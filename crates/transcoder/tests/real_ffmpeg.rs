//! Real-ffmpeg integration coverage (§4 transcoder).
//!
//! GATED behind the `requires-ffmpeg` cargo feature (off by default) so the
//! ordinary `cargo test -p transcoder` stays hermetic and needs no ffmpeg on
//! the box. The full unit suite exercises the session state machine against a
//! shell stub (see `session.rs` `mod tests`); it deliberately never decodes a
//! byte — that is the honest scaffold boundary the module doc calls out. The
//! gap that leaves: nothing proved the argv we hand ffmpeg actually produces
//! *playable* HLS.
//!
//! This suite closes that gap with the smallest honest end-to-end check:
//!   1. generate a ~1s fixture via `ffmpeg -f lavfi -i testsrc`,
//!   2. assemble the production argv with the crate's real
//!      [`transcoder::args::ffmpeg_args`],
//!   3. run REAL ffmpeg with it,
//!   4. assert `index.m3u8` is valid HLS and a `seg_*.ts` is ffprobe-demuxable
//!      (reports a real video stream) — i.e. decoded media, not the 3 stub
//!      bytes (`b"seg"`) the unit harness writes.
//!
//! CI runs this inside the `mwader/static-ffmpeg` image already pinned in the
//! Dockerfile:  `cargo test -p transcoder --features requires-ffmpeg`.
//!
//! If the feature is enabled on a host with no ffmpeg/ffprobe on PATH the test
//! SKIPs (prints why) rather than failing — a missing toolchain is an
//! environment gap, not a regression in our code.

#![cfg(feature = "requires-ffmpeg")]

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use tower::ServiceExt;
use transcoder::args::{ArgSpec, HwEncoder, ffmpeg_args, ffmpeg_args_for};
use transcoder::concurrency::{Caps, Limiter};
use transcoder::plan::{AudioOp, SegmentFormat, SubtitleOp, TranscodePlan, VideoOp};
use transcoder::session::SessionManager;
use transcoder::{AppState, build_router};

/// Resolve an ffmpeg-family binary: honor the same `TRANSCODER_FFMPEG_BIN`
/// override the service uses for `ffmpeg`; fall back to the bare name on PATH.
fn ffmpeg_bin() -> String {
    std::env::var("TRANSCODER_FFMPEG_BIN").unwrap_or_else(|_| "ffmpeg".to_string())
}

/// `ffprobe` is taken from `TRANSCODER_FFPROBE_BIN`, else next to a resolved
/// absolute ffmpeg, else the bare name on PATH.
fn ffprobe_bin() -> String {
    if let Ok(explicit) = std::env::var("TRANSCODER_FFPROBE_BIN") {
        return explicit;
    }
    let ff = ffmpeg_bin();
    if let Some(parent) = Path::new(&ff).parent() {
        if !parent.as_os_str().is_empty() {
            let candidate = parent.join("ffprobe");
            if candidate.exists() {
                return candidate.to_string_lossy().into_owned();
            }
        }
    }
    "ffprobe".to_string()
}

/// True if `bin -version` runs — used to SKIP cleanly when the toolchain is
/// absent rather than reporting a false failure.
fn runnable(bin: &str) -> bool {
    Command::new(bin)
        .arg("-version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Generate a tiny self-contained fixture so the suite needs no committed
/// binary media. `testsrc` is a built-in lavfi source; 1s @ 24fps is enough to
/// force at least one HLS segment.
fn make_fixture(dir: &Path) -> std::path::PathBuf {
    let ffmpeg = ffmpeg_bin();
    let fixture = dir.join("fixture.mp4");
    let status = Command::new(&ffmpeg)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=320x240:rate=24:duration=1",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=1",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-shortest",
        ])
        .arg(&fixture)
        .status()
        .expect("spawn ffmpeg to build fixture");
    assert!(
        status.success(),
        "ffmpeg failed to build the testsrc fixture"
    );
    assert!(fixture.exists(), "fixture was not written");
    fixture
}

/// Audio packet count of one media file, via ffprobe.
fn audio_packet_count(ffprobe: &str, file: &Path) -> usize {
    let out = Command::new(ffprobe)
        .args([
            "-v",
            "error",
            "-select_streams",
            "a",
            "-show_entries",
            "packet=pts_time",
            "-of",
            "csv=p=0",
        ])
        .arg(file)
        .output()
        .expect("spawn ffprobe for audio packets");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| !l.trim().is_empty())
        .count()
}

