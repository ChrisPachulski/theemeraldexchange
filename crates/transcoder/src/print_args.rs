//! `transcoder print-args`: print the exact ffmpeg argv the service would run
//! for a grant, without starting the service or ffmpeg.
//!
//! The encoder bench (`scripts/encoder-bench/`) scores what the transcoder
//! really emits, so it must not keep its own copy of the encode settings. This
//! reads one JSON object on stdin, shaped like the grant body plus the facts
//! the service resolves at boot (encoder family, the full-hardware probe), and
//! runs the same planning and argv code as a grant: [`plan_transcode_with`] /
//! [`plan_transcode_forced_with`], the session manager's full-hardware gate, then
//! [`ffmpeg_args_for`].
//!
//! What a grant learns with ffprobe is NOT repeated here, because this command
//! never touches the file: the Dolby Vision back-fill (pass `hdr_format`
//! already labelled), odd picture sizes, and late or short audio (audio does
//! not change the video encode the bench measures).
//!
//! `reencode_codecs` stands in for `TRANSCODER_REENCODE_CODECS`, with the boot
//! probe taken as passed: it is how the bench asks for the HEVC argv.
//!
//! Fields this build does not know (say `"out_codec": "hevc"` sent to a binary
//! from before that existed) are not an error; they come back in
//! `ignored_fields` so the caller can refuse to label a run with a setting
//! that was never applied.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::PathBuf;

use media_core::capability::ClientCaps;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::args::{ArgSpec, HwEncoder, ffmpeg_args_for};
use crate::concurrency::{Caps, Limiter};
use crate::plan::{ReencodePolicy, TranscodePlan, plan_transcode_forced_with, plan_transcode_with};
use crate::routes::GrantFile;
use crate::session::SessionManager;

/// The stdin document. `file` and `caps` are exactly the grant body's.
#[derive(Debug, Deserialize)]
pub struct PrintArgsRequest {
    pub file: GrantFile,
    #[serde(default)]
    pub caps: ClientCaps,
    #[serde(default = "default_media_kind")]
    pub media_kind: String,
    #[serde(default)]
    pub start_secs: u64,
    #[serde(default)]
    pub force_transcode: bool,
    #[serde(default)]
    pub force_reencode: bool,
    /// Encoder family (`cpu`, `vaapi`, `qsv`, `nvenc`, `videotoolbox`). Absent:
    /// the service's own env (`TRANSCODER_HW_ENCODER` / `TRANSCODER_FORCE_CPU`).
    #[serde(default)]
    pub encoder: Option<String>,
    /// Result of the boot probe for the full-hardware VAAPI pipeline. Absent:
    /// true, the state on a box where VAAPI works.
    #[serde(default = "default_true")]
    pub vaapi_hw_decode: bool,
    /// Directory the playlist and segments are written to.
    #[serde(default = "default_session_dir")]
    pub session_dir: String,
    #[serde(default)]
    pub start_number: u64,
    /// Overrides the source average the grant derives from size and duration.
    #[serde(default)]
    pub source_avg_kbps: Option<u32>,
    /// Codecs a re-encode may target, as in `TRANSCODER_REENCODE_CODECS`
    /// (`"hevc"`). Absent: H.264. The caps must also allow it.
    #[serde(default)]
    pub reencode_codecs: String,
    /// Anything else, reported back as `ignored_fields`.
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

fn default_media_kind() -> String {
    "movie".to_string()
}

fn default_true() -> bool {
    true
}

fn default_session_dir() -> String {
    "/scratch/print-args".to_string()
}

fn encoder_family(enc: HwEncoder) -> &'static str {
    match enc {
        HwEncoder::VideoToolbox => "videotoolbox",
        HwEncoder::Nvenc => "nvenc",
        HwEncoder::Vaapi => "vaapi",
        HwEncoder::Qsv => "qsv",
        HwEncoder::Cpu => "cpu",
    }
}

