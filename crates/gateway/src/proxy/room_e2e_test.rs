//! Room correction from end to end: a simulated 5.1 room is measured through
//! the gateway, solved, and a film played through the profile carries the
//! solved response in every speaker. Real media-core, transcoder and ffmpeg;
//! prints its timings with `--nocapture`.

use std::f64::consts::TAU;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use media_core::config::PrincipalMode;
use media_core::room::{Layout, float_wav};
use serde_json::{Value, json};
use transcoder::args::HwEncoder;
use transcoder::concurrency::{Caps, Limiter};
use transcoder::session::SessionManager;

use super::room_test::{SECRET, listen, recording, serve_media_core, wav};
use crate::testutil::{ALICE, json_req, member, send, state_in};

#[path = "../../../room-correction/tests/support/mod.rs"]
mod support;

const RATE: usize = 48_000;
const LAYOUT: Layout = Layout::Surround51;
const SECONDS: usize = 12;
const SEATS: usize = 2;
const SPOTS: usize = 2;

/// Three tones per film channel, none shared: bass that may move between
/// speakers, and midrange the correction only shapes. The LFE channel, and
/// what reaches the LFE speaker, is bass.
fn tones(channel: usize) -> [f64; 3] {
    let c = channel as f64;
    let mid = if channel == 3 {
        77.0
    } else {
        700.0 + 130.0 * c
    };
    [35.0 + 5.0 * c, 85.0 + 5.0 * c, mid]
}

fn ffmpeg(args: &[&str]) -> Vec<u8> {
    let out = Command::new("ffmpeg")
        .args(["-v", "error", "-y"])
        .args(args)
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{args:?}: {err}");
    out.stdout
}

fn film(dir: &Path) -> String {
    let samples: Vec<f32> = (0..SECONDS * RATE)
        .flat_map(|n| {
            (0..6).map(move |c| {
                let t = n as f64 / RATE as f64;
                (0.05 * tones(c).iter().map(|hz| (TAU * hz * t).sin()).sum::<f64>()) as f32
            })
        })
        .collect();
    let sound = dir.join("film.wav");
    std::fs::write(&sound, float_wav(6, &samples)).unwrap();
    let film = dir.join("film.mp4").to_string_lossy().into_owned();
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        &format!("testsrc=size=160x120:rate=24:duration={SECONDS}"),
        "-i",
        sound.to_str().unwrap(),
        "-c:v",
        "libx264",
        "-preset",
        "ultrafast",
        "-pix_fmt",
        "yuv420p",
        "-g",
        "48",
        "-c:a",
        "ac3",
        "-b:a",
        "640k",
        &film,
    ]);
    film
}

