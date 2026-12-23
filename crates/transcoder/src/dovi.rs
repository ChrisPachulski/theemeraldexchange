//! Dolby Vision profile 8 copied through to the player.
//!
//! Profile 8 is an ordinary HDR10 (or HLG) picture plus per-frame Dolby Vision
//! metadata, so any HDR client can play the stream as it is, and a Dolby Vision
//! TV shows it as Dolby Vision when the init segment says so. ffmpeg 5.1's HLS
//! muxer does not write that record (`dvvC`), so it is added when `init.mp4` is
//! served.
//!
//! Profile 5 has no such base picture. Copied without its record it plays with
//! wrong colours, and with one AVPlayer refuses it (CoreMediaErrorDomain -4;
//! both measured 2026-12-22), so it stays on the libplacebo re-encode, as does
//! profile 7, whose second layer cannot ride HLS.

use std::time::Duration;

use media_core::launch::{self, Tool};
use serde::Serialize;

/// What the `dvvC` record of a profile 8 stream says about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct DoviP8 {
    pub level: u8,
    /// What the base picture is: 1 = HDR10, 4 = HLG.
    pub base: u8,
}

/// ffprobe's arguments for `path`'s video stream side data.
pub(crate) fn probe_args(path: &str) -> Vec<String> {
    let mut a: Vec<String> = [
        "-v",
        "error",
        "-select_streams",
        "v:0",
        "-show_entries",
        "stream_side_data",
        "-print_format",
        "json",
    ]
    .map(String::from)
    .into();
    a.extend(media_core::local_input::LOCAL_INPUT.map(String::from));
    a.extend(["-i".into(), launch::file_arg(path)]);
    a
}

/// Read `path`'s Dolby Vision record. `None` for anything but a single-layer
/// profile 8 stream with an HDR base, and for any failure: the caller then
/// re-encodes, as it did before.
pub(crate) async fn probe_p8(ffmpeg_bin: &str, path: &str) -> Option<DoviP8> {
    let bin = crate::routes::ffprobe_bin(ffmpeg_bin);
    let mut cmd = launch::command(Tool::Ffprobe, bin, &probe_args(path)).ok()?;
    cmd.stderr(std::process::Stdio::null());
    let out = crate::keyframes::output_within(&mut cmd, Duration::from_secs(10)).await?;
    parse_p8(&serde_json::from_slice(&out.stdout).ok()?)
}

fn parse_p8(probe: &serde_json::Value) -> Option<DoviP8> {
    let record = probe["streams"][0]["side_data_list"]
        .as_array()?
        .iter()
        .find(|d| d["dv_profile"].is_number())?;
    let field = |k: &str| record[k].as_u64();
    let base = field("dv_bl_signal_compatibility_id")?;
    let ok = field("dv_profile") == Some(8)
        && field("rpu_present_flag") == Some(1)
        && field("el_present_flag") == Some(0)
        && field("bl_present_flag") == Some(1)
        && matches!(base, 1 | 4);
    let level = field("dv_level").filter(|l| (1..=13).contains(l))?;
    ok.then_some(DoviP8 {
        level: level as u8,
        base: base as u8,
    })
}

/// `init` with a `dvvC` record in its video sample entry. `None` when it
/// already has one or is not the shape expected; the caller serves it as it is,
/// which plays as HDR10.
pub(crate) fn tag_init(init: &[u8], dv: DoviP8) -> Option<Vec<u8>> {
    // Header sizes before the children: `stsd` adds version and entry count, a
    // video sample entry its fixed fields.
    const PATH: [(&[u8; 4], usize); 7] = [
        (b"moov", 8),
        (b"trak", 8),
        (b"mdia", 8),
        (b"minf", 8),
        (b"stbl", 8),
        (b"stsd", 16),
        (b"hvc1", 86),
    ];
    let mut parents = Vec::new();
    let entry = find(init, 0..init.len(), &PATH, &mut parents)?;
    if boxes(init, entry.start + 86..entry.end).any(|(_, t)| t == *b"dvvC" || t == *b"dvcC") {
        return None;
    }

    // Record version 1.0; profile (7 bits), level (6), RPU, no enhancement
    // layer, base layer; base compatibility (4 bits); the rest reserved.
    let bits = (8u16 << 9) | (u16::from(dv.level) << 3) | 0b101;
    let mut record = [0u8; 32];
    record[..4].copy_from_slice(&32u32.to_be_bytes());
    record[4..8].copy_from_slice(b"dvvC");
    record[8] = 1;
    record[10..12].copy_from_slice(&bits.to_be_bytes());
    record[12] = dv.base << 4;

    let mut out = Vec::with_capacity(init.len() + record.len());
    out.extend_from_slice(&init[..entry.end]);
    out.extend_from_slice(&record);
    out.extend_from_slice(&init[entry.end..]);
    for at in parents {
        let size = u32::from_be_bytes(out[at..at + 4].try_into().ok()?) + record.len() as u32;
        out[at..at + 4].copy_from_slice(&size.to_be_bytes());
    }
    Some(out)
}

