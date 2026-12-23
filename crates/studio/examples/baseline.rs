//! Step 0 baseline: how long TODAY's home server takes from a play request to
//! the first playable HLS segment, and what the 5th simultaneous viewer gets.
//!
//! It drives the home product's real `transcoder::session::SessionManager`
//! exactly as `crates/transcoder/src/routes.rs` (`grant`) does: build the
//! probe row, `plan_transcode(row, caps)`, fill `StartOpts`, `start()`, then
//! poll for what the player polls for: the on-disk playlist listing a segment
//! and that segment existing with bytes in it.
//!
//!   cargo run --release -p studio --features baseline --example baseline -- <media-dir>
//!
//! `<media-dir>` must hold h264_1080p.mkv, hevc_1080p.mkv, mpeg2_1080p.mkv
//! (see docs/baseline.md for the ffmpeg lines that make them).

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use media_core::capability::ClientCaps;
use media_core::models::MediaFileRow;
use transcoder::args::HwEncoder;
use transcoder::concurrency::{Caps, Limiter};
use transcoder::plan::{TranscodePlan, plan_sidecar_subtitle, plan_transcode};
use transcoder::session::{SessionManager, StartError, StartOpts};

struct Case {
    label: &'static str,
    file: &'static str,
    codec: &'static str,
    audio: &'static str,
}

const CASES: &[Case] = &[
    Case {
        label: "H.264/AAC 1080p in MKV (copy-remux, no re-encode)",
        file: "h264_1080p.mkv",
        codec: "h264",
        audio: "aac",
    },
    Case {
        label: "HEVC/AAC 1080p (real transcode to H.264)",
        file: "hevc_1080p.mkv",
        codec: "hevc",
        audio: "aac",
    },
    Case {
        label: "MPEG-2/AC-3 1080p (real transcode to H.264 + AAC)",
        file: "mpeg2_1080p.mkv",
        codec: "mpeg2video",
        audio: "ac3",
    },
];

fn row(dir: &Path, case: &Case, id: i64) -> MediaFileRow {
    let path = dir.join(case.file);
    let size = std::fs::metadata(&path).expect("media file").len() as i64;
    MediaFileRow {
        id,
        path: path.to_string_lossy().into_owned(),
        size_bytes: size,
        mtime: "2026-01-01T00:00:00Z".into(),
        container: Some("matroska".into()),
        duration_secs: Some(60),
        video_codec: Some(case.codec.into()),
        video_height: Some(1080),
        video_profile: Some("High".into()),
        video_codec_tag: None,
        hdr_format: None,
        audio_tracks_json: format!(
            r#"[{{"index":1,"codec":"{}","channels":1,"language":"eng"}}]"#,
            case.audio
        ),
        subtitle_tracks_json: "[]".into(),
        scanned_at: "2026-01-01T00:00:00Z".into(),
    }
}

/// What the web player (hls.js in a browser) advertises.
fn browser_caps() -> ClientCaps {
    ClientCaps {
        containers: vec!["mp4".into(), "webm".into()],
        video_codecs: vec!["h264".into()],
        ..ClientCaps::default()
    }
}

fn opts(row: &MediaFileRow, viewer: &str) -> (StartOpts, TranscodePlan) {
    let caps = browser_caps();
    let plan = plan_transcode(row, &caps);
    let source_avg_kbps = u32::try_from(row.size_bytes * 8 / 60 / 1000).ok();
    (
        StartOpts {
            media_kind: "movie".into(),
            media_id: row.id,
            sub: viewer.into(),
            input_path: row.path.clone(),
            plan: plan.clone(),
            start_secs: 0,
            source_codec: row.video_codec.clone(),
            source_profile: row.video_profile.clone(),
            source_avg_kbps,
            client_max_kbps: None,
            duration_secs: row.duration_secs,
            owner: Some(viewer.into()),
            subtitle: plan_sidecar_subtitle(row),
            audio_tracks: row.audio_tracks(),
        },
        plan,
    )
}

/// The first segment the playlist lists, once it is on disk and non-empty.
async fn first_playable(manifest: &Path) -> Option<PathBuf> {
    let text = tokio::fs::read_to_string(manifest).await.ok()?;
    let seg = text
        .lines()
        .find(|l| !l.starts_with('#') && !l.trim().is_empty())?;
    let p = manifest.parent()?.join(seg.trim());
    let len = tokio::fs::metadata(&p).await.ok()?.len();
    (len > 0).then_some(p)
}

