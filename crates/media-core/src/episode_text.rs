//! Which episode a file is, read from what is said in it.
//!
//! A file name says which slot a file was filed under; it cannot say what the
//! file holds. A special imported as S01E01, or a file the parser could not
//! number at all, is told apart only by its content, and the cheapest content
//! there is to read is its subtitle text. TMDB describes each episode in a
//! sentence or two, and what makes one description different from the next is
//! mostly names: the guest character, the town, the thing being stolen. Those
//! words are spoken in the episode and (mostly) in no other.
//!
//! [`rank_episodes`] scores a subtitle text against every episode of the show
//! by the distinctive words of each episode's name and overview that occur in
//! the text. "Distinctive" is measured within the show itself: a word's weight
//! falls with the number of episodes whose description uses it (inverse
//! document frequency over the show's own episodes), a word most episodes use
//! (the leads' names) weighs nothing, and a word written as a name counts
//! double. [`clear_match`] turns the ranking into an answer only under the
//! house rule: never guess. One episode must win by a clear margin on enough
//! distinct words, names among them; a two-parter whose halves share their
//! names, a subtitle in another language, a forced-only track or a show whose
//! overviews are empty all yield `None`.
//!
//! Two uses, both in [`crate::scanner::text_gate`]: placing a file the parser
//! left unnumbered when exactly one episode clearly wins, and flagging (never
//! moving) a file whose text clearly matches another episode than its slot.
//!
//! The thresholds below are set from reasoning and synthetic fixtures, not
//! from a measured library; they are deliberately strict.
//!
//! Everything here is pure.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde_json::Value;

/// A subtitle text with fewer words than this is not judged: a forced-only
/// track (signs, a few foreign lines) says too little.
pub const MIN_TEXT_WORDS: usize = 200;

/// Fewer described episodes than this give no document frequencies worth the
/// name: with two or three, every word is "distinctive".
pub const MIN_EPISODES: usize = 4;

/// The winner must match at least this many distinct weighted words.
pub const MIN_TERMS: usize = 4;

/// ...of which at least this many written as names in its description.
pub const MIN_NAMES: usize = 2;

/// The winner's score must be at least this multiple of the runner-up's.
/// Ordinary words of any overview ("village", "birthday") turn up in any
/// hour of dialogue, so every episode scores something; the right one adds
/// its names on top. Two-parters and recap-heavy serials fall under this and
/// stay undecided.
pub const MARGIN: f64 = 2.0;

/// A name weighs this many times an ordinary word.
const NAME_WEIGHT: f64 = 2.0;

/// Words shorter than this are dropped.
const MIN_WORD_LEN: usize = 3;

/// At most this many matched words are reported with a verdict.
const REPORTED_TERMS: usize = 8;

/// Function words and the stock vocabulary of episode synopses, which say
/// nothing about which episode this is.
const STOPWORDS: &[&str] = &[
    "about",
    "after",
    "again",
    "against",
    "all",
    "also",
    "and",
    "another",
    "any",
    "are",
    "back",
    "became",
    "because",
    "become",
    "becomes",
    "been",
    "before",
    "begin",
    "begins",
    "being",
    "between",
    "both",
    "but",
    "can",
    "cannot",
    "come",
    "comes",
    "could",
    "day",
    "did",
    "does",
    "down",
    "during",
    "each",
    "end",
    "ends",
    "episode",
    "even",
    "ever",
    "every",
    "find",
    "finds",
    "first",
    "for",
    "from",
    "get",
    "gets",
    "give",
    "gives",
    "goes",
    "going",
    "gone",
    "got",
    "had",
    "has",
    "have",
    "having",
    "help",
    "helps",
    "her",
    "here",
    "hers",
    "herself",
    "him",
    "himself",
    "his",
    "how",
    "into",
    "its",
    "itself",
    "just",
    "keep",
    "keeps",
    "last",
    "learn",
    "learns",
    "leave",
    "leaves",
    "left",
    "let",
    "lets",
    "like",
    "made",
    "make",
    "makes",
    "man",
    "many",
    "may",
    "meanwhile",
    "meet",
    "meets",
    "more",
    "most",
    "much",
    "must",
    "new",
    "next",
    "not",
    "now",
    "off",
    "old",
    "once",
    "one",
    "only",
    "other",
    "others",
    "our",
    "out",
    "over",
    "own",
    "part",
    "put",
    "puts",
    "same",
    "season",
    "see",
    "sees",
    "series",
    "set",
    "sets",
    "she",
    "should",
    "show",
    "since",
    "some",
    "soon",
    "still",
    "such",
    "take",
    "takes",
    "tell",
    "tells",
    "than",
    "that",
    "the",
    "their",
    "them",
    "themselves",
    "then",
    "there",
    "these",
    "they",
    "this",
    "those",
    "three",
    "through",
    "time",
    "too",
    "tries",
    "try",
    "turn",
    "turns",
    "two",
    "under",
    "until",
    "upon",
    "very",
    "want",
    "wants",
    "was",
    "way",
    "well",
    "were",
    "what",
    "when",
    "where",
    "which",
    "while",
    "who",
    "whom",
    "whose",
    "why",
    "will",
    "with",
    "without",
    "woman",
    "would",
    "yet",
    "you",
    "your",
];

