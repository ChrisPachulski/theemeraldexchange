//! Language tags, normalised to ISO 639-2/B as ffprobe reports them.
//!
//! Subtitle file names and the speech model use a mix of ISO 639-1 (`en`),
//! 639-2/T (`deu`), 639-2/B (`ger`), BCP 47 (`pt-BR`) and English or native
//! names (`English`, `Español`). Everything maps to the one form the rest of
//! the stack compares against.

/// `(639-1, 639-2/B, 639-2/T when it differs, names)`. Covers every language
/// the speech model knows plus the names that turn up in subtitle file names.
const TABLE: &[(&str, &str, &str, &[&str])] = &[
    ("af", "afr", "", &["afrikaans"]),
    ("am", "amh", "", &["amharic"]),
    ("ar", "ara", "", &["arabic"]),
    ("as", "asm", "", &["assamese"]),
    ("az", "aze", "", &["azerbaijani"]),
    ("ba", "bak", "", &["bashkir"]),
    ("be", "bel", "", &["belarusian"]),
    ("bg", "bul", "", &["bulgarian"]),
    ("bn", "ben", "", &["bengali"]),
    ("bo", "tib", "bod", &["tibetan"]),
    ("br", "bre", "", &["breton"]),
    ("bs", "bos", "", &["bosnian"]),
    ("ca", "cat", "", &["catalan", "català"]),
    ("cs", "cze", "ces", &["czech", "čeština", "cesky"]),
    ("cy", "wel", "cym", &["welsh"]),
    ("da", "dan", "", &["danish", "dansk"]),
    ("de", "ger", "deu", &["german", "deutsch"]),
    ("el", "gre", "ell", &["greek"]),
    ("en", "eng", "", &["english"]),
    (
        "es",
        "spa",
        "",
        &[
            "spanish",
            "español",
            "espanol",
            "castilian",
            "castellano",
            "latino",
        ],
    ),
    ("et", "est", "", &["estonian"]),
    ("eu", "baq", "eus", &["basque"]),
    ("fa", "per", "fas", &["persian", "farsi"]),
    ("fi", "fin", "", &["finnish", "suomi"]),
    ("fo", "fao", "", &["faroese"]),
    ("fr", "fre", "fra", &["french", "français", "francais"]),
    ("gl", "glg", "", &["galician"]),
    ("gu", "guj", "", &["gujarati"]),
    ("ha", "hau", "", &["hausa"]),
    ("haw", "haw", "", &["hawaiian"]),
    ("he", "heb", "", &["hebrew"]),
    ("hi", "hin", "", &["hindi"]),
    ("hr", "hrv", "", &["croatian", "hrvatski"]),
    ("ht", "hat", "", &["haitian"]),
    ("hu", "hun", "", &["hungarian", "magyar"]),
    ("hy", "arm", "hye", &["armenian"]),
    ("id", "ind", "", &["indonesian"]),
    ("is", "ice", "isl", &["icelandic"]),
    ("it", "ita", "", &["italian", "italiano"]),
    ("ja", "jpn", "", &["japanese"]),
    ("jw", "jav", "", &["javanese"]),
    ("ka", "geo", "kat", &["georgian"]),
    ("kk", "kaz", "", &["kazakh"]),
    ("km", "khm", "", &["khmer"]),
    ("kn", "kan", "", &["kannada"]),
    ("ko", "kor", "", &["korean"]),
    ("la", "lat", "", &["latin"]),
    ("lb", "ltz", "", &["luxembourgish"]),
    ("ln", "lin", "", &["lingala"]),
    ("lo", "lao", "", &["lao"]),
    ("lt", "lit", "", &["lithuanian"]),
    ("lv", "lav", "", &["latvian"]),
    ("mg", "mlg", "", &["malagasy"]),
    ("mi", "mao", "mri", &["maori"]),
    ("mk", "mac", "mkd", &["macedonian"]),
    ("ml", "mal", "", &["malayalam"]),
    ("mn", "mon", "", &["mongolian"]),
    ("mr", "mar", "", &["marathi"]),
    ("ms", "may", "msa", &["malay"]),
    ("mt", "mlt", "", &["maltese"]),
    ("my", "bur", "mya", &["burmese"]),
    ("ne", "nep", "", &["nepali"]),
    ("nl", "dut", "nld", &["dutch", "nederlands", "flemish"]),
    ("nn", "nno", "", &["nynorsk"]),
    ("no", "nor", "", &["norwegian", "norsk"]),
    ("nb", "nob", "", &["bokmal", "bokmål"]),
    ("oc", "oci", "", &["occitan"]),
    ("pa", "pan", "", &["punjabi"]),
    ("pl", "pol", "", &["polish", "polski"]),
    ("ps", "pus", "", &["pashto"]),
    (
        "pt",
        "por",
        "",
        &["portuguese", "português", "portugues", "brazilian"],
    ),
    ("ro", "rum", "ron", &["romanian", "română"]),
    ("ru", "rus", "", &["russian", "русский"]),
    ("sa", "san", "", &["sanskrit"]),
    ("sd", "snd", "", &["sindhi"]),
    ("si", "sin", "", &["sinhala"]),
    ("sk", "slo", "slk", &["slovak"]),
    ("sl", "slv", "", &["slovenian", "slovene"]),
    ("sn", "sna", "", &["shona"]),
    ("so", "som", "", &["somali"]),
    ("sq", "alb", "sqi", &["albanian"]),
    ("sr", "srp", "", &["serbian"]),
    ("su", "sun", "", &["sundanese"]),
    ("sv", "swe", "", &["swedish", "svenska"]),
    ("sw", "swa", "", &["swahili"]),
    ("ta", "tam", "", &["tamil"]),
    ("te", "tel", "", &["telugu"]),
    ("tg", "tgk", "", &["tajik"]),
    ("th", "tha", "", &["thai"]),
    ("tk", "tuk", "", &["turkmen"]),
    ("tl", "tgl", "", &["tagalog", "filipino"]),
    ("tr", "tur", "", &["turkish", "türkçe"]),
    ("tt", "tat", "", &["tatar"]),
    ("uk", "ukr", "", &["ukrainian"]),
    ("ur", "urd", "", &["urdu"]),
    ("uz", "uzb", "", &["uzbek"]),
    ("vi", "vie", "", &["vietnamese"]),
    ("yi", "yid", "", &["yiddish"]),
    ("yo", "yor", "", &["yoruba"]),
    ("yue", "yue", "", &["cantonese"]),
    (
        "zh",
        "chi",
        "zho",
        &[
            "chinese",
            "mandarin",
            "chs",
            "cht",
            "simplified",
            "traditional",
        ],
    ),
];

