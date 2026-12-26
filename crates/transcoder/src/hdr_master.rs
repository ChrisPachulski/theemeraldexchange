//! What a native master must say about an HDR video COPY.
//!
//! AVPlayer takes a variant with no `VIDEO-RANGE` for SDR and fails the item
//! (CoreMediaErrorDomain -12927) once the init segment says PQ. A variant
//! with `VIDEO-RANGE` and no `FRAME-RATE` it drops before fetching anything
//! (NSURLErrorDomain -1002), and one whose range is not the stream's (HLG
//! declared over PQ video) fails like the first. With the true range, the
//! frame rate and the codecs declared it plays and lists the subtitle group.
//! All measured 2026-12-26 on a real AVPlayer against a UHD HDR10 copy.
//!
//! The probe row has no frame rate, tier or level, so the stream's own header
//! is read once per session, when a native client first asks for the master.
//! Anything that header does not settle leaves the session without a master,
//! as it was before: the plain media playlist makes no claim to contradict.
//! `TRANSCODER_HDR_MASTER=0` turns the master off for every HDR copy.

use std::time::Duration;

use media_core::launch::{self, Tool};

/// The facts an HDR copy's variant declares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HdrVariant {
    /// `PQ` or `HLG`, from the stream's transfer characteristics.
    pub video_range: &'static str,
    /// Frames per second, to three decimals.
    pub frame_rate: String,
    /// RFC 6381 string of the copied video, from its own `hvcC` record.
    pub video_codec: String,
}

impl HdrVariant {
    /// `master` with its variant declared as this video plus `audio_codecs`.
    pub(crate) fn declare(&self, master: String, audio_codecs: &[&str]) -> String {
        let codecs = std::iter::once(self.video_codec.as_str())
            .chain(audio_codecs.iter().copied())
            .collect::<Vec<_>>()
            .join(",");
        crate::codec_string::with_variant_attrs(
            master,
            &format!(
                ",CODECS=\"{codecs}\",FRAME-RATE={},VIDEO-RANGE={}",
                self.frame_rate, self.video_range
            ),
        )
    }
}

/// Whether an HDR copy may get a master at all. Reads `TRANSCODER_HDR_MASTER`;
/// on unless it is set to a falsy value.
pub(crate) fn enabled() -> bool {
    enabled_from(std::env::var("TRANSCODER_HDR_MASTER").ok().as_deref())
}

fn enabled_from(value: Option<&str>) -> bool {
    !matches!(
        value
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "0" | "false" | "no" | "off"
    )
}

/// ffprobe's arguments for the header facts of `path`'s video stream.
/// `-show_data` is what prints `extradata`, the codec configuration record.
pub(crate) fn probe_args(path: &str) -> Vec<String> {
    let mut a: Vec<String> = [
        "-v",
        "error",
        "-select_streams",
        "v:0",
        "-show_data",
        "-show_entries",
        "stream=codec_name,color_transfer,avg_frame_rate,r_frame_rate,extradata",
        "-print_format",
        "json",
    ]
    .map(String::from)
    .into();
    a.extend(media_core::local_input::LOCAL_INPUT.map(String::from));
    a.extend(["-i".into(), launch::file_arg(path)]);
    a
}

/// Read what `path`'s video stream is. Header-only ffprobe, bounded by a
/// timeout; `None` for any failure and for any fact it does not state.
pub(crate) async fn probe(ffmpeg_bin: &str, path: &str) -> Option<HdrVariant> {
    let bin = crate::routes::ffprobe_bin(ffmpeg_bin);
    let mut cmd = launch::command(Tool::Ffprobe, bin, &probe_args(path)).ok()?;
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::null());
    let out = crate::keyframes::output_within(&mut cmd, Duration::from_secs(5)).await?;
    out.status.success().then(|| parse(&out.stdout)).flatten()
}

