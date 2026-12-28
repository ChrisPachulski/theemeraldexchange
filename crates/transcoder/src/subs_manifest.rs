//! Subtitle rendition for NATIVE HLS clients (AVPlayer / AVKit).
//!
//! The web player attaches the pre-extracted sidecar `subtitles.vtt` as a
//! `<track>` element, but AVPlayer only renders subtitles it discovers INSIDE
//! the HLS manifest — a sidecar URL in the grant JSON is invisible to it, so
//! Apple clients never had a legible track to offer (the tvOS/iOS subtitle
//! pickers stayed empty). The fix: when a session has a sidecar subtitle and a
//! finite VOD media playlist, serve native clients a MASTER playlist that
//! advertises the SAME extracted WebVTT as a `TYPE=SUBTITLES` rendition:
//!
//! ```text
//! index.m3u8  → master: #EXT-X-MEDIA subs group + variant → media.m3u8
//! media.m3u8  → the synthesized VOD media playlist (crate::vod_manifest)
//! subs.m3u8   → single-entry VOD playlist → subtitles.vtt (whole file)
//! ```
//!
//! Both timelines cover the FULL title from 0 (the media playlist declares the
//! whole duration even on resume, and every resumed/backfilled ffmpeg child
//! preserves title-time segment timestamps via `-output_ts_offset`; the sidecar
//! extraction never `-ss`-seeks). fMP4 fragments start `tfdt` at 0 (or
//! `start_secs` on resume), so WebVTT cues align directly without an
//! `X-TIMESTAMP-MAP`; MPEG-TS segments start at ffmpeg's default 1.4 s muxdelay
//! (`126000` 90 kHz ticks), so native clients on MPEG-TS sessions receive an
//! `X-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:126000` header (see
//! [`with_mpegts_timestamp_map`]).
//!
//! Web (hls.js) never sees any of this — it keeps the proven EVENT playlist and
//! `<track>` sidecar byte-for-byte.
//!
//! A session with prepared tracks advertises EACH of them the same way: one
//! `#EXT-X-MEDIA` per track, each with its own single-entry playlist
//! (`subs_<key>.m3u8` → `subs/<key>.vtt`). Only tracks whose file exists when
//! the master is built are listed (see `SessionManager::advertisable_subtitles`).

use crate::plan::SidecarSubtitle;
use crate::subs::offer::Offer;

/// Filename the master gives the subtitle media playlist (synthesized by
/// [`subs_playlist`], served by `routes::session_segment`).
pub(crate) const SUBS_PLAYLIST_NAME: &str = "subs.m3u8";

/// Marks a track for the hearing impaired, so a player with that preference
/// set picks it (and others do not).
const SDH_CHARACTERISTICS: &str = "public.accessibility.describes-music-and-sound";

/// One subtitle rendition of a native master.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SubtitleRendition {
    /// Shown by the player's picker; unique within the master.
    pub name: String,
    pub language: Option<String>,
    pub forced: bool,
    pub sdh: bool,
    /// The rendition's media playlist, relative to the master.
    pub uri: String,
}

/// The media playlist name of the prepared track `key`.
pub(crate) fn track_playlist_name(key: &str) -> String {
    format!("subs_{key}.m3u8")
}

/// The track key a `subs_<key>.m3u8` request names, when it is one.
pub(crate) fn track_playlist_key(name: &str) -> Option<&str> {
    name.strip_prefix("subs_")?
        .strip_suffix(".m3u8")
        .filter(|key| crate::subs::offer::is_valid_key(key))
}

/// The renditions for a session's prepared tracks, in the order given.
pub(crate) fn renditions(offers: &[Offer]) -> Vec<SubtitleRendition> {
    crate::subs::offer::display_names(offers)
        .into_iter()
        .zip(offers)
        .map(|(name, offer)| SubtitleRendition {
            name,
            language: offer.language.clone(),
            forced: offer.forced,
            sdh: offer.sdh,
            uri: track_playlist_name(&offer.key),
        })
        .collect()
}

/// The single rendition of a session that has only the one sidecar file
/// (`subtitles.vtt`), named by its language tag as before.
pub(crate) fn sidecar_rendition(subs: &SidecarSubtitle) -> SubtitleRendition {
    let lang = quoted(subs.language.as_deref().unwrap_or(""));
    SubtitleRendition {
        name: if lang.is_empty() {
            "Subtitles".to_string()
        } else {
            lang.clone()
        },
        language: (!lang.is_empty()).then_some(lang),
        forced: subs.forced,
        sdh: false,
        uri: SUBS_PLAYLIST_NAME.to_string(),
    }
}

