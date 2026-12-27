//! Real-ffmpeg end-to-end for the pre-encode store (gated like `real_ffmpeg.rs`):
//!
//!   1. build a short lavfi clip,
//!   2. Play it COLD through the real router (grant → manifest lists a segment
//!      → first segment received) and time it,
//!   3. pre-encode it with the real worker (real ffmpeg, the worker's own argv),
//!   4. Play it again — now served from the store — and time that,
//!   5. prove the pre-encoded play used no ffmpeg slot, returned a complete
//!      playlist at once, and that the stored title is the one a finished live
//!      session produces (same playlist).
//!
//! Both timings are printed (run with `-- --nocapture`). They are from this
//! machine, with the software encoder, on a synthetic clip — an illustration
//! of the mechanism, not a prediction for the NAS.
//!
//!   cargo test -p transcoder --features requires-ffmpeg --test preencode_e2e -- --nocapture

#![cfg(feature = "requires-ffmpeg")]

mod subs_fixture;

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use media_core::capability::ClientCaps;
use media_core::config::PrincipalMode;
use serde_json::{Value, json};
use subs_fixture::{ffmpeg_bin, ffprobe_bin};
use tower::ServiceExt;
use transcoder::args::HwEncoder;
use transcoder::concurrency::{Caps, Limiter};
use transcoder::langid::LangId;
use transcoder::plan::{ReencodePolicy, VideoCodec};
use transcoder::preencode::types::{CapsProfile, Job, QUEUE_FILE_NAME, QueueFile};
use transcoder::preencode::worker::{Tick, Window, WorkerEnv};
use transcoder::preencode::{Handle, Store, Worker, WorkerConfig};
use transcoder::routes::GrantFile;
use transcoder::session::SessionManager;
use transcoder::{AppState, build_router};

fn runnable(bin: &str) -> bool {
    std::process::Command::new(bin)
        .arg("-version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

const CLIP_SECS: u32 = 20;

/// 20 s of 720p H.264 + AAC in Matroska: big enough that a re-encode to 480p
/// takes real work, small enough to run in a test.
fn make_fixture(dir: &Path) -> std::path::PathBuf {
    let fixture = dir.join("clip.mkv");
    let status = std::process::Command::new(ffmpeg_bin())
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
        ])
        .arg(format!(
            "testsrc2=size=1280x720:rate=24:duration={CLIP_SECS}"
        ))
        .args(["-f", "lavfi", "-i"])
        .arg(format!("sine=frequency=440:duration={CLIP_SECS}"))
        .args([
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-pix_fmt",
            "yuv420p",
            "-g",
            "48",
            "-c:a",
            "aac",
            "-shortest",
        ])
        .arg(&fixture)
        .status()
        .expect("spawn ffmpeg to build fixture");
    assert!(status.success(), "ffmpeg failed to build the fixture");
    fixture
}

/// Always inside the window, on an idle box.
struct OpenWindow;

impl WorkerEnv for OpenWindow {
    fn unix_now(&self) -> u64 {
        1_800_000_000
    }
    fn local_minute_of_day(&self) -> u32 {
        120
    }
    fn load1(&self) -> Option<f64> {
        Some(0.0)
    }
    fn process_cpu_secs(&self, _pid: u32) -> Option<f64> {
        None
    }
}

async fn post(app: &Router, uri: &str, body: String) -> (StatusCode, Value) {
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn get(app: &Router, uri: &str) -> (StatusCode, Vec<u8>) {
    let resp = app
        .clone()
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 64 << 20)
        .await
        .unwrap();
    (status, bytes.to_vec())
}

fn first_segment(playlist: &str) -> Option<String> {
    playlist
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with('#'))
        .map(str::to_string)
}

