//! RFC 6381 `CODECS` strings for the master playlists of an opt-in HEVC/AV1
//! re-encode session (see [`crate::plan::VideoOp::Encode`]).
//!
//! H.264 sessions (and every copy-remux but an HDR one, which
//! [`crate::hdr_master`] declares) keep their masters exactly as they
//! were, with no `CODECS` attribute: those are the byte-for-byte playlists the
//! shipped players are proven on. A master whose variant is HEVC or AV1 says
//! so, because a player choosing a decoder from the master (AVPlayer always,
//! hls.js for its `MediaSource.isTypeSupported` level filter) must not have
//! to guess that an fMP4 variant is not H.264.
//!
//! The probe row carries no frame rate or width, so the LEVEL is the lowest
//! one that covers the output height at 16:9 and up to 60 fps. Declaring a
//! level slightly above the encoded one is harmless (every hardware decoder
//! for these codecs covers 5.1); declaring one below it can make a strict
//! player refuse the variant.

use media_core::models::AudioTrack;

use crate::plan::{AudioOp, TranscodePlan, VideoCodec, VideoOp};

/// `hvc1.1.6.L<level>.90`: HEVC Main profile (`1`), Main+Main10 compatibility
/// (`6`), main tier at `level_idc` (`L120` = level 4.0), and the constraint
/// byte every encoder here writes for progressive frame-only video (`90`;
/// read back from a real libx265 init segment).
pub(crate) fn hevc_main(output_height: Option<i64>) -> String {
    let level_idc = match output_height.unwrap_or(1080) {
        h if h <= 480 => 93,   // 3.1
        h if h <= 720 => 120,  // 4.0
        h if h <= 1080 => 123, // 4.1
        _ => 153,              // 5.1
    };
    format!("hvc1.1.6.L{level_idc}.90")
}

/// `av01.0.<level>M.08`: AV1 Main profile (`0`), main tier (`M`), 8-bit, at
/// `seq_level_idx` (`09` = level 4.1).
pub(crate) fn av1_main(output_height: Option<i64>) -> String {
    let level_idx = match output_height.unwrap_or(1080) {
        h if h <= 480 => 5,  // 3.1
        h if h <= 720 => 8,  // 4.0
        h if h <= 1080 => 9, // 4.1
        _ => 13,             // 5.1
    };
    format!("av01.0.{level_idx:02}M.08")
}

/// The `CODECS` entry for one delivered audio track, or `None` when the
/// source codec of a COPIED track is not one we can name.
fn audio_entry(op: &AudioOp, track: Option<&AudioTrack>) -> Option<&'static str> {
    match op {
        AudioOp::EncodeAac { .. }
        | AudioOp::EncodeAacPadded { .. }
        | AudioOp::RoomCorrected { .. } => Some("mp4a.40.2"),
        AudioOp::Copy => match track?
            .codec
            .as_deref()
            .map(|c| c.trim().to_ascii_lowercase())
            .as_deref()
        {
            Some("aac") => Some("mp4a.40.2"),
            Some("ac3") => Some("ac-3"),
            Some("eac3") => Some("ec-3"),
            _ => None,
        },
    }
}

/// The variant's `CODECS` value for an HEVC/AV1 RE-ENCODE plan: the video
/// codec, then each distinct audio codec the variant or its audio group
/// delivers. `None` for every other plan (H.264, copies, direct play), and
/// when any copied audio track's codec is unknown: an incomplete `CODECS`
/// list is worse than none (a player may treat an unlisted codec as absent).
pub(crate) fn variant_codecs(plan: &TranscodePlan, tracks: &[AudioTrack]) -> Option<String> {
    let TranscodePlan::Transcode {
        video: video @ VideoOp::Encode { .. },
        ..
    } = plan
    else {
        return None;
    };
    let re = video.reencode()?;
    let mut out = vec![match re.codec {
        VideoCodec::Hevc => hevc_main(re.output_height()),
        VideoCodec::Av1 => av1_main(re.output_height()),
        VideoCodec::H264 => return None,
    }];
    out.extend(audio_codecs(plan, tracks)?.into_iter().map(String::from));
    Some(out.join(","))
}

