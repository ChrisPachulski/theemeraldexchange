//! Fuzz entry points: one function per parser of bytes the transcoder did not
//! produce (ffmpeg/ffprobe/whisper output, grant bodies, asset names) and the
//! playlists built from them. Driven by `crates/fuzz-harness`.

use serde_json::Value;

use crate::{encoders, keyframes, langid, plan, routes, session, subs_manifest, trickplay};
use crate::vod_manifest as vod;

fn text(data: &[u8]) -> std::borrow::Cow<'_, str> {
    String::from_utf8_lossy(data)
}

/// Every tag line of `m` carries exactly one attribute list on one line, and
/// every media line is a bare file name this service writes.
fn check_playlist(m: &str) {
    assert!(m.starts_with("#EXTM3U\n") && m.ends_with('\n'));
    for line in m.lines() {
        if line.starts_with('#') {
            assert_eq!(line.matches('"').count() % 2, 0, "unbalanced quotes: {line}");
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
        let _ = vod::copy_segment_start(&kf, total, start);
    }
    for m in [trickplay::iframe_playlist(total), subs_manifest::subs_playlist(total)]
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
    check_playlist(&trickplay::master(1, Some((1, 1)), true, subs.as_ref(), &audio));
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