/// Rig case `a-audio-starts-late-mkv`: H.264 + AC-3 whose first audio packet
/// is 3 s in. The session is `-c:v copy -c:a aac`; before the fix the first
/// 2 s segment held video only, hls.js sized its MediaSource without audio and
/// failed with a fatal `bufferAppendError` when audio arrived.
#[test]
fn late_starting_audio_is_in_the_first_segment() {
    let ffmpeg = ffmpeg_bin();
    let ffprobe = ffprobe_bin();
    if !runnable(&ffmpeg) || !runnable(&ffprobe) {
        eprintln!("SKIP late_starting_audio_is_in_the_first_segment: ffmpeg/ffprobe not runnable");
        return;
    }
    let tmp = tempfile::tempdir().expect("tmpdir");
    let fixture = tmp.path().join("late.mkv");
    // 6 s of video with a keyframe every second; AC-3 delayed by 3 s.
    let status = Command::new(&ffmpeg)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=320x240:rate=24:duration=6",
            "-itsoffset",
            "3",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=3",
            "-map",
            "0:v",
            "-map",
            "1:a",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-pix_fmt",
            "yuv420p",
            "-g",
            "24",
            "-c:a",
            "ac3",
        ])
        .arg(&fixture)
        .status()
        .expect("spawn ffmpeg to build the late-audio fixture");
    assert!(status.success(), "ffmpeg failed to build the fixture");

    let session_dir = tmp.path().join("session");
    std::fs::create_dir_all(&session_dir).expect("create session dir");
    let plan = TranscodePlan::Transcode {
        video: VideoOp::Copy,
        audio: AudioOp::EncodeAac { bitrate_kbps: 192 },
        subtitle: SubtitleOp::None,
        segment_format: SegmentFormat::MpegTs,
        audio_index: 0,
        extra_audio: Vec::new(),
        alt_audio: Vec::new(),
        reason: "real-ffmpeg integration: late audio".into(),
    };
    let argv = ffmpeg_args(
        &plan,
        &fixture.to_string_lossy(),
        &session_dir.to_string_lossy(),
        0,
        HwEncoder::Cpu,
    );
    let out = Command::new(&ffmpeg)
        .args(&argv)
        .output()
        .expect("spawn real ffmpeg with production argv");
    assert!(
        out.status.success(),
        "real ffmpeg rejected our production argv:\nargv={argv:?}\nstderr={}",
        String::from_utf8_lossy(&out.stderr)
    );

    // Segment 0 covers 0-2 s of video, a second before the source audio
    // starts. It must carry audio packets all the same (padded silence).
    let first = session_dir.join("seg_00000.ts");
    assert!(first.exists(), "no first segment was written");
    let n = audio_packet_count(&ffprobe, &first);
    // 2 s of 48 kHz AAC is ~94 frames; allow a wide margin.
    assert!(
        n >= 60,
        "segment 0 holds {n} audio packets; the late track was not padded back to 0"
    );
    // And the tone still starts where it did: the last segment has audio too.
    let last = session_dir.join("seg_00002.ts");
    assert!(
        audio_packet_count(&ffprobe, &last) >= 60,
        "audio missing from the last segment"
    );
}

