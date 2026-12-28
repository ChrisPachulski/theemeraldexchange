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
//! CI runs this in `.github/workflows/transcoder-ffmpeg.yml`: inside the same
//! digest-pinned `debian:bookworm-slim` as the transcoder image's runtime stage,
//! against Debian's own ffmpeg, the one that image ships (not the
//! `mwader/static-ffmpeg` build the gateway and media-core images copy in):
//! `cargo test -p transcoder --features requires-ffmpeg`.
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
    if let Some(parent) = Path::new(&ff).parent()
        && !parent.as_os_str().is_empty()
    {
        let candidate = parent.join("ffprobe");
        if candidate.exists() {
            return candidate.to_string_lossy().into_owned();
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
             real-ffmpeg gate (CI uses the transcoder image's Debian ffmpeg)."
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

/// A copy of an HDR10 film reaches AVPlayer under a master that says what the
/// video is, every fact read by the real ffprobe from a real stream: the
/// range, the frame rate, and the codec string of the very init segment the
/// player fetches next. Played until the keyframe map and the subtitle are
/// cached, which is when a session gets a master at all.
#[tokio::test(flavor = "multi_thread")]
async fn an_hdr_copy_gets_a_master_that_declares_its_video() {
    if !runnable(&ffmpeg_bin()) || !runnable(&ffprobe_bin()) {
        eprintln!("SKIP an_hdr_copy_gets_a_master_that_declares_its_video: no ffmpeg/ffprobe");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let film = tmp.path().join("film.mkv");
    let srt = tmp.path().join("a.srt");
    std::fs::write(&srt, "1\n00:00:00,500 --> 00:00:03,000\nHello.\n").unwrap();
    // 10-bit PQ HEVC at 23.976 fps, a keyframe a second, AAC, one SubRip track.
    let built = Command::new(ffmpeg_bin())
        .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
        .arg("testsrc2=size=320x240:rate=24000/1001:duration=6")
        .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=6", "-i"])
        .arg(&srt)
        .args(["-vf", "format=yuv420p10le,setparams=color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc"])
        .args(["-c:v", "libx265", "-preset", "ultrafast", "-x265-params"])
        .arg("colorprim=bt2020:transfer=smpte2084:colormatrix=bt2020nc:keyint=24:min-keyint=24:log-level=error")
        .args(["-color_primaries", "bt2020", "-color_trc", "smpte2084"])
        .args(["-colorspace", "bt2020nc", "-c:a", "aac", "-c:s", "srt"])
        .arg(&film)
        .status()
        .unwrap();
    if !built.success() {
        eprintln!("SKIP: this ffmpeg has no 10-bit libx265");
        return;
    }

    let scratch = tmp.path().join("scratch");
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
    let grant = json!({
        "file": {
            "path": film,
            "container": "mkv",
            "size_bytes": std::fs::metadata(&film).unwrap().len(),
            "duration_secs": 6,
            "video_codec": "hevc",
            "video_height": 240,
            "video_profile": "Main 10",
            "hdr_format": "HDR10",
            "audio_tracks_json": "[{\"index\":1,\"codec\":\"aac\",\"channels\":1}]",
            "subtitle_tracks_json":
                "[{\"index\":2,\"codec\":\"subrip\",\"language\":\"eng\",\"forced\":false}]",
        },
        "caps": {
            "containers": ["mp4"], "video_codecs": ["hevc", "h264"], "audio_codecs": ["aac"],
            "hdr": true, "hls_fmp4_hevc": true,
        },
        "media_kind": "movie",
        "media_id": 1,
        "sub": "t",
    });
    let warm = json!({ "path": film });
    let (status, text) = call(&app, "POST", "/api/transcode/warm", Some(warm)).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{text}");

    let deadline = Instant::now() + Duration::from_secs(90);
    let (session, master) = loop {
        let (status, text) = call(&app, "POST", "/api/transcode/grant", Some(grant.clone())).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let v: Value = serde_json::from_str(&text).unwrap();
        let session = format!(
            "/api/transcode/session/{}",
            v["sessionId"].as_str().unwrap()
        );
        let asked = Request::builder()
            .uri(format!("{session}/index.m3u8"))
            .header("user-agent", "AppleCoreMedia/1.0.0 (Apple TV)")
            .body(Body::empty())
            .unwrap();
        let res = app.clone().oneshot(asked).await.unwrap();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&bytes).into_owned();
        if text.contains("#EXT-X-STREAM-INF:") {
            break (session, text);
        }
        call(&app, "DELETE", &session, None).await;
        assert!(Instant::now() < deadline, "never a master: {text}");
        tokio::time::sleep(Duration::from_millis(250)).await;
    };

    // What the player reads next: the configuration record in init.mp4.
    let init = loop {
        let found = std::fs::read_dir(&scratch)
            .unwrap()
            .filter_map(|e| std::fs::read(e.unwrap().path().join("init.mp4")).ok())
            .find(|init| init.windows(4).any(|w| w == b"hvcC"));
        if let Some(init) = found {
            break init;
        }
        assert!(Instant::now() < deadline, "the copy wrote no init.mp4");
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    let at = init.windows(4).position(|w| w == b"hvcC").unwrap() + 4;
    let record = &init[at..at + 13];
    let tier = if record[1] & 0x20 == 0 { 'L' } else { 'H' };
    let flags = u32::from_be_bytes(record[2..6].try_into().unwrap()).reverse_bits();
    let mut video = format!("hvc1.{}.{flags:X}.{tier}{}", record[1] & 0x1f, record[12]);
    let used = record[6..12]
        .iter()
        .rposition(|b| *b != 0)
        .map_or(0, |i| i + 1);
    for byte in &record[6..6 + used] {
        video.push_str(&format!(".{byte:X}"));
    }
    assert!(video.starts_with("hvc1.2.4."), "a Main 10 stream: {video}");

    let variant = master
        .lines()
        .find(|l| l.starts_with("#EXT-X-STREAM-INF:"))
        .unwrap();
    assert!(variant.contains(",SUBTITLES=\"subs\","), "{master}");
    assert!(
        variant.ends_with(&format!(
            ",CODECS=\"{video},mp4a.40.2\",FRAME-RATE=23.976,VIDEO-RANGE=PQ"
        )),
        "{master}\nwanted {video}"
    );
    call(&app, "DELETE", &session, None).await;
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

// ─────────────────────────────────────────────────────────────────────────
// Opt-in HEVC / AV1 re-encode (TRANSCODER_REENCODE_CODECS), REAL encodes.
//
// What is proven here is the CPU-family argv (libx265, libsvtav1): the HLS
// muxer flags, the fMP4 init segment, the forced-IDR segment grid and its
// agreement with the manifest the session manager synthesizes for native
// clients, the resume and crash-resume respawns, and the boot probe. The
// HARDWARE argv (hevc_vaapi, hevc_qsv, hevc_nvenc, hevc_videotoolbox and the
// av1_* encoders) cannot run without the device and is snapshot-tested only
// (src/args.rs `reencode_codec_tests`).
// ─────────────────────────────────────────────────────────────────────────

mod reencode_codecs {
    use super::*;
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    use media_core::capability::ClientCaps;
    use media_core::models::MediaFileRow;
    use transcoder::args::{ArgSpec, ffmpeg_args_for};
    use transcoder::concurrency::{Caps, Limiter};
    use transcoder::encoders::probe_reencode_codecs;
    use transcoder::plan::{ReencodePolicy, VideoCodec, plan_transcode_with};
    use transcoder::session::{SessionManager, StartOpts};

    /// Fixture length. An integer, because the probe row's duration (and so
    /// the synthesized manifest) is whole seconds.
    const CLIP_SECS: u32 = 7;
    const SEGMENT_SECS: f64 = 2.0;

    fn toolchain(test: &str, encoder: &str) -> Option<(String, String)> {
        let ffmpeg = ffmpeg_bin();
        let ffprobe = ffprobe_bin();
        if !runnable(&ffmpeg) || !runnable(&ffprobe) {
            eprintln!("SKIP {test}: ffmpeg/ffprobe not runnable");
            return None;
        }
        let listed = Command::new(&ffmpeg)
            .args(["-hide_banner", "-encoders"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default();
        if !listed
            .lines()
            .any(|l| l.split_whitespace().nth(1) == Some(encoder))
        {
            eprintln!("SKIP {test}: this ffmpeg build has no {encoder}");
            return None;
        }
        Some((ffmpeg, ffprobe))
    }

    /// A `CLIP_SECS` clip the planner must RE-ENCODE for any client: MPEG-4
    /// part 2 video (no HLS copy path) with moving content and AAC audio.
    fn make_clip(dir: &Path, rate: &str) -> PathBuf {
        let out = dir.join(format!("clip_{}.mkv", rate.replace('/', "_")));
        let status = Command::new(ffmpeg_bin())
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
                "testsrc2=size=320x240:rate={rate}:duration={CLIP_SECS}"
            ))
            .args(["-f", "lavfi", "-i"])
            .arg(format!("sine=frequency=440:duration={CLIP_SECS}"))
            .args([
                "-c:v",
                "mpeg4",
                "-q:v",
                "5",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
                "-shortest",
            ])
            .arg(&out)
            .status()
            .expect("spawn ffmpeg to build the clip");
        assert!(status.success(), "ffmpeg failed to build the clip");
        out
    }

    fn row(path: &Path) -> MediaFileRow {
        MediaFileRow {
            id: 1,
            path: path.to_string_lossy().into_owned(),
            size_bytes: std::fs::metadata(path).unwrap().len() as i64,
            mtime: "0".into(),
            container: Some("matroska".into()),
            duration_secs: Some(i64::from(CLIP_SECS)),
            video_codec: Some("mpeg4".into()),
            video_height: Some(240),
            video_profile: Some("Simple Profile".into()),
            video_codec_tag: None,
            hdr_format: None,
            audio_tracks_json: r#"[{"index":1,"codec":"aac","channels":1,"language":"eng"}]"#
                .into(),
            subtitle_tracks_json: "[]".into(),
            scanned_at: "0".into(),
        }
    }

    /// The plan the REAL planner produces for an fMP4-capable web client with
    /// `codec` enabled: never hand-built, so the test also proves the planner
    /// and the args builder agree.
    fn planned(clip: &Path, codec: VideoCodec) -> TranscodePlan {
        let caps = ClientCaps {
            containers: vec!["mp4".into()],
            video_codecs: vec!["h264".into(), "hevc".into()],
            max_height: Some(2160),
            hls_fmp4_hevc: true,
            hls_fmp4_av1: true,
            ..ClientCaps::default()
        };
        let policy = ReencodePolicy {
            codecs: vec![codec],
        };
        let plan = plan_transcode_with(&row(clip), &caps, &policy);
        assert_eq!(plan.reencode_codec(), Some(codec), "{plan:?}");
        assert!(
            matches!(
                plan,
                TranscodePlan::Transcode {
                    segment_format: SegmentFormat::Fmp4,
                    ..
                }
            ),
            "{plan:?}"
        );
        plan
    }

    fn run_ffmpeg(argv: &[String]) {
        let out = Command::new(ffmpeg_bin())
            .args(argv)
            .output()
            .expect("spawn real ffmpeg");
        assert!(
            out.status.success(),
            "real ffmpeg rejected the production argv:\nargv={argv:?}\nstderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn probe(args: &[&str], file: &Path) -> String {
        let out = Command::new(ffprobe_bin())
            .args(["-v", "error"])
            .args(args)
            .arg(file)
            .output()
            .expect("spawn ffprobe");
        assert!(
            out.status.success(),
            "ffprobe failed on {file:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// `(segment name, EXTINF seconds)` for every media segment of a playlist.
    fn segments(playlist: &str) -> Vec<(String, f64)> {
        let mut out = Vec::new();
        let mut pending = None;
        for line in playlist.lines() {
            if let Some(d) = line.strip_prefix("#EXTINF:") {
                pending = d.trim_end_matches(',').parse::<f64>().ok();
            } else if !line.starts_with('#') && !line.trim().is_empty() {
                out.push((line.trim().to_string(), pending.take().expect("EXTINF")));
            }
        }
        out
    }

    /// One fMP4 media segment made standalone by prefixing the init segment.
    /// Returns `(first video packet is a keyframe, first pts, video seconds,
    /// video frames)`.
    fn inspect_segment(dir: &Path, name: &str) -> (bool, f64, f64, usize) {
        let mut bytes = std::fs::read(dir.join("init.mp4")).expect("init.mp4");
        bytes.extend(std::fs::read(dir.join(name)).unwrap_or_else(|e| panic!("{name}: {e}")));
        let joined = dir.join(format!("{name}.standalone.mp4"));
        std::fs::write(&joined, bytes).unwrap();
        let packets = probe(
            &[
                "-select_streams",
                "v:0",
                "-show_entries",
                "packet=pts_time,duration_time,flags",
                "-of",
                "csv=p=0",
            ],
            &joined,
        );
        std::fs::remove_file(&joined).unwrap();
        // Some muxer/codec pairs leave packet durations unset ("N/A"); such
        // a packet lasts one frame, taken from a neighbour or the pts spacing.
        let rows: Vec<(f64, Option<f64>, bool)> = packets
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| {
                let f: Vec<&str> = l.split(',').collect();
                (
                    f[0].parse().expect("pts_time"),
                    f[1].parse().ok(),
                    f[2].contains('K'),
                )
            })
            .collect();
        assert!(!rows.is_empty(), "{name} holds no video packets");
        // Packets are in decode order; presentation starts at the lowest pts.
        let first_pts = rows.iter().map(|r| r.0).fold(f64::INFINITY, f64::min);
        let last_pts = rows.iter().map(|r| r.0).fold(f64::NEG_INFINITY, f64::max);
        let typical = rows
            .iter()
            .find_map(|r| r.1)
            .unwrap_or((last_pts - first_pts) / (rows.len().max(2) - 1) as f64);
        let seconds: f64 = rows.iter().map(|r| r.1.unwrap_or(typical)).sum();
        (rows[0].2, first_pts, seconds, rows.len())
    }

    /// Video frames in the source clip (the count every output must keep).
    fn clip_frames(clip: &Path) -> usize {
        probe(
            &[
                "-count_packets",
                "-select_streams",
                "v:0",
                "-show_entries",
                "stream=nb_read_packets",
                "-of",
                "csv=p=0",
            ],
            clip,
        )
        .trim()
        .trim_end_matches(',')
        .parse()
        .expect("clip frame count")
    }

    /// First presentation time of `stream` in `file`, read WITHOUT edit lists
    /// (`-ignore_editlist`, a no-op for MPEG-TS): what hls.js and browser MSE
    /// see, since both ignore them.
    fn first_pts(file: &Path, stream: &str) -> f64 {
        probe(
            &[
                "-ignore_editlist",
                "1",
                "-select_streams",
                stream,
                "-show_entries",
                "packet=pts_time",
                "-of",
                "csv=p=0",
            ],
            file,
        )
        .lines()
        .filter_map(|l| l.split(',').next()?.trim().parse::<f64>().ok())
        .fold(f64::INFINITY, f64::min)
    }

    /// `video first pts - audio first pts` of a session's first segment.
    fn av_offset(dir: &Path, first_segment: &str) -> f64 {
        let file = if first_segment.ends_with(".m4s") {
            let mut bytes = std::fs::read(dir.join("init.mp4")).expect("init.mp4");
            bytes.extend(std::fs::read(dir.join(first_segment)).unwrap());
            let joined = dir.join("av_offset.mp4");
            std::fs::write(&joined, bytes).unwrap();
            joined
        } else {
            dir.join(first_segment)
        };
        first_pts(&file, "v:0") - first_pts(&file, "a:0")
    }

    /// Output frame count check. ffmpeg pads the end of a constant-rate
    /// encode with at most one duplicated frame when the source's timestamps
    /// are millisecond-rounded (Matroska, i.e. most of a real library), so
    /// the output holds the source's frames or one more; never fewer.
    fn assert_all_frames(got: usize, source: usize, what: &str) {
        assert!(
            got == source || got == source + 1,
            "{what}: {got} frames out for {source} in"
        );
    }

    fn wait_for_endlist(playlist: &Path) -> String {
        let deadline = Instant::now() + Duration::from_secs(180);
        loop {
            let text = std::fs::read_to_string(playlist).unwrap_or_default();
            if text.contains("#EXT-X-ENDLIST") {
                return text;
            }
            assert!(
                Instant::now() < deadline,
                "the real encode never finished; playlist so far:\n{text}"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn start_opts(clip: &Path, plan: TranscodePlan, media_id: i64, start_secs: u64) -> StartOpts {
        StartOpts {
            media_kind: "movie".into(),
            media_id,
            sub: "test:real".into(),
            input_path: clip.to_string_lossy().into_owned(),
            plan,
            start_secs,
            source_codec: Some("mpeg4".into()),
            source_profile: None,
            source_odd_size: false,
            source_hdr: false,
            source_avg_kbps: None,
            client_max_kbps: None,
            duration_secs: Some(i64::from(CLIP_SECS)),
            owner: None,
            device: None,
            subtitle: None,
            subtitle_tracks: Vec::new(),
            audio_tracks: row(clip).audio_tracks(),
        }
    }

    /// The headline case: a REAL session (session manager -> real ffmpeg ->
    /// libx265) for the planner's HEVC plan, checked against the manifest the
    /// session manager synthesizes for native clients BEFORE any segment
    /// exists. Then a resumed session, whose init segment must be the same
    /// bytes.
    #[test]
    fn hevc_session_output_matches_the_synthesized_fmp4_manifest() {
        let test = "hevc_session_output_matches_the_synthesized_fmp4_manifest";
        let Some((ffmpeg, _)) = toolchain(test, "libx265") else {
            return;
        };
        let tmp = tempfile::tempdir().expect("tmpdir");
        let clip = make_clip(tmp.path(), "24");
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let mgr = SessionManager::new(
            Limiter::new(Caps {
                max_total: 4,
                max_cpu: 4,
            }),
            ffmpeg,
            tmp.path().join("sessions"),
            HwEncoder::Cpu,
        );

        let id = rt
            .block_on(mgr.start(start_opts(&clip, planned(&clip, VideoCodec::Hevc), 1, 0)))
            .expect("start the HEVC session");
        let playlist = rt.block_on(mgr.manifest_path(&id)).expect("manifest path");
        let dir = playlist.parent().unwrap().to_path_buf();
        let on_disk = wait_for_endlist(&playlist);

        // 1) ffmpeg's own playlist: fMP4 with the init map.
        assert!(
            on_disk.contains("#EXT-X-MAP:URI=\"init.mp4\""),
            "no init segment map:\n{on_disk}"
        );
        assert!(std::fs::metadata(dir.join("init.mp4")).unwrap().len() > 100);

        // 2) codec hevc, tag hvc1, Main profile, 8-bit 4:2:0.
        let stream = probe(
            &[
                "-select_streams",
                "v:0",
                "-show_entries",
                "stream=codec_name,codec_tag_string,profile,pix_fmt",
                "-of",
                "default=nw=1",
            ],
            &playlist,
        );
        for want in [
            "codec_name=hevc",
            "codec_tag_string=hvc1",
            "profile=Main",
            "pix_fmt=yuv420p",
        ] {
            assert!(
                stream.lines().any(|l| l == want),
                "missing {want}:\n{stream}"
            );
        }

        // 3) The synthesized VOD manifest lists exactly the segments on disk,
        //    with the durations they really have.
        let synthesized = rt
            .block_on(mgr.vod_manifest(&id))
            .expect("a re-encode session synthesizes its VOD manifest");
        assert!(
            synthesized.contains("#EXT-X-MAP:URI=\"init.mp4\""),
            "{synthesized}"
        );
        let want = segments(&synthesized);
        let got = segments(&on_disk);
        assert_eq!(
            want.iter().map(|s| &s.0).collect::<Vec<_>>(),
            got.iter().map(|s| &s.0).collect::<Vec<_>>(),
            "segment lists differ:\nsynthesized:\n{synthesized}\non disk:\n{on_disk}"
        );
        assert_eq!(want.len(), 4, "ceil(7 s / 2 s): {synthesized}");
        let frame = 1.0 / 24.0;
        let mut frames = 0;
        for (i, ((name, want_secs), (_, ffmpeg_secs))) in want.iter().zip(&got).enumerate() {
            // Every full segment is EXACTLY the synthesized 2 s. The final
            // one carries the remainder of a duration the probe row only
            // knows in whole seconds (and ffmpeg's EXTINF there runs to the
            // end of the longer stream, the audio), so it agrees to within a
            // tenth of a second, as it does for H.264 sessions.
            let tolerance = if i + 1 == want.len() { 0.1 } else { 0.001 };
            assert!(
                (want_secs - ffmpeg_secs).abs() < tolerance,
                "{name}: synthesized EXTINF {want_secs} vs ffmpeg's {ffmpeg_secs}"
            );
            let (starts_on_keyframe, first_pts, secs, count) = inspect_segment(&dir, name);
            assert!(starts_on_keyframe, "{name} does not start with a keyframe");
            // Full segments hold exactly 2 s of video; the last one may hold
            // the one padding frame (see `assert_all_frames`).
            let slack = if i + 1 == want.len() {
                1.5 * frame
            } else {
                frame / 2.0
            };
            assert!(
                (secs - want_secs).abs() < slack,
                "{name}: holds {secs} s of video, manifest says {want_secs}"
            );
            // Cut exactly on the 2 s grid (a constant decode-delay offset is
            // the same for every segment, so compare against segment 0).
            let (_, pts0, _, _) = inspect_segment(&dir, &want[0].0);
            let on_grid = (first_pts - pts0) - i as f64 * SEGMENT_SECS;
            assert!(
                on_grid.abs() < 0.001,
                "{name} starts {on_grid} s off the grid"
            );
            frames += count;
        }
        let source_frames = clip_frames(&clip);
        assert_eq!(source_frames, 7 * 24, "fixture: 7 s at 24 fps");
        assert_all_frames(frames, source_frames, "segments");
        // No edit lists: every timestamp a player needs is in the fragments.
        let init = std::fs::read(dir.join("init.mp4")).unwrap();
        assert!(
            !init.windows(4).any(|w| w == b"elst"),
            "the init segment must not carry edit lists"
        );

        // 4) Playable end to end: the playlist decodes cleanly, all frames.
        let decode = Command::new(ffmpeg_bin())
            .args(["-v", "error", "-xerror", "-i"])
            .arg(&playlist)
            .args(["-map", "0:v:0", "-f", "null", "-"])
            .output()
            .expect("decode the playlist");
        assert!(
            decode.status.success() && decode.stderr.is_empty(),
            "playlist does not decode cleanly: {}",
            String::from_utf8_lossy(&decode.stderr)
        );
        let counted = probe(
            &[
                "-count_frames",
                "-select_streams",
                "v:0",
                "-show_entries",
                "stream=nb_read_frames",
                "-of",
                "csv=p=0",
            ],
            &playlist,
        );
        // (ffprobe lists the stream once per HLS program: take the first.)
        let decoded: usize = counted
            .lines()
            .find_map(|l| l.trim().trim_end_matches(',').parse().ok())
            .expect("decoded frame count");
        assert_eq!(decoded, frames, "the playlist decodes every muxed frame");

        // 5) A RESUMED session (seek to 4 s): numbered on the same grid, and
        //    its init segment is byte-identical, so a player that cached
        //    init.mp4 keeps decoding across the respawn.
        let resumed = rt
            .block_on(mgr.start(start_opts(&clip, planned(&clip, VideoCodec::Hevc), 2, 4)))
            .expect("start the resumed session");
        let resumed_playlist = rt.block_on(mgr.manifest_path(&resumed)).unwrap();
        let resumed_dir = resumed_playlist.parent().unwrap().to_path_buf();
        let resumed_on_disk = wait_for_endlist(&resumed_playlist);
        let names: Vec<String> = segments(&resumed_on_disk)
            .into_iter()
            .map(|s| s.0)
            .collect();
        assert_eq!(
            names,
            ["seg_00002.m4s", "seg_00003.m4s"],
            "a 4 s resume starts at segment 2:\n{resumed_on_disk}"
        );
        assert_eq!(
            std::fs::read(resumed_dir.join("init.mp4")).unwrap(),
            init,
            "the init segment must not change across a respawn"
        );
        for name in &names {
            assert!(
                inspect_segment(&resumed_dir, name).0,
                "resumed {name} does not start with a keyframe"
            );
        }
        // The native manifest still covers the WHOLE title and points at the
        // resume offset.
        let resumed_synth = rt.block_on(mgr.vod_manifest(&resumed)).unwrap();
        assert!(resumed_synth.contains("#EXT-X-START:TIME-OFFSET=4.000000"));
        assert_eq!(segments(&resumed_synth).len(), 4);

        rt.block_on(mgr.stop(&id));
        rt.block_on(mgr.stop(&resumed));
    }

    /// Crash-resume at the argv level, as the supervisor does it: the dead
    /// child's finished segments stay, and a new ffmpeg APPENDS to the same
    /// directory (`-ss` at the frontier, `-start_number` at the first listed
    /// segment).
    #[test]
    fn hevc_crash_resume_appends_to_the_same_fmp4_playlist() {
        let test = "hevc_crash_resume_appends_to_the_same_fmp4_playlist";
        if toolchain(test, "libx265").is_none() {
            return;
        }
        let tmp = tempfile::tempdir().expect("tmpdir");
        let clip = make_clip(tmp.path(), "24");
        let dir = tmp.path().join("session");
        std::fs::create_dir_all(&dir).unwrap();
        let plan = planned(&clip, VideoCodec::Hevc);
        let input = clip.to_string_lossy().into_owned();
        let session_dir = dir.to_string_lossy().into_owned();
        let spec = |start_secs: u64| ArgSpec {
            plan: &plan,
            input: &input,
            session_dir: &session_dir,
            start_secs,
            start_millis: 0,
            keyframe_secs: None,
            fill_missing_ts: false,
            source_odd_size: false,
            encoder: HwEncoder::Cpu,
            hw_decode: false,
            source_codec: Some("mpeg4"),
            media_kind: "movie",
            start_number: 0,
            source_avg_kbps: None,
            client_max_kbps: None,
        };
        run_ffmpeg(&ffmpeg_args_for(&spec(0)));
        let playlist = dir.join("index.m3u8");
        let first = std::fs::read_to_string(&playlist).unwrap();
        assert_eq!(segments(&first).len(), 4, "{first}");
        let init = std::fs::read(dir.join("init.mp4")).unwrap();

        // The crash: the child died while writing segment 2. Segments 0 and 1
        // are listed and complete; nothing after them survives.
        let mut listed = 0;
        let mut kept = String::new();
        let mut lines = first.lines();
        while let Some(line) = lines.next() {
            if line.starts_with("#EXT-X-ENDLIST") {
                continue;
            }
            if line.starts_with("#EXTINF:") {
                let name = lines.next().unwrap();
                listed += 1;
                if listed <= 2 {
                    kept.push_str(&format!("{line}\n{name}\n"));
                }
                continue;
            }
            kept.push_str(line);
            kept.push('\n');
        }
        std::fs::write(&playlist, kept).unwrap();
        std::fs::remove_file(dir.join("seg_00002.m4s")).unwrap();
        std::fs::remove_file(dir.join("seg_00003.m4s")).unwrap();

        // The respawn: resume at 2 segments * 2 s, appending.
        run_ffmpeg(&ffmpeg_args_for(&spec(4)));
        let after = std::fs::read_to_string(&playlist).unwrap();
        let names: Vec<String> = segments(&after).into_iter().map(|s| s.0).collect();
        assert_eq!(
            names,
            [
                "seg_00000.m4s",
                "seg_00001.m4s",
                "seg_00002.m4s",
                "seg_00003.m4s"
            ],
            "the new child must continue the numbering:\n{after}"
        );
        let seam = after.find("seg_00001.m4s").unwrap();
        assert!(
            after[seam..].contains("#EXT-X-DISCONTINUITY"),
            "ffmpeg marks the seam before the first appended segment:\n{after}"
        );
        assert!(after.contains("#EXT-X-ENDLIST"), "{after}");
        assert_eq!(after.matches("#EXT-X-MAP").count(), 1, "{after}");
        assert_eq!(
            std::fs::read(dir.join("init.mp4")).unwrap(),
            init,
            "the rewritten init segment must match the one the old segments use"
        );
        let mut frames = 0;
        for name in &names {
            let (starts_on_keyframe, _, _, count) = inspect_segment(&dir, name);
            assert!(starts_on_keyframe, "{name} does not start with a keyframe");
            frames += count;
        }
        assert_all_frames(frames, clip_frames(&clip), "old + appended segments");
    }

    /// A/V sync of a RESUMED session with COPIED audio. After `-ss`, a copied
    /// audio track starts at the demuxer's seek point, before the re-encoded
    /// video; MPEG-TS (the proven H.264 path) carries that lead in its PTS.
    /// The HEVC fMP4 session must present the same lead to a player that
    /// ignores edit lists (hls.js, browser MSE), not hide it in the init
    /// segment: resumed-minus-fresh A/V offset must match the H.264 MPEG-TS
    /// session's for the same resume point.
    #[test]
    fn hevc_fmp4_resume_keeps_the_av_alignment_of_the_mpegts_path() {
        let test = "hevc_fmp4_resume_keeps_the_av_alignment_of_the_mpegts_path";
        if toolchain(test, "libx265").is_none() || toolchain(test, "libx264").is_none() {
            return;
        }
        let tmp = tempfile::tempdir().expect("tmpdir");
        let clip = make_clip(tmp.path(), "24");
        let input = clip.to_string_lossy().into_owned();
        let hevc = planned(&clip, VideoCodec::Hevc);
        // The planner copies this AAC track (the case under test).
        assert!(
            matches!(
                &hevc,
                TranscodePlan::Transcode {
                    audio: AudioOp::Copy,
                    ..
                }
            ),
            "{hevc:?}"
        );
        let h264 = plan_transcode_with(
            &row(&clip),
            &ClientCaps {
                containers: vec!["mp4".into()],
                video_codecs: vec!["h264".into()],
                ..ClientCaps::default()
            },
            &ReencodePolicy::h264_only(),
        );
        assert_eq!(h264.reencode_codec(), Some(VideoCodec::H264));

        let run = |plan: &TranscodePlan, label: &str, start_secs: u64| -> (PathBuf, String) {
            let dir = tmp.path().join(label);
            std::fs::create_dir_all(&dir).unwrap();
            run_ffmpeg(&ffmpeg_args_for(&ArgSpec {
                plan,
                input: &input,
                session_dir: &dir.to_string_lossy(),
                start_secs,
                start_millis: 0,
                keyframe_secs: None,
                fill_missing_ts: false,
                source_odd_size: false,
                encoder: HwEncoder::Cpu,
                hw_decode: false,
                source_codec: Some("mpeg4"),
                media_kind: "movie",
                start_number: start_secs / 2,
                source_avg_kbps: None,
                client_max_kbps: None,
            }));
            let playlist = std::fs::read_to_string(dir.join("index.m3u8")).unwrap();
            let first = segments(&playlist).remove(0).0;
            (dir, first)
        };
        // An off-keyframe resume point, so the copied audio leads the video.
        let (hevc_fresh, hevc_fresh_seg) = run(&hevc, "hevc_fresh", 0);
        let (hevc_resumed, hevc_resumed_seg) = run(&hevc, "hevc_resumed", 4);
        let (h264_fresh, h264_fresh_seg) = run(&h264, "h264_fresh", 0);
        let (h264_resumed, h264_resumed_seg) = run(&h264, "h264_resumed", 4);
        assert_eq!(hevc_resumed_seg, "seg_00002.m4s");
        assert_eq!(h264_resumed_seg, "seg_00002.ts");

        let hevc_shift =
            av_offset(&hevc_resumed, &hevc_resumed_seg) - av_offset(&hevc_fresh, &hevc_fresh_seg);
        let h264_shift =
            av_offset(&h264_resumed, &h264_resumed_seg) - av_offset(&h264_fresh, &h264_fresh_seg);
        if h264_shift.abs() < 0.05 {
            eprintln!(
                "NOTE {test}: this ffmpeg build seeks the copied audio to within \
                 {h264_shift} s of the video, so the fixture has no lead to preserve"
            );
        }
        let frame = 1.0 / 24.0;
        assert!(
            (hevc_shift - h264_shift).abs() < frame,
            "a resumed HEVC fMP4 session shifts audio against video by {hevc_shift} s, \
             the MPEG-TS session by {h264_shift} s: the lead of the copied audio was lost"
        );

        // And the init segment does not depend on where the child started,
        // copied audio included.
        assert_eq!(
            std::fs::read(hevc_fresh.join("init.mp4")).unwrap(),
            std::fs::read(hevc_resumed.join("init.mp4")).unwrap(),
            "init.mp4 must be identical for a fresh and a resumed child"
        );

        // Resumed segments carry their real title timestamps in `tfdt` / PTS
        // (even with `-ignore_editlist`) rather than resetting to 0, so native
        // AVPlayer WebVTT subtitles stay aligned across resume and backfill.
        let hevc_resumed_pts = {
            let joined = hevc_resumed.join("pts_check.mp4");
            let mut bytes = std::fs::read(hevc_resumed.join("init.mp4")).unwrap();
            bytes.extend_from_slice(&std::fs::read(hevc_resumed.join(&hevc_resumed_seg)).unwrap());
            std::fs::write(&joined, bytes).unwrap();
            first_pts(&joined, "v:0")
        };
        assert!(
            (hevc_resumed_pts - 4.0).abs() < 0.25,
            "resumed HEVC fMP4 first segment must start at ~4 s, got {hevc_resumed_pts}"
        );
        let h264_resumed_pts = first_pts(&h264_resumed.join(&h264_resumed_seg), "v:0");
        assert!(
            (h264_resumed_pts - 5.4).abs() < 0.25,
            "resumed H.264 MPEG-TS first segment must start at ~5.4 s (4 s + 1.4 s muxdelay), got {h264_resumed_pts}"
        );
    }

    /// NTSC frame rates do not land on whole seconds. The forced keyframe is
    /// the first frame at or after each 2 s mark, so every cut stays within
    /// one frame of the synthesized grid and never drifts.
    #[test]
    fn hevc_cuts_stay_within_a_frame_of_the_grid_at_ntsc_rates() {
        let test = "hevc_cuts_stay_within_a_frame_of_the_grid_at_ntsc_rates";
        if toolchain(test, "libx265").is_none() {
            return;
        }
        let tmp = tempfile::tempdir().expect("tmpdir");
        let clip = make_clip(tmp.path(), "30000/1001");
        let dir = tmp.path().join("session");
        std::fs::create_dir_all(&dir).unwrap();
        let plan = planned(&clip, VideoCodec::Hevc);
        run_ffmpeg(&ffmpeg_args_for(&ArgSpec {
            plan: &plan,
            input: &clip.to_string_lossy(),
            session_dir: &dir.to_string_lossy(),
            start_secs: 0,
            start_millis: 0,
            keyframe_secs: None,
            fill_missing_ts: false,
            source_odd_size: false,
            encoder: HwEncoder::Cpu,
            hw_decode: false,
            source_codec: Some("mpeg4"),
            media_kind: "movie",
            start_number: 0,
            source_avg_kbps: None,
            client_max_kbps: None,
        }));
        let on_disk = std::fs::read_to_string(dir.join("index.m3u8")).unwrap();
        let segs = segments(&on_disk);
        assert_eq!(segs.len(), 4, "{on_disk}");
        let frame = 1001.0 / 30000.0;
        let (_, pts0, _, _) = inspect_segment(&dir, &segs[0].0);
        for (i, (name, extinf)) in segs.iter().enumerate() {
            let (starts_on_keyframe, first_pts, _, _) = inspect_segment(&dir, name);
            assert!(starts_on_keyframe, "{name} does not start with a keyframe");
            let late = (first_pts - pts0) - i as f64 * SEGMENT_SECS;
            assert!(
                (0.0..frame + 0.001).contains(&(late + 0.0005)),
                "{name} starts {late} s after its grid slot (one frame is {frame} s)"
            );
            if i + 1 < segs.len() {
                assert!(
                    (extinf - SEGMENT_SECS).abs() <= frame + 0.001,
                    "{name}: EXTINF {extinf}"
                );
            }
        }
    }

    /// The offline pre-encoder's CPU AV1 argv (never used by a live session).
    /// libsvtav1 (ffmpeg 6.x) ignores forced keyframes, so the GOP is pinned
    /// by `keyint=2s`, which SVT-AV1 turns into `2 * fps + 1` frames at an
    /// integer frame rate. Segments therefore start on a keyframe and are
    /// playable, but run up to one frame over 2 s: ffmpeg's OWN playlist is
    /// exact, while the uniform synthesized manifest must not be used with
    /// this encoder (it never is: the boot probe keeps CPU AV1 out of live
    /// sessions).
    #[test]
    fn av1_libsvtav1_argv_produces_keyframe_aligned_fmp4() {
        let test = "av1_libsvtav1_argv_produces_keyframe_aligned_fmp4";
        if toolchain(test, "libsvtav1").is_none() {
            return;
        }
        let tmp = tempfile::tempdir().expect("tmpdir");
        let clip = make_clip(tmp.path(), "24");
        let dir = tmp.path().join("session");
        std::fs::create_dir_all(&dir).unwrap();
        let plan = planned(&clip, VideoCodec::Av1);
        run_ffmpeg(&ffmpeg_args_for(&ArgSpec {
            plan: &plan,
            input: &clip.to_string_lossy(),
            session_dir: &dir.to_string_lossy(),
            start_secs: 0,
            start_millis: 0,
            keyframe_secs: None,
            fill_missing_ts: false,
            source_odd_size: false,
            encoder: HwEncoder::Cpu,
            hw_decode: false,
            source_codec: Some("mpeg4"),
            media_kind: "movie",
            start_number: 0,
            source_avg_kbps: None,
            client_max_kbps: None,
        }));
        let playlist = dir.join("index.m3u8");
        let on_disk = std::fs::read_to_string(&playlist).unwrap();
        assert!(on_disk.contains("#EXT-X-MAP:URI=\"init.mp4\""), "{on_disk}");
        let stream = probe(
            &[
                "-select_streams",
                "v:0",
                "-show_entries",
                "stream=codec_name,codec_tag_string,pix_fmt",
                "-of",
                "default=nw=1",
            ],
            &playlist,
        );
        for want in ["codec_name=av1", "codec_tag_string=av01", "pix_fmt=yuv420p"] {
            assert!(
                stream.lines().any(|l| l == want),
                "missing {want}:\n{stream}"
            );
        }
        let segs = segments(&on_disk);
        assert_eq!(segs.len(), 4, "{on_disk}");
        let frame = 1.0 / 24.0;
        let mut frames = 0;
        for (i, (name, extinf)) in segs.iter().enumerate() {
            let (starts_on_keyframe, _, secs, count) = inspect_segment(&dir, name);
            assert!(starts_on_keyframe, "{name} does not start with a keyframe");
            // ffmpeg's playlist describes the segment it wrote.
            assert!(
                (secs - extinf).abs() < frame / 2.0,
                "{name}: {secs} vs {extinf}"
            );
            if i + 1 < segs.len() {
                assert!(
                    (SEGMENT_SECS - 0.001..SEGMENT_SECS + frame + 0.001).contains(extinf),
                    "{name}: EXTINF {extinf} is not 2 s (+ at most one frame)"
                );
            }
            frames += count;
        }
        assert_all_frames(frames, clip_frames(&clip), "segments");
    }

    /// The boot probe against the real binary: libx265 passes its smoke test
    /// (the exact production encoder options), and CPU AV1 is never enabled
    /// for live sessions even though libsvtav1 would encode.
    #[test]
    fn boot_probe_enables_libx265_and_never_cpu_av1() {
        let test = "boot_probe_enables_libx265_and_never_cpu_av1";
        let Some((ffmpeg, _)) = toolchain(test, "libx265") else {
            return;
        };
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let policy = rt.block_on(probe_reencode_codecs(
            &ffmpeg,
            HwEncoder::Cpu,
            &[VideoCodec::Hevc, VideoCodec::Av1],
        ));
        assert_eq!(policy.codecs, vec![VideoCodec::Hevc]);
        // No GPU on a CI/dev box: the hardware smoke tests must FAIL cleanly
        // (H.264 fallback), not hang or panic. Skipped where a render node
        // exists, since the encoder might genuinely work there.
        if !Path::new("/dev/dri/renderD128").exists() {
            let policy = rt.block_on(probe_reencode_codecs(
                &ffmpeg,
                HwEncoder::Vaapi,
                &[VideoCodec::Hevc, VideoCodec::Av1],
            ));
            assert_eq!(policy, ReencodePolicy::h264_only());
        }
    }
}