/// `value` as it may stand inside a quoted playlist attribute, which has no
/// escape for a quote or a line break.
pub(crate) fn quoted(value: &str) -> String {
    let kept: String = value
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .filter(|c| *c != '"')
        .collect();
    kept.trim().to_string()
}

/// The `#EXT-X-MEDIA` line advertising one subtitle rendition.
///
/// `NAME` is required. `DEFAULT=NO` always — the app's own track-startup rules
/// decide whether subtitles come on, not the manifest. `FORCED` mirrors the
/// track so AVPlayer can auto-apply forced narrative subs. An SDH track
/// carries the accessibility characteristic.
pub(crate) fn media_tag(rendition: &SubtitleRendition) -> String {
    let name = quoted(&rendition.name);
    let name = if name.is_empty() { "Subtitles" } else { &name };
    let language_attr = match rendition.language.as_deref().map(quoted) {
        Some(lang) if !lang.is_empty() => format!("LANGUAGE=\"{lang}\","),
        _ => String::new(),
    };
    let forced = if rendition.forced { "YES" } else { "NO" };
    let characteristics = if rendition.sdh {
        format!(",CHARACTERISTICS=\"{SDH_CHARACTERISTICS}\"")
    } else {
        String::new()
    };
    format!(
        "#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"{name}\",{language_attr}AUTOSELECT=YES,DEFAULT=NO,FORCED={forced}{characteristics},URI=\"{uri}\"\n",
        uri = rendition.uri,
    )
}

pub(crate) const NATIVE_PICTURE_PLAYLIST: &str = "native-picture.m3u8";
const NATIVE_PICTURE_SEGMENT_PREFIX: &str = "native-picture-";
const PICTURE_SEGMENT_MS: u64 = crate::args::HLS_SEGMENT_SECS as u64 * 1000;
const INITIAL_PICTURE_SEGMENTS: usize = 2;

pub(crate) fn native_picture_segment(name: &str) -> Option<usize> {
    name.strip_prefix(NATIVE_PICTURE_SEGMENT_PREFIX)?
        .strip_suffix(".vtt")?
        .parse()
        .ok()
}

/// The native master points at one stable rendition. The EVENT playlist can
/// append more segments, but the contents of every announced segment are fixed.
#[derive(Debug)]
pub(crate) struct NativePicture {
    pub key: String,
    pub rendition: SubtitleRendition,
    duration_ms: u64,
    resume_ms: u64,
    playlist_origin_ms: u64,
    pub resume_window: Option<(String, u64)>,
    pub master_advertised: bool,
    header: String,
    segments: Vec<PictureSegment>,
    finished: bool,
}

#[derive(Debug)]
struct PictureSegment {
    end_ms: u64,
    body: Option<String>,
}

impl NativePicture {
    pub fn new(offer: Offer, duration_secs: u64, fmp4: bool) -> Self {
        let key = offer.key.clone();
        let mut rendition = renditions(&[offer]).remove(0);
        rendition.uri = NATIVE_PICTURE_PLAYLIST.into();
        // MPEG-TS starts at FFmpeg's default 1.4s mux offset. fMP4 starts at zero.
        let ticks = if fmp4 { 0 } else { 126_000 };
        let header = format!("WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:{ticks}\n\n");
        Self {
            key,
            rendition,
            duration_ms: duration_secs * 1000,
            resume_ms: 0,
            playlist_origin_ms: 0,
            resume_window: None,
            master_advertised: false,
            header,
            segments: Vec::new(),
            finished: false,
        }
    }

    pub fn set_resume(&mut self, seconds: u64, uses_title_playlist: bool) {
        self.resume_ms = seconds.saturating_mul(1000).min(self.duration_ms);
        // A finite VOD playlist covers the complete title. An off-grid EVENT
        // playlist instead begins at the resumed encoder's first segment.
        if !uses_title_playlist {
            self.playlist_origin_ms = self.resume_ms;
        }
    }

    pub fn is_announced(&self) -> bool {
        !self.segments.is_empty()
    }