/// Rig case `a-audio-shorter-mkv`: the audio ends seconds before the video.
/// A MediaSource plays only as far as its shortest track, so the browser froze
/// where the audio stopped. The padded plan must put audio in EVERY segment.
#[test]
fn short_audio_is_padded_to_the_last_segment() {
    let ffmpeg = ffmpeg_bin();
    let ffprobe = ffprobe_bin();
    if !runnable(&ffmpeg) || !runnable(&ffprobe) {
        eprintln!("SKIP short_audio_is_padded_to_the_last_segment: ffmpeg/ffprobe not runnable");
        return;
    }
    let tmp = tempfile::tempdir().expect("tmpdir");
    let fixture = tmp.path().join("short-audio.mkv");
    // 6 s of video with a keyframe every second; 2 s of audio.
    let status = Command::new(&ffmpeg)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=320x240:rate=24:duration=6",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=2",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-pix_fmt",
            "yuv420p",
            "-g",
            "24",
            "-c:a",
            "aac",
        ])
        .arg(&fixture)
        .status()
        .expect("spawn ffmpeg to build the short-audio fixture");
    assert!(status.success(), "ffmpeg failed to build the fixture");

    let run = |audio: AudioOp, name: &str| -> Vec<usize> {
        let session_dir = tmp.path().join(name);
        std::fs::create_dir_all(&session_dir).expect("create session dir");
        let plan = TranscodePlan::Transcode {
            video: VideoOp::Copy,
            audio,
            subtitle: SubtitleOp::None,
            segment_format: SegmentFormat::MpegTs,
            audio_index: 0,
            extra_audio: Vec::new(),
            alt_audio: Vec::new(),
            reason: "real-ffmpeg integration: short audio".into(),
        };
        let argv = ffmpeg_args(
            &plan,
            &fixture.to_string_lossy(),
            &session_dir.to_string_lossy(),
            0,
            HwEncoder::Cpu,
        );
        let out = Command::new(&ffmpeg)
            .args(&argv)
            .output()
            .expect("spawn real ffmpeg with production argv");
        assert!(
            out.status.success(),
            "real ffmpeg rejected our production argv:\nargv={argv:?}\nstderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        (0..3)
            .map(|i| audio_packet_count(&ffprobe, &session_dir.join(format!("seg_{i:05}.ts"))))
            .collect()
    };

    // The bug, as a control: a plain copy leaves the last segment silent.
    let copied = run(AudioOp::Copy, "copy");
    assert_eq!(
        copied[2], 0,
        "fixture should end its audio early: {copied:?}"
    );

    // 2 s of 48 kHz AAC is ~94 frames per segment; allow a wide margin.
    let padded = run(
        AudioOp::EncodeAacPadded {
            bitrate_kbps: 128,
            channels: 2,
            audio_end_secs: 2,
            pad_to_secs: 6,
        },
        "padded",
    );
    assert!(
        padded.iter().all(|n| *n >= 60),
        "every segment must carry audio, got packet counts {padded:?}"
    );
}

/// Rig case `v-h264-odd-853x479-yuv444-mkv`: an odd-sized source that has to
/// be re-encoded. libx264 refused the picture ("width not divisible by 2"),
/// ffmpeg was respawned to the restart cap and the manifest answered 404.
#[test]
fn odd_sized_source_reencodes_to_even_dimensions() {
    let ffmpeg = ffmpeg_bin();
    let ffprobe = ffprobe_bin();
    if !runnable(&ffmpeg) || !runnable(&ffprobe) {
        eprintln!(
            "SKIP odd_sized_source_reencodes_to_even_dimensions: ffmpeg/ffprobe not runnable"
        );
        return;
    }
    let tmp = tempfile::tempdir().expect("tmpdir");
    let fixture = tmp.path().join("odd.mkv");
    // 4:4:4 is the only H.264 chroma layout that can carry odd dimensions.
    let status = Command::new(&ffmpeg)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=853x479:rate=24:duration=1",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-pix_fmt",
            "yuv444p",
        ])
        .arg(&fixture)
        .status()
        .expect("spawn ffmpeg to build the odd-size fixture");
    assert!(status.success(), "ffmpeg failed to build the fixture");

    let session_dir = tmp.path().join("session");
    std::fs::create_dir_all(&session_dir).expect("create session dir");
    let plan = TranscodePlan::Transcode {
        video: VideoOp::EncodeH264 {
            scale_to_height: None,
            tone_map: false,
            burn_subtitle_index: None,
            source_height: Some(479),
        },
        audio: AudioOp::Copy,
        subtitle: SubtitleOp::None,
        segment_format: SegmentFormat::MpegTs,
        audio_index: 0,
        extra_audio: Vec::new(),
        alt_audio: Vec::new(),
        reason: "real-ffmpeg integration: odd picture size".into(),
    };
    let input = fixture.to_string_lossy();
    let argv_for = |dir: &Path, source_odd_size: bool| {
        std::fs::create_dir_all(dir).expect("create session dir");
        let dir = dir.to_string_lossy();
        ffmpeg_args_for(&ArgSpec {
            plan: &plan,
            input: &input,
            session_dir: &dir,
            start_secs: 0,
            keyframe_secs: None,
            fill_missing_ts: false,
            encoder: HwEncoder::Cpu,
            hw_decode: false,
            source_codec: Some("h264"),
            media_kind: "movie",
            start_number: 0,
            source_avg_kbps: None,
            client_max_kbps: None,
            source_odd_size,
            start_millis: 0,
        })
    };

    // The bug, as a control: without the odd-size handling libx264 refuses.
    let out = Command::new(&ffmpeg)
        .args(argv_for(&tmp.path().join("control"), false))
        .output()
        .expect("spawn real ffmpeg");
    assert!(
        !out.status.success(),
        "the fixture should be un-encodable as it is"
    );

    let argv = argv_for(&session_dir, true);
    let out = Command::new(&ffmpeg)
        .args(&argv)
        .output()
        .expect("spawn real ffmpeg with production argv");
    assert!(
        out.status.success(),
        "real ffmpeg rejected an odd-sized re-encode:\nargv={argv:?}\nstderr={}",
        String::from_utf8_lossy(&out.stderr)
    );

    let probe = Command::new(&ffprobe)
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=width,height,pix_fmt",
            "-of",
            "csv=p=0",
        ])
        .arg(session_dir.join("seg_00000.ts"))
        .output()
        .expect("spawn ffprobe on segment");
    let text = String::from_utf8_lossy(&probe.stdout);
    // Cropped by one pixel each way, not rescaled; MPEG-TS lists the stream
    // under its program too, so the line may repeat.
    assert!(
        text.lines()
            .next()
            .is_some_and(|l| l.trim() == "852,478,yuv420p"),
        "expected an 852x478 yuv420p picture, ffprobe reported {text:?}"
    );
}