fn find(
    tag: &str,
) -> Option<&'static (
    &'static str,
    &'static str,
    &'static str,
    &'static [&'static str],
)> {
    let tag = tag.trim().to_lowercase();
    // BCP 47 / locale forms: `pt-BR`, `zh_Hans`, `en-US` → primary subtag.
    let primary = tag.split(['-', '_']).next().unwrap_or("");
    if primary.is_empty() {
        return None;
    }
    TABLE.iter().find(|(a, b, t, names)| {
        *a == primary
            || *b == primary
            || (!t.is_empty() && *t == primary)
            || names.contains(&tag.as_str())
    })
}

/// Normalise any tag or language name to ISO 639-2/B (`en`, `EN-us`, `deu`,
/// `German` → `eng`, `eng`, `ger`, `ger`). `None` when it is not a language
/// this table knows, so a release-group word is never mistaken for one.
pub fn to_iso639_2b(tag: &str) -> Option<&'static str> {
    find(tag).map(|e| e.1)
}

/// The two-letter (ISO 639-1) form the speech model takes.
pub fn to_iso639_1(tag: &str) -> Option<&'static str> {
    find(tag).map(|e| e.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_form_normalises_to_the_bibliographic_code() {
        for (input, want) in [
            ("en", "eng"),
            ("ENG", "eng"),
            ("en-US", "eng"),
            ("pt-BR", "por"),
            ("pt_br", "por"),
            ("deu", "ger"),
            ("ger", "ger"),
            ("German", "ger"),
            ("fra", "fre"),
            ("Español", "spa"),
            ("zh-Hans", "chi"),
            ("nld", "dut"),
        ] {
            assert_eq!(to_iso639_2b(input), Some(want), "{input}");
        }
        assert_eq!(to_iso639_1("spa"), Some("es"));
        assert_eq!(to_iso639_1("fre"), Some("fr"));
    }

    #[test]
    fn ordinary_words_are_not_languages() {
        for w in ["sdh", "forced", "x264", "the", "", "-", "e", "english2"] {
            assert_eq!(to_iso639_2b(w), None, "{w}");
        }
    }

    #[test]
    fn codes_are_unique() {
        for (i, a) in TABLE.iter().enumerate() {
            for b in &TABLE[i + 1..] {
                assert_ne!(a.0, b.0);
                assert_ne!(a.1, b.1);
            }
        }
    }
}