fn parse(stdout: &[u8]) -> Option<HdrVariant> {
    let probe: serde_json::Value = serde_json::from_slice(stdout).ok()?;
    let stream = &probe["streams"][0];
    if stream["codec_name"].as_str()? != "hevc" {
        return None;
    }
    let video_range = match stream["color_transfer"].as_str()? {
        "smpte2084" => "PQ",
        "arib-std-b67" => "HLG",
        _ => return None,
    };
    // The average is the stream's own rate; a container that states none
    // (`0/0`) leaves the rate its timestamps are spaced at.
    let frame_rate = ["avg_frame_rate", "r_frame_rate"]
        .iter()
        .find_map(|k| frame_rate(stream[*k].as_str()?))?;
    let video_codec = hevc_codec(&dump_head(stream["extradata"].as_str()?)?)?;
    Some(HdrVariant {
        video_range,
        frame_rate,
        video_codec,
    })
}

/// ffprobe's `num/den` as frames per second to three decimals. `None` for
/// `0/0` and for a rate no video has.
fn frame_rate(ratio: &str) -> Option<String> {
    let (num, den) = ratio.split_once('/')?;
    let (num, den) = (num.parse::<u32>().ok()?, den.parse::<u32>().ok()?);
    let fps = f64::from(num) / f64::from(den);
    (den > 0 && (1.0..=120.0).contains(&fps)).then(|| format!("{fps:.3}"))
}

/// The first bytes (up to 16) of ffprobe's `-show_data` dump, whose lines are
/// an offset, 40 columns of hex in groups of two bytes, then the same bytes
/// as text.
fn dump_head(dump: &str) -> Option<Vec<u8>> {
    let line = dump.lines().find_map(|l| l.strip_prefix("00000000: "))?;
    let hex: Vec<u8> = line.bytes().take(40).filter(|b| *b != b' ').collect();
    hex.chunks_exact(2)
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok())
        .collect()
}