/// Rig cases `t-corrupt-packets-mkv` / `t-corrupt-keyframe-mkv`: one second
/// of damaged packets (the rig's own recipe: the `noise` bitstream filter).
/// The copy-remux dies at the first packet it cannot parse; the plan the
/// session switches to on that signal (re-encode video and audio) must run to
/// the end of the file and leave nothing a decoder refuses.
#[test]
fn damaged_packets_are_survived_by_the_repair_plan() {
    use transcoder::args::{FFMPEG_EXIT_INVALID_DATA, is_damage_stderr_line};
    let ffmpeg = ffmpeg_bin();
    let ffprobe = ffprobe_bin();
    if !runnable(&ffmpeg) || !runnable(&ffprobe) {
        eprintln!(
            "SKIP damaged_packets_are_survived_by_the_repair_plan: ffmpeg/ffprobe not runnable"
        );
        return;
    }
    let tmp = tempfile::tempdir().expect("tmpdir");
    let clean = tmp.path().join("clean.mkv");
    let damaged = tmp.path().join("damaged.mkv");
    let status = Command::new(&ffmpeg)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
        ])
        .arg("testsrc=size=320x240:rate=24:duration=6")
        .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=6"])
        .args([
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-pix_fmt",
            "yuv420p",
        ])
        .args(["-g", "24", "-c:a", "aac"])
        .arg(&clean)
        .status()
        .expect("spawn ffmpeg to build the clean fixture");
    assert!(status.success(), "ffmpeg failed to build the fixture");
    let status = Command::new(&ffmpeg)
        .args(["-hide_banner", "-loglevel", "error", "-y", "-i"])
        .arg(&clean)
        .args(["-c", "copy", "-bsf:v"])
        .arg("noise=amount='if(between(pts*tb\\,3\\,4)*not(key)\\,40\\,0)'")
        .arg("-bsf:a")
        .arg("noise=amount='if(between(pts*tb\\,3\\,4)\\,40\\,0)'")
        .arg(&damaged)
        .status()
        .expect("spawn ffmpeg to damage the fixture");
    if !status.success() {
        eprintln!(
            "SKIP damaged_packets_are_survived_by_the_repair_plan: this ffmpeg's noise filter takes no expression"
        );
        return;
    }

    let plan_of = |video: VideoOp, audio: AudioOp| TranscodePlan::Transcode {
        video,
        audio,
        subtitle: SubtitleOp::None,
        segment_format: SegmentFormat::MpegTs,
        audio_index: 0,
        extra_audio: Vec::new(),
        alt_audio: Vec::new(),
        reason: "real-ffmpeg integration: damaged packets".into(),
    };
    let run = |plan: &TranscodePlan, name: &str| {
        let dir = tmp.path().join(name);
        std::fs::create_dir_all(&dir).expect("create session dir");
        let argv = ffmpeg_args(
            plan,
            &damaged.to_string_lossy(),
            &dir.to_string_lossy(),
            0,
            HwEncoder::Cpu,
        );
        let out = Command::new(&ffmpeg)
            .args(&argv)
            .output()
            .expect("spawn real ffmpeg with production argv");
        (dir, out)
    };

    // The signal the supervisor acts on. The noise is random, so a run in
    // which the copy happens to survive proves nothing either way; when it
    // dies, it must die the way the session recognises.
    let (_, copy) = run(&plan_of(VideoOp::Copy, AudioOp::Copy), "copy");
    if !copy.status.success() {
        let stderr = String::from_utf8_lossy(&copy.stderr);
        // The stderr line on every version; the exit status is 183 on
        // ffmpeg 6.x and plain 1 on 5.1.
        assert!(stderr.lines().any(is_damage_stderr_line), "{stderr}");
        assert!(
            matches!(copy.status.code(), Some(1) | Some(FFMPEG_EXIT_INVALID_DATA)),
            "exit {:?}: {stderr}",
            copy.status.code()
        );
    }

    // The plan begin_damage_repair switches the session to.
    let repair = plan_of(
        VideoOp::EncodeH264 {
            scale_to_height: None,
            tone_map: false,
            burn_subtitle_index: None,
            source_height: None,
        },
        AudioOp::EncodeAac { bitrate_kbps: 256 },
    );
    let (dir, out) = run(&repair, "repair");
    assert!(
        out.status.success(),
        "the repair plan must run through the damage:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let playlist = std::fs::read_to_string(dir.join("index.m3u8")).expect("read index.m3u8");
    let listed_secs: f64 = playlist
        .lines()
        .filter_map(|l| l.strip_prefix("#EXTINF:"))
        .filter_map(|d| d.trim_end_matches(',').parse::<f64>().ok())
        .sum();
    assert!(
        listed_secs > 5.5,
        "all 6 s must be there, got {listed_secs}: {playlist}"
    );
    assert!(playlist.contains("#EXT-X-ENDLIST"), "{playlist}");

    // What a strict decoder (Chrome's treats any packet error as fatal) sees.
    let check = Command::new(&ffmpeg)
        .args(["-hide_banner", "-loglevel", "error", "-nostdin", "-xerror"])
        .args(["-err_detect", "explode", "-i"])
        .arg(dir.join("index.m3u8"))
        .args(["-f", "null", "-"])
        .output()
        .expect("spawn ffmpeg to decode the output");
    assert!(
        check.status.success(),
        "the repaired output does not decode cleanly:\n{}",
        String::from_utf8_lossy(&check.stderr)
    );
}