/// The boxes in `range`: each one's extent and type. Stops at the first that
/// does not fit (a 64-bit or to-end size never appears inside a `moov`).
fn boxes(
    data: &[u8],
    range: std::ops::Range<usize>,
) -> impl Iterator<Item = (std::ops::Range<usize>, [u8; 4])> {
    let mut at = range.start;
    std::iter::from_fn(move || {
        let head = data.get(at..at + 8).filter(|_| at + 8 <= range.end)?;
        let size = u32::from_be_bytes(head[..4].try_into().ok()?) as usize;
        let end = at
            .checked_add(size)
            .filter(|e| size >= 8 && *e <= range.end)?;
        let found = (at..end, head[4..].try_into().ok()?);
        at = end;
        Some(found)
    })
}

/// The first box at the end of `path`, leaving where it and each of its
/// parents start in `parents`.
fn find(
    data: &[u8],
    range: std::ops::Range<usize>,
    path: &[(&[u8; 4], usize)],
    parents: &mut Vec<usize>,
) -> Option<std::ops::Range<usize>> {
    let ((name, header), rest) = path.split_first()?;
    for (extent, kind) in boxes(data, range) {
        if kind != **name || extent.len() < *header {
            continue;
        }
        parents.push(extent.start);
        if rest.is_empty() {
            return Some(extent);
        }
        if let Some(hit) = find(data, extent.start + header..extent.end, rest, parents) {
            return Some(hit);
        }
        parents.pop();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const HDR10: DoviP8 = DoviP8 { level: 6, base: 1 };

    fn boxed(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut b = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        b.extend_from_slice(kind);
        b.extend_from_slice(body);
        b
    }

    /// An init segment with an audio track first, as a remux can have.
    fn init(entry: &[u8; 4], extra: &[u8]) -> Vec<u8> {
        let track = |entry: &[u8; 4], fixed: usize, children: &[u8]| {
            let sample = boxed(entry, &[&vec![0u8; fixed][..], children].concat());
            let stsd = boxed(b"stsd", &[&[0, 0, 0, 0, 0, 0, 0, 1][..], &sample].concat());
            let stbl = boxed(b"stbl", &[stsd, boxed(b"stts", &[0; 8])].concat());
            boxed(b"trak", &boxed(b"mdia", &boxed(b"minf", &stbl)))
        };
        let video = [boxed(b"hvcC", &[7; 20]), extra.to_vec()].concat();
        let moov = [
            boxed(b"mvhd", &[0; 100]),
            track(b"ec-3", 28, &[]),
            track(entry, 78, &video),
        ]
        .concat();
        [boxed(b"ftyp", b"iso5"), boxed(b"moov", &moov)].concat()
    }

    #[test]
    fn the_record_lands_in_the_video_entry_and_every_size_still_adds_up() {
        let plain = init(b"hvc1", &[]);
        let tagged = tag_init(&plain, HDR10).unwrap();
        assert_eq!(tagged.len(), plain.len() + 32);
        // Top level still walks to the end, so moov's own size was raised.
        let end = boxes(&tagged, 0..tagged.len()).last().unwrap().0.end;
        assert_eq!(end, tagged.len());
        // The bytes ffmpeg's own muxer writes for profile 8, level 6, HDR10.
        let at = tagged.windows(4).position(|w| w == b"dvvC").unwrap();
        assert_eq!(tagged[at + 4..at + 9], [1, 0, 0x10, 0x35, 0x10]);
        // Tagging again finds the record, so the walk reached the same entry.
        assert_eq!(tag_init(&tagged, HDR10), None);
    }

    #[test]
    fn an_unexpected_init_is_left_alone() {
        assert_eq!(tag_init(b"init", HDR10), None);
        assert_eq!(tag_init(&init(b"avc1", &[]), HDR10), None);
        assert_eq!(
            tag_init(&init(b"hvc1", &boxed(b"dvcC", &[0; 24])), HDR10),
            None
        );
        let whole = init(b"hvc1", &[]);
        assert_eq!(tag_init(&whole[..whole.len() - 40], HDR10), None);
    }

    #[test]
    fn only_a_single_layer_profile_8_with_an_hdr_base_is_copied() {
        let probe = |profile: u8, el: u8, base: u8| {
            json!({ "streams": [{ "side_data_list": [
                { "side_data_type": "Content light level metadata" },
                { "dv_profile": profile, "dv_level": 6, "rpu_present_flag": 1,
                  "el_present_flag": el, "bl_present_flag": 1,
                  "dv_bl_signal_compatibility_id": base },
            ] }] })
        };
        assert_eq!(parse_p8(&probe(8, 0, 1)), Some(HDR10));
        assert_eq!(
            parse_p8(&probe(8, 0, 4)),
            Some(DoviP8 { level: 6, base: 4 })
        );
        assert_eq!(parse_p8(&probe(8, 0, 2)), None, "an SDR base");
        assert_eq!(parse_p8(&probe(5, 0, 0)), None);
        assert_eq!(parse_p8(&probe(7, 1, 6)), None);
        assert_eq!(parse_p8(&json!({ "streams": [{}] })), None);
    }
}
