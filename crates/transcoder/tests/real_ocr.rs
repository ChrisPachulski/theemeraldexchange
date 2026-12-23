//! Image-subtitle OCR against real `ffmpeg` and `tesseract`.
//!
//! Gated behind `requires-ffmpeg` like `real_ffmpeg.rs`, and skipped at run
//! time when either tool (or the English pack) is missing, so the default
//! `cargo test -p transcoder` stays hermetic.
//!
//! The fixtures in `tests/fixtures/ocr/` are SYNTHETIC renderings, not disc
//! rips: three English cues drawn with a free font into a genuine PGS stream
//! (`synthetic_pgs.mkv`) and, through ffmpeg's `dvdsub` encoder, a genuine
//! DVD subtitle stream (`synthetic_dvd.mkv`). Stream 0 is the image track,
//! stream 1 the same cues as SubRip text, which is the reference here.

#![cfg(feature = "requires-ffmpeg")]

use std::path::{Path, PathBuf};
use std::process::Command;

use transcoder::subs::ocr::{OcrOptions, OcrTools, read_image_track_with};
use transcoder::subs::{Cue, vtt};

fn ffmpeg_bin() -> String {
    std::env::var("TRANSCODER_FFMPEG_BIN").unwrap_or_else(|_| "ffmpeg".to_string())
}

fn tesseract_bin() -> String {
    std::env::var("TRANSCODER_TESSERACT_BIN").unwrap_or_else(|_| "tesseract".to_string())
}

/// Both tools present, and Tesseract has its English pack?
fn tools() -> Option<OcrTools> {
    let ffmpeg = ffmpeg_bin();
    let tesseract = tesseract_bin();
    let ok = |bin: &str, arg: &str, needle: &str| {
        Command::new(bin).arg(arg).output().is_ok_and(|o| {
            let mut text = String::from_utf8_lossy(&o.stdout).into_owned();
            text.push_str(&String::from_utf8_lossy(&o.stderr));
            o.status.success() && text.contains(needle)
        })
    };
    if !ok(&ffmpeg, "-version", "ffmpeg") {
        eprintln!("SKIP: no ffmpeg ({ffmpeg})");
        return None;
    }
    if !ok(&tesseract, "--list-langs", "eng") {
        eprintln!("SKIP: no tesseract with the eng pack ({tesseract})");
        return None;
    }
    Some(OcrTools {
        ffmpeg_bin: ffmpeg,
        tesseract_bin: Some(tesseract),
        threads: 2,
        background: None,
    })
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/ocr")
        .join(name)
}

/// The text track beside the image track, via ffmpeg's own WebVTT muxer.
fn reference(file: &Path) -> Vec<Cue> {
    let out = Command::new(ffmpeg_bin())
        .args(["-v", "error", "-nostdin", "-i"])
        .arg(file)
        .args(["-map", "0:1", "-f", "webvtt", "-"])
        .output()
        .expect("run ffmpeg");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    vtt::parse(&String::from_utf8_lossy(&out.stdout))
}

fn edit_distance(a: &str, b: &str) -> usize {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, x) in a.iter().enumerate() {
        let mut cur = vec![i + 1];
        for (j, y) in b.iter().enumerate() {
            cur.push(
                (prev[j + 1] + 1)
                    .min(cur[j] + 1)
                    .min(prev[j] + usize::from(x != y)),
            );
        }
        prev = cur;
    }
    prev[b.len()]
}

async fn check(tools: &OcrTools, name: &str, codec: &str) {
    let file = fixture(name);
    let want = reference(&file);
    assert_eq!(want.len(), 3, "fixture reference");
    let report = read_image_track_with(tools, &file, 0, codec, Some("eng"), &OcrOptions::default())
        .await
        .unwrap_or_else(|e| panic!("{name}: {e}"));
    assert_eq!(report.pack, "eng");
    assert_eq!(report.cues.len(), want.len(), "{name}: {:?}", report.cues);
    let (mut errors, mut chars) = (0, 0);
    for (got, want) in report.cues.iter().zip(&want) {
        assert!(
            got.start_ms.abs_diff(want.start_ms) <= 2 && got.end_ms.abs_diff(want.end_ms) <= 2,
            "{name}: cue times {}-{} vs {}-{}",
            got.start_ms,
            got.end_ms,
            want.start_ms,
            want.end_ms
        );
        assert_eq!(
            got.text.lines().count(),
            want.text.lines().count(),
            "{name}: line breaks kept: {:?} vs {:?}",
            got.text,
            want.text
        );
        let plain = vtt::plain_text(&got.text);
        errors += edit_distance(&plain, &vtt::plain_text(&want.text));
        chars += want.text.chars().count();
    }
    // Engine versions differ in the odd character; a broken pipeline does not
    // get anywhere near this.
    assert!(
        errors * 10 <= chars,
        "{name}: {errors} character errors in {chars}: {:?}",
        report.cues
    );
    assert!(
        report.mean_confidence > 60.0,
        "{name}: confidence {}",
        report.mean_confidence
    );
}

#[tokio::test]
async fn reads_a_pgs_track_with_real_tools() {
    let Some(tools) = tools() else { return };
    check(&tools, "synthetic_pgs.mkv", "hdmv_pgs_subtitle").await;
}

#[tokio::test]
async fn reads_a_dvd_track_with_real_tools() {
    let Some(tools) = tools() else { return };
    check(&tools, "synthetic_dvd.mkv", "dvd_subtitle").await;
}