/// The `CODECS` entry for HEVC video whose configuration record (`hvcC`)
/// starts with `record` (ISO/IEC 14496-15 annex E): profile space and
/// profile, the compatibility flags bit-reversed, tier and level, then the
/// constraint bytes up to the last one that is not zero. `None` for anything
/// but a version 1 record: MPEG-TS and raw streams carry bare parameter sets
/// (a leading `00 00 01`) instead, which are not read here.
fn hevc_codec(record: &[u8]) -> Option<String> {
    let [1, profile, c0, c1, c2, c3, rest @ ..] = record else {
        return None;
    };
    let (constraints, level) = (rest.get(..6)?, rest.get(6)?);
    let space = ["", "A", "B", "C"][usize::from(profile >> 6)];
    let tier = if profile & 0x20 == 0 { 'L' } else { 'H' };
    let compatibility = u32::from_be_bytes([*c0, *c1, *c2, *c3]).reverse_bits();
    let mut codec = format!(
        "hvc1.{space}{}.{compatibility:X}.{tier}{level}",
        profile & 0x1f
    );
    let used = constraints
        .iter()
        .rposition(|b| *b != 0)
        .map_or(0, |i| i + 1);
    for byte in &constraints[..used] {
        codec.push_str(&format!(".{byte:X}"));
    }
    Some(codec)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// ffprobe's answer for The Lego Movie (UHD HDR10, Main 10, high tier,
    /// level 5.1), cut to the first two lines of its `extradata` dump.
    const LEGO: &str = r#"{"programs": [], "streams": [{
        "codec_name": "hevc",
        "color_transfer": "smpte2084",
        "r_frame_rate": "24000/1001",
        "avg_frame_rate": "24000/1001",
        "extradata": "\n00000000: 0122 2000 0000 9000 0000 0000 99f0 00fc  .\" .............\n00000010: fdfa fa00 000f 04a0 0001 0018 4001 0c01  ............@...\n"
    }]}"#;

    fn lego() -> HdrVariant {
        HdrVariant {
            video_range: "PQ",
            frame_rate: "23.976".into(),
            video_codec: "hvc1.2.4.H153.90".into(),
        }
    }

    #[test]
    fn reads_range_frame_rate_and_codec_from_the_stream_header() {
        assert_eq!(parse(LEGO.as_bytes()), Some(lego()));
        let hlg = LEGO.replace("smpte2084", "arib-std-b67");
        assert_eq!(parse(hlg.as_bytes()).map(|v| v.video_range), Some("HLG"));
    }

    #[test]
    fn any_missing_fact_is_no_answer() {
        // No average stated: the rate the timestamps are spaced at answers.
        let no_avg = LEGO.replace(
            r#""avg_frame_rate": "24000/1001""#,
            r#""avg_frame_rate": "0/0""#,
        );
        assert_eq!(parse(no_avg.as_bytes()), Some(lego()));
        for (from, to) in [
            // An SDR or untagged transfer is not a range to declare.
            ("smpte2084", "bt709"),
            ("smpte2084", "unknown"),
            (r#""codec_name": "hevc""#, r#""codec_name": "av1""#),
            (
                r#""r_frame_rate": "24000/1001""#,
                r#""r_frame_rate": "0/0""#,
            ),
            (
                r#""r_frame_rate": "24000/1001""#,
                r#""r_frame_rate": "90000/1""#,
            ),
            // Bare parameter sets (MPEG-TS), not a configuration record.
            ("00000000: 0122 2000", "00000000: 0000 0001"),
            ("00000000: ", "00000000: zz"),
            (r#""extradata""#, r#""extradata_size""#),
        ] {
            let text = no_avg.replace(from, to);
            assert_ne!(text, no_avg, "{from}");
            assert_eq!(parse(text.as_bytes()), None, "{from} -> {to}");
        }
        assert_eq!(parse(b""), None);
        assert_eq!(parse(br#"{"streams": []}"#), None);
    }

    #[test]
    fn hevc_codec_follows_the_configuration_record() {
        // Main, main tier, level 4.1: what libx265 writes for 8-bit 1080p.
        let main = [1, 0x01, 0x60, 0, 0, 0, 0x90, 0, 0, 0, 0, 0, 123];
        assert_eq!(hevc_codec(&main).as_deref(), Some("hvc1.1.6.L123.90"));
        // Constraint bytes run to the last one set; a zero between is kept.
        let mut odd = main;
        (odd[1], odd[6], odd[8]) = (0x42, 0xb0, 0x08);
        assert_eq!(hevc_codec(&odd).as_deref(), Some("hvc1.A2.6.L123.B0.0.8"));
        odd[6..12].fill(0);
        assert_eq!(hevc_codec(&odd).as_deref(), Some("hvc1.A2.6.L123"));
        assert_eq!(hevc_codec(&main[..12]), None, "cut before the level");
    }

    #[test]
    fn frame_rate_is_three_decimals_of_a_plausible_rate() {
        assert_eq!(frame_rate("24000/1001").as_deref(), Some("23.976"));
        assert_eq!(frame_rate("25/1").as_deref(), Some("25.000"));
        assert_eq!(frame_rate("60000/1001").as_deref(), Some("59.940"));
        for bad in ["0/0", "24/0", "1/2", "90000/1", "24", "a/b", ""] {
            assert_eq!(frame_rate(bad), None, "{bad}");
        }
    }

    #[test]
    fn declares_the_three_attributes_on_the_variant_line() {
        let master = "#EXTM3U\n#EXT-X-VERSION:4\n\
            #EXT-X-STREAM-INF:BANDWIDTH=9606000,SUBTITLES=\"subs\"\nmedia.m3u8\n";
        // The line the real AVPlayer played (2026-12-26).
        assert_eq!(
            lego().declare(master.to_string(), &["mp4a.40.2"]),
            "#EXTM3U\n#EXT-X-VERSION:4\n\
             #EXT-X-STREAM-INF:BANDWIDTH=9606000,SUBTITLES=\"subs\",\
             CODECS=\"hvc1.2.4.H153.90,mp4a.40.2\",FRAME-RATE=23.976,VIDEO-RANGE=PQ\nmedia.m3u8\n"
        );
    }

    #[test]
    fn only_a_falsy_value_turns_the_master_off() {
        for on in [None, Some(""), Some("1"), Some("true"), Some("anything")] {
            assert!(enabled_from(on), "{on:?}");
        }
        for off in ["0", "false", "no", "off", " OFF "] {
            assert!(!enabled_from(Some(off)), "{off}");
        }
    }
}