    pub fn append(&mut self, vtt: &str, coverage: u64, finished: bool) {
        if self.finished {
            return;
        }
        let mut cues = crate::subs::vtt::parse(vtt);
        cues.sort_by_key(|cue| cue.start_ms);
        let confirmed = cues
            .iter()
            .map(|cue| cue.end_ms)
            .max()
            .unwrap_or(0)
            .max(coverage);
        let available = if finished {
            self.duration_ms
        } else if self.segments.is_empty() && confirmed == 0 {
            // At the readiness deadline the resumed video still needs a
            // playable first subtitle segment, even while OCR yields to load.
            self.resume_ms.max(self.playlist_origin_ms)
                + PICTURE_SEGMENT_MS * INITIAL_PICTURE_SEGMENTS as u64
        } else {
            confirmed
        }
        .min(self.duration_ms);
        let mut start = self
            .segments
            .last()
            .map_or(self.playlist_origin_ms, |segment| segment.end_ms);
        let mut first = 0;
        while start < available {
            // A short segment ends at the last confirmed cue, so AVPlayer
            // receives its whole interval and later cues can follow without
            // rewriting this part of the playlist.
            let end = (start + PICTURE_SEGMENT_MS).min(available);
            while cues.get(first).is_some_and(|cue| cue.end_ms <= start) {
                first += 1;
            }
            let selected: Vec<_> = cues[first..]
                .iter()
                .take_while(|cue| cue.start_ms < end)
                .filter(|cue| cue.end_ms > start)
                .cloned()
                .collect();
            let body = (!selected.is_empty()).then(|| {
                let document = crate::subs::vtt::write(&selected);
                format!(
                    "{}{}",
                    self.header,
                    document.trim_start_matches("WEBVTT\n\n")
                )
            });
            self.segments.push(PictureSegment { end_ms: end, body });
            start = end;
        }
        self.finished = finished;
    }

    pub fn playlist(&self) -> String {
        use std::fmt::Write as _;
        let target = crate::args::HLS_SEGMENT_SECS;
        let mut body = format!(
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:{target}\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-PLAYLIST-TYPE:EVENT\n"
        );
        if self.resume_ms != 0 {
            let seconds = (self.resume_ms - self.playlist_origin_ms) as f64 / 1000.0;
            let _ = writeln!(body, "#EXT-X-START:TIME-OFFSET={seconds:.3}");
        }
        let mut start = self.playlist_origin_ms;
        for (index, segment) in self.segments.iter().enumerate() {
            let duration = (segment.end_ms - start) as f64 / 1000.0;
            let _ = writeln!(
                body,
                "#EXTINF:{duration:.3},\n{NATIVE_PICTURE_SEGMENT_PREFIX}{index}.vtt"
            );
            start = segment.end_ms;
        }
        if self.finished {
            body.push_str("#EXT-X-ENDLIST\n");
        }
        body
    }

    pub fn segment(&self, index: usize) -> Option<Vec<u8>> {
        Some(
            self.segments
                .get(index)?
                .body
                .as_deref()
                .unwrap_or(&self.header)
                .as_bytes()
                .to_vec(),
        )
    }
}

/// The subtitle MEDIA playlist: one segment — the whole sidecar VTT — spanning
/// the full title. AVPlayer fetches the file once and windows cues itself.
/// `None` mirrors `vod_manifest::synthesize` on an unusable duration.
pub(crate) fn subs_playlist(total_duration_secs: f64) -> Option<String> {
    playlist_for(total_duration_secs, crate::session::SIDECAR_SUBTITLE_NAME)
}

/// The media playlist of the prepared track `key`: the whole `subs/<key>.vtt`.
pub(crate) fn track_playlist(total_duration_secs: f64, key: &str) -> Option<String> {
    playlist_for(total_duration_secs, &format!("subs/{key}.vtt"))
}

/// ffmpeg's default MPEG-TS muxer initial PTS offset: `2 * mux_delay`
/// (`2 * 0.7 s = 1.4 s = 126000` ticks on the 90 kHz MPEG-TS clock).
const MPEGTS_INITIAL_PTS_TICKS: u64 = 126_000;