#[test]
fn production_argv_produces_playable_hls() {
    let ffmpeg = ffmpeg_bin();
    let ffprobe = ffprobe_bin();
    if !runnable(&ffmpeg) || !runnable(&ffprobe) {
        eprintln!(
            "SKIP production_argv_produces_playable_hls: ffmpeg/ffprobe not runnable \
             (ffmpeg={ffmpeg:?}, ffprobe={ffprobe:?}). Enable the toolchain to run the \
             real-ffmpeg gate (CI uses the static-ffmpeg image)."
        );
        return;
    }

    let tmp = tempfile::tempdir().expect("tmpdir");
    let fixture = make_fixture(tmp.path());

    let session_dir = tmp.path().join("session");
    std::fs::create_dir_all(&session_dir).expect("create session dir");

    // The crate's REAL argv assembly — the exact function the unit tests only
    // string-asserted and never executed. A remux plan (`Copy`/`Copy`) repacks
    // the elementary streams into HLS: a real ffmpeg run over real input that
    // still proves the muxer flags, segment filename, and playlist path are
    // all correct against a live binary. (DirectPlay would return an empty
    // argv by design, so we use the smallest non-direct-play plan.)
    let plan = TranscodePlan::Transcode {
        video: VideoOp::Copy,
        audio: AudioOp::Copy,
        subtitle: SubtitleOp::None,
        // MPEG-TS to match the `.ts` playlist/segment assertions below (the
        // h264-copy production path; fMP4 is the HEVC-copy variant).
        segment_format: SegmentFormat::MpegTs,
        audio_index: 0,
        extra_audio: Vec::new(),
        alt_audio: Vec::new(),
        reason: "real-ffmpeg integration: remux to HLS".into(),
    };
    let argv = ffmpeg_args(
        &plan,
        &fixture.to_string_lossy(),
        &session_dir.to_string_lossy(),
        0,
        HwEncoder::Cpu,
    );
    assert!(
        !argv.is_empty(),
        "a Transcode plan must yield a non-empty ffmpeg argv"
    );

    let out = Command::new(&ffmpeg)
        .args(&argv)
        .output()
        .expect("spawn real ffmpeg with production argv");
    assert!(
        out.status.success(),
        "real ffmpeg rejected our production argv:\nargv={argv:?}\nstderr={}",
        String::from_utf8_lossy(&out.stderr)
    );

    // 1) index.m3u8 is valid HLS with at least one segment reference.
    let playlist = session_dir.join("index.m3u8");
    let m3u8 = std::fs::read_to_string(&playlist).expect("read index.m3u8");
    assert!(
        m3u8.starts_with("#EXTM3U"),
        "playlist is not a valid HLS manifest:\n{m3u8}"
    );
    assert!(
        m3u8.contains("#EXTINF") && m3u8.contains(".ts"),
        "playlist lists no media segments:\n{m3u8}"
    );

    // 2) at least one seg_*.ts segment exists and is more than the 3 stub bytes.
    let seg = std::fs::read_dir(&session_dir)
        .expect("read session dir")
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.starts_with("seg_") && n.ends_with(".ts"))
                .unwrap_or(false)
        })
        .expect("no seg_*.ts segment was written");
    let seg_len = std::fs::metadata(&seg).expect("stat segment").len();
    assert!(
        seg_len > 3,
        "segment is suspiciously tiny ({seg_len} bytes) — not real media"
    );

    // 3) ffprobe can demux the segment and reports a real video stream — i.e.
    //    decoded media, not the literal `b"seg"` a stub would write.
    let probe = Command::new(&ffprobe)
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=codec_type",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
        ])
        .arg(&seg)
        .output()
        .expect("spawn ffprobe on segment");
    assert!(
        probe.status.success(),
        "ffprobe could not demux the segment:\nstderr={}",
        String::from_utf8_lossy(&probe.stderr)
    );
    let codec_type = String::from_utf8_lossy(&probe.stdout);
    // An HLS segment is MPEG-TS, which carries a PROGRAM. ffprobe therefore
    // enumerates each selected stream twice — once under `[PROGRAM]` and once
    // under the top-level `[STREAM]` list — so `-select_streams v:0` legitimately
    // prints "video" on more than one line (verified on static-ffmpeg 7.1 and
    // ffmpeg 8.1 alike). The honest assertion is that ffprobe resolved at least
    // one video stream and EVERY codec_type it reported for v:0 is "video" — not
    // that the raw stdout equals the single string "video".
    let codec_lines: Vec<&str> = codec_type
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    assert!(
        !codec_lines.is_empty() && codec_lines.iter().all(|&l| l == "video"),
        "segment has no decodable video stream (ffprobe reported {codec_type:?})"
    );
}