/// One episode as TMDB describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EpisodeText {
    pub season: i64,
    pub episode: i64,
    pub name: Option<String>,
    pub overview: Option<String>,
}

/// The episodes of a `/tv/{id}/season/{n}` document with their names and
/// overviews. An episode with neither is kept (its slot exists) and scores
/// nothing.
pub fn season_texts(doc: &Value) -> Vec<EpisodeText> {
    let text = |v: &Value, key: &str| {
        v.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    doc.get("episodes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|e| {
            Some(EpisodeText {
                season: e.get("season_number").and_then(Value::as_i64)?,
                episode: e.get("episode_number").and_then(Value::as_i64)?,
                name: text(e, "name"),
                overview: text(e, "overview"),
            })
        })
        .collect()
}

/// The spoken text of an SRT or WebVTT document: cue numbers, timing lines,
/// the `WEBVTT` header, `NOTE`/`STYLE` blocks and inline tags (`<i>`,
/// `{\an8}`) removed, one cue line per line.
pub fn plain_text(subtitle: &str) -> String {
    let mut out = String::new();
    let mut skipping_block = false;
    for raw in subtitle.lines() {
        let line = raw.trim().trim_start_matches('\u{feff}');
        if line.is_empty() {
            skipping_block = false;
            continue;
        }
        if skipping_block {
            continue;
        }
        if line.starts_with("NOTE") || line == "STYLE" || line == "REGION" {
            skipping_block = true;
            continue;
        }
        if line.starts_with("WEBVTT")
            || line.contains("-->")
            || line.bytes().all(|b| b.is_ascii_digit())
        {
            continue;
        }
        let mut depth = 0usize;
        for c in line.chars() {
            match c {
                '<' | '{' => depth += 1,
                '>' | '}' => depth = depth.saturating_sub(1),
                c if depth == 0 => out.push(c),
                _ => {}
            }
        }
        out.push('\n');
    }
    out
}

/// Lowercased words of at least [`MIN_WORD_LEN`] characters, possessive
/// `'s` dropped, stopwords and bare numbers left out.
fn words(text: &str) -> impl Iterator<Item = String> + '_ {
    raw_words(text).filter_map(|w| weighable(&w.to_lowercase()))
}

/// Maximal alphanumeric runs, with a trailing possessive (`Mira's`) cut to
/// its stem.
fn raw_words(text: &str) -> impl Iterator<Item = &str> + '_ {
    text.split(|c: char| !(c.is_alphanumeric() || c == '\'' || c == '\u{2019}'))
        .map(|w| {
            let w = w.trim_matches(['\'', '\u{2019}']);
            w.strip_suffix("'s")
                .or_else(|| w.strip_suffix("\u{2019}s"))
                .unwrap_or(w)
        })
        .filter(|w| !w.is_empty())
}

fn weighable(lower: &str) -> Option<String> {
    let word: String = lower.chars().filter(|c| c.is_alphanumeric()).collect();
    (word.chars().count() >= MIN_WORD_LEN
        && !word.chars().all(|c| c.is_ascii_digit())
        && !STOPWORDS.contains(&word.as_str()))
    .then_some(word)
}

/// The weighable words of an episode's description, each with whether the
/// overview writes it as a name: capitalised somewhere other than at the
/// start of a sentence. (Episode names are title case throughout, so they
/// mark nothing.)
fn description_terms(ep: &EpisodeText) -> BTreeMap<String, bool> {
    let mut terms: BTreeMap<String, bool> = BTreeMap::new();
    for w in ep.name.as_deref().into_iter().flat_map(words) {
        terms.entry(w).or_insert(false);
    }
    let Some(overview) = ep.overview.as_deref() else {
        return terms;
    };
    for sentence in overview.split(['.', '!', '?', ':', ';', '\n']) {
        for (i, raw) in raw_words(sentence).enumerate() {
            let Some(word) = weighable(&raw.to_lowercase()) else {
                continue;
            };
            let name = i > 0 && raw.chars().next().is_some_and(char::is_uppercase);
            *terms.entry(word).or_insert(false) |= name;
        }
    }
    terms
}