/// Plan the request and build its argv. A direct-play file returns an empty
/// `argv` with `direct_play: true`.
pub fn print_args(req: PrintArgsRequest) -> Value {
    let PrintArgsRequest {
        file,
        caps,
        media_kind,
        start_secs,
        force_transcode,
        force_reencode,
        encoder,
        vaapi_hw_decode,
        session_dir,
        start_number,
        source_avg_kbps,
        reencode_codecs,
        extra,
    } = req;
    let encoder = match encoder.as_deref() {
        Some(name) => HwEncoder::parse(name),
        None => HwEncoder::from_env(),
    };
    let input = file.path.clone();
    let row = file.into_row();

    // Same derivations as the grant handler (routes.rs).
    let source_avg_kbps = source_avg_kbps.or(match (row.size_bytes, row.duration_secs) {
        (size, Some(dur)) if size > 0 && dur > 0 => {
            u32::try_from(size.saturating_mul(8) / dur / 1000).ok()
        }
        _ => None,
    });
    let client_max_kbps = caps
        .max_bitrate
        .filter(|bps| *bps > 0)
        .and_then(|bps| u32::try_from(bps / 1000).ok());
    let policy = ReencodePolicy {
        codecs: ReencodePolicy::parse_requested(&reencode_codecs),
    };
    let plan = if force_reencode {
        crate::plan::plan_recovery(&row, &caps)
    } else if force_transcode {
        plan_transcode_forced_with(&row, &caps, &policy)
    } else {
        plan_transcode_with(&row, &caps, &policy)
    };

    // The manager is only asked which pipeline it would pick; it never spawns.
    let manager = SessionManager::new(
        Limiter::new(Caps::default()),
        "ffmpeg".to_string(),
        PathBuf::from(&session_dir),
        encoder,
    )
    .with_vaapi_hw_decode(vaapi_hw_decode);
    let hw_decode = manager.uses_full_hw_pipeline(
        &plan,
        row.video_codec.as_deref(),
        row.video_profile.as_deref(),
    );

    let argv = ffmpeg_args_for(&ArgSpec {
        plan: &plan,
        input: &input,
        session_dir: &session_dir,
        start_secs,
        start_millis: 0,
        keyframe_secs: None,
        fill_missing_ts: false,
        source_odd_size: false,
        encoder,
        hw_decode,
        source_codec: row.video_codec.as_deref(),
        media_kind: &media_kind,
        start_number,
        source_avg_kbps,
        client_max_kbps,
    });

    json!({
        "argv": argv,
        "direct_play": matches!(plan, TranscodePlan::DirectPlay { .. }),
        "reencodes_video": plan.reencodes_video(),
        "plan": plan,
        "encoder": encoder_family(encoder),
        "hw_decode": hw_decode,
        "source_avg_kbps": source_avg_kbps,
        "client_max_kbps": client_max_kbps,
        "ignored_fields": extra.keys().collect::<Vec<_>>(),
    })
}

/// Parse a request document and answer it.
pub fn print_args_json(input: &str) -> Result<Value, serde_json::Error> {
    serde_json::from_str::<PrintArgsRequest>(input).map(print_args)
}