/// Each distinct audio codec the variant or its audio group delivers, in the
/// plan's order. `None` for direct play and when any copied track's codec is
/// unknown.
pub(crate) fn audio_codecs(
    plan: &TranscodePlan,
    tracks: &[AudioTrack],
) -> Option<Vec<&'static str>> {
    let TranscodePlan::Transcode {
        audio,
        audio_index,
        extra_audio,
        alt_audio,
        ..
    } = plan
    else {
        return None;
    };
    let mut out = Vec::new();
    // A file with no audio maps nothing (`-map 0:a:N?`): video-only variant.
    if !tracks.is_empty() {
        let slots = std::iter::once((*audio_index, audio))
            .chain(extra_audio.iter().map(|(i, op)| (*i, op)))
            .chain(alt_audio.iter().map(|(i, op)| (*i, op)));
        for (i, op) in slots {
            let entry = audio_entry(op, tracks.get(i))?;
            if !out.contains(&entry) {
                out.push(entry);
            }
        }
    }
    Some(out)
}

/// Add `CODECS="<codecs>"` to the master's `#EXT-X-STREAM-INF` line. `None`
/// returns the master untouched, so an H.264 session's master stays
/// byte-identical.
pub(crate) fn with_codecs(master: String, codecs: Option<&str>) -> String {
    match codecs {
        Some(codecs) => with_variant_attrs(master, &format!(",CODECS=\"{codecs}\"")),
        None => master,
    }
}

