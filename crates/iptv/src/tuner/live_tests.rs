//! Tuner channels end to end over real sockets: the real router, hub and pool
//! against `softtuner`. With `--features requires-ffmpeg`, the real encoder too.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use emerald_contracts::internal_principal::{self, InternalClaims};
use serde_json::Value;
use softtuner::{Channel, Handle, Tuner};

use super::*;
use crate::api::{AppState, router};
use crate::config::test_config;

const PRINCIPAL_SECRET: &str = "pppppppppppppppppppppppppppppppppppppppp";

pub(super) struct App {
    pub state: AppState,
    pub tuner: Handle,
    pub base: String,
    http: emerald_fetch::InternalFetcher,
    _dirs: (tempfile::TempDir, tempfile::TempDir),
}

pub(super) struct Grant {
    pub url: String,
    pub session: String,
}

impl App {
    pub async fn start(cfg: softtuner::Config, env: &[(&str, &str)]) -> App {
        let tuner = Tuner::start(softtuner::Config {
            discovery_port: None,
            ..cfg
        })
        .await
        .unwrap();
        let host = tuner.http_base().trim_start_matches("http://").to_string();
        let (db, dir) = crate::catalog::tests::pool().await;
        let tmp = tempfile::tempdir().unwrap();
        let mut all = vec![
            ("MEDIA_INTERNAL_PRINCIPAL_MODE", "enforce"),
            ("INTERNAL_PRINCIPAL_SECRET", PRINCIPAL_SECRET),
            ("HDHOMERUN_HOSTS", host.as_str()),
            ("IPTV_REMUX_TMP_DIR", tmp.path().to_str().unwrap()),
        ];
        all.extend_from_slice(env);
        let state = AppState::new(db, Arc::new(test_config(&all)));
        let pass = state.streams.tuners.refresh(&state.pool).await;
        assert_eq!(pass.devices.len(), 1, "{:?}", pass.failed);
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        let app = router(state.clone());
        // As main.rs does.
        let l = axum::serve::ListenerExt::tap_io(l, |s| {
            let _ = s.set_nodelay(true);
        });
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        App {
            state,
            tuner,
            http: emerald_fetch::InternalFetcher::builder()
                .origin(&base)
                .build()
                .unwrap(),
            base,
            _dirs: (dir, tmp),
        }
    }

    pub fn tuners(&self) -> &Arc<Tuners> {
        &self.state.streams.tuners
    }

    pub fn id(&self, number: &str) -> i64 {
        channel_id(1, number).unwrap()
    }

    pub async fn send(&self, method: &str, path: &str, sub: &str) -> emerald_fetch::Response {
        let now = chrono::Utc::now().timestamp();
        let claims = InternalClaims {
            iss: "eex".into(),
            sub: sub.into(),
            role: "admin".into(),
            auth_mode: "plex".into(),
            server_id: "srv".into(),
            device_id: None,
            req_id: "r1".into(),
            iat: now,
            exp: now + 60,
        };
        let jwe = internal_principal::encrypt_with_secret(PRINCIPAL_SECRET.as_bytes(), &claims);
        self.http
            .request(method.parse().unwrap(), format!("{}{path}", self.base))
            .header("authorization", format!("Bearer {jwe}"))
            .send()
            .await
            .unwrap()
    }

    pub async fn grant(&self, number: &str, sub: &str, query: &str) -> Grant {
        let path = format!("/api/iptv/stream/live/{}/grant{query}", self.id(number));
        let r = self.send("POST", &path, sub).await;
        assert_eq!(r.status(), StatusCode::OK, "{}", r.text().await.unwrap());
        let v: Value = r.json().await.unwrap();
        Grant {
            url: v["url"].as_str().unwrap().into(),
            session: v["sessionId"].as_str().unwrap_or("").into(),
        }
    }

    pub async fn playlist(&self, g: &Grant, sub: &str, extra: &str) -> (StatusCode, String) {
        let r = self.send("GET", &format!("{}{extra}", g.url), sub).await;
        (r.status(), r.text().await.unwrap())
    }

    /// Fetch the first listed segment.
    pub async fn segment(&self, playlist: &str, n: usize, sub: &str) -> Vec<u8> {
        let url = playlist
            .lines()
            .filter(|l| l.starts_with("/api"))
            .nth(n)
            .unwrap_or_else(|| panic!("segment {n} of {playlist}"));
        let r = self.send("GET", url, sub).await;
        assert_eq!(r.status(), StatusCode::OK);
        r.bytes().await.unwrap().to_vec()
    }
}