/// One episode's score against a subtitle text.
#[derive(Debug, Clone, PartialEq)]
pub struct Scored {
    pub season: i64,
    pub episode: i64,
    /// Sum of the weights of the episode's description words found in the
    /// text.
    pub score: f64,
    /// The matched words, heaviest first, with whether each is a name.
    pub terms: Vec<(String, bool)>,
}

/// Every episode scored against `text` (already [`plain_text`]), best first;
/// ties keep listing order. Empty when the text is under [`MIN_TEXT_WORDS`]
/// or fewer than [`MIN_EPISODES`] episodes have a description.
pub fn rank_episodes(text: &str, episodes: &[EpisodeText]) -> Vec<Scored> {
    if raw_words(text).take(MIN_TEXT_WORDS).count() < MIN_TEXT_WORDS {
        return Vec::new();
    }
    let described: Vec<(&EpisodeText, BTreeMap<String, bool>)> =
        episodes.iter().map(|e| (e, description_terms(e))).collect();
    let n = described.iter().filter(|(_, t)| !t.is_empty()).count();
    if n < MIN_EPISODES {
        return Vec::new();
    }
    let mut df: HashMap<&str, usize> = HashMap::new();
    for (_, terms) in &described {
        for word in terms.keys() {
            *df.entry(word.as_str()).or_default() += 1;
        }
    }
    let spoken: BTreeSet<String> = words(text).collect();
    let mut scored: Vec<Scored> = described
        .iter()
        .map(|(ep, terms)| {
            let mut matched: Vec<(f64, String, bool)> = terms
                .iter()
                .filter(|(word, _)| spoken.contains(*word))
                .filter_map(|(word, name)| {
                    let seen = df[word.as_str()];
                    // A word most of the show's episodes use (the leads,
                    // the setting) says nothing about which one this is.
                    if seen * 2 > n {
                        return None;
                    }
                    let idf = ((n as f64 + 1.0) / seen as f64).ln();
                    let weight = if *name { idf * NAME_WEIGHT } else { idf };
                    Some((weight, word.clone(), *name))
                })
                .collect();
            matched.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
            Scored {
                season: ep.season,
                episode: ep.episode,
                score: matched.iter().map(|(w, _, _)| w).sum(),
                terms: matched.into_iter().map(|(_, w, name)| (w, name)).collect(),
            }
        })
        .collect();
    scored.sort_by(|a, b| b.score.total_cmp(&a.score));
    scored
}

/// The one episode a subtitle text clearly is.
#[derive(Debug, Clone, PartialEq)]
pub struct TextMatch {
    pub season: i64,
    pub episode: i64,
    pub score: f64,
    /// The next best episode's score (0 when nothing else matched a word).
    pub runner_up: f64,
    /// Up to eight of the matched words, heaviest first: what a person
    /// reading a flag checks the claim by.
    pub terms: Vec<String>,
}

/// The episode `text` clearly matches, or `None` when none does: the best
/// must match [`MIN_TERMS`] distinct words, [`MIN_NAMES`] of them names, and
/// score at least [`MARGIN`] times the runner-up.
pub fn clear_match(text: &str, episodes: &[EpisodeText]) -> Option<TextMatch> {
    let ranked = rank_episodes(text, episodes);
    let best = ranked.first()?;
    let runner_up = ranked.get(1).map_or(0.0, |s| s.score);
    let names = best.terms.iter().filter(|(_, name)| *name).count();
    if best.terms.len() < MIN_TERMS || names < MIN_NAMES || best.score < runner_up * MARGIN {
        return None;
    }
    Some(TextMatch {
        season: best.season,
        episode: best.episode,
        score: best.score,
        runner_up,
        terms: best
            .terms
            .iter()
            .take(REPORTED_TERMS)
            .map(|(w, _)| w.clone())
            .collect(),
    })
}

