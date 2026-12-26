//! Fuzz entry points: one function per parser of bytes the transcoder did not
//! produce (ffmpeg/ffprobe/whisper output, grant bodies, asset names) and the
//! playlists built from them. Driven by `crates/fuzz-harness`.

use media_core::launch::{Site, Tool};
use serde_json::Value;

use crate::args::{self, HwEncoder};
use crate::subs::{generate, ocr, sync};
use crate::vod_manifest as vod;
use crate::{encoders, keyframes, langid, plan, routes, session, subs_manifest, trickplay};

fn text(data: &[u8]) -> std::borrow::Cow<'_, str> {
    String::from_utf8_lossy(data)
}

/// Every encoder family with every codec a re-encode may be set to.
fn reencodes() -> Vec<(Vec<plan::VideoCodec>, HwEncoder)> {
    let mut out = Vec::new();
    for encoder in [
        HwEncoder::Cpu,
        HwEncoder::VideoToolbox,
        HwEncoder::Nvenc,
        HwEncoder::Vaapi,
        HwEncoder::Qsv,
    ] {
        out.push((Vec::new(), encoder));
        for codec in [plan::VideoCodec::Hevc, plan::VideoCodec::Av1] {
            out.push((vec![codec], encoder));
        }
    }
    out
}

/// Every argv the transcoder builds, with `v` as each value from outside: the
/// source path, the media kind, the codec name.
pub fn launch_sites(v: &str) -> Vec<Site> {
    let ffmpeg = |name, a: Vec<String>| Site::new(name, Some(Tool::Ffmpeg), &a);
    let ffprobe = |name, a: Vec<String>| Site::new(name, Some(Tool::Ffprobe), &a);
    let dir = format!("/scratch/{}_1", session::sanitize(v));
    let row = |codec: &str, hdr: Option<&str>| media_core::models::MediaFileRow {
        id: 1,
        path: v.into(),
        size_bytes: 1 << 30,
        mtime: String::new(),
        container: Some("mkv".into()),
        duration_secs: Some(3600),
        video_codec: Some(codec.into()),
        video_height: Some(2160),
        video_profile: Some(v.into()),
        video_codec_tag: Some(v.into()),
        hdr_format: hdr.map(String::from),
        audio_tracks_json:
            r#"[{"index":1,"codec":"eac3","channels":6},{"index":2,"codec":"aac","channels":2}]"#
                .into(),
        subtitle_tracks_json: "[]".into(),
        scanned_at: String::new(),
    };
    let mut out = Vec::new();
    for input in [v.to_string(), format!("/media/{v}.mkv")] {
        for codec in ["h264", "hevc", "av1", v] {
            for hdr in [None, Some("HDR10"), Some("Dolby Vision (P5)"), Some(v)] {
                for native in [false, true] {
                    let caps = media_core::capability::ClientCaps {
                        video_codecs: vec!["h264".into(), "hevc".into()],
                        max_height: Some(1080),
                        native_hls: native,
                        hls_fmp4_hevc: native,
                        hls_fmp4_av1: native,
                        alt_audio: !native,
                        ..Default::default()
                    };
                    let row = row(codec, hdr);
                    for (codecs, encoder) in reencodes() {
                        // Another codec needs a client that takes it, and is
                        // the same whatever the source's codec.
                        let takes_it = native && codec == "h264";
                        if !(codecs.is_empty() || takes_it) {
                            continue;
                        }
                        let policy = plan::ReencodePolicy { codecs };
                        let plan = plan::plan_transcode_forced_with(&row, &caps, &policy);
                        for (hw_decode, media_kind, resumed) in [
                            (false, v, false),
                            (true, "live", false),
                            (true, "movie", true),
                        ] {
                            out.push(ffmpeg(
                                "transcoder session",
                                args::ffmpeg_args_for(&args::ArgSpec {
                                    plan: &plan,
                                    input: &input,
                                    session_dir: &dir,
                                    start_secs: 7,
                                    encoder,
                                    hw_decode,
                                    source_codec: Some(codec),
                                    media_kind,
                                    start_number: 3,
                                    keyframe_secs: resumed.then_some(6.5),
                                    fill_missing_ts: resumed,
                                    source_odd_size: resumed,
                                    start_millis: if resumed { 250 } else { 0 },
                                    source_avg_kbps: Some(9000),
                                    client_max_kbps: Some(4000),
                                }),
                            ));
                        }
                    }
                }
            }
        }
        out.push(ffmpeg(
            "transcoder sidecar subtitle",
            args::sidecar_vtt_args(&input, 2, &format!("{dir}/subtitles.vtt.partial")),
        ));
        out.push(ffmpeg(
            "transcoder subtitle text",
            crate::subtext::args(&input, &[2, 3], std::path::Path::new(&dir)),
        ));
        out.push(ffmpeg(
            "transcoder thumbnails",
            trickplay::thumb_args(&input, &dir, 10, 320),
        ));
        for op in [
            plan::AudioOp::Copy,
            plan::AudioOp::EncodeAac { bitrate_kbps: 192 },
            plan::AudioOp::EncodeAacPadded {
                bitrate_kbps: 192,
                channels: 2,
                audio_end_secs: 30,
                pad_to_secs: 60,
            },
            plan::AudioOp::RoomCorrected {
                source_channels: 6,
                bitrate_kbps: 256,
                room: std::sync::Arc::new(media_core::fuzz_api::room()),
            },
        ] {
            out.push(ffmpeg(
                "transcoder audio rendition",
                trickplay::audio_rendition_args(&input, &dir, 1, &op),
            ));
            out.push(ffmpeg(
                "transcoder audio renditions",
                trickplay::audio_renditions_args(
                    &input,
                    &dir,
                    &[(1, op.clone()), (2, op)],
                    Some("7".into()),
                    10,
                ),
            ));
        }
        out.push(ffprobe(
            "transcoder keyframes",
            keyframes::packet_args(std::path::Path::new(&input))
                .iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect(),
        ));
        out.push(ffprobe(
            "transcoder start time probe",
            keyframes::start_time_args(std::path::Path::new(&input))
                .iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect(),
        ));
        out.push(ffprobe(
            "transcoder stream ends probe",
            routes::stream_ends_args(&input),
        ));
        out.push(ffprobe(
            "transcoder audio end probe",
            routes::audio_packet_args(&input, 1, 100.5, 200.0),
        ));
        out.push(ffprobe(
            "transcoder picture size probe",
            session::picture_size_args(&input),
        ));
        out.push(ffmpeg(
            "transcoder copy start probe",
            session::copy_start_args(&input, 7, 250),
        ));
        out.push(ffprobe(
            "transcoder hdr variant probe",
            crate::hdr_master::probe_args(&input),
        ));
        out.push(ffprobe(
            "transcoder dolby vision record probe",
            crate::dovi::probe_args(&input),
        ));
        out.push(ffprobe(
            "transcoder dolby vision probe",
            routes::dolby_args(&input),
        ));
        out.push(ffprobe(
            "transcoder audio start probe",
            routes::audio_start_args(&input),
        ));
        out.push(ffprobe(
            "transcoder language probe",
            langid::probe_args(&input),
        ));
        out.push(ffmpeg(
            "transcoder language window",
            langid::window_args(&input, 0, 1000, 30_000, "/tmp/langid-1-0.wav"),
        ));
    }
    // A container whose clock may jump gets extra outputs after the others.
    for input in [
        v.to_string(),
        format!("/media/{v}.mkv"),
        format!("/media/{v}.ts"),
    ] {
        let file = |name: &str| std::path::PathBuf::from(format!("{dir}/{name}"));
        out.push(ffmpeg(
            "transcoder subtitle tracks",
            args::subtitle_tracks_vtt_args(
                &input,
                &[(2, format!("{dir}/a.vtt")), (3, format!("{dir}/b.vtt"))],
            ),
        ));
        out.push(ffmpeg(
            "transcoder image subtitles",
            ocr::extract_args(
                &input,
                &[
                    (2, ocr::ImageCodec::Pgs, file("s2.sup")),
                    (3, ocr::ImageCodec::VobSub, file("s3.mkv")),
                    (4, ocr::ImageCodec::Dvb, file("s4.mkv")),
                ],
            ),
        ));
        out.push(ffmpeg(
            "transcoder speech activity",
            sync::decode_args(&input, Some(1)),
        ));
        out.push(ffprobe(
            "transcoder speech probe",
            generate::probe_args(&input),
        ));
        out.push(ffmpeg(
            "transcoder speech window",
            generate::decode_args(&input, 1, 0, 30_000),
        ));
    }
    // The boot probe of each re-encode codec: a session's encoder options.
    for (codecs, encoder) in reencodes() {
        for codec in codecs {
            out.push(ffmpeg(
                "transcoder session",
                encoders::reencode_smoke_args(encoder, codec),
            ));
        }
    }
    out.push(ffmpeg(
        "transcoder thumbnail jpeg",
        trickplay::thumb_jpeg_args(
            &format!("{dir}/thumb_00001.ts"),
            &format!("{dir}/thumb_00001.jpg.1.partial"),
        ),
    ));
    out
}