/// Inject `X-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:126000` into a WebVTT
/// document so native HLS players (AVPlayer) align cue times to ffmpeg's
/// 1.4 s MPEG-TS initial PTS rather than presenting cues 1.4 s early.
///
/// Idempotent when the WebVTT header block already carries an `X-TIMESTAMP-MAP`
/// line, and leaves non-WebVTT bytes untouched.
pub(crate) fn with_mpegts_timestamp_map(vtt: Vec<u8>) -> Vec<u8> {
    let Ok(text) = std::str::from_utf8(&vtt) else {
        return vtt;
    };
    let trimmed = text.strip_prefix('\u{feff}').unwrap_or(text);
    if !trimmed.starts_with("WEBVTT") {
        return vtt;
    }
    let Some(first_nl) = text.find('\n') else {
        return vtt;
    };
    let rest = &text[first_nl + 1..];
    // Header block ends at the first blank line (immediately after `WEBVTT\n`,
    // or after header lines via `\n\n` / `\r\n\r\n`).
    let header_end = if rest.starts_with('\n') || rest.starts_with("\r\n") {
        0
    } else {
        rest.find("\n\n")
            .or_else(|| rest.find("\r\n\r\n"))
            .unwrap_or(rest.len())
    };
    if rest[..header_end].contains("X-TIMESTAMP-MAP") {
        return vtt;
    }
    let eol = if text[..first_nl].ends_with('\r') {
        "\r\n"
    } else {
        "\n"
    };
    let map_line =
        format!("X-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:{MPEGTS_INITIAL_PTS_TICKS}{eol}");
    let mut out = Vec::with_capacity(vtt.len() + map_line.len());
    out.extend_from_slice(&vtt[..first_nl + 1]);
    out.extend_from_slice(map_line.as_bytes());
    out.extend_from_slice(&vtt[first_nl + 1..]);
    out
}