/// Amplitude of `hz` in the second of `x` that starts at `from`.
fn tone(x: impl Iterator<Item = f64>, hz: f64) -> f64 {
    let (mut re, mut im) = (0.0, 0.0);
    for (n, s) in x.enumerate() {
        let (sin, cos) = (TAU * hz * n as f64 / RATE as f64).sin_cos();
        re += s * cos;
        im += s * sin;
    }
    re.hypot(im)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_measured_room_shapes_every_speaker_of_a_film() {
    let have = |bin: &str| Command::new(bin).arg("-version").output().is_ok();
    if !have("ffmpeg") {
        eprintln!("SKIP: no ffmpeg");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (tc_listener, tc_url) = listen().await;
    let (mc_listener, mc_url) = listen().await;
    let db = serve_media_core(mc_listener, dir.path(), Some(tc_url.clone())).await;
    let limits = Caps {
        max_total: 2,
        max_cpu: 2,
    };
    let scratch = dir.path().join("scratch");
    let transcoder = transcoder::AppState {
        sessions: SessionManager::new(
            Limiter::new(limits),
            "ffmpeg".into(),
            scratch.clone(),
            HwEncoder::Cpu,
        ),
        principal_mode: PrincipalMode::Enforce,
        internal_principal_secret: Some(std::sync::Arc::new(SECRET.into())),
        langid: Default::default(),
        subtext: transcoder::subtext::Subtext::new("ffmpeg", f64::INFINITY),
        subtitle_tools: Default::default(),
    };
    tokio::spawn(async move {
        axum::serve(tc_listener, transcoder::build_router(transcoder))
            .await
            .unwrap()
    });
    let st = state_in(
        &dir,
        &[
            ("USE_MEDIA_CORE", "1"),
            ("ROOM_CORRECTION_ENABLED", "1"),
            ("MEDIA_CORE_URL", &mc_url),
            ("MEDIA_TRANSCODER_URL", &tc_url),
        ],
    )
    .await;
    let alice = member(&st, ALICE, "alice", "user").await;
    let app = crate::router(st);
    let post = async |path: &str, body: Value| -> Value {
        let r = send(&app, json_req("POST", path, Some(&alice), Some(&body))).await;
        assert_eq!(r.status, 200, "{path}: {}", r.body);
        serde_json::from_str(&r.body).unwrap()
    };

    // Two seats, two spots each; simulating the room is most of the test.
    let session = post(
        "/api/media/room/sessions",
        json!({ "name": "Simulated", "layout": "5.1" }),
    )
    .await;
    let id = session["id"].as_str().unwrap();
    let started = Instant::now();
    let room = support::Room::random(LAYOUT, SEATS, 4);
    let heard: Vec<(usize, usize, Vec<f32>)> = std::thread::scope(|scope| {
        let mut phones = Vec::new();
        for seat in 0..SEATS {
            for (spot, at) in room.spots(seat, SPOTS, 0.25, 1).into_iter().enumerate() {
                let room = &room;
                phones.push(scope.spawn(move || {
                    let n = seat * SPOTS + spot;
                    let phone = support::Phone {
                        start: 0.1 + 0.09 * n as f64,
                        seed: n as u64,
                        ..Default::default()
                    };
                    let heard = support::record(LAYOUT, &room.responses(at), &phone);
                    (seat + 1, spot + 1, heard)
                }));
            }
        }
        phones.into_iter().map(|p| p.join().unwrap()).collect()
    });
    println!("simulated in {:?}", started.elapsed());
    let started = Instant::now();
    for (seat, spot, heard) in &heard {
        let uri = format!("/api/media/room/sessions/{id}/captures?seat={seat}&spot={spot}");
        let r = send(&app, recording(&uri, Some(&alice), wav(heard).into())).await;
        let answer: Value = serde_json::from_str(&r.body).unwrap();
        assert_eq!(
            answer["accepted"], true,
            "seat {seat} spot {spot}: {answer}"
        );
    }
    println!(
        "{} recordings analysed in {:?}",
        heard.len(),
        started.elapsed()
    );

    // The first request gives up; the solve goes on, and asking again gets it.
    let solve = format!("/api/media/room/sessions/{id}/solve");
    let started = Instant::now();
    let cut = tokio::time::timeout(
        Duration::from_millis(100),
        send(
            &app,
            json_req("POST", &solve, Some(&alice), Some(&json!({}))),
        ),
    )
    .await;
    assert!(cut.is_err(), "a solve this fast makes the test say nothing");
    let profile = post(&solve, json!({})).await;
    println!("solved in {:?}: {}", started.elapsed(), profile["seats"]);
    assert_eq!(profile["corrects"], true, "{profile}");
    for seat in profile["seats"].as_array().unwrap() {
        assert!(seat["predicted_after_db"].as_f64() < seat["before_db"].as_f64());
    }
    let made: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM room_profiles")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(made, 1, "the cut request and the second made one profile");

    // The film, through the gateway.
    let film = film(dir.path());
    let file: i64 = sqlx::query_scalar(
        "INSERT INTO media_files (path, size_bytes, mtime, container, duration_secs, video_codec, \
         video_height, video_profile, audio_tracks_json, subtitle_tracks_json, scanned_at) \
         VALUES (?, 1000000, 't', 'mp4', ?, 'h264', 120, 'High', ?, '[]', 't') RETURNING id",
    )
    .bind(&film)
    .bind(SECONDS as i64)
    .bind(r#"[{"index":1,"codec":"ac3","channels":6}]"#)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    let movie: i64 = sqlx::query_scalar(
        "INSERT INTO movies (title, year, added_at, file_id) VALUES ('T', 2020, 't', ?) \
         RETURNING id",
    )
    .bind(file)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    let play = format!("/api/media/playback/movie/{movie}");
    let caps = json!({ "native_hls": true, "audio_codecs": ["aac", "ac3"] });
    let plain = post(&play, caps.clone()).await;
    assert_eq!(plain["delivery"], "progressive");
    let mut with = caps;
    with["room_profile"] = profile["id"].clone();
    let played = post(&play, with).await;
    assert_eq!(played["room_correction"], "applied", "{played}");
    assert_eq!(played["delivery"], "hls");

    let playlist = std::fs::read_dir(&scratch)
        .unwrap()
        .flatten()
        .map(|e| e.path().join("index.m3u8"))
        .find(|p| p.exists())
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while !std::fs::read_to_string(&playlist)
        .unwrap()
        .contains("ENDLIST")
    {
        assert!(Instant::now() < deadline, "the film never finished");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let decode = |input: &str| -> Vec<f64> {
        ffmpeg(&[
            "-i",
            input,
            "-map",
            "0:a:0",
            "-af",
            "channelmap=map=0|1|2|3|4|5",
            "-f",
            "f32le",
            "-",
        ])
        .chunks_exact(4)
        .map(|b| f64::from(f32::from_le_bytes(b.try_into().unwrap())))
        .collect()
    };
    let (before, after) = (decode(&film), decode(playlist.to_str().unwrap()));

    let (taps, pairs, filters): (i64, String, Vec<u8>) =
        sqlx::query_as("SELECT taps, pairs_json, filters FROM room_profiles")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    let pairs: Vec<[usize; 2]> = serde_json::from_str(&pairs).unwrap();
    let filters: Vec<f64> = filters
        .chunks_exact(4)
        .map(|b| f64::from(f32::from_le_bytes(b.try_into().unwrap())))
        .collect();
    let (mut worst, mut compared, mut moved) = (0.0f64, 0, 0.0f64);
    for input in 0..6 {
        for hz in tones(input) {
            let level = |x: &[f64], c: usize| {
                let second = x[5 * RATE * 6..6 * RATE * 6].iter().skip(c).step_by(6);
                tone(second.copied(), hz)
            };
            let source = level(&before, input);
            for output in 0..6 {
                if output == 3 && hz > 120.0 {
                    continue; // AAC's LFE channel carries bass only
                }
                let want = pairs
                    .iter()
                    .position(|p| *p == [input, output])
                    .map_or(0.0, |k| {
                        let taps = taps as usize;
                        tone(filters[k * taps..(k + 1) * taps].iter().copied(), hz)
                    });
                let got = level(&after, output) / source;
                let floor = 0.01; // -40 dB
                if want < floor {
                    assert!(got < 2.0 * floor, "{input}->{output} {hz} Hz: {got:.4}");
                    continue;
                }
                let error = (20.0 * (got / want).log10()).abs();
                worst = worst.max(error);
                compared += 1;
                if input == output {
                    moved = moved.max((20.0 * want.log10()).abs());
                }
                assert!(
                    error < 0.5,
                    "{input}->{output} {hz} Hz: {got:.4}, solved {want:.4}"
                );
            }
        }
    }
    println!(
        "{} filters; {compared} responses compared, worst {worst:.3} dB, largest change \
         {moved:.1} dB",
        pairs.len()
    );
    assert!(moved > 0.5, "the profile changes nothing to measure");
}