/// Every tag line of `m` carries exactly one attribute list on one line, and
/// every media line is a bare file name this service writes.
fn check_playlist(m: &str) {
    assert!(m.starts_with("#EXTM3U\n") && m.ends_with('\n'));
    for line in m.lines() {
        if line.starts_with('#') {
            assert_eq!(
                line.matches('"').count() % 2,
                0,
                "unbalanced quotes: {line}"
            );
        } else {
            assert!(
                !line.is_empty()
                    && line
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b)),
                "unexpected media line {line:?}"
            );
        }
    }
}

/// `ffprobe -show_entries packet=pts_time,flags -of csv=p=0`, then the VOD
/// playlist built from those keyframes at several resume points. The first
/// line is the duration.
pub fn keyframe_csv(data: &[u8]) {
    let s = text(data);
    let (dur, csv) = s.split_once('\n').unwrap_or(("60", &s));
    let mut kf = keyframes::parse_keyframes(csv);
    assert!(kf.iter().all(|k| k.is_finite()));
    kf.sort_by(f64::total_cmp);
    kf.dedup();
    let total: f64 = dur.trim().parse().unwrap_or(60.0);
    for start in [0, 7, 3600, u64::MAX] {
        for fmp4 in [false, true] {
            for m in [
                vod::synthesize_copy(&kf, total, start, fmp4),
                vod::synthesize(total, start, fmp4),
            ]
            .into_iter()
            .flatten()
            {
                check_playlist(&m);
                check_playlist(&vod::mark_discontinuities(m, &[0, 1, start]));
            }
        }
        let _ = vod::copy_segment_root(&kf, total, start, start);
    }
    for m in [
        trickplay::iframe_playlist(total),
        subs_manifest::subs_playlist(total),
    ]
    .into_iter()
    .flatten()
    {
        check_playlist(&m);
    }
}