// ── a damaged film ──────────────────────────────────────────────────────────

/// A film whose picture says what time it is: the left half's brightness is
/// the second, the right half's the fraction. Keyframes every 100 frames
/// (4.17 s), and every byte of the packets between `damage` seconds is noise,
/// which ends a stream copy there. `None` when this ffmpeg cannot make it.
fn build_damaged_clock(dir: &Path, damage: (u32, u32)) -> Option<std::path::PathBuf> {
    let run = |args: &[&str]| {
        Command::new(ffmpeg_bin())
            .args(["-hide_banner", "-loglevel", "error", "-y"])
            .args(args)
            .status()
            .is_ok_and(|s| s.success())
    };
    let clean = dir.join("clean.mkv").to_string_lossy().into_owned();
    let damaged = dir.join("damaged.mkv");
    let picture = "color=black:size=160x120:rate=24:duration=40,format=yuv420p,\
                   geq=lum='if(lt(X,W/2),40+4*floor(T),40+160*(T-floor(T)))':cb=128:cr=128";
    assert!(run(&[
        "-f",
        "lavfi",
        "-i",
        picture,
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=440:duration=40",
        "-c:v",
        "libx264",
        "-preset",
        "ultrafast",
        "-qp",
        "4",
        "-g",
        "100",
        "-sc_threshold",
        "0",
        "-profile:v",
        "high",
        "-c:a",
        "aac",
        &clean,
    ]));
    let noise = format!(
        "noise=amount='if(between(pts*tb\\,{}\\,{})*not(key)\\,1\\,0)'",
        damage.0, damage.1
    );
    run(&[
        "-i",
        &clean,
        "-c",
        "copy",
        "-bsf:v",
        &noise,
        &damaged.to_string_lossy(),
    ])
    .then_some(damaged)
}