/// Whether a clear match contradicts the slot `(season, episode)` a file is
/// filed under: it names another episode, and the slot's own episode is in
/// the listing with enough of a description ([`MIN_TERMS`] weighable words)
/// that it could have won. A slot TMDB does not describe proves nothing by
/// losing.
pub fn contradicts(found: &TextMatch, slot: (i64, i64), episodes: &[EpisodeText]) -> bool {
    if (found.season, found.episode) == slot {
        return false;
    }
    episodes
        .iter()
        .find(|e| (e.season, e.episode) == slot)
        .is_some_and(|e| description_terms(e).len() >= MIN_TERMS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn fixture() -> Value {
        serde_json::from_str(include_str!("../tests/fixtures/tmdb-episode-text.json"))
            .expect("episode text fixture parses")
    }

    fn episodes() -> Vec<EpisodeText> {
        season_texts(&fixture()["season"])
    }

    /// A fixture subtitle, as its plain text.
    fn subtitle(key: &str) -> String {
        plain_text(fixture()["subtitles"][key].as_str().expect("subtitle"))
    }

    #[test]
    fn plain_text_drops_timing_numbers_tags_and_notes() {
        let srt = "\u{feff}1\r\n00:00:01,000 --> 00:00:02,500\r\n<i>Hello,</i> {\\an8}Mira.\r\n\r\n\
                   2\r\n00:00:03,000 --> 00:00:04,000\r\n- Who's there?\r\n- 42\r\n";
        assert_eq!(plain_text(srt), "Hello, Mira.\n- Who's there?\n- 42\n");
        let vtt = "WEBVTT\n\nNOTE made by a tool\nsecond note line\n\nSTYLE\n::cue { color: red }\n\n\
                   intro\n00:01.000 --> 00:02.000 align:start\nGood <b>morning</b>.\n";
        assert_eq!(plain_text(vtt), "intro\nGood morning.\n");
    }

    #[test]
    fn season_texts_keep_undescribed_slots() {
        let eps = season_texts(&json!({"episodes": [
            {"season_number": 1, "episode_number": 1, "name": "Pilot", "overview": "  "},
            {"season_number": 1, "episode_number": 2},
            {"episode_number": 3, "name": "no season"},
        ]}));
        assert_eq!(eps.len(), 2);
        assert_eq!(eps[0].name.as_deref(), Some("Pilot"));
        assert_eq!(
            (eps[0].overview.as_deref(), eps[1].name.as_deref()),
            (None, None)
        );
    }

    #[test]
    fn names_are_words_capitalised_inside_a_sentence() {
        let terms = description_terms(&EpisodeText {
            season: 1,
            episode: 1,
            name: Some("The Lighthouse".into()),
            overview: Some("Trapped by the tide, Mira asks Captain Oduya's crew for help.".into()),
        });
        assert_eq!(terms.get("mira"), Some(&true));
        assert_eq!(terms.get("oduya"), Some(&true));
        // Sentence-initial and title words are not marked; stopwords and
        // short words are not terms at all.
        assert_eq!(terms.get("trapped"), Some(&false));
        assert_eq!(terms.get("lighthouse"), Some(&false));
        assert_eq!(terms.get("tide"), Some(&false));
        assert!(!terms.contains_key("help") && !terms.contains_key("the"));
    }

    #[test]
    fn the_episode_whose_names_are_spoken_wins_clearly() {
        let eps = episodes();
        for (key, want) in [("s01e02", (1, 2)), ("s01e04", (1, 4))] {
            let found = clear_match(&subtitle(key), &eps).unwrap_or_else(|| panic!("{key}"));
            assert_eq!((found.season, found.episode), want, "{key}");
            assert!(found.score >= found.runner_up * MARGIN);
            assert!(found.terms.len() >= MIN_TERMS);
        }
        let found = clear_match(&subtitle("s01e02"), &eps).unwrap();
        assert!(
            found.terms.contains(&"oduya".to_string()),
            "{:?}",
            found.terms
        );
        // The leads, in every overview, are never among the evidence.
        assert!(!found.terms.contains(&"mira".to_string()));
    }

    #[test]
    fn a_two_parter_or_generic_dialogue_decides_nothing() {
        let eps = episodes();
        // Parts one and two share their names: both score, neither clearly.
        let ranked = rank_episodes(&subtitle("two_parter"), &eps);
        let top: BTreeSet<(i64, i64)> = ranked[..2].iter().map(|s| (s.season, s.episode)).collect();
        assert_eq!(top, BTreeSet::from([(1, 5), (1, 6)]));
        assert_eq!(clear_match(&subtitle("two_parter"), &eps), None);
        // Dialogue naming nobody.
        assert_eq!(clear_match(&subtitle("generic"), &eps), None);
    }

    #[test]
    fn too_little_text_or_too_few_described_episodes_is_not_judged() {
        let eps = episodes();
        let short: String = subtitle("s01e02")
            .lines()
            .take(3)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rank_episodes(&short, &eps).is_empty());
        assert_eq!(clear_match(&short, &eps), None);
        assert!(rank_episodes(&subtitle("s01e02"), &eps[..3]).is_empty());
        assert!(rank_episodes(&subtitle("s01e02"), &[]).is_empty());
    }

    #[test]
    fn a_clear_match_contradicts_only_a_described_other_slot() {
        let mut eps = episodes();
        let found = clear_match(&subtitle("s01e02"), &eps).unwrap();
        assert!(!contradicts(&found, (1, 2), &eps));
        assert!(contradicts(&found, (1, 1), &eps));
        // A slot outside the listing, or one TMDB does not describe.
        assert!(!contradicts(&found, (3, 1), &eps));
        eps[0].overview = None;
        assert!(!contradicts(&found, (1, 1), &eps));
    }
}