async fn time_one(mgr: &SessionManager, o: StartOpts) -> Result<Duration, StartError> {
    let t0 = Instant::now();
    let id = mgr.start(o).await?;
    let manifest = mgr.manifest_path(&id).await.expect("manifest path");
    loop {
        if first_playable(&manifest).await.is_some() {
            let d = t0.elapsed();
            mgr.stop(&id).await;
            return Ok(d);
        }
        if t0.elapsed() > Duration::from_secs(120) {
            mgr.stop(&id).await;
            panic!("no playable segment within 120 s");
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn manager(tmp: &Path) -> SessionManager {
    // Production defaults: MAX_CONCURRENT_TRANSCODES=4, MAX_CONCURRENT_CPU_TRANSCODES=1.
    SessionManager::new(
        Limiter::new(Caps::default()),
        "ffmpeg".into(),
        tmp.to_path_buf(),
        HwEncoder::Cpu,
    )
}

fn stats(mut v: Vec<f64>) -> (f64, f64, f64) {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    (v[0], v[v.len() / 2], v[v.len() - 1])
}

#[tokio::main]
async fn main() {
    let dir = PathBuf::from(
        std::env::args()
            .nth(1)
            .expect("usage: baseline <media-dir>"),
    );
    let scratch = std::env::temp_dir().join(format!("studio-baseline-{}", std::process::id()));
    std::fs::create_dir_all(&scratch).unwrap();
    let caps = Caps::default();
    println!(
        "caps: max_total={} max_cpu={} encoder=cpu(libx264) cores={}",
        caps.max_total,
        caps.max_cpu,
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(0)
    );

    println!("\n== single viewer: play request -> first playable segment (5 runs each) ==");
    for (i, case) in CASES.iter().enumerate() {
        let r = row(&dir, case, 100 + i as i64);
        let mut runs = Vec::new();
        let mut plan_txt = String::new();
        for n in 0..5 {
            let mgr = manager(&scratch.join(format!("single-{i}-{n}")));
            let (o, plan) = opts(&r, "viewer-1");
            plan_txt = match &plan {
                TranscodePlan::DirectPlay { reason } => format!("direct play ({reason})"),
                TranscodePlan::Transcode {
                    video,
                    audio,
                    segment_format,
                    ..
                } => {
                    format!("{video:?} / {audio:?} / {segment_format:?}")
                }
            };
            let d = time_one(&mgr, o).await.expect("start");
            runs.push(d.as_secs_f64());
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        let all = runs
            .iter()
            .map(|s| format!("{s:.3}"))
            .collect::<Vec<_>>()
            .join(", ");
        let (min, med, max) = stats(runs);
        println!(
            "{}\n  plan: {plan_txt}\n  runs(s): {all}\n  min {min:.3}  median {med:.3}  worst {max:.3}",
            case.label
        );
    }

    println!("\n== five simultaneous viewers, five different titles ==");
    for case in CASES {
        let mgr = manager(&scratch.join(format!("five-{}", case.codec)));
        let mut handles = Vec::new();
        for v in 0..5i64 {
            // Distinct media ids: the same title would coalesce onto one session.
            let r = row(&dir, case, 1000 + v);
            let (o, _) = opts(&r, &format!("viewer-{}", v + 1));
            let mgr = mgr.clone();
            handles.push(tokio::spawn(async move {
                // Stagger by 50 ms so "the 5th" is well defined.
                tokio::time::sleep(Duration::from_millis(50 * v as u64)).await;
                let t0 = Instant::now();
                match mgr.start(o).await {
                    Ok(id) => {
                        let manifest = mgr.manifest_path(&id).await.unwrap();
                        loop {
                            if first_playable(&manifest).await.is_some() {
                                return (v + 1, Ok((id, t0.elapsed())));
                            }
                            if t0.elapsed() > Duration::from_secs(180) {
                                return (v + 1, Err("no segment in 180 s".to_string()));
                            }
                            tokio::time::sleep(Duration::from_millis(5)).await;
                        }
                    }
                    Err(e) => (v + 1, Err(format!("REFUSED: {e}"))),
                }
            }));
        }
        println!("{}", case.label);
        let mut ids = Vec::new();
        for h in handles {
            let (v, r) = h.await.unwrap();
            match r {
                Ok((id, d)) => {
                    println!("  viewer {v}: first segment after {:.3} s", d.as_secs_f64());
                    ids.push(id);
                }
                Err(e) => println!("  viewer {v}: {e}"),
            }
        }
        for id in ids {
            mgr.stop(&id).await;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let _ = std::fs::remove_dir_all(&scratch);
}