/// Append `attrs` (each with its leading comma) to the master's
/// `#EXT-X-STREAM-INF` line.
pub(crate) fn with_variant_attrs(master: String, attrs: &str) -> String {
    let mut out = String::with_capacity(master.len() + attrs.len());
    for line in master.split_inclusive('\n') {
        match line.strip_suffix('\n') {
            Some(body) if body.starts_with("#EXT-X-STREAM-INF:") => {
                out.push_str(body);
                out.push_str(attrs);
                out.push('\n');
            }
            _ => out.push_str(line),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::{SegmentFormat, SubtitleOp};

    fn track(codec: &str) -> AudioTrack {
        AudioTrack {
            index: 1,
            codec: Some(codec.into()),
            language: None,
            channels: Some(2),
            title: None,
        }
    }

    fn plan(video: VideoOp, audio: AudioOp) -> TranscodePlan {
        TranscodePlan::Transcode {
            video,
            audio,
            subtitle: SubtitleOp::None,
            segment_format: SegmentFormat::Fmp4,
            audio_index: 0,
            extra_audio: Vec::new(),
            alt_audio: Vec::new(),
            reason: "t".into(),
        }
    }

    fn encode(codec: VideoCodec, scale: Option<i64>, source: Option<i64>) -> VideoOp {
        VideoOp::Encode {
            codec,
            scale_to_height: scale,
            tone_map: false,
            burn_subtitle_index: None,
            source_height: source,
        }
    }

    #[test]
    fn hevc_level_tracks_the_output_height() {
        assert_eq!(hevc_main(Some(480)), "hvc1.1.6.L93.90");
        assert_eq!(hevc_main(Some(720)), "hvc1.1.6.L120.90");
        assert_eq!(hevc_main(Some(1080)), "hvc1.1.6.L123.90");
        assert_eq!(hevc_main(Some(2160)), "hvc1.1.6.L153.90");
        // Unknown height: the 1080p default the rate ladder also assumes.
        assert_eq!(hevc_main(None), "hvc1.1.6.L123.90");
    }

    #[test]
    fn av1_level_tracks_the_output_height() {
        assert_eq!(av1_main(Some(480)), "av01.0.05M.08");
        assert_eq!(av1_main(Some(720)), "av01.0.08M.08");
        assert_eq!(av1_main(Some(1080)), "av01.0.09M.08");
        assert_eq!(av1_main(Some(2160)), "av01.0.13M.08");
    }

    #[test]
    fn hevc_reencode_lists_video_then_audio() {
        // Scaled 4K -> 1080p: the level keys on the OUTPUT height.
        let p = plan(
            encode(VideoCodec::Hevc, Some(1080), Some(2160)),
            AudioOp::EncodeAac { bitrate_kbps: 192 },
        );
        assert_eq!(
            variant_codecs(&p, &[track("dts")]).as_deref(),
            Some("hvc1.1.6.L123.90,mp4a.40.2")
        );
        let p = plan(encode(VideoCodec::Av1, None, Some(720)), AudioOp::Copy);
        assert_eq!(
            variant_codecs(&p, &[track("eac3")]).as_deref(),
            Some("av01.0.08M.08,ec-3")
        );
    }

    #[test]
    fn every_delivered_audio_codec_is_listed_once() {
        let mut p = plan(encode(VideoCodec::Hevc, None, Some(1080)), AudioOp::Copy);
        if let TranscodePlan::Transcode {
            extra_audio,
            alt_audio,
            ..
        } = &mut p
        {
            extra_audio.push((1, AudioOp::EncodeAac { bitrate_kbps: 192 }));
            alt_audio.push((2, AudioOp::Copy));
        }
        let tracks = [track("ac3"), track("dts"), track("aac")];
        assert_eq!(
            variant_codecs(&p, &tracks).as_deref(),
            Some("hvc1.1.6.L123.90,ac-3,mp4a.40.2")
        );
    }

    #[test]
    fn a_file_without_audio_is_video_only() {
        let p = plan(encode(VideoCodec::Hevc, None, Some(1080)), AudioOp::Copy);
        assert_eq!(variant_codecs(&p, &[]).as_deref(), Some("hvc1.1.6.L123.90"));
    }

    #[test]
    fn unknown_copied_audio_codec_omits_codecs_entirely() {
        let p = plan(encode(VideoCodec::Hevc, None, Some(1080)), AudioOp::Copy);
        assert_eq!(variant_codecs(&p, &[track("opus")]), None);
    }

    #[test]
    fn h264_and_copy_plans_have_no_codecs() {
        let h264 = plan(
            VideoOp::EncodeH264 {
                scale_to_height: None,
                tone_map: false,
                burn_subtitle_index: None,
                source_height: Some(1080),
            },
            AudioOp::Copy,
        );
        assert_eq!(variant_codecs(&h264, &[track("aac")]), None);
        assert_eq!(
            variant_codecs(&plan(VideoOp::Copy, AudioOp::Copy), &[track("aac")]),
            None
        );
        let direct = TranscodePlan::DirectPlay { reason: "t".into() };
        assert_eq!(variant_codecs(&direct, &[]), None);
    }

    #[test]
    fn with_codecs_tags_only_the_variant_line() {
        let master = "#EXTM3U\n#EXT-X-VERSION:4\n\
            #EXT-X-I-FRAME-STREAM-INF:BANDWIDTH=120000,URI=\"iframe.m3u8\"\n\
            #EXT-X-STREAM-INF:BANDWIDTH=6000000,AUDIO=\"aud\"\nmedia.m3u8\n";
        let tagged = with_codecs(master.to_string(), Some("hvc1.1.6.L123.90,mp4a.40.2"));
        assert_eq!(
            tagged,
            "#EXTM3U\n#EXT-X-VERSION:4\n\
             #EXT-X-I-FRAME-STREAM-INF:BANDWIDTH=120000,URI=\"iframe.m3u8\"\n\
             #EXT-X-STREAM-INF:BANDWIDTH=6000000,AUDIO=\"aud\",CODECS=\"hvc1.1.6.L123.90,mp4a.40.2\"\nmedia.m3u8\n"
        );
        // No codecs: untouched, byte for byte.
        assert_eq!(with_codecs(master.to_string(), None), master);
    }
}