/// One Play, as the gateway + player do it: grant, poll the manifest until it
/// lists a segment, fetch that segment. Returns (grant JSON, time from the
/// grant request to the first segment being received, the segment's bytes).
async fn play(app: &Router, body: &str) -> (Value, Duration, Vec<u8>) {
    let t0 = Instant::now();
    let (status, grant) = post(app, "/api/transcode/grant", body.to_string()).await;
    assert_eq!(status, StatusCode::OK, "{grant}");
    let manifest_url = grant["manifestUrl"].as_str().unwrap().to_string();
    let base = manifest_url.trim_end_matches("index.m3u8").to_string();
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let (status, bytes) = get(app, &manifest_url).await;
        if status == StatusCode::OK
            && let Some(seg) = first_segment(&String::from_utf8_lossy(&bytes))
        {
            let (status, seg_bytes) = get(app, &format!("{base}{seg}")).await;
            if status == StatusCode::OK && !seg_bytes.is_empty() {
                return (grant, t0.elapsed(), seg_bytes);
            }
        }
        assert!(Instant::now() < deadline, "no first segment within 60 s");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn preencoded_play_needs_no_ffmpeg_and_starts_faster_than_a_cold_one() {
    run(false).await;
}

/// The same with the HEVC re-encode switched on and a client that takes it:
/// fMP4 segments plus an init segment, all from the store.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn preencoded_hevc_play_is_served_whole_from_the_store() {
    run(true).await;
}