/// ffprobe JSON (stream starts, the language probe) and `ffmpeg -encoders`,
/// whisper-cli and stderr text.
pub fn tool_output(data: &[u8]) {
    let s = text(data);
    let _ = routes::parse_stream_start_secs(data);
    if let Ok(v) = serde_json::from_slice::<Value>(data)
        && let Ok(p) = langid::parse_probe(&v)
        && let Some(w) = langid::window_plan(p.duration_ms)
    {
        assert_eq!(w.len(), langid::WINDOWS);
        assert!(w.iter().all(|(s, l)| s.saturating_add(*l) <= p.duration_ms));
    }
    let _ = encoders::AvailableEncoders::parse(&s);
    if let Some((lang, _)) = langid::parse_detection(&s) {
        assert!(lang.bytes().all(|b| b.is_ascii_lowercase()));
    }
    assert!(langid::first_line(data).chars().count() <= 200);
}

/// A grant body: probed tracks and client caps through the planner and the
/// master playlists that quote their language tags and titles.
pub fn grant_body(data: &[u8]) {
    let Ok(req) = serde_json::from_slice::<routes::GrantRequest>(data) else {
        return;
    };
    let caps = req.caps.clone();
    let row = req.file.into_row();
    let _ = media_core::capability::decide(&row, &caps);
    for mut p in [
        plan::plan_transcode(&row, &caps),
        plan::plan_transcode_forced(&row, &caps),
    ] {
        let _ = plan::needs_audio_start_probe(&p, &row);
        let starts = row.audio_tracks().iter().map(|t| (t.index, 5.4)).collect();
        let _ = plan::reencode_late_packet_configured_audio(&mut p, &row, &starts);
    }
    let subs = plan::plan_sidecar_subtitle(&row);
    let audio = row
        .audio_tracks()
        .iter()
        .enumerate()
        .map(|(i, t)| session::rendition_from(Some(t), i, i == 0, (i > 0).then_some(i)))
        .collect::<Vec<_>>();
    check_playlist(&trickplay::master(
        1,
        Some((1, 1)),
        true,
        subs.as_ref()
            .map(subs_manifest::sidecar_rendition)
            .as_slice(),
        &audio,
    ));
    check_playlist(&trickplay::audio_master(1, &audio));
}

/// A session asset name from the URL.
pub fn asset_name(data: &[u8]) {
    let s = text(data);
    if session::is_safe_segment_name(&s) {
        let p = std::path::Path::new("/s").join(s.as_ref());
        assert_eq!(p.parent(), Some(std::path::Path::new("/s")));
        assert_eq!(p.components().count(), 3);
    }
    let _ = session::segment_index(&s);
    let clean = session::sanitize(&s);
    assert!(!clean.contains(['/', '%', '\\', ':', '|', '\'']));
}
