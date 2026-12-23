//! What a player is told about one prepared track: the grant's `subtitles`
//! entries, the session's track list and the native master's renditions are
//! all built from an [`Offer`], so the three never disagree about a track.

use serde::Serialize;

use super::{PreparedTrack, SyncVerdict, TrackSource};

/// The wire name of a track's origin (`source` in a grant).
pub fn source_label(source: &TrackSource) -> &'static str {
    match source {
        TrackSource::Embedded { .. } => "embedded",
        TrackSource::External { .. } => "external",
        TrackSource::Ocr { .. } => "ocr",
        TrackSource::Generated { .. } => "generated",
    }
}

/// True for a key that may name a served file: `[a-z0-9-]+`, bounded, and
/// neither starting nor ending with a dash. Everything a route receives as a
/// track key passes this before it touches a path.
pub fn is_valid_key(key: &str) -> bool {
    (1..=64).contains(&key.len())
        && !key.starts_with('-')
        && !key.ends_with('-')
        && key
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// One track a player can be offered, without its cues.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Offer {
    pub key: String,
    pub language: Option<String>,
    pub title: Option<String>,
    pub forced: bool,
    pub sdh: bool,
    /// `embedded`, `external`, `ocr` or `generated`.
    pub source: &'static str,
    /// The cue times were corrected against the audio.
    pub shifted: bool,
}

impl Offer {
    pub fn of(track: &PreparedTrack) -> Self {
        Offer {
            key: track.key.clone(),
            language: track.language.clone(),
            title: track.title.clone(),
            forced: track.forced,
            sdh: track.sdh,
            source: source_label(&track.source),
            shifted: matches!(track.sync, SyncVerdict::Shifted { .. }),
        }
    }

    /// The grant / list entry for this track, served at `url`.
    pub fn descriptor(&self, url: String) -> serde_json::Value {
        serde_json::json!({
            "key": self.key,
            "url": url,
            "language": self.language,
            "title": self.title,
            "forced": self.forced,
            "sdh": self.sdh,
            "source": self.source,
            "shifted": self.shifted,
        })
    }
}

/// The household's subtitle languages in order, from
/// `TRANSCODER_SUBTITLE_LANGUAGES` (comma-separated tags, English when unset).
fn preferred_languages() -> &'static [String] {
    static LANGUAGES: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    LANGUAGES.get_or_init(|| {
        parse_languages(&std::env::var("TRANSCODER_SUBTITLE_LANGUAGES").unwrap_or_default())
    })
}

fn parse_languages(setting: &str) -> Vec<String> {
    let listed: Vec<String> = setting
        .split(',')
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect();
    if listed.is_empty() {
        return vec!["eng".into()];
    }
    listed
}

/// Put the household's languages first, in their order; every other track
/// keeps the file's order after them.
pub fn in_household_order(offers: Vec<Offer>) -> Vec<Offer> {
    order_by(offers, preferred_languages())
}

fn order_by(mut offers: Vec<Offer>, languages: &[String]) -> Vec<Offer> {
    offers.sort_by_key(|o| rank(o.language.as_deref(), languages));
    offers
}

/// Where a track's language stands in the household's order; those it does not
/// name come last.
pub(super) fn language_rank(tag: Option<&str>) -> usize {
    rank(tag, preferred_languages())
}

fn rank(tag: Option<&str>, languages: &[String]) -> usize {
    let code = media_core::lang_gate::whisper_code;
    let tag = tag.and_then(code);
    languages
        .iter()
        .position(|l| tag.is_some() && code(l) == tag)
        .unwrap_or(languages.len())
}

/// The offers of every track in `manifest` a player may be shown, the
/// household's languages first.
pub fn offers(manifest: &super::Manifest) -> Vec<Offer> {
    let offers = manifest
        .offered()
        .filter(|t| is_valid_key(&t.key))
        .map(Offer::of)
        .collect();
    in_household_order(offers)
}

/// English names for the language tags ffprobe reports most (ISO 639-2, both
/// the bibliographic and terminologic forms, and 639-1). A native picker shows
/// `NAME` verbatim, and "eng" is not a name.
fn language_name(tag: &str) -> Option<&'static str> {
    Some(match tag.to_ascii_lowercase().as_str() {
        "en" | "eng" => "English",
        "es" | "spa" => "Spanish",
        "fr" | "fre" | "fra" => "French",
        "de" | "ger" | "deu" => "German",
        "it" | "ita" => "Italian",
        "pt" | "por" => "Portuguese",
        "nl" | "dut" | "nld" => "Dutch",
        "sv" | "swe" => "Swedish",
        "no" | "nor" | "nob" => "Norwegian",
        "da" | "dan" => "Danish",
        "fi" | "fin" => "Finnish",
        "pl" | "pol" => "Polish",
        "cs" | "cze" | "ces" => "Czech",
        "hu" | "hun" => "Hungarian",
        "ro" | "rum" | "ron" => "Romanian",
        "el" | "gre" | "ell" => "Greek",
        "tr" | "tur" => "Turkish",
        "ru" | "rus" => "Russian",
        "uk" | "ukr" => "Ukrainian",
        "ar" | "ara" => "Arabic",
        "he" | "heb" => "Hebrew",
        "hi" | "hin" => "Hindi",
        "ja" | "jpn" => "Japanese",
        "ko" | "kor" => "Korean",
        "zh" | "chi" | "zho" => "Chinese",
        "th" | "tha" => "Thai",
        "vi" | "vie" => "Vietnamese",
        "id" | "ind" => "Indonesian",
        _ => return None,
    })
}