/// The `print-args` subcommand: request on stdin, answer on stdout.
pub fn run_stdio() -> Result<(), Box<dyn std::error::Error>> {
    let mut input = String::new();
    std::io::stdin().read_to_string(&mut input)?;
    let out = print_args_json(&input).map_err(|e| format!("print-args: bad request: {e}"))?;
    println!("{out}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(doc: Value) -> Value {
        print_args_json(&doc.to_string()).expect("valid request")
    }

    fn argv(out: &Value) -> Vec<String> {
        out["argv"]
            .as_array()
            .expect("argv array")
            .iter()
            .map(|v| v.as_str().expect("string arg").to_string())
            .collect()
    }

    fn value_after(args: &[String], flag: &str) -> String {
        let i = args
            .iter()
            .position(|a| a == flag)
            .unwrap_or_else(|| panic!("{flag} missing from {args:?}"));
        args[i + 1].clone()
    }

    /// A 4K HDR10 HEVC title for a 1080p SDR browser: the common re-encode.
    fn hdr_request(encoder: &str) -> Value {
        json!({
            "file": {
                "path": "/media/a.mkv",
                "container": "mkv",
                "size_bytes": 30_000_000_000_i64,
                "duration_secs": 7200,
                "video_codec": "hevc",
                "video_height": 2160,
                "video_profile": "Main 10",
                "hdr_format": "HDR10",
                "audio_tracks_json": "[{\"index\":1,\"codec\":\"aac\",\"channels\":2}]"
            },
            "caps": {
                "containers": ["mp4"],
                "video_codecs": ["h264"],
                "max_height": 1080
            },
            "encoder": encoder,
            "session_dir": "/tmp/s"
        })
    }

    #[test]
    fn recovery_reencodes_copied_hdr_video_and_audio_to_h264_sdr_and_aac() {
        let mut doc = hdr_request("cpu");
        doc["caps"] = json!({
            "containers": ["mp4"], "video_codecs": ["hevc"], "hdr": true,
            "hls_fmp4_hevc": true, "max_height": 2160
        });
        doc["reencode_codecs"] = json!("hevc");
        let original = argv(&run(doc.clone()));
        assert_eq!(value_after(&original, "-c:v"), "copy");
        assert_eq!(value_after(&original, "-c:a"), "copy");
        doc["force_reencode"] = json!(true);
        let repaired = argv(&run(doc));
        assert_eq!(value_after(&repaired, "-c:v"), "libx264");
        assert_eq!(value_after(&repaired, "-c:a"), "aac");
        assert!(value_after(&repaired, "-vf").contains("tonemap=hable"));
    }

    #[test]
    fn cpu_request_matches_the_session_argv() {
        let out = run(hdr_request("cpu"));
        let args = argv(&out);
        assert_eq!(value_after(&args, "-c:v"), "libx264");
        assert_eq!(value_after(&args, "-preset"), "fast");
        // 1080p arm of the ladder, uncapped (the source averages ~33 Mbps).
        assert_eq!(value_after(&args, "-b:v"), "10000k");
        assert_eq!(value_after(&args, "-maxrate"), "15000k");
        assert_eq!(value_after(&args, "-bufsize"), "30000k");
        assert!(value_after(&args, "-vf").contains("tonemap=hable"));
        assert!(value_after(&args, "-vf").contains("scale=-2:1080"));
        assert_eq!(args.last().unwrap(), "/tmp/s/index.m3u8");
        assert_eq!(out["encoder"], "cpu");
        assert_eq!(out["hw_decode"], false);
        assert_eq!(out["direct_play"], false);
        assert_eq!(out["reencodes_video"], true);
        assert_eq!(out["source_avg_kbps"], 33_333);
        assert_eq!(out["ignored_fields"], json!([]));

        // Byte-for-byte what the public builder gives for the same plan.
        let req: PrintArgsRequest = serde_json::from_value(hdr_request("cpu")).unwrap();
        let caps = req.caps.clone();
        let row = req.file.into_row();
        let plan = crate::plan::plan_transcode(&row, &caps);
        let expected = ffmpeg_args_for(&ArgSpec {
            plan: &plan,
            input: "/media/a.mkv",
            session_dir: "/tmp/s",
            start_secs: 0,
            start_millis: 0,
            keyframe_secs: None,
            fill_missing_ts: false,
            source_odd_size: false,
            encoder: HwEncoder::Cpu,
            hw_decode: false,
            source_codec: Some("hevc"),
            media_kind: "movie",
            start_number: 0,
            source_avg_kbps: Some(33_333),
            client_max_kbps: None,
        });
        assert_eq!(args, expected);
    }

    #[test]
    fn vaapi_request_takes_the_full_hardware_route_unless_the_probe_failed() {
        let out = run(hdr_request("vaapi"));
        let args = argv(&out);
        assert_eq!(out["hw_decode"], true);
        assert_eq!(value_after(&args, "-c:v"), "h264_vaapi");
        assert_eq!(value_after(&args, "-rc_mode"), "QVBR");
        assert_eq!(value_after(&args, "-global_quality"), "23");
        assert_eq!(value_after(&args, "-hwaccel"), "vaapi");

        let mut doc = hdr_request("vaapi");
        doc["vaapi_hw_decode"] = json!(false);
        let out = run(doc);
        let args = argv(&out);
        assert_eq!(out["hw_decode"], false);
        assert!(!args.contains(&"-hwaccel".to_string()));
        assert!(value_after(&args, "-vf").ends_with("format=nv12,hwupload"));
    }

    #[test]
    fn client_cap_start_offset_and_source_average_reach_the_argv() {
        let mut doc = hdr_request("cpu");
        doc["caps"]["max_bitrate"] = json!(4_000_000);
        doc["caps"]["max_height"] = json!(720);
        doc["start_secs"] = json!(600);
        let args = argv(&run(doc));
        assert_eq!(value_after(&args, "-ss"), "600");
        // 720p arm (4000k) under a 4 Mbps cap less the audio allowance.
        assert_eq!(value_after(&args, "-b:v"), "3744k");
        assert_eq!(value_after(&args, "-maxrate"), "3744k");

        let mut doc = hdr_request("cpu");
        doc["source_avg_kbps"] = json!(5_000);
        let out = run(doc);
        assert_eq!(value_after(&argv(&out), "-b:v"), "4500k");
        assert_eq!(out["source_avg_kbps"], 5_000);
    }

    #[test]
    fn direct_play_answers_with_no_argv() {
        let out = run(json!({
            "file": {
                "path": "/media/b.mp4",
                "container": "mp4",
                "video_codec": "h264",
                "video_height": 1080,
                "video_profile": "High",
                "audio_tracks_json": "[{\"index\":1,\"codec\":\"aac\",\"channels\":2}]"
            },
            "caps": { "containers": ["mp4"], "video_codecs": ["h264"], "max_height": 1080 },
            "encoder": "cpu"
        }));
        assert_eq!(out["direct_play"], true);
        assert_eq!(out["argv"], json!([]));
    }

    #[test]
    fn unknown_fields_are_reported_not_rejected() {
        let mut doc = hdr_request("cpu");
        doc["out_codec"] = json!("hevc");
        let out = run(doc);
        assert_eq!(out["ignored_fields"], json!(["out_codec"]));
        assert!(!argv(&out).is_empty());
    }

    #[test]
    fn a_request_without_a_file_is_an_error() {
        assert!(print_args_json("{}").is_err());
        assert!(print_args_json("not json").is_err());
    }

    #[test]
    fn hevc_is_printed_only_when_asked_for_and_the_client_takes_it() {
        let mut req = hdr_request("vaapi");
        req["caps"]["hls_fmp4_hevc"] = json!(true);
        assert_eq!(value_after(&argv(&run(req.clone())), "-c:v"), "h264_vaapi");

        req["reencode_codecs"] = json!("hevc");
        let out = run(req.clone());
        let args = argv(&out);
        assert_eq!(value_after(&args, "-c:v"), "hevc_vaapi");
        assert_eq!(value_after(&args, "-hls_segment_type"), "fmp4");
        assert_eq!(out["ignored_fields"], json!([]));

        req["caps"]["hls_fmp4_hevc"] = json!(false);
        assert_eq!(value_after(&argv(&run(req)), "-c:v"), "h264_vaapi");
    }
}