/// The film time the first picture of `segment` shows.
fn clock_of(segment: &Path) -> f64 {
    let out = Command::new(ffmpeg_bin())
        .args(["-v", "error", "-i"])
        .arg(segment)
        .args([
            "-frames:v",
            "1",
            "-pix_fmt",
            "yuv420p",
            "-f",
            "rawvideo",
            "-",
        ])
        .output()
        .unwrap();
    assert!(
        out.stdout.len() >= 160 * 120,
        "no picture in {segment:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let at = |x: usize| f64::from(out.stdout[60 * 160 + x]);
    ((at(40) - 40.0) / 4.0).round() + (at(120) - 40.0) / 160.0
}

/// A copied film that meets damage goes on as a re-encode at the picture the
/// kept segments end with: nothing is skipped, and whatever a client times
/// against the playlist (subtitles) stays in step. Run from the start and from
/// an offset that is not a keyframe, where the copy begins earlier than asked.
#[tokio::test(flavor = "multi_thread")]
async fn a_damage_repair_resumes_where_the_copy_ended() {
    if !runnable(&ffmpeg_bin()) || !runnable(&ffprobe_bin()) {
        eprintln!("SKIP a_damage_repair_resumes_where_the_copy_ended: ffmpeg/ffprobe not runnable");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let Some(film) = build_damaged_clock(tmp.path(), (22, 23)) else {
        eprintln!("SKIP: this ffmpeg's noise filter takes no expression");
        return;
    };
    let mut worst: Vec<(u64, f64)> = Vec::new();
    for asked in [0u64, 11] {
        let scratch = tmp.path().join(format!("scratch{asked}"));
        let app = build_router(AppState {
            sessions: SessionManager::new(
                Limiter::new(Caps {
                    max_total: 2,
                    max_cpu: 2,
                }),
                ffmpeg_bin(),
                scratch.clone(),
                HwEncoder::Cpu,
            ),
            principal_mode: media_core::config::PrincipalMode::Off,
            internal_principal_secret: None,
            langid: transcoder::langid::LangId::default(),
            subtext: transcoder::subtext::Subtext::new(&ffmpeg_bin(), f64::INFINITY),
            subtitle_tools: Default::default(),
        });
        let body = json!({
            "file": {
                "path": film,
                "container": "mkv",
                "size_bytes": std::fs::metadata(&film).unwrap().len(),
                "duration_secs": 40,
                "video_codec": "h264",
                "video_height": 120,
                "video_profile": "High",
                "audio_tracks_json": "[{\"index\":1,\"codec\":\"aac\",\"channels\":1}]",
                "subtitle_tracks_json": "[]",
            },
            "caps": { "containers": ["mp4"], "video_codecs": ["h264"], "audio_codecs": ["aac"] },
            "media_kind": "movie",
            "media_id": 1,
            "sub": "t",
            "start_secs": asked,
        });
        let (status, text) = call(&app, "POST", "/api/transcode/grant", Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let v: Value = serde_json::from_str(&text).unwrap();
        let session = format!(
            "/api/transcode/session/{}",
            v["sessionId"].as_str().unwrap()
        );
        let deadline = Instant::now() + Duration::from_secs(90);
        let playlist = loop {
            let (status, text) = call(&app, "GET", &format!("{session}/index.m3u8"), None).await;
            if status == StatusCode::OK && text.contains("#EXT-X-ENDLIST") {
                break text;
            }
            assert!(Instant::now() < deadline, "never finished: {text}");
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        // One at the first segment is ffmpeg's own; the join adds another.
        assert_eq!(
            playlist.matches("#EXT-X-DISCONTINUITY").count(),
            2,
            "{playlist}"
        );
        let dir = std::fs::read_dir(&scratch)
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.join("index.m3u8").exists())
            .expect("the session's folder");
        let (mut start, mut at, mut len, mut off) = (None, 0.0, 0.0, 0.0f64);
        for line in playlist.lines() {
            if let Some(d) = line.strip_prefix("#EXTINF:") {
                len = d.trim_end_matches(',').parse::<f64>().unwrap();
            } else if line.starts_with("seg_") {
                let shown = clock_of(&dir.join(line.split('?').next().unwrap()));
                let start = *start.get_or_insert(shown);
                // Inside the damage a picture may be a repeat of an older one.
                if !(21.9..24.5).contains(&shown) {
                    off = off.max((start + at - shown).abs());
                }
                at += len;
            }
        }
        worst.push((asked, off));
        call(&app, "DELETE", &session, None).await;
    }
    assert!(
        worst.iter().all(|w| w.1 < 0.1),
        "seconds off, by start asked for: {worst:?}"
    );
}

async fn call(
    app: &axum::Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, String) {
    let req = Request::builder().method(method).uri(uri);
    let req = match body {
        Some(b) => req
            .header("content-type", "application/json")
            .body(Body::from(b.to_string())),
        None => req.body(Body::empty()),
    };
    let res = app.clone().oneshot(req.unwrap()).await.unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

/// The moments index's copy (`transcoder::subtext`) with real muxers: SRT, ASS
/// and WebVTT tracks in Matroska and mov_text in MP4 all come back as text
/// `media_core::moments` reads, with their times and ASS styles.
#[tokio::test]
async fn embedded_text_tracks_come_out_readable() {
    if !runnable(&ffmpeg_bin()) {
        eprintln!("SKIP: no ffmpeg on PATH");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let video = make_fixture(dir);
    std::fs::write(
        dir.join("a.srt"),
        "1\n00:00:00,200 --> 00:00:00,900\n<i>You're a fool</i>\nfor traveling alone.\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("b.ass"),
        "[Script Info]\nScriptType: v4.00+\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize\n\
         Style: Default,Arial,20\nStyle: Signs,Arial,20\n\n[Events]\n\
         Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
         Dialogue: 0,0:00:00.10,0:00:00.50,Signs,,0,0,0,,EXIT\n\
         Dialogue: 0,0:00:00.50,0:00:00.90,Default,,0,0,0,,Well, hello\\Nthere.\n",
    )
    .unwrap();
    let mux = |out: &str, maps: &[&str], codecs: &[&str]| {
        let status = Command::new(ffmpeg_bin())
            .args(["-v", "error", "-y", "-i"])
            .arg(&video)
            .arg("-i")
            .arg(dir.join("a.srt"))
            .arg("-i")
            .arg(dir.join("b.ass"))
            .args(maps.iter().flat_map(|m| ["-map", m]))
            .args(["-c:v", "copy"])
            .args(codecs)
            .arg(dir.join(out))
            .status()
            .unwrap();
        assert!(status.success(), "mux {out}");
        dir.join(out).to_string_lossy().into_owned()
    };
    let mkv = mux(
        "f.mkv",
        &["0:v", "1", "2", "1"],
        &["-c:s:0", "srt", "-c:s:1", "ass", "-c:s:2", "webvtt"],
    );
    let mp4 = mux("f2.mp4", &["0:v", "1"], &["-c:s", "mov_text"]);

    let subtext = transcoder::subtext::Subtext::new(&ffmpeg_bin(), f64::INFINITY);
    let idle = transcoder::concurrency::Limiter::new(transcoder::concurrency::Caps {
        max_total: 1,
        max_cpu: 1,
    });
    let mut texts = subtext.copy(&mkv, &[1, 2, 3], &idle).await.unwrap();
    texts.extend(subtext.copy(&mp4, &[1], &idle).await.unwrap());
    let lines: Vec<Vec<(u32, String)>> = texts
        .into_iter()
        .map(|t| {
            media_core::moments::text::parse(&t.expect("text"))
                .into_iter()
                .map(|l| (l.start_ms, l.text))
                .collect()
        })
        .collect();
    let fool = vec![(200, "You're a fool for traveling alone.".to_string())];
    assert_eq!(lines[1], [(500, "Well, hello there.".to_string())]);
    for n in [0, 2, 3] {
        assert_eq!(lines[n], fool, "track {n}");
    }

    // A stream that is not there gives no text and no error.
    assert_eq!(subtext.copy(&mp4, &[7], &idle).await.unwrap(), [None]);
}