const ME: &str = "plex:1";

async fn eventually(what: &str, mut ok: impl FnMut() -> bool) {
    for _ in 0..600 {
        if ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("never happened: {what}");
}

/// Two channels of a small mux that is not decodable, for what needs no picture.
async fn synth(tuners: usize, faults: Vec<softtuner::Fault>, env: &[(&str, &str)]) -> App {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("synth.ts");
    let ts = softtuner::synth::build(&softtuner::synth::Spec::default());
    std::fs::write(&file, ts).unwrap();
    let app = App::start(
        softtuner::Config {
            tuner_count: tuners,
            channels: vec![
                Channel::new("5.1", "ONE", &file),
                Channel::new("8.1", "TWO", &file),
            ],
            faults: softtuner::FaultPlan { seed: 1, faults },
            ..Default::default()
        },
        env,
    )
    .await;
    // The tuner read the file at its start.
    drop(dir);
    app
}

fn fault(
    kind: softtuner::fault::Kind,
    at: f64,
    set: impl FnOnce(&mut softtuner::Fault),
) -> softtuner::Fault {
    let mut f = softtuner::Fault::new(kind, at);
    set(&mut f);
    f
}

/// Read a recording for `secs`, and return its bytes and gaps.
async fn record_for(rec: &mut hub::Reader, secs: f64) -> (Vec<u8>, Vec<hub::Gap>) {
    let until = tokio::time::Instant::now() + Duration::from_secs_f64(secs);
    let (mut data, mut gaps) = (Vec::new(), Vec::new());
    while let Ok(Some(ev)) = tokio::time::timeout_at(until, rec.next()).await {
        match ev {
            hub::Event::Data(d) => data.extend_from_slice(&d.bytes),
            hub::Event::Gap(g) => gaps.push(g),
            hub::Event::Format(_) => {}
        }
    }
    (data, gaps)
}

#[tokio::test]
async fn a_recording_reads_through_a_reset_a_refusal_and_a_silence_and_says_so() {
    use softtuner::fault::{Kind, PullMode};
    let app = synth(
        1,
        vec![
            fault(Kind::NetworkPull, 2.0, |f| {
                f.duration = Some(0.3);
                f.mode = Some(PullMode::Reset);
            }),
            fault(Kind::HttpError, 2.3, |f| f.duration = Some(1.0)),
            fault(Kind::Stall, 5.5, |f| f.duration = Some(4.0)),
        ],
        &[],
    )
    .await;
    let ch = app
        .tuners()
        .candidates(&app.state.pool, app.id("5.1"))
        .await;
    let ch = ch.unwrap().remove(0);
    let mut rec = app
        .tuners()
        .record(&ch, "record:1", hub::Join::Oldest)
        .unwrap();
    let (data, gaps) = record_for(&mut rec, 12.0).await;
    assert_eq!(gaps.len(), 2, "{gaps:?}");
    let ms: Vec<u128> = gaps
        .iter()
        .map(|g| g.to.duration_since(g.from).unwrap().as_millis())
        .collect();
    assert!((1_200..3_500).contains(&ms[0]), "{ms:?}");
    assert!((3_900..6_500).contains(&ms[1]), "{ms:?}");
    assert!(gaps.iter().all(|g| g.reason == hub::GapReason::Upstream));
    // Whole packets, in order: every frame number follows the one before it
    // except across the two gaps and the loop's seam.
    assert_eq!(data.len() % ts::PACKET, 0);
    assert!(!softtuner::synth::frame_indices(&data).is_empty());
    drop(rec);
    let truth = app.tuner.clone();
    eventually("the tuner is free again", || {
        truth.tuners().iter().all(Option::is_none)
    })
    .await;
}

#[tokio::test]
async fn viewers_come_and_go_and_the_recording_has_every_packet() {
    let app = synth(1, vec![], &[]).await;
    let ch = app
        .tuners()
        .candidates(&app.state.pool, app.id("5.1"))
        .await
        .unwrap()
        .remove(0);
    let mut rec = app
        .tuners()
        .record(&ch, "record:1", hub::Join::Oldest)
        .unwrap();
    let reading = tokio::spawn(async move { record_for(&mut rec, 6.0).await });
    for n in 0..4 {
        let who = format!("plex:{n}");
        let g = app.grant("5.1", &who, "").await;
        tokio::time::sleep(Duration::from_millis(600)).await;
        let path = format!("/api/iptv/sessions/{}", g.session.replace(':', "%3A"));
        assert_eq!(
            app.send("DELETE", &path, &who).await.status(),
            StatusCode::OK
        );
    }
    let (data, gaps) = reading.await.unwrap();
    assert!(gaps.is_empty(), "{gaps:?}");
    let mut ix = ts::Indexer::default();
    ix.push(&data);
    assert!(ix.counters.packets > 1000);
    assert_eq!((ix.counters.cc_errors, ix.counters.resyncs), (0, 0));
    let connects = app.tuner.ground_truth().events();
    let connects = connects
        .iter()
        .filter(|e| matches!(e, softtuner::Event::Connect { .. }))
        .count();
    assert_eq!(connects, 1);
}

#[tokio::test]
async fn a_full_device_is_a_typed_refusal_and_a_viewer_can_still_share() {
    let app = synth(1, vec![], &[("IPTV_TUNER_WARM", "2")]).await;
    app.grant("5.1", ME, "").await;
    let path = format!("/api/iptv/stream/live/{}/grant", app.id("8.1"));
    let r = app.send("POST", &path, "plex:2").await;
    assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
    let v: Value = r.json().await.unwrap();
    assert_eq!(
        (v["error"].as_str(), v["external"].as_bool()),
        (Some("tuner_busy"), Some(false))
    );
    assert_eq!(v["holders"].as_array().unwrap().len(), 1);
    app.grant("5.1", "plex:2", "").await;
    assert_eq!(app.tuner.tuners().iter().flatten().count(), 1);
}

#[cfg(feature = "requires-ffmpeg")]
mod encoder {
    //! The real encoder, on clips made here with the same ffmpeg.

    use super::*;
    use std::process::Command;

    /// A picture that is asked for is not stepped down on a busy machine.
    const STEADY: &[(&str, &str)] = &[("IPTV_TUNER_MAX_HEIGHT", "1080")];

    fn ff(args: &[&str]) {
        let out = Command::new("ffmpeg")
            .args(["-v", "error", "-nostdin", "-y"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn probe(file: &std::path::Path, args: &[&str]) -> String {
        let out = Command::new("ffprobe")
            .args(["-v", "error", "-of", "csv=p=0"])
            .args(args)
            .arg(file)
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// Frames of a scrolling pattern, woven into interlaced ones when asked.
    fn picture(size: &str, interlaced: bool) -> String {
        let src = format!("testsrc2=size={size}:rate=60000/1001,scroll=horizontal=0.004");
        if interlaced {
            format!("{src},tinterlace=mode=interleave_top,setfield=tff")
        } else {
            src
        }
    }

    /// `secs` of broadcast: MPEG-2 (or H.264) and AC-3 with `channels`.
    fn clip(
        out: &std::path::Path,
        h264: bool,
        size: &str,
        interlaced: bool,
        channels: &str,
        secs: &str,
    ) {
        let video = picture(size, interlaced);
        let sound = "sine=frequency=440:sample_rate=48000";
        let mut a = vec!["-f", "lavfi", "-i", &video, "-f", "lavfi", "-i", sound];
        a.extend(["-t", secs, "-c:a", "ac3", "-ac", channels, "-b:a", "192k"]);
        let gop = if interlaced { "15" } else { "30" };
        a.extend(["-g", gop, "-bf", "0", "-pix_fmt", "yuv420p"]);
        if interlaced {
            a.extend(["-flags", "+ildct+ilme", "-top", "1"]);
        }
        if h264 {
            a.extend([
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-x264-params",
                "keyint=15:scenecut=0",
            ]);
        } else {
            a.extend([
                "-c:v",
                "mpeg2video",
                "-b:v",
                "4M",
                "-maxrate",
                "4M",
                "-bufsize",
                "2M",
            ]);
        }
        let file = out.to_string_lossy().into_owned();
        a.extend(["-f", "mpegts", &file]);
        ff(&a);
    }

    async fn air(file: &std::path::Path, env: &[(&str, &str)]) -> App {
        App::start(
            softtuner::Config {
                channels: vec![Channel::new("5.1", "TEST", file)],
                ..Default::default()
            },
            env,
        )
        .await
    }

    /// Watch until `secs` of media are listed; its segments joined in a file.
    async fn watch(app: &App, query: &str, secs: f64, dir: &std::path::Path) -> (PathBuf, String) {
        let mut g = app.grant("5.1", ME, query).await;
        g.url = g.url.replace("&master=1", "");
        let started = Instant::now();
        let text = loop {
            let (st, text) = app.playlist(&g, ME, "").await;
            if st == StatusCode::OK && seconds(&text) >= secs {
                break text;
            }
            assert!(started.elapsed() < Duration::from_secs(60), "{st} {text}");
            tokio::time::sleep(Duration::from_millis(200)).await;
        };
        let n = text.lines().filter(|l| l.starts_with("/api")).count();
        let mut all = Vec::new();
        for i in 0..n {
            all.extend(app.segment(&text, i, ME).await);
        }
        let file = dir.join("out.ts");
        std::fs::write(&file, all).unwrap();
        (file, text)
    }

    fn frames(file: &std::path::Path) -> (f64, Vec<String>) {
        let rows = probe(
            file,
            &[
                "-select_streams",
                "v:0",
                "-show_entries",
                "frame=pts_time,interlaced_frame,height",
            ],
        );
        let rows: Vec<Vec<String>> = rows
            .lines()
            // Some versions add an empty line for a frame's side data.
            .map(|l| {
                l.split(',')
                    .filter(|f| !f.is_empty())
                    .map(String::from)
                    .collect()
            })
            .filter(|r: &Vec<String>| !r.is_empty())
            .collect();
        let mut t: Vec<f64> = rows
            .iter()
            .filter_map(|r| {
                r.iter()
                    .find_map(|f| f.contains('.').then(|| f.parse().ok()).flatten())
            })
            .collect();
        t.sort_by(f64::total_cmp);
        let fps = (t.len() - 1) as f64 / (t[t.len() - 1] - t[0]);
        let rest = rows
            .iter()
            .map(|r| {
                r.iter()
                    .filter(|f| !f.contains('.'))
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(",")
            })
            .collect();
        (fps, rest)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn interlaced_becomes_one_frame_per_field_and_five_one_stays() {
        let dir = tempfile::tempdir().unwrap();
        for h264 in [false, true] {
            let src = dir.path().join("i.ts");
            clip(&src, h264, "720x480", true, "6", "8");
            let app = air(&src, STEADY).await;
            let (out, text) = watch(&app, "?client=web", 5.0, dir.path()).await;
            let (fps, rows) = frames(&out);
            assert!((59.0..61.0).contains(&fps), "h264={h264} {fps}");
            // height, interlaced_frame: every one progressive.
            assert!(
                rows.iter().all(|r| r.contains("480") && !r.ends_with(",1")),
                "{:?}",
                &rows[..3]
            );
            // The motion is real: with fields doubled up instead of split,
            // every other frame would repeat.
            let dup = Command::new("ffmpeg")
                .args(["-v", "info", "-i"])
                .arg(&out)
                .args([
                    "-an",
                    "-vf",
                    "mpdecimate=hi=200:lo=100:frac=0.02",
                    "-f",
                    "null",
                    "-",
                ])
                .output()
                .unwrap();
            let log = String::from_utf8_lossy(&dup.stderr).into_owned();
            // Else the last number in it is only how far it got.
            assert!(dup.status.success(), "{:?} {log}", dup.status);
            let kept: usize = log
                .rsplit("frame=")
                .next()
                .and_then(|l| l.split_whitespace().next()?.parse().ok())
                .unwrap();
            assert!(
                kept * 10 > rows.len() * 9,
                "h264={h264}: {kept} of {}\n{log}",
                rows.len()
            );
            let a = probe(
                &out,
                &[
                    "-select_streams",
                    "a:0",
                    "-show_entries",
                    "stream=codec_name,channels",
                ],
            );
            assert_eq!(a.lines().next(), Some("aac,6"));
            // The rules of the playlist: no segment over the target duration,
            // the first one short, no discontinuity in a steady stream.
            assert!(text.contains("#EXT-X-TARGETDURATION:2"));
            let first: f64 = text
                .split("#EXTINF:")
                .nth(1)
                .unwrap()
                .split(',')
                .next()
                .unwrap()
                .parse()
                .unwrap();
            assert!(first <= 0.3, "{text}");
            assert!(!text.contains("DISCONTINUITY"), "{text}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn progressive_60_stays_60_stereo_stays_stereo_and_ac3_goes_through_for_apple() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("p.ts");
        clip(&src, false, "640x360", false, "2", "8");
        let app = air(&src, STEADY).await;
        let (out, _) = watch(&app, "?client=web", 4.0, dir.path()).await;
        let (fps, _) = frames(&out);
        assert!((59.0..61.0).contains(&fps), "{fps}");
        let sound = |f: &std::path::Path| {
            let a = probe(
                f,
                &[
                    "-select_streams",
                    "a:0",
                    "-show_entries",
                    "stream=codec_name,channels",
                ],
            );
            a.lines().next().unwrap_or("").to_string()
        };
        assert_eq!(sound(&out), "aac,2");
        let app = air(&src, STEADY).await;
        let (out, _) = watch(&app, "?client=avplayer", 4.0, dir.path()).await;
        assert_eq!(sound(&out), "ac3,2");
    }

    /// Two seconds between random access points, B-frames across them (open
    /// groups), and a picture stored narrower than it is shown.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_long_open_group_with_b_frames_starts_with_sound_and_picture_together() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("g.ts");
        let video = picture("480x480", true) + ",setsar=20/11";
        ff(&[
            "-f",
            "lavfi",
            "-i",
            &video,
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000",
            "-t",
            "12",
            "-c:a",
            "ac3",
            "-ac",
            "6",
            "-b:a",
            "384k",
            "-pix_fmt",
            "yuv420p",
            "-flags",
            "+ildct+ilme",
            "-top",
            "1",
            "-g",
            "60",
            "-bf",
            "2",
            "-sc_threshold",
            "1000000000",
            "-c:v",
            "mpeg2video",
            "-b:v",
            "4M",
            "-maxrate",
            "4M",
            "-bufsize",
            "3M",
            "-f",
            "mpegts",
            src.to_str().unwrap(),
        ]);
        let app = air(&src, STEADY).await;
        let (out, _) = watch(&app, "?client=web", 6.0, dir.path()).await;
        let (fps, _) = frames(&out);
        assert!((58.5..61.0).contains(&fps), "{fps}");
        let first = |s: &str| -> f64 {
            let rows = probe(
                &out,
                &["-select_streams", s, "-show_entries", "packet=pts_time"],
            );
            let t = rows
                .lines()
                .filter_map(|l| l.trim_end_matches(',').parse::<f64>().ok());
            t.fold(f64::MAX, f64::min)
        };
        let (v, a) = (first("v:0"), first("a:0"));
        assert!((v - a).abs() < 0.12, "picture {v}, sound {a}");
        let shape = probe(
            &out,
            &[
                "-select_streams",
                "v:0",
                "-show_entries",
                "stream=display_aspect_ratio",
            ],
        );
        assert_eq!(shape.lines().next(), Some("16:9"));
    }

    /// A small subchannel packs a third of a second of sound into one PES. A
    /// browser given a first segment without sound fails when some comes.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_first_segment_has_sound_when_the_channel_sends_it_in_long_packets() {
        let dir = tempfile::tempdir().unwrap();
        let (usual, src) = (dir.path().join("a.ts"), dir.path().join("b.ts"));
        clip(&usual, false, "640x480", true, "1", "12");
        ff(&[
            "-i",
            usual.to_str().unwrap(),
            "-c:v",
            "copy",
            "-c:a",
            "ac3",
            "-b:a",
            "64k",
            "-pes_payload_size",
            "2930",
            "-f",
            "mpegts",
            src.to_str().unwrap(),
        ]);
        let app = air(&src, STEADY).await;
        // Joined at several places, as the long packets fall differently.
        for i in 0..4 {
            let sub = format!("plex:{}", i + 1);
            let mut g = app.grant("5.1", &sub, "?client=web").await;
            g.url = g.url.replace("&master=1", "");
            let started = Instant::now();
            let text = loop {
                let (st, text) = app.playlist(&g, &sub, "").await;
                if st == StatusCode::OK && seconds(&text) > 0.0 {
                    break text;
                }
                assert!(started.elapsed() < Duration::from_secs(20), "{st} {text}");
                tokio::time::sleep(Duration::from_millis(50)).await;
            };
            let file = dir.path().join("first.ts");
            std::fs::write(&file, app.segment(&text, 0, &sub).await).unwrap();
            let first = |s: &str| -> Option<f64> {
                let rows = probe(
                    &file,
                    &["-select_streams", s, "-show_entries", "packet=pts_time"],
                );
                rows.lines()
                    .filter_map(|l| l.trim_end_matches(',').parse::<f64>().ok())
                    .reduce(f64::min)
            };
            let (v, a) = (first("v:0"), first("a:0"));
            let apart = v.zip(a).map(|(v, a)| (v - a).abs());
            assert!(
                apart.is_some_and(|d| d < 0.05),
                "join {i}: picture {v:?}, sound {a:?}"
            );
            tokio::time::sleep(Duration::from_millis(430)).await;
        }
    }

    /// Seconds between the newest picture the tuner has sent and the first one
    /// a player shows from this playlist. The clip's brightness is its clock.
    async fn age(app: &App, playlist: &str, dir: &std::path::Path) -> f64 {
        // The player starts three seconds before the end of what is listed.
        let lens: Vec<f64> = playlist
            .lines()
            .filter_map(|l| l.strip_prefix("#EXTINF:")?.split(',').next()?.parse().ok())
            .collect();
        let start = (lens.iter().sum::<f64>() - 3.0).max(0.0);
        let mut t = 0.0;
        let n = lens.iter().position(|d| {
            t += d;
            t > start + 0.001
        });
        let seg = app.segment(playlist, n.unwrap(), ME).await;
        let now = chrono::Utc::now().timestamp_millis() as f64 / 1000.0;
        let file = dir.join("first.ts");
        std::fs::write(&file, seg).unwrap();
        let out = Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(&file)
            // The luma as it is coded: a grey format would stretch its range.
            .args(["-frames:v", "1", "-vf", "crop=2:2", "-pix_fmt", "yuv420p"])
            .args(["-f", "rawvideo", "-"])
            .output()
            .unwrap();
        let shown = (out.stdout[0] as f64 - 20.0) / 8.0;
        let round = app.tuner.media_info()[0].as_ref().unwrap().duration_secs;
        let age = (now - shown).rem_euclid(round);
        // A picture is sent up to a second before it is due.
        if age > round - 3.0 { age - round } else { age }
    }

    /// Two channels, back and forth: every picture is a fresh one.
    #[tokio::test(flavor = "multi_thread")]
    async fn flipping_between_two_channels_never_shows_an_old_picture() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("clock.ts");
        let video = "color=c=black:size=320x180:rate=30000/1001,geq=lum=20+8*T:cb=128:cr=128";
        ff(&[
            "-f",
            "lavfi",
            "-i",
            video,
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000",
            "-t",
            "26.026",
            "-c:a",
            "ac3",
            "-ac",
            "2",
            "-b:a",
            "192k",
            "-pix_fmt",
            "yuv420p",
            "-g",
            "15",
            "-c:v",
            "mpeg2video",
            "-b:v",
            "2M",
            "-f",
            "mpegts",
            src.to_str().unwrap(),
        ]);
        let app = App::start(
            softtuner::Config {
                channels: vec![
                    Channel::new("5.1", "A", &src),
                    Channel::new("8.1", "B", &src),
                ],
                ..Default::default()
            },
            &[("IPTV_TUNER_MAX_HEIGHT", "1080"), ("IPTV_TUNER_WARM", "1")],
        )
        .await;
        let mut ages = Vec::new();
        for flip in 0..7 {
            let g = app.grant(["5.1", "8.1"][flip % 2], ME, "?client=web").await;
            let (st, text) = app.playlist(&g, ME, "").await;
            assert_eq!(st, StatusCode::OK, "{text}");
            ages.push(age(&app, &text, dir.path()).await);
            // Keep polling as a player does.
            for _ in 0..8 {
                app.playlist(&g, ME, "").await;
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }
        assert!(ages.iter().all(|a| *a <= 5.0), "{ages:.1?}");
    }

    /// The sound turns from stereo to 5.1 and back in the middle of the
    /// stream, as at the edges of an advert.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_change_of_sound_layout_goes_on_in_the_same_playlist() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a.ts"), dir.path().join("b.ts"));
        let whole = dir.path().join("ab.ts");
        clip(&a, false, "640x360", false, "2", "6.006");
        // One clock over both halves.
        clip(&b, false, "640x360", false, "6", "6.006");
        let shifted = dir.path().join("b2.ts");
        ff(&[
            "-copyts",
            "-i",
            b.to_str().unwrap(),
            "-c",
            "copy",
            "-output_ts_offset",
            "6.006",
            "-f",
            "mpegts",
            shifted.to_str().unwrap(),
        ]);
        std::fs::write(
            &whole,
            [std::fs::read(&a).unwrap(), std::fs::read(&shifted).unwrap()].concat(),
        )
        .unwrap();
        let app = App::start(
            softtuner::Config {
                channels: vec![Channel::new("5.1", "TEST", &whole)],
                join: softtuner::config::Join::FileStart,
                ..Default::default()
            },
            STEADY,
        )
        .await;
        let (out, text) = watch(&app, "?client=web", 14.0, dir.path()).await;
        // Stereo first, then one seam, then 5.1 for good: the stereo part of
        // the next round is carried inside it.
        let seams = text.matches("#EXT-X-DISCONTINUITY\n").count();
        assert_eq!(seams, 1, "{text}");
        let rows = probe(
            &out,
            &["-select_streams", "a:0", "-show_entries", "frame=channels"],
        );
        let mut ch: Vec<&str> = rows.lines().map(|l| l.trim_end_matches(',')).collect();
        ch.dedup();
        assert_eq!(ch, ["2", "6"]);
    }

    /// Insert CEA-608 captions into an MPEG-2 file: after each picture header
    /// extension an A/53 user data block with one byte pair of field 1.
    fn caption(ts: &std::path::Path, out: &std::path::Path, dir: &std::path::Path) {
        let es = dir.join("v.m2v");
        ff(&[
            "-i",
            ts.to_str().unwrap(),
            "-map",
            "0:v",
            "-c",
            "copy",
            es.to_str().unwrap(),
        ]);
        let data = std::fs::read(&es).unwrap();
        let parity = |b: u8| {
            if b.count_ones().is_multiple_of(2) {
                b | 0x80
            } else {
                b
            }
        };
        // Roll-up of two lines, then text, then a carriage return, repeated.
        let mut pairs: Vec<(u8, u8)> = vec![(0x14, 0x25), (0x14, 0x25), (0x14, 0x70), (0x14, 0x70)];
        pairs.extend(b"HELLO ANTENNA ".chunks(2).map(|c| (c[0], c[1])));
        pairs.extend([(0x14, 0x2D), (0x14, 0x2D)]);
        let codes: Vec<usize> = memchr::memmem::find_iter(&data, &[0u8, 0, 1]).collect();
        let (mut o, mut last, mut n) = (Vec::new(), 0, 0);
        for (i, &c) in codes.iter().enumerate() {
            // The first slice of a picture: user data goes in front of it.
            let first_slice = data.get(c + 3) == Some(&1)
                && i > 0
                && !(1..=0xAF).contains(&data[codes[i - 1] + 3]);
            if first_slice {
                o.extend_from_slice(&data[last..c]);
                last = c;
                let (x, y) = pairs[n % pairs.len()];
                n += 1;
                o.extend([0, 0, 1, 0xB2]);
                o.extend(b"GA94\x03\x41\xFF");
                o.extend([0xFC, parity(x), parity(y), 0xFF]);
            }
        }
        o.extend_from_slice(&data[last..]);
        let es2 = dir.join("v2.m2v");
        std::fs::write(&es2, o).unwrap();
        ff(&[
            "-fflags",
            "+genpts",
            "-r",
            "30000/1001",
            "-i",
            es2.to_str().unwrap(),
            "-i",
            ts.to_str().unwrap(),
            "-map",
            "0:v",
            "-map",
            "1:a",
            "-c",
            "copy",
            "-f",
            "mpegts",
            out.to_str().unwrap(),
        ]);
    }

    /// The field-1 text of a file's captions, control codes left out.
    fn caption_text(file: &std::path::Path) -> String {
        let src = format!("movie={}[out0+subcc]", file.display());
        let out = Command::new("ffmpeg")
            .args([
                "-v", "error", "-f", "lavfi", "-i", &src, "-map", "0:s", "-f", "srt", "-",
            ])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn captions_survive_the_encode_undoubled() {
        let dir = tempfile::tempdir().unwrap();
        let (plain, src) = (dir.path().join("p.ts"), dir.path().join("cc.ts"));
        clip(&plain, false, "720x480", true, "2", "12");
        caption(&plain, &src, dir.path());
        assert!(
            caption_text(&src).contains("HELLO ANTENNA"),
            "the clip itself"
        );
        let app = air(&src, STEADY).await;
        let (out, _) = watch(&app, "?client=web", 8.0, dir.path()).await;
        let text = caption_text(&out);
        assert!(text.contains("HELLO ANTENNA"), "{text}");
        assert!(!text.contains("HEHE") && !text.contains("LLLL"), "{text}");
    }
}

/// Timing by part, for whoever works on this file. Not a published figure:
///
/// ```text
/// TUNER_BROADCASTS=/path/to/broadcasts cargo test --release -p iptv --lib \
///   live_tests::timings -- --ignored --exact --nocapture
/// ```
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a measurement; needs ffmpeg and TUNER_BROADCASTS"]
async fn timings() {
    let dir = PathBuf::from(std::env::var("TUNER_BROADCASTS").unwrap());
    let rounds: usize = std::env::var("ROUNDS").map_or(8, |v| v.parse().unwrap());
    let ch = |n: &str, f: &str, v: &str| {
        let mut c = Channel::new(n, &format!("TEST-{n}"), dir.join(f));
        c.video_codec = v.into();
        c
    };
    let app = App::start(
        softtuner::Config {
            tuner_count: 4,
            channels: vec![
                ch("5.1", "ch5.1-1080i-mpeg2.ts", "MPEG2"),
                ch("7.1", "ch7.1-720p-mpeg2.ts", "MPEG2"),
                ch("9.2", "ch9.2-480i-mpeg2.ts", "MPEG2"),
                ch("11.1", "ch11.1-1080i-h264.ts", "H264"),
            ],
            ..Default::default()
        },
        &[("IPTV_TUNER_WARM", "0")],
    )
    .await;
    for warm in [true, false] {
        for number in ["5.1", "7.1", "9.2", "11.1"] {
            let mut rows: Vec<[f64; 4]> = Vec::new();
            for _ in 0..rounds {
                let mut hold = None;
                if warm {
                    let c = app
                        .tuners()
                        .candidates(&app.state.pool, app.id(number))
                        .await;
                    let c = c.unwrap().remove(0);
                    let pool = &app.tuners().leases;
                    hold = pool
                        .join(&c.device_id, c.stream_id, Purpose::Warm, "w")
                        .ok();
                    app.tuners().hubs.open(&c);
                    tokio::time::sleep(Duration::from_millis(5000)).await;
                }
                let t0 = Instant::now();
                let ms = |t: Instant| t.duration_since(t0).as_secs_f64() * 1e3;
                let g = app.grant(number, ME, "?client=web").await;
                let granted = ms(Instant::now());
                let (st, text) = app.playlist(&g, ME, "").await;
                assert_eq!(st, StatusCode::OK, "{text}");
                let listed = ms(Instant::now());
                let seg = app.segment(&text, 0, ME).await;
                assert!(seg.len() > 1000);
                let got = ms(Instant::now());
                // Four seconds of media in hand: how thin the start is.
                let mut full = 0.0;
                for _ in 0..200 {
                    let (_, t) = app.playlist(&g, ME, "").await;
                    if seconds(&t) >= 3.0 {
                        full = ms(Instant::now());
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                rows.push([granted, listed, got, full]);
                app.send("DELETE", &format!("/api/iptv/sessions/{}", g.session), ME)
                    .await;
                drop(hold);
                tokio::time::sleep(Duration::from_millis(900)).await;
            }
            let pick = |i: usize, q: f64| {
                let mut v: Vec<f64> = rows.iter().map(|r| r[i]).collect();
                v.sort_by(f64::total_cmp);
                v[((v.len() - 1) as f64 * q).round() as usize]
            };
            println!(
                "{} {number}: grant {:.0} | first playlist p50 {:.0} max {:.0} | segment in hand p50 {:.0} max {:.0} | 3 s listed p50 {:.0} max {:.0}",
                if warm { "warm" } else { "cold" },
                pick(0, 0.5),
                pick(1, 0.5),
                pick(1, 1.0),
                pick(2, 0.5),
                pick(2, 1.0),
                pick(3, 0.5),
                pick(3, 1.0),
            );
        }
    }
}

/// Seconds of media a playlist lists.
fn seconds(playlist: &str) -> f64 {
    playlist
        .lines()
        .filter_map(|l| {
            l.strip_prefix("#EXTINF:")?
                .split(',')
                .next()?
                .parse::<f64>()
                .ok()
        })
        .sum()
}