/// Display names for `offers`, one each, unique within the list (HLS requires a
/// unique `NAME` per rendition group, and two "English" entries are no use to a
/// viewer either). The container's title wins; otherwise the language name,
/// with what distinguishes the track appended.
pub fn display_names(offers: &[Offer]) -> Vec<String> {
    let mut names: Vec<String> = Vec::with_capacity(offers.len());
    for offer in offers {
        let clean = |s: &str| {
            s.chars()
                .filter(|c| !c.is_control() && *c != '"')
                .collect::<String>()
                .trim()
                .to_string()
        };
        let title = offer.title.as_deref().map(clean).filter(|t| !t.is_empty());
        let language = offer
            .language
            .as_deref()
            .map(clean)
            .filter(|l| !l.is_empty() && !l.eq_ignore_ascii_case("und"));
        let mut name = match (title, language) {
            (Some(title), _) => title,
            (None, Some(tag)) => {
                let mut name = language_name(&tag).map_or(tag, str::to_string);
                if offer.forced {
                    name.push_str(" (Forced)");
                }
                if offer.sdh {
                    name.push_str(" (SDH)");
                }
                name
            }
            (None, None) => "Subtitles".to_string(),
        };
        if offer.source == "generated" && !name.to_ascii_lowercase().contains("generated") {
            name.push_str(" (Generated)");
        }
        let base = name.clone();
        let mut n = 2;
        while names.contains(&name) {
            name = format!("{base} {n}");
            n += 1;
        }
        names.push(name);
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offer(key: &str, language: Option<&str>, title: Option<&str>) -> Offer {
        Offer {
            key: key.into(),
            language: language.map(str::to_string),
            title: title.map(str::to_string),
            forced: false,
            sdh: false,
            source: "embedded",
            shifted: false,
        }
    }

    #[test]
    fn keys_are_strictly_lowercase_alphanumerics_and_inner_dashes() {
        for ok in ["emb-2", "ocr-13", "gen-1", "ext-0", "a"] {
            assert!(is_valid_key(ok), "{ok}");
        }
        for bad in [
            "",
            "-emb",
            "emb-",
            "Emb-2",
            "emb_2",
            "emb.2",
            "../etc",
            "emb/2",
            "emb-2.vtt",
            "emb 2",
            "é",
            &"a".repeat(65),
        ] {
            assert!(!is_valid_key(bad), "{bad}");
        }
    }

    #[test]
    fn a_shifted_verdict_and_the_source_reach_the_descriptor() {
        let track = PreparedTrack {
            key: "ext-0".into(),
            source: TrackSource::External {
                file: "movie.en.srt".into(),
            },
            language: Some("eng".into()),
            title: None,
            forced: false,
            sdh: true,
            sync: SyncVerdict::Shifted {
                offset_ms: 1200,
                scale: 1.0,
                confidence: 0.9,
            },
            cues: 4,
            vtt: String::new(),
        };

        let json = Offer::of(&track).descriptor("/x/ext-0.vtt".into());

        assert_eq!(json["key"], "ext-0");
        assert_eq!(json["url"], "/x/ext-0.vtt");
        assert_eq!(json["source"], "external");
        assert_eq!(json["shifted"], true);
        assert_eq!(json["sdh"], true);
        assert_eq!(json["title"], serde_json::Value::Null);
    }

    #[test]
    fn the_households_languages_come_first_and_the_rest_keep_the_files_order() {
        let file = || {
            vec![
                offer("emb-2", Some("ger"), None),
                offer("emb-3", None, None),
                offer("emb-4", Some("en"), None),
                offer("emb-5", Some("spa"), None),
                offer("emb-6", Some("eng"), None),
            ]
        };
        let keys = |setting: &str| -> Vec<String> {
            order_by(file(), &parse_languages(setting))
                .into_iter()
                .map(|o| o.key)
                .collect()
        };
        assert_eq!(keys(""), ["emb-4", "emb-6", "emb-2", "emb-3", "emb-5"]);
        assert_eq!(
            keys("es, eng"),
            ["emb-5", "emb-4", "emb-6", "emb-2", "emb-3"]
        );
    }

    #[test]
    fn names_prefer_the_title_then_the_language_and_stay_unique() {
        let mut forced = offer("emb-3", Some("spa"), None);
        forced.forced = true;
        let mut sdh = offer("emb-4", Some("eng"), None);
        sdh.sdh = true;
        let offers = [
            offer("emb-2", Some("eng"), None),
            forced,
            sdh,
            offer("emb-5", Some("eng"), None),
            offer("emb-6", Some("fre"), Some("Signs \"& Songs\"")),
            offer("emb-7", Some("und"), None),
            offer("emb-8", Some("xyz"), None),
        ];

        assert_eq!(
            display_names(&offers),
            [
                "English",
                "Spanish (Forced)",
                "English (SDH)",
                "English 2",
                "Signs & Songs",
                "Subtitles",
                "xyz",
            ]
        );
    }
}