async fn run(hevc: bool) {
    let ffmpeg = ffmpeg_bin();
    if !runnable(&ffmpeg) {
        eprintln!("SKIP preencode e2e: ffmpeg not runnable ({ffmpeg:?})");
        return;
    }
    let tmp = tempfile::tempdir().expect("tmpdir");
    let fixture = make_fixture(tmp.path());
    let size = std::fs::metadata(&fixture).unwrap().len();

    let store = Store::open(tmp.path().join("preencode"), 1 << 30)
        .await
        .unwrap();
    // Not about how full the disk of the machine running this is.
    store.set_space_probe(std::sync::Arc::new(|_| Some((1 << 50, 1 << 50))));
    // The software encoder, one CPU transcode slot — the NAS's worst case.
    let mut sessions = SessionManager::new(
        Limiter::new(Caps {
            max_total: 1,
            max_cpu: 1,
        }),
        ffmpeg.clone(),
        tmp.path().join("scratch"),
        HwEncoder::Cpu,
    )
    .with_preencode(Handle::new(store.clone()));
    if hevc {
        sessions.set_reencode_policy(ReencodePolicy {
            codecs: vec![VideoCodec::Hevc],
        });
    }
    let app = build_router(AppState {
        sessions: sessions.clone(),
        principal_mode: PrincipalMode::Off,
        internal_principal_secret: None,
        langid: LangId::default(),
        subtext: transcoder::subtext::Subtext::new("ffmpeg", f64::INFINITY),
        subtitle_tools: Default::default(),
    });

    // The grant `file` object media-core would send for this clip, and a
    // 480p-capped H.264 client: a real video re-encode (scale + libx264).
    let file = GrantFile {
        id: Some(1),
        path: fixture.to_string_lossy().into_owned(),
        container: Some("matroska".into()),
        size_bytes: size as i64,
        duration_secs: Some(i64::from(CLIP_SECS)),
        video_codec: Some("h264".into()),
        video_height: Some(720),
        video_profile: Some("High".into()),
        video_codec_tag: None,
        hdr_format: None,
        audio_tracks_json: "[{\"index\":1,\"codec\":\"aac\",\"channels\":1}]".into(),
        subtitle_tracks_json: "[]".into(),
    };
    let caps = ClientCaps {
        containers: vec!["mp4".into()],
        video_codecs: vec!["h264".into()],
        max_height: Some(480),
        hls_fmp4_hevc: hevc,
        ..ClientCaps::default()
    };
    let body = json!({
        "file": file,
        "caps": { "containers": ["mp4"], "video_codecs": ["h264"], "max_height": 480, "hdr": false, "hls_fmp4_hevc": hevc },
        "media_kind": "movie",
        "media_id": 1,
        "sub": "e2e",
        "start_secs": 0,
    })
    .to_string();

    // ── 1. cold Play ──────────────────────────────────────────────────────
    let (cold_grant, cold, cold_seg) = play(&app, &body).await;
    assert_eq!(cold_grant["preencoded"], false);
    assert_eq!(
        sessions.limiter().active(),
        (1, 1),
        "a cold play holds the CPU slot"
    );
    let cold_sid = cold_grant["sessionId"].as_str().unwrap().to_string();
    let cold_manifest_url = cold_grant["manifestUrl"].as_str().unwrap().to_string();
    // Let the live session finish so its final playlist can be compared.
    let deadline = Instant::now() + Duration::from_secs(120);
    let live_playlist = loop {
        let (_, bytes) = get(&app, &cold_manifest_url).await;
        let text = String::from_utf8_lossy(&bytes).into_owned();
        if text.contains("#EXT-X-ENDLIST") {
            break text;
        }
        assert!(Instant::now() < deadline, "live session never finished");
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    sessions.stop(&cold_sid).await;
    assert_eq!(sessions.limiter().active(), (0, 0));

    // ── 2. pre-encode with the worker ─────────────────────────────────────
    let queue = QueueFile {
        version: 1,
        generated_at: 0,
        jobs: vec![Job {
            file_id: 1,
            media_kind: "movie".into(),
            priority: 1,
            file: file.clone(),
            profile: CapsProfile::from_request(&caps, false),
        }],
    };
    std::fs::write(
        store.root().join(QUEUE_FILE_NAME),
        serde_json::to_vec(&queue).unwrap(),
    )
    .unwrap();
    let mut worker = Worker::with_env(
        sessions.clone(),
        store.clone(),
        WorkerConfig {
            window: Window::parse("00:00-24:00"),
            poll: Duration::from_millis(100),
            ..WorkerConfig::default()
        },
        Arc::new(OpenWindow),
    );
    let t_encode = Instant::now();
    let tick = worker.tick().await;
    let encode = t_encode.elapsed();
    assert!(matches!(tick, Tick::Encoded { .. }), "worker: {tick:?}");
    let stats = store.stats();
    assert_eq!(stats.entries, 1);

    // ── 3. pre-encoded Play, with the only slot taken by someone else ─────
    let someone_else = sessions.limiter().try_acquire(true).unwrap();
    let (pre_grant, pre, pre_seg) = play(&app, &body).await;
    assert_eq!(pre_grant["preencoded"], true, "{pre_grant}");
    assert_eq!(
        sessions.limiter().active(),
        (1, 1),
        "the pre-encoded play took no slot"
    );
    let (status, bytes) = get(&app, pre_grant["manifestUrl"].as_str().unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    let pre_playlist = String::from_utf8(bytes).unwrap();
    assert!(pre_playlist.trim_end().ends_with("#EXT-X-ENDLIST"));
    // The stored title is the title a finished live session produced.
    assert_eq!(
        pre_playlist, live_playlist,
        "same playlist as the finished live session"
    );
    let is_segment = |l: &&str| !l.is_empty() && !l.starts_with('#');
    let segments = pre_playlist.lines().filter(is_segment).count();
    assert!(
        segments >= (CLIP_SECS / 2) as usize - 1,
        "{segments} segments"
    );
    // Every segment is there already (a seek to the end is a file read).
    let last = pre_playlist.lines().rfind(is_segment).unwrap();
    let base = pre_grant["manifestUrl"]
        .as_str()
        .unwrap()
        .trim_end_matches("index.m3u8")
        .to_string();
    let (status, last_bytes) = get(&app, &format!("{base}{last}")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(!last_bytes.is_empty());
    if hevc {
        assert!(pre_playlist.contains("#EXT-X-MAP:URI=\"init.mp4\""));
        let (status, init) = get(&app, &format!("{base}init.mp4")).await;
        assert_eq!(status, StatusCode::OK);
        // init + first segment is a playable HEVC file under Apple's tag.
        let joined = tmp.path().join("joined.mp4");
        std::fs::write(&joined, [init, pre_seg.clone()].concat()).unwrap();
        let out = std::process::Command::new(ffprobe_bin())
            .args(["-v", "error", "-select_streams", "v:0"])
            .args(["-show_entries", "stream=codec_name,codec_tag_string"])
            .args(["-of", "csv=p=0"])
            .arg(&joined)
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "hevc,hvc1");
    } else {
        assert!(!pre_playlist.contains("#EXT-X-MAP"));
    }
    drop(someone_else);

    println!();
    println!(
        "── pre-encode e2e (this machine, software encoder {}, synthetic {CLIP_SECS}s 720p→480p clip) ──",
        if hevc { "libx265" } else { "libx264" }
    );
    println!(
        "cold Play, request → first segment received:         {:>7.1} ms",
        cold.as_secs_f64() * 1000.0
    );
    println!(
        "pre-encoded Play, request → first segment received:  {:>7.1} ms",
        pre.as_secs_f64() * 1000.0
    );
    println!(
        "worker encode of the whole clip (+ thumbnails):      {:>7.1} ms",
        encode.as_secs_f64() * 1000.0
    );
    println!(
        "store entry: {} bytes, {} segments; first segment identical to live: {}",
        stats.bytes,
        segments,
        cold_seg == pre_seg
    );
    println!();

    assert!(
        pre < cold,
        "pre-encoded ({pre:?}) should start faster than cold ({cold:?})"
    );
}

/// A Dolby Vision profile 8 title is a copy for an HDR client. Pre-encoded, it
/// must still go out with its Dolby Vision record: that is added when
/// `init.mp4` is served, so the store holds ffmpeg's own bytes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_preencoded_profile_8_title_keeps_its_dolby_vision_record() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let real = ffmpeg_bin();
    if !runnable(&real) {
        eprintln!("SKIP preencode e2e: ffmpeg not runnable ({real:?})");
        return;
    }
    let real_probe = ffprobe_bin();
    let tmp = tempfile::tempdir().expect("tmpdir");
    let which = |bin: &str| {
        let out = std::process::Command::new("sh")
            .args(["-c", "command -v -- \"$1\"", "sh", bin])
            .output()
            .unwrap();
        assert!(out.status.success(), "cannot resolve {bin:?}");
        let resolved = String::from_utf8(out.stdout)
            .unwrap()
            .trim_end_matches(['\r', '\n'])
            .to_string();
        assert!(!resolved.is_empty(), "cannot resolve {bin:?}");
        let path = std::path::PathBuf::from(resolved);
        if path.is_relative() {
            std::env::current_dir().unwrap().join(path)
        } else {
            path
        }
    };
    // No encoder here writes Dolby Vision, so ffprobe is wrapped: it answers
    // the profile 8 question itself and passes everything else through.
    let bin = tmp.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    symlink(which(&real), bin.join("ffmpeg")).unwrap();
    symlink(which(&real_probe), bin.join("ffprobe-real")).unwrap();
    let probe = bin.join("ffprobe");
    let record = r#"{"streams":[{"side_data_list":[{"dv_profile":8,"dv_level":6,"rpu_present_flag":1,"el_present_flag":0,"bl_present_flag":1,"dv_bl_signal_compatibility_id":1}]}]}"#;
    std::fs::write(
        &probe,
        format!(
            "#!/bin/sh\ncase \"$*\" in *\"stream_side_data -print_format\"*) echo '{record}'; exit 0;; esac\nexec \"${{0%/*}}/ffprobe-real\" \"$@\"\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(&probe, std::fs::Permissions::from_mode(0o755)).unwrap();

    let fixture = tmp.path().join("p8.mkv");
    let status = std::process::Command::new(&real)
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args([
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=640x360:rate=24:duration=8",
        ])
        .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=8"])
        .args([
            "-c:v",
            "libx265",
            "-preset",
            "ultrafast",
            "-pix_fmt",
            "yuv420p10le",
        ])
        .args(["-x265-params", "keyint=48:log-level=error", "-c:a", "aac"])
        .arg(&fixture)
        .status()
        .unwrap();
    assert!(status.success());

    let store = Store::open(tmp.path().join("preencode"), 1 << 30)
        .await
        .unwrap();
    // Not about how full the disk of the machine running this is.
    store.set_space_probe(std::sync::Arc::new(|_| Some((1 << 50, 1 << 50))));
    let sessions = SessionManager::new(
        Limiter::new(Caps {
            max_total: 1,
            max_cpu: 1,
        }),
        bin.join("ffmpeg").to_string_lossy().into_owned(),
        tmp.path().join("scratch"),
        HwEncoder::Cpu,
    )
    .with_preencode(Handle::new(store.clone()));
    let app = build_router(AppState {
        sessions: sessions.clone(),
        principal_mode: PrincipalMode::Off,
        internal_principal_secret: None,
        langid: LangId::default(),
        subtext: transcoder::subtext::Subtext::new("ffmpeg", f64::INFINITY),
        subtitle_tools: Default::default(),
    });
    let file = GrantFile {
        id: Some(8),
        path: fixture.to_string_lossy().into_owned(),
        container: Some("matroska".into()),
        size_bytes: std::fs::metadata(&fixture).unwrap().len() as i64,
        duration_secs: Some(8),
        video_codec: Some("hevc".into()),
        video_height: Some(360),
        video_profile: Some("Main 10".into()),
        video_codec_tag: None,
        hdr_format: Some("Dolby Vision P8".into()),
        audio_tracks_json: "[{\"index\":1,\"codec\":\"aac\",\"channels\":1}]".into(),
        subtitle_tracks_json: "[]".into(),
    };
    let caps = ClientCaps {
        containers: vec!["mp4".into()],
        video_codecs: vec!["h264".into(), "hevc".into()],
        max_height: Some(2160),
        hdr: true,
        hls_fmp4_hevc: true,
        ..ClientCaps::default()
    };
    let body = json!({
        "file": file,
        "caps": { "containers": ["mp4"], "video_codecs": ["h264", "hevc"], "max_height": 2160,
                  "hdr": true, "hls_fmp4_hevc": true },
        "media_kind": "movie",
        "media_id": 8,
        "sub": "e2e",
        "start_secs": 0,
    })
    .to_string();
    let init_of = async |grant: &Value| {
        let base = grant["manifestUrl"].as_str().unwrap();
        let base = base.trim_end_matches("index.m3u8");
        let (status, init) = get(&app, &format!("{base}init.mp4")).await;
        assert_eq!(status, StatusCode::OK);
        init
    };
    let records = |init: &[u8]| init.windows(4).filter(|w| w == b"dvvC").count();

    // Live first: the behaviour a pre-encoded play has to match.
    let (live, _, _) = play(&app, &body).await;
    assert_eq!(live["preencoded"], false);
    let live_init = init_of(&live).await;
    assert_eq!(records(&live_init), 1, "the live copy carries the record");
    sessions.stop(live["sessionId"].as_str().unwrap()).await;

    let queue = QueueFile {
        version: 1,
        generated_at: 0,
        jobs: vec![Job {
            file_id: 8,
            media_kind: "movie".into(),
            priority: 1,
            file: file.clone(),
            profile: CapsProfile::from_request(&caps, false),
        }],
    };
    std::fs::write(
        store.root().join(QUEUE_FILE_NAME),
        serde_json::to_vec(&queue).unwrap(),
    )
    .unwrap();
    let mut worker = Worker::with_env(
        sessions.clone(),
        store.clone(),
        WorkerConfig {
            window: Window::parse("00:00-24:00"),
            poll: Duration::from_millis(100),
            ..WorkerConfig::default()
        },
        Arc::new(OpenWindow),
    );
    let tick = worker.tick().await;
    assert!(matches!(tick, Tick::Encoded { .. }), "worker: {tick:?}");

    let (pre, _, segment) = play(&app, &body).await;
    assert_eq!(pre["preencoded"], true, "{pre}");
    assert_eq!(init_of(&pre).await, live_init, "same init as the live copy");
    assert!(!segment.is_empty());
}