fn playlist_for(total_duration_secs: f64, vtt_uri: &str) -> Option<String> {
    if !crate::vod_manifest::usable_duration(total_duration_secs) {
        return None;
    }
    let target = total_duration_secs.ceil() as u64;
    Some(format!(
        "#EXTM3U\n\
         #EXT-X-VERSION:3\n\
         #EXT-X-TARGETDURATION:{target}\n\
         #EXT-X-MEDIA-SEQUENCE:0\n\
         #EXT-X-PLAYLIST-TYPE:VOD\n\
         #EXTINF:{total_duration_secs:.6},\n\
         {vtt_uri}\n\
         #EXT-X-ENDLIST\n",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resumed_picture_playlist_keeps_the_title_timeline() {
        let mut picture = NativePicture::new(
            Offer {
                key: "ocr-3".into(),
                language: Some("eng".into()),
                title: None,
                forced: true,
                sdh: false,
                source: "ocr",
                shifted: false,
            },
            180,
            false,
        );
        picture.set_resume(120, true);
        picture.append("", 0, false);
        assert!(
            picture
                .playlist()
                .contains("#EXT-X-START:TIME-OFFSET=120.000")
        );
        assert!(
            picture.segment(60).is_some(),
            "a resumed player can start under load"
        );
        assert!(picture.segment(62).is_none());
        picture.append(
            "WEBVTT\n\n00:02:05.000 --> 00:02:07.000\nHarbor lights\n",
            127_000,
            false,
        );
        let cue = String::from_utf8(picture.segment(62).unwrap()).unwrap();
        assert!(cue.contains("00:02:05.000 --> 00:02:07.000"));
        assert!(cue.contains("MPEGTS:126000"));
        assert!(!picture.playlist().contains("#EXT-X-ENDLIST"));
    }

    #[test]
    fn native_picture_appends_stable_segments_and_closes_the_playlist() {
        let mut picture = NativePicture::new(
            Offer {
                key: "ocr-2".into(),
                language: Some("eng".into()),
                title: None,
                forced: true,
                sdh: false,
                source: "ocr",
                shifted: false,
            },
            19,
            false,
        );
        picture.append("", 0, false);
        assert!(picture.playlist().contains("native-picture-1.vtt"));
        assert!(picture.segment(2).is_none());

        let vtt = "WEBVTT\n\n00:00:02.000 --> 00:00:03.000\nEarly\n\n00:00:12.000 --> 00:00:15.000\nLate\n";
        picture.append(vtt, 0, false);
        assert!(
            !String::from_utf8(picture.segment(1).unwrap())
                .unwrap()
                .contains("Early")
        );
        assert!(
            String::from_utf8(picture.segment(6).unwrap())
                .unwrap()
                .contains("Late")
        );
        assert!(
            String::from_utf8(picture.segment(7).unwrap())
                .unwrap()
                .contains("Late")
        );
        assert!(
            picture
                .playlist()
                .contains("#EXTINF:1.000,\nnative-picture-7.vtt")
        );
        assert!(picture.segment(8).is_none());

        picture.append(vtt, 0, true);
        assert!(
            String::from_utf8(picture.segment(7).unwrap())
                .unwrap()
                .contains("Late")
        );
        assert!(
            picture
                .playlist()
                .ends_with("#EXTINF:2.000,\nnative-picture-9.vtt\n#EXT-X-ENDLIST\n")
        );
    }

    /// Fuzz regression: a track's language tag wrote its own playlist line.
    #[test]
    fn a_hostile_track_tag_stays_inside_its_attribute() {
        let tag = "x\",URI=\"http://host.example.test/a\"\n#EXT-X-MEDIA:TYPE=AUDIO";
        let subs = SidecarSubtitle {
            source_index: 2,
            language: Some(tag.into()),
            forced: false,
        };
        let audio = crate::trickplay::AudioRendition {
            name: tag.into(),
            language: Some(tag.into()),
            is_default: true,
            uri: None,
        };
        for line in [
            media_tag(&sidecar_rendition(&subs)),
            crate::trickplay::audio_media_tag(&audio),
        ] {
            assert_eq!(line.matches('\n').count(), 1, "{line}");
            assert_eq!(line.matches('"').count() % 2, 0, "{line}");
            assert!(!line.contains("URI=\"http"), "{line}");
        }
    }

    fn subs(lang: Option<&str>, forced: bool) -> SubtitleRendition {
        sidecar_rendition(&SidecarSubtitle {
            source_index: 2,
            language: lang.map(str::to_string),
            forced,
        })
    }

    fn offer(key: &str, language: &str, title: Option<&str>, forced: bool, sdh: bool) -> Offer {
        Offer {
            key: key.into(),
            language: Some(language.into()),
            title: title.map(str::to_string),
            forced,
            sdh,
            source: "embedded",
            shifted: false,
        }
    }

    #[test]
    fn media_tag_carries_language_and_forced() {
        let tag = media_tag(&subs(Some("eng"), false));
        assert!(tag.contains("TYPE=SUBTITLES"));
        assert!(tag.contains("GROUP-ID=\"subs\""));
        assert!(tag.contains("NAME=\"eng\""));
        assert!(tag.contains("LANGUAGE=\"eng\""));
        assert!(tag.contains("FORCED=NO"));
        assert!(tag.contains(&format!("URI=\"{SUBS_PLAYLIST_NAME}\"")));
        assert!(!tag.contains("CHARACTERISTICS"));
    }

    #[test]
    fn media_tag_unknown_language_still_named() {
        let tag = media_tag(&subs(None, true));
        assert!(tag.contains("NAME=\"Subtitles\""));
        assert!(!tag.contains("LANGUAGE="));
        assert!(tag.contains("FORCED=YES"));
    }

    #[test]
    fn each_prepared_track_gets_its_own_tag_and_playlist() {
        let tags: Vec<String> = renditions(&[
            offer("emb-2", "eng", None, false, false),
            offer("emb-3", "spa", None, true, false),
            offer("emb-4", "eng", Some("English SDH"), false, true),
        ])
        .iter()
        .map(media_tag)
        .collect();

        assert_eq!(
            tags[0],
            "#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"English\",LANGUAGE=\"eng\",AUTOSELECT=YES,DEFAULT=NO,FORCED=NO,URI=\"subs_emb-2.m3u8\"\n"
        );
        assert_eq!(
            tags[1],
            "#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"Spanish (Forced)\",LANGUAGE=\"spa\",AUTOSELECT=YES,DEFAULT=NO,FORCED=YES,URI=\"subs_emb-3.m3u8\"\n"
        );
        assert_eq!(
            tags[2],
            "#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"English SDH\",LANGUAGE=\"eng\",AUTOSELECT=YES,DEFAULT=NO,FORCED=NO,CHARACTERISTICS=\"public.accessibility.describes-music-and-sound\",URI=\"subs_emb-4.m3u8\"\n"
        );
    }

    #[test]
    fn a_quote_or_line_break_in_a_title_cannot_break_out_of_the_attribute() {
        let tag = media_tag(
            &renditions(&[offer(
                "emb-2",
                "eng",
                Some("Evil\",URI=\"http://x/\n#EXT-X-ENDLIST"),
                false,
                false,
            )])[0],
        );

        assert_eq!(tag.matches('\n').count(), 1, "{tag}");
        assert_eq!(tag.matches("URI=\"").count(), 1, "{tag}");
        assert!(tag.ends_with("URI=\"subs_emb-2.m3u8\"\n"), "{tag}");
    }

    #[test]
    fn track_playlist_names_round_trip_and_reject_unsafe_keys() {
        assert_eq!(track_playlist_name("emb-2"), "subs_emb-2.m3u8");
        assert_eq!(track_playlist_key("subs_emb-2.m3u8"), Some("emb-2"));
        assert_eq!(track_playlist_key("subs.m3u8"), None);
        assert_eq!(track_playlist_key("subs_.m3u8"), None);
        assert_eq!(track_playlist_key("subs_a.b.m3u8"), None);
        assert_eq!(track_playlist_key("subs_EMB.m3u8"), None);
    }

    #[test]
    fn subs_playlist_is_a_single_whole_file_vod_entry() {
        let p = subs_playlist(5401.5).expect("finite duration");
        assert!(p.contains("#EXT-X-TARGETDURATION:5402\n"));
        assert!(p.contains("#EXTINF:5401.500000,\n"));
        assert!(p.contains("subtitles.vtt\n"));
        assert!(p.ends_with("#EXT-X-ENDLIST\n"));
    }

    #[test]
    fn a_track_playlist_points_at_the_track_route() {
        let p = track_playlist(60.0, "emb-3").expect("finite duration");
        assert!(p.contains("#EXTINF:60.000000,\nsubs/emb-3.vtt\n"), "{p}");
    }

    #[test]
    fn subs_playlist_rejects_unusable_durations() {
        assert!(subs_playlist(0.0).is_none());
        assert!(subs_playlist(-3.0).is_none());
        assert!(subs_playlist(f64::NAN).is_none());
        assert!(track_playlist(0.0, "emb-2").is_none());
    }

    #[test]
    fn a_track_name_stays_inside_its_attribute() {
        let name = "The \"Director's\"\ncut";
        let subs = SidecarSubtitle {
            source_index: 2,
            language: Some(name.into()),
            forced: false,
        };
        let audio = crate::trickplay::AudioRendition {
            name: name.into(),
            language: Some(name.into()),
            is_default: true,
            uri: None,
        };
        for line in [
            media_tag(&sidecar_rendition(&subs)),
            crate::trickplay::audio_media_tag(&audio),
        ] {
            assert!(line.contains("NAME=\"The Director's cut\""), "{line}");
            assert_eq!(line.matches('\n').count(), 1, "{line}");
        }
    }

    #[test]
    fn mpegts_timestamp_map_injects_once_and_preserves_bom_and_crlf() {
        let plain = b"WEBVTT\n\n00:01.000 --> 00:02.000\nHello\n".to_vec();
        let mapped = String::from_utf8(with_mpegts_timestamp_map(plain)).unwrap();
        assert_eq!(
            mapped,
            "WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:126000\n\n00:01.000 --> 00:02.000\nHello\n"
        );
        // Idempotent on already-mapped WebVTT.
        assert_eq!(
            with_mpegts_timestamp_map(mapped.as_bytes().to_vec()),
            mapped.as_bytes()
        );

        // UTF-8 BOM + CRLF preserved.
        let bom_crlf = "\u{feff}WEBVTT\r\n\r\n00:01.000 --> 00:02.000\r\nHi\r\n"
            .as_bytes()
            .to_vec();
        let mapped_bom = String::from_utf8(with_mpegts_timestamp_map(bom_crlf)).unwrap();
        assert_eq!(
            mapped_bom,
            "\u{feff}WEBVTT\r\nX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:126000\r\n\r\n00:01.000 --> 00:02.000\r\nHi\r\n"
        );

        // Non-WebVTT bytes are left untouched.
        let raw = b"not a vtt\n".to_vec();
        assert_eq!(with_mpegts_timestamp_map(raw.clone()), raw);

        // Literal "X-TIMESTAMP-MAP" inside a cue body does not suppress header injection.
        let in_cue = b"WEBVTT\n\n00:01.000 --> 00:02.000\nX-TIMESTAMP-MAP\n".to_vec();
        let mapped_cue = String::from_utf8(with_mpegts_timestamp_map(in_cue)).unwrap();
        assert!(
            mapped_cue.starts_with("WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:126000\n\n"),
            "{mapped_cue}"
        );
    }
}
