//! The request parser: a plain-language ask becomes hard filters plus the
//! residual soft text. Deterministic token matching, no model: a filter the
//! parser reports is one the engine enforces exactly, so every rule here errs
//! toward the stricter reading ("under 90 minutes" is < 90, "before 2000" is
//! <= 1999) and toward leaving a word in the soft text when unsure.
//!
//! Phases run in a fixed order, each consuming the tokens it understood:
//! "like <title>" anchors, watched / owned phrases, certifications, decades,
//! runtimes, years, people, then genres / tones / kinds / languages with
//! negation. Whatever is left, minus filler, is the soft text.

use std::collections::HashMap;
use std::sync::OnceLock;

use serde_json::{Value, json};

use super::lexicon::{
    ACCLAIM, COMPARATIVES, CONCEPTS, Concept, Genre, Kind, OBSCURE, POPULAR, severity_label,
};
use super::text;

/// A catalog title the request named.
#[derive(Clone, Debug, PartialEq)]
pub struct TitleRef {
    /// Position in the index the catalog resolved against.
    pub doc: u32,
    pub tmdb_id: i64,
    pub kind: Kind,
    pub title: String,
    pub year: Option<i32>,
    pub runtime: Option<u32>,
    pub votes: u32,
    /// False when found through typo tolerance.
    pub exact: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PersonRef {
    pub idx: u32,
    pub name: String,
}

/// What the parser needs to know about the catalog. Keys are
/// [`text::squash`]ed.
pub trait Catalog {
    /// The best-known title with exactly this key.
    fn title(&self, key: &str) -> Option<TitleRef>;
    /// A well-known title within a typo of this key.
    fn title_fuzzy(&self, key: &str) -> Option<TitleRef>;
    /// A credited person by full name. Uncued (no "with", "starring", "by"
    /// before the name) only people of some standing match, so that two
    /// ordinary words are not read as an obscure actor.
    fn person(&self, key: &str, cued: bool) -> Option<PersonRef>;
    fn person_fuzzy(&self, key: &str) -> Option<PersonRef>;
    /// The one famous person this surname means ("spielberg"), if any.
    fn surname(&self, token: &str) -> Option<PersonRef>;
    /// In how many titles' text the word occurs; 0 marks a likely typo.
    fn word_df(&self, token: &str) -> u32;
}

/// How the quality / popularity prior should lean.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Prior {
    #[default]
    Default,
    /// "best", "acclaimed": rating matters more.
    Acclaim,
    /// "blockbuster", "popular": vote count matters more.
    Popular,
    /// "hidden gem", "underrated": well rated but not widely seen.
    Obscure,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Parsed {
    // ---- hard filters ----
    pub runtime_min: Option<u32>,
    pub runtime_max: Option<u32>,
    pub year_min: Option<i32>,
    pub year_max: Option<i32>,
    pub kind: Option<Kind>,
    /// Every one of these is required.
    pub genres: Vec<Genre>,
    pub genres_not: Vec<Genre>,
    /// Certification bounds on the parental severity scale.
    pub cert_min: Option<u8>,
    pub cert_max: Option<u8>,
    pub owned: Option<bool>,
    /// Some(false): not yet watched by the asking member(s).
    pub watched: Option<bool>,
    pub langs: Vec<&'static str>,
    pub langs_not: Vec<&'static str>,
    pub people: Vec<PersonRef>,
    /// "like <title>" anchors; never returned themselves.
    pub like: Vec<TitleRef>,
    // ---- soft ----
    /// The request names this title: it leads when it passes the filters.
    pub title: Option<TitleRef>,
    /// Tone / theme / plot words for the embedder and the lexical match.
    pub soft: String,
    /// Genre leanings from tone words; negative for "less scary".
    pub lean: Vec<(Genre, f32)>,
    pub keywords: Vec<&'static str>,
    pub keywords_not: Vec<&'static str>,
    /// Words after a negation that are not in the lexicon ("no clowns").
    pub avoid_terms: Vec<String>,
    pub prior: Prior,
}

impl Parsed {
    pub fn has_hard_filter(&self) -> bool {
        self.runtime_min.is_some()
            || self.runtime_max.is_some()
            || self.year_min.is_some()
            || self.year_max.is_some()
            || self.kind.is_some()
            || !self.genres.is_empty()
            || !self.genres_not.is_empty()
            || self.cert_min.is_some()
            || self.cert_max.is_some()
            || self.owned.is_some()
            || self.watched.is_some()
            || !self.langs.is_empty()
            || !self.langs_not.is_empty()
            || !self.people.is_empty()
    }

    /// Nothing to rank by but quality: no soft text, tone, anchor or title.
    pub fn is_filter_only(&self) -> bool {
        self.soft.is_empty()
            && self.lean.is_empty()
            && self.keywords.is_empty()
            && self.like.is_empty()
            && self.title.is_none()
    }

    /// The `parsed` object of the /search answer: only what was understood.
    pub fn to_json(&self) -> Value {
        let mut o = serde_json::Map::new();
        let mut put = |k: &str, v: Value| {
            o.insert(k.to_string(), v);
        };
        if self.runtime_min.is_some() || self.runtime_max.is_some() {
            put(
                "runtime",
                json!({ "min": self.runtime_min, "max": self.runtime_max }),
            );
        }
        if self.year_min.is_some() || self.year_max.is_some() {
            put(
                "year",
                json!({ "min": self.year_min, "max": self.year_max }),
            );
        }
        if let Some(k) = self.kind {
            put("kind", json!(k.as_str()));
        }
        let genres = |gs: &[Genre]| -> Value {
            gs.iter()
                .map(|g| json!({ "name": g.label(), "ids": g.ids() }))
                .collect()
        };
        if !self.genres.is_empty() {
            put("genres", genres(&self.genres));
        }
        if !self.genres_not.is_empty() {
            put("genres_not", genres(&self.genres_not));
        }
        if self.cert_min.is_some() || self.cert_max.is_some() {
            put(
                "certification",
                json!({
                    "min": self.cert_min.map(severity_label),
                    "max": self.cert_max.map(severity_label),
                }),
            );
        }
        if let Some(owned) = self.owned {
            put("owned", json!(owned));
        }
        if let Some(watched) = self.watched {
            put("watched", json!(watched));
        }
        if !self.langs.is_empty() {
            put("languages", json!(self.langs));
        }
        if !self.langs_not.is_empty() {
            put("languages_not", json!(self.langs_not));
        }
        if !self.people.is_empty() {
            put(
                "people",
                self.people.iter().map(|p| json!(p.name)).collect(),
            );
        }
        let title = |t: &TitleRef| json!({ "tmdb_id": t.tmdb_id, "kind": t.kind.as_str(), "title": t.title });
        if !self.like.is_empty() {
            put("like", self.like.iter().map(title).collect());
        }
        if let Some(t) = &self.title {
            put("title", title(t));
        }
        if !self.soft.is_empty() {
            put("soft", json!(self.soft));
        }
        if !self.lean.is_empty() {
            put(
                "tone",
                self.lean
                    .iter()
                    .map(|(g, w)| json!({ "genre": g.label(), "weight": w }))
                    .collect(),
            );
        }
        if !self.avoid_terms.is_empty() {
            put("avoid", json!(self.avoid_terms));
        }
        match self.prior {
            Prior::Default => {}
            Prior::Acclaim => put("prior", json!("acclaimed")),
            Prior::Popular => put("prior", json!("popular")),
            Prior::Obscure => put("prior", json!("lesser-known")),
        }
        Value::Object(o)
    }
}

/// What "recent", "old" and "short" mean in numbers. One place, so the
/// product can tune them without touching the grammar.
pub mod defaults {
    /// "short", "quick".
    pub const SHORT_MAX: u32 = 90;
    /// "short film", "shorts".
    pub const SHORT_FILM_MAX: u32 = 40;
    /// "not too long".
    pub const NOT_LONG_MAX: u32 = 120;
    /// "long movie".
    pub const LONG_MIN: u32 = 150;
    /// "recent": this many years back, inclusive.
    pub const RECENT_YEARS: i32 = 5;
    /// "new", "latest".
    pub const NEW_YEARS: i32 = 2;
    /// "modern".
    pub const MODERN_FROM: i32 = 2010;
    /// "old", "older".
    pub const OLD_UNTIL: i32 = 1989;
    /// "golden age", "vintage".
    pub const VINTAGE_UNTIL: i32 = 1969;
}

enum Entry {
    Concept(&'static Concept),
    Prior(Prior),
}

/// Every lexicon phrase by its first token, longest first.
fn phrase_table() -> &'static HashMap<&'static str, Vec<(Vec<&'static str>, Entry)>> {
    static TABLE: OnceLock<HashMap<&'static str, Vec<(Vec<&'static str>, Entry)>>> =
        OnceLock::new();
    TABLE.get_or_init(|| {
        let mut map: HashMap<&'static str, Vec<(Vec<&'static str>, Entry)>> = HashMap::new();
        let mut add = |phrase: &'static str, entry: Entry| {
            let toks: Vec<&'static str> = phrase.split(' ').collect();
            map.entry(toks[0]).or_default().push((toks, entry));
        };
        for c in CONCEPTS {
            for p in c.phrases {
                add(p, Entry::Concept(c));
            }
        }
        for (table, prior) in [
            (ACCLAIM, Prior::Acclaim),
            (POPULAR, Prior::Popular),
            (OBSCURE, Prior::Obscure),
        ] {
            for p in table {
                add(p, Entry::Prior(prior));
            }
        }
        for v in map.values_mut() {
            v.sort_by_key(|(toks, _)| std::cmp::Reverse(toks.len()));
        }
        map
    })
}

/// Single-word lexicon phrases, for typo repair ("commedy", "thiller").
fn single_words() -> &'static Vec<(&'static str, &'static Concept)> {
    static WORDS: OnceLock<Vec<(&'static str, &'static Concept)>> = OnceLock::new();
    WORDS.get_or_init(|| {
        CONCEPTS
            .iter()
            .flat_map(|c| c.phrases.iter().map(move |p| (*p, c)))
            .filter(|(p, _)| !p.contains(' ') && p.len() >= 5)
            .collect()
    })
}

#[derive(Clone, Copy, PartialEq)]
enum Neg {
    /// "no", "not", "nothing": excludes.
    Hard,
    /// "less", "not as": only steers ranking.
    Soft,
}

#[derive(Clone, Copy, PartialEq)]
enum Cmp {
    Max,
    /// Strictly below: "under", "less than".
    Below,
    Min,
    /// Strictly above: "over", "more than".
    Above,
    About,
}

struct Parser<'a> {
    toks: Vec<String>,
    /// No separator between this token and the one before ("90" + "s").
    glued: Vec<bool>,
    used: Vec<bool>,
    /// Tone words: understood, but left in the soft text.
    seen: Vec<bool>,
    cat: &'a dyn Catalog,
    now_year: i32,
    out: Parsed,
}

/// Parse `query` against `cat`. `now_year` anchors "recent" and "new".
pub fn parse(query: &str, cat: &dyn Catalog, now_year: i32) -> Parsed {
    let whole = text::squash(query);
    let named = (!whole.is_empty()).then(|| cat.title(&whole)).flatten();
    let mut p = Parser::new(query, cat, now_year);
    p.run();
    let mut out = p.out;
    if let Some(t) = named {
        // The whole request is a catalog title. "Scary Movie" and "Home
        // Alone" are titles first; a lone word that is also a genre or filter
        // ("thriller") stays a filter unless the title is a famous one.
        let filtered = out.has_hard_filter() || !out.like.is_empty();
        let famous = t.votes
            >= if text::words(query).len() > 1 {
                150
            } else {
                2000
            };
        if !filtered {
            out.title = Some(t);
        } else if famous {
            return Parsed {
                title: Some(t),
                soft: text::words(query).join(" "),
                ..Parsed::default()
            };
        }
    }
    out
}

const FILLER: &[&str] = &[
    "something",
    "anything",
    "somethin",
    "sth",
    "smth",
    "a",
    "an",
    "the",
    "some",
    "any",
    "we",
    "i",
    "us",
    "me",
    "my",
    "our",
    "want",
    "wanna",
    "wants",
    "wanted",
    "need",
    "to",
    "watch",
    "watching",
    "see",
    "find",
    "looking",
    "look",
    "for",
    "give",
    "get",
    "recommend",
    "recommendation",
    "recommendations",
    "recommended",
    "suggest",
    "suggestion",
    "suggestions",
    "please",
    "pls",
    "plz",
    "can",
    "could",
    "you",
    "would",
    "should",
    "id",
    "wed",
    "tonight",
    "today",
    "now",
    "this",
    "evening",
    "weekend",
    "that",
    "thats",
    "which",
    "is",
    "are",
    "be",
    "with",
    "and",
    "or",
    "but",
    "of",
    "in",
    "on",
    "from",
    "about",
    "one",
    "ones",
    "thing",
    "things",
    "stuff",
    "kind",
    "kinda",
    "sort",
    "sorta",
    "type",
    "maybe",
    "just",
    "really",
    "very",
    "pretty",
    "quite",
    "bit",
    "little",
    "im",
    "were",
    "mood",
    "feel",
    "feeling",
    "hey",
    "hi",
    "hello",
    "ok",
    "okay",
    "what",
    "whats",
    "whatever",
    "got",
    "have",
    "has",
    "pick",
    "picks",
    "ideas",
    "idea",
    "options",
    "option",
    "titles",
    "title",
    "also",
    "ideally",
    "preferably",
    "though",
    "too",
    "so",
    "more",
    "most",
    "lets",
    "let",
    "do",
    "does",
    "there",
    "where",
    "who",
    "its",
    "it",
    "show",
    "tell",
    "search",
    "set",
    "featuring",
    "involving",
    "themed",
    "based",
    "vibe",
    "vibes",
    "ish",
    "type",
    "style",
    "all",
    "both",
    "either",
    "night",
    "put",
    "play",
    "by",
    "at",
    "if",
    "possible",
    "than",
    "as",
    "not",
    "no",
    "only",
    "ones",
    "will",
    "them",
    "they",
    "he",
    "she",
    "enjoy",
    "nice",
    "fancy",
    "after",
    "how",
    "other",
    "such",
    "bunch",
    "few",
    "lot",
    "lots",
    "plenty",
    "tho",
    "yet",
    "still",
    "ever",
    "been",
];

/// Common words that open place names; "new" before these is not recency.
const NEW_PLACES: &[&str] = &[
    "york",
    "zealand",
    "orleans",
    "jersey",
    "mexico",
    "year",
    "years",
    "england",
    "hampshire",
    "world",
    "girl",
    "hope",
    "kid",
    "moon",
    "guy",
    "neighbor",
    "neighbors",
    "neighbour",
];

impl<'a> Parser<'a> {
    fn new(query: &str, cat: &'a dyn Catalog, now_year: i32) -> Self {
        let folded = text::fold(query)
            .replace('<', " under ")
            .replace('>', " over ");
        let mut toks: Vec<String> = Vec::new();
        let mut glued = Vec::new();
        // 0 separator, 1 letters, 2 digits.
        let mut prev = 0u8;
        let chars: Vec<char> = folded.chars().collect();
        for (i, &c) in chars.iter().enumerate() {
            let decimal_point =
                c == '.' && prev == 2 && chars.get(i + 1).is_some_and(|n| n.is_ascii_digit());
            let class = if c.is_ascii_digit() || decimal_point {
                2
            } else if c.is_alphanumeric() {
                1
            } else {
                0
            };
            if class != 0 {
                if class == prev {
                    toks.last_mut().expect("prev != 0").push(c);
                } else {
                    toks.push(c.to_string());
                    glued.push(prev != 0);
                }
            }
            prev = class;
        }
        let n = toks.len();
        Parser {
            toks,
            glued,
            used: vec![false; n],
            seen: vec![false; n],
            cat,
            now_year,
            out: Parsed::default(),
        }
    }

    fn run(&mut self) {
        self.anchors();
        self.membership();
        self.certification();
        self.decades();
        self.runtime();
        self.years();
        self.recency();
        self.people();
        self.concepts();
        self.finish();
    }

    // ---- token helpers ----------------------------------------------------

    fn tok(&self, i: usize) -> &str {
        self.toks.get(i).map_or("", String::as_str)
    }

    fn free(&self, i: usize) -> bool {
        i < self.toks.len() && !self.used[i] && !self.seen[i]
    }

    /// The phrase's token count when it sits at `i` on unconsumed tokens.
    fn at(&self, i: usize, phrase: &str) -> Option<usize> {
        let mut n = 0;
        for (k, w) in phrase.split(' ').enumerate() {
            if !self.free(i + k) || self.toks[i + k] != w {
                return None;
            }
            n = k + 1;
        }
        Some(n)
    }

    /// The longest of `phrases` at `i`.
    fn at_any(&self, i: usize, phrases: &[&str]) -> Option<usize> {
        phrases.iter().filter_map(|p| self.at(i, p)).max()
    }

    /// The longest of `phrases` ending just before `end`.
    fn before_any(&self, end: usize, phrases: &[&str]) -> Option<usize> {
        phrases
            .iter()
            .filter_map(|p| {
                let n = p.split(' ').count();
                (n <= end).then(|| self.at(end - n, p)).flatten()
            })
            .max()
    }

    fn take(&mut self, i: usize, n: usize) {
        for u in &mut self.used[i..(i + n).min(self.toks.len())] {
            *u = true;
        }
    }

    /// First position where one of `phrases` matches, with its length.
    fn find_any(&self, phrases: &[&str]) -> Option<(usize, usize)> {
        (0..self.toks.len()).find_map(|i| self.at_any(i, phrases).map(|n| (i, n)))
    }

    fn key(&self, from: usize, to: usize) -> String {
        text::squash(&self.toks[from..to].join(" "))
    }

    // ---- "like <title>" ---------------------------------------------------

    fn anchors(&mut self) {
        const TRIGGERS: &[&str] = &[
            "similar to",
            "in the vein of",
            "along the lines of",
            "reminds me of",
            "reminiscent of",
            "in the style of",
            "same vibe as",
            "same vibes as",
            "same feel as",
            "a la",
            "something like",
            "movies like",
            "movie like",
            "films like",
            "film like",
            "shows like",
            "show like",
            "stuff like",
            "more like",
            "anything like",
            "kind of like",
            "sort of like",
            "comparable to",
            "if we liked",
            "if i liked",
            "we liked",
            "i liked",
            "we loved",
            "i loved",
            "fans of",
            "like",
        ];
        // "we'd like a comedy": the verb, not a comparison.
        const VERB_BEFORE: &[&str] = &[
            "i", "id", "we", "wed", "would", "you", "they", "dont", "didnt", "really", "feel",
            "feels", "looks", "seems", "kids", "might", "will", "to", "who", "that", "do",
            "always", "also",
        ];
        const STOPS: &[&str] = &[
            "but", "only", "except", "with", "without", "that", "thats", "for", "under", "over",
            "from", "we", "i", "which", "though", "just", "minus", "however", "not", "less",
            "more", "set", "starring",
        ];
        let mut i = 0;
        while i < self.toks.len() {
            let Some(n) = self.at_any(i, TRIGGERS) else {
                i += 1;
                continue;
            };
            if n == 1 && i > 0 && VERB_BEFORE.contains(&self.tok(i - 1)) {
                i += 1;
                continue;
            }
            let start = i + n;
            let mut end = start;
            if let Some((len, t)) = self.title_span(start, STOPS) {
                self.out.like.push(t);
                end = start + len;
                // "like Alien or Predator", "Alien meets Jaws".
                while matches!(self.tok(end), "or" | "and" | "meets" | "crossed") {
                    let Some((len, t)) = self.title_span(end + 1, STOPS) else {
                        break;
                    };
                    // A second title must be a known one: "and funny" is not.
                    if !t.exact || t.votes < 100 {
                        break;
                    }
                    self.out.like.push(t);
                    end += 1 + len;
                }
                self.take(i, end - i);
            }
            i = end.max(i + 1);
        }
    }

    /// The longest run of tokens from `start` that names a catalog title:
    /// exact keys first (titles contain "with", "for", "but"), then a typo'd
    /// one up to the first word that usually ends a title mention.
    fn title_span(&self, start: usize, stops: &[&str]) -> Option<(usize, TitleRef)> {
        let limit = (start + 8).min(self.toks.len());
        for end in (start + 1..=limit).rev() {
            if !(start..end).all(|k| self.free(k)) {
                continue;
            }
            if let Some(t) = self.cat.title(&self.key(start, end))
                && t.votes >= 20
            {
                return Some((end - start, t));
            }
        }
        let stop = (start..limit)
            .find(|&k| !self.free(k) || stops.contains(&self.tok(k)))
            .unwrap_or(limit);
        for end in (start + 1..=stop).rev() {
            let key = self.key(start, end);
            if key.len() >= 5
                && let Some(t) = self.cat.title_fuzzy(&key)
            {
                return Some((end - start, t));
            }
        }
        None
    }

    // ---- watched / owned --------------------------------------------------

    fn membership(&mut self) {
        const SUBJECT: &[&str] = &[
            "we",
            "i",
            "that",
            "which",
            "weve",
            "ive",
            "the",
            "kids",
            "family",
            "of",
            "us",
            "none",
            "nobody",
            "noone",
            "one",
            "no",
            "any",
            "anyone",
            "ones",
            "stuff",
            "things",
            "titles",
            "something",
            "anything",
            "and",
            "but",
            "ours",
            "they",
            "theyve",
        ];
        const NOT_OWNED: &[&str] = &[
            "dont own",
            "do not own",
            "dont have",
            "do not have",
            "dont already have",
            "dont already own",
            "dont yet own",
            "dont yet have",
            "havent got",
            "not in our library",
            "not in the library",
            "not in my library",
            "not in library",
            "isnt in our library",
            "isnt in the library",
            "arent in our library",
            "not yet in our library",
            "not already in our library",
            "not owned",
            "unowned",
            "missing from our library",
            "missing from the library",
            "outside our library",
            "to add",
            "to download",
            "to request",
            "to buy",
            "to grab",
            "to acquire",
            "worth adding",
            "should add",
            "could add",
            "we should get",
            "add to our library",
            "add to the library",
            "to add to our library",
            "to add to the library",
            "not on plex",
            "not on the server",
            "not on our server",
            "new additions",
            "dont own yet",
            "dont have yet",
            "not in our collection",
            "not in my collection",
            "we lack",
            "we are missing",
            "were missing",
        ];
        const OWNED: &[&str] = &[
            "we own",
            "i own",
            "we already own",
            "we have",
            "we already have",
            "weve got",
            "ive got",
            "we got",
            "i have",
            "in our library",
            "in my library",
            "in the library",
            "in library",
            "in our collection",
            "in my collection",
            "in the collection",
            "on our server",
            "on the server",
            "on my server",
            "on our plex",
            "on plex",
            "on the nas",
            "already downloaded",
            "downloaded",
            "that we have",
            "already have",
            "already own",
            "from our library",
            "from the library",
            "from my library",
            "from our collection",
            "our library",
            "my library",
            "available now",
            "owned",
            "ready to watch",
            "we can watch right now",
            "on hand",
            "that we own",
            "weve already got",
            "on the shelf",
            "we already got",
            "from what we have",
            "from what we own",
            "out of what we have",
            "out of what we own",
            "of ours",
        ];
        const UNWATCHED: &[&str] = &[
            "unwatched",
            "unseen",
            "new to us",
            "new to me",
            "new for us",
            "new for me",
            "first watch",
            "first time watch",
            "first time viewing",
            "yet to see",
            "yet to watch",
            "still need to watch",
            "still need to see",
            "not seen",
            "never seen",
            "not watched",
            "never watched",
            "not yet seen",
            "not yet watched",
            "havent gotten to",
            "havent got to",
            "havent got round to",
            "missed",
            "havent gotten around to",
            "new to the family",
            "fresh to us",
            "none of us have seen",
            "none of us has seen",
            "nobody has seen",
            "no one has seen",
            "noone has seen",
            "none of us have watched",
            "nobody has watched",
            "no one has watched",
            "nobody here has seen",
            "neither of us has seen",
            "neither of us have seen",
        ];
        const WATCHED: &[&str] = &[
            "rewatch",
            "re watch",
            "rewatchable",
            "watch again",
            "see again",
            "seen before",
            "weve seen",
            "we have seen",
            "already seen",
            "already watched",
            "we watched",
            "ive seen",
            "i watched",
            "weve watched",
            "ive watched",
            "to revisit",
            "revisit",
            "weve already seen",
            "weve already watched",
            "ive already seen",
            "we saw",
            "watched before",
            "i have seen",
            "i saw",
            "old favorite",
            "old favourite",
            "old favorites",
            "old favourites",
        ];
        const NEGATOR: &[&str] = &[
            "havent",
            "have not",
            "hasnt",
            "has not",
            "didnt",
            "did not",
            "never",
            "aint",
            "havnt",
            "hadnt",
            "have never",
            "has never",
            "havent ever",
            "not",
        ];
        const BETWEEN: &[&str] = &["yet", "ever", "already", "all", "both", "actually", "even"];
        const SEE: &[&str] = &["seen", "watched", "watch", "see", "caught", "viewed", "saw"];

        // "haven't seen", "has never watched", "didn't see".
        for i in 0..self.toks.len() {
            let Some(n) = self.at_any(i, NEGATOR) else {
                continue;
            };
            let mut j = i + n;
            while BETWEEN.contains(&self.tok(j)) && j < i + n + 2 {
                j += 1;
            }
            if self.free(j) && SEE.contains(&self.tok(j)) {
                // "not seen" needs no subject; a bare "not watch" is not this.
                if self.tok(i) == "not" && !matches!(self.tok(j), "seen" | "watched") {
                    continue;
                }
                let mut end = j + 1;
                while matches!(self.tok(end), "yet" | "before" | "already") {
                    end += 1;
                }
                self.take(i, end - i);
                self.take_subject(i, SUBJECT);
                self.out.watched = Some(false);
            }
        }
        for (table, value) in [(UNWATCHED, false), (WATCHED, true)] {
            while let Some((i, n)) = self.find_any(table) {
                // "new to us" can also follow "something".
                self.take(i, n);
                self.take_subject(i, SUBJECT);
                self.out.watched.get_or_insert(value);
            }
        }
        for (table, value) in [(NOT_OWNED, false), (OWNED, true)] {
            while let Some((i, n)) = self.find_any(table) {
                self.take(i, n);
                let mut end = i + n;
                while matches!(self.tok(end), "yet" | "already" | "currently") {
                    self.take(end, 1);
                    end += 1;
                }
                self.take_subject(i, SUBJECT);
                self.out.owned.get_or_insert(value);
            }
        }
    }

    /// Consume the subject words leading up to a phrase ("that none of us").
    fn take_subject(&mut self, i: usize, subject: &[&str]) {
        let mut k = i;
        while k > 0 && self.free(k - 1) && subject.contains(&self.tok(k - 1)) {
            k -= 1;
            self.take(k, 1);
        }
    }

    // ---- certification ----------------------------------------------------

    fn certification(&mut self) {
        const CEIL_AFTER: &[&str] = &[
            "or under",
            "or below",
            "or lower",
            "or less",
            "and under",
            "and below",
            "and lower",
            "or younger",
            "or milder",
            "max",
            "maximum",
            "at most",
            "at the most",
            "tops",
            "or tamer",
            "or gentler",
            "or softer",
            "or cleaner",
        ];
        const CEIL_BEFORE: &[&str] = &[
            "up to",
            "max",
            "maximum",
            "no higher than",
            "nothing above",
            "nothing over",
            "at most",
            "not above",
            "no more than",
            "nothing higher than",
            "capped at",
            "nothing rated above",
            "nothing rated higher than",
            "not over",
            "no worse than",
            "nothing worse than",
            "nothing stronger than",
        ];
        const EXCLUDE_BEFORE: &[&str] = &[
            "no",
            "not",
            "nothing",
            "non",
            "not rated",
            "nothing rated",
            "no rated",
            "isnt",
            "isnt rated",
            "arent rated",
            "not an",
            "not a",
        ];
        const FLOOR_AFTER: &[&str] = &["or above", "or higher", "and above", "and up", "or over"];
        let mut i = 0;
        while i < self.toks.len() {
            let Some((sev, n)) = self.rating_at(i) else {
                i += 1;
                continue;
            };
            let (mut start, mut end) = (i, i + n);
            // "rated PG", "PG rated", "PG-rated", "a PG rating".
            let rated_before = self.before_any(start, &["rated", "rating", "certificate", "cert"]);
            let rated_after = self.at_any(end, &["rated", "rating", "ratings", "certificate"]);
            // A bare "g" or "r" is a letter, not a rating.
            if n == 1
                && matches!(self.tok(i), "g" | "r")
                && rated_before.is_none()
                && rated_after.is_none()
            {
                i += 1;
                continue;
            }
            start -= rated_before.unwrap_or(0);
            end += rated_after.unwrap_or(0);
            if let Some(k) = self.at_any(end, CEIL_AFTER) {
                end += k;
                self.out.cert_max = Some(self.out.cert_max.map_or(sev, |m| m.min(sev)));
            } else if let Some(k) = self.at_any(end, FLOOR_AFTER) {
                end += k;
                self.out.cert_min = Some(sev);
            } else if let Some(k) = self.before_any(start, CEIL_BEFORE) {
                start -= k;
                self.out.cert_max = Some(self.out.cert_max.map_or(sev, |m| m.min(sev)));
            } else if let Some(k) = self.before_any(start, EXCLUDE_BEFORE) {
                start -= k;
                // "nothing R-rated": everything milder.
                if sev > 0 {
                    let below = sev - 1;
                    self.out.cert_max = Some(self.out.cert_max.map_or(below, |m| m.min(below)));
                }
            } else {
                // "a PG-13 action movie" means that rating; the stricter reading.
                self.out.cert_min = Some(sev);
                self.out.cert_max = Some(self.out.cert_max.map_or(sev, |m| m.min(sev)));
            }
            self.take(start, end - start);
            i = end;
        }
        if let (Some(lo), Some(hi)) = (self.out.cert_min, self.out.cert_max)
            && lo > hi
        {
            self.out.cert_min = None;
        }
    }

    /// A certification at `i` on the severity scale, and its token count.
    fn rating_at(&self, i: usize) -> Option<(u8, usize)> {
        if !self.free(i) {
            return None;
        }
        let next = |k: usize| {
            if self.free(i + k) {
                self.tok(i + k)
            } else {
                ""
            }
        };
        Some(match (self.tok(i), next(1)) {
            ("pg", "13") => (2, 2),
            ("pg13", _) => (2, 1),
            ("pg", _) => (1, 1),
            ("nc", "17") => (4, 2),
            ("tv", "ma") => (3, 2),
            ("tv", "14") => (2, 2),
            ("tv", "pg") => (1, 2),
            ("tv", "g") => (0, 2),
            ("tv", "y") if next(2) == "7" && self.glued.get(i + 2) == Some(&true) => (1, 3),
            ("tv", "y7") => (1, 2),
            ("tv", "y") => (0, 2),
            ("g", _) => (0, 1),
            ("r", _) => (3, 1),
            _ => return None,
        })
    }

    // ---- decades and years ------------------------------------------------

    fn decades(&mut self) {
        const WORDS: &[(&str, i32)] = &[
            ("twenties", 1920),
            ("thirties", 1930),
            ("forties", 1940),
            ("fourties", 1940),
            ("fifties", 1950),
            ("sixties", 1960),
            ("seventies", 1970),
            ("eighties", 1980),
            ("nineties", 1990),
            ("ninties", 1990),
            ("noughties", 2000),
            ("aughts", 2000),
            ("naughties", 2000),
            ("oughts", 2000),
            ("teens", 2010),
            ("tens", 2010),
        ];
        let mut i = 0;
        while i < self.toks.len() {
            let mut hit: Option<(i32, usize)> = None;
            if self.free(i) {
                let t = self.tok(i);
                let plural = self.tok(i + 1) == "s" && self.glued.get(i + 1) == Some(&true);
                if plural && let Ok(n) = t.parse::<i32>() {
                    match t.len() {
                        // "90s"; "20s" and below read as this century.
                        2 if n % 10 == 0 => {
                            hit = Some((if n >= 30 { 1900 + n } else { 2000 + n }, 2));
                        }
                        4 if n % 10 == 0 && (1880..=2030).contains(&n) => hit = Some((n, 2)),
                        _ => {}
                    }
                } else if let Some(&(_, d)) = WORDS.iter().find(|(w, _)| *w == t) {
                    // "teens" is an audience unless a decade word surrounds it.
                    let decade_context =
                        i > 0 && matches!(self.tok(i - 1), "the" | "early" | "late" | "mid");
                    if !matches!(t, "teens" | "tens")
                        || (decade_context && self.tok(i.saturating_sub(2)) != "for")
                    {
                        hit = Some((d, 1));
                    }
                }
            }
            let Some((decade, n)) = hit else {
                i += 1;
                continue;
            };
            let (mut lo, mut hi) = (decade, decade + 9);
            let mut start = i;
            if start > 0 && self.tok(start - 1) == "the" {
                start -= 1;
            }
            match self.tok(start.wrapping_sub(1)) {
                "early" => (hi, start) = (decade + 3, start - 1),
                "mid" => (lo, hi, start) = (decade + 3, decade + 6, start - 1),
                "late" => (lo, start) = (decade + 6, start - 1),
                _ => {}
            }
            if start > 0 && self.tok(start - 1) == "the" {
                start -= 1;
            }
            let mut end = i + n;
            // "80s or 90s", "the 80s and 90s", "80s to the 90s": one span.
            if matches!(self.tok(end), "or" | "and" | "to" | "through" | "thru")
                && let Some(n2) =
                    (end + 1..end + 3).find_map(|k| self.decade_len(k).map(|n| (k, n)))
                && let Ok(d2) = self.decade_value(n2.0)
            {
                hi = hi.max(d2 + 9);
                lo = lo.min(d2);
                end = n2.0 + n2.1;
            }
            // "from the 80s" is the decade; "since the 80s" is open-ended.
            let bound = self
                .bound_before(start)
                .filter(|&(k, _)| !(k == 1 && self.tok(start - 1) == "from"));
            let (lo, hi) = match bound {
                Some((k, Cmp::Below)) => {
                    start -= k;
                    (None, Some(lo - 1))
                }
                Some((k, Cmp::Above)) => {
                    start -= k;
                    (Some(hi + 1), None)
                }
                Some((k, Cmp::Min)) => {
                    start -= k;
                    (Some(lo), None)
                }
                Some((k, Cmp::Max)) => {
                    start -= k;
                    (None, Some(hi))
                }
                _ => (Some(lo), Some(hi)),
            };
            start -= self
                .before_any(
                    start,
                    &[
                        "from",
                        "in",
                        "of",
                        "during",
                        "made in",
                        "released in",
                        "out of",
                        "set in",
                    ],
                )
                .unwrap_or(0);
            self.set_years(lo, hi);
            self.take(start, end - start);
            i = end;
        }
    }

    fn decade_len(&self, i: usize) -> Option<usize> {
        let plural = self.tok(i + 1) == "s" && self.glued.get(i + 1) == Some(&true);
        (self.free(i) && plural && self.tok(i).parse::<i32>().is_ok()).then_some(2)
    }

    fn decade_value(&self, i: usize) -> Result<i32, ()> {
        let n: i32 = self.tok(i).parse().map_err(|_| ())?;
        Ok(match self.tok(i).len() {
            2 if n >= 30 => 1900 + n,
            2 => 2000 + n,
            _ => n,
        })
    }

    /// A comparison word before a year or decade.
    fn bound_before(&self, start: usize) -> Option<(usize, Cmp)> {
        const TABLE: &[(&str, Cmp)] = &[
            ("before", Cmp::Below),
            ("pre", Cmp::Below),
            ("prior to", Cmp::Below),
            ("older than", Cmp::Below),
            ("earlier than", Cmp::Below),
            ("until", Cmp::Max),
            ("up to", Cmp::Max),
            ("through", Cmp::Max),
            ("no later than", Cmp::Max),
            ("not after", Cmp::Max),
            ("up until", Cmp::Max),
            ("or earlier", Cmp::Max),
            ("after", Cmp::Above),
            ("post", Cmp::Above),
            ("newer than", Cmp::Above),
            ("later than", Cmp::Above),
            ("since", Cmp::Min),
            ("from", Cmp::Min),
            ("not before", Cmp::Min),
            ("no earlier than", Cmp::Min),
            ("starting", Cmp::Min),
            ("starting from", Cmp::Min),
            ("made before", Cmp::Below),
            ("released before", Cmp::Below),
            ("made after", Cmp::Above),
            ("released after", Cmp::Above),
            ("made since", Cmp::Min),
            ("released since", Cmp::Min),
            ("nothing after", Cmp::Max),
            ("nothing before", Cmp::Min),
            ("nothing newer than", Cmp::Max),
            ("nothing older than", Cmp::Min),
            ("came out before", Cmp::Below),
            ("came out after", Cmp::Above),
        ];
        TABLE
            .iter()
            .filter_map(|&(p, c)| {
                let n = p.split(' ').count();
                (n <= start && self.at(start - n, p).is_some()).then_some((n, c))
            })
            .max_by_key(|&(n, _)| n)
    }

    fn set_years(&mut self, lo: Option<i32>, hi: Option<i32>) {
        if let Some(lo) = lo {
            self.out.year_min = Some(self.out.year_min.map_or(lo, |m| m.max(lo)));
        }
        if let Some(hi) = hi {
            self.out.year_max = Some(self.out.year_max.map_or(hi, |m| m.min(hi)));
        }
    }

    fn year_at(&self, i: usize) -> Option<i32> {
        let t = self.tok(i);
        if !self.free(i) || t.len() != 4 || self.glued[i] {
            return None;
        }
        // "2001s" was a decade; a letter glued after ("2049er") is not a year.
        if self.glued.get(i + 1) == Some(&true) {
            return None;
        }
        t.parse().ok().filter(|y| (1900..=2035).contains(y))
    }

    fn years(&mut self) {
        let mut i = 0;
        while i < self.toks.len() {
            let Some(y) = self.year_at(i) else {
                i += 1;
                continue;
            };
            let (mut start, mut end) = (i, i + 1);
            // "1990 to 2000", "between 1990 and 2000", "1990-2000".
            let second = [
                (1, ""),
                (2, "to"),
                (2, "and"),
                (2, "through"),
                (2, "until"),
                (2, "thru"),
            ]
            .iter()
            .find_map(|&(off, word)| {
                (off == 1 || self.tok(i + 1) == word)
                    .then(|| self.year_at(i + off))
                    .flatten()
                    .map(|y2| (y2, off))
            });
            if let Some((y2, off)) = second
                && y2 > y
            {
                end = i + off + 1;
                start -= self
                    .before_any(
                        start,
                        &[
                            "between",
                            "from",
                            "made between",
                            "released between",
                            "anywhere from",
                        ],
                    )
                    .unwrap_or(0);
                self.set_years(Some(y), Some(y2));
            } else {
                let (lo, hi) = match self.bound_before(start) {
                    Some((k, c)) => {
                        start -= k;
                        match c {
                            Cmp::Below => (None, Some(y - 1)),
                            Cmp::Max => (None, Some(y)),
                            Cmp::Above => (Some(y + 1), None),
                            // "from 1994" is that year; "since 1994" is open.
                            Cmp::Min
                                if self.tok(start) == "from"
                                    && self
                                        .at_any(
                                            end,
                                            &[
                                                "on",
                                                "onwards",
                                                "onward",
                                                "or later",
                                                "or newer",
                                                "and later",
                                                "and newer",
                                                "and up",
                                            ],
                                        )
                                        .is_none() =>
                            {
                                (Some(y), Some(y))
                            }
                            _ => (Some(y), None),
                        }
                    }
                    None => (Some(y), Some(y)),
                };
                let (mut lo, mut hi) = (lo, hi);
                if let Some(k) = self.at_any(
                    end,
                    &[
                        "or later",
                        "or newer",
                        "onwards",
                        "onward",
                        "and later",
                        "and newer",
                        "or after",
                        "and after",
                        "and up",
                        "on",
                    ],
                ) {
                    end += k;
                    (lo, hi) = (Some(y), None);
                } else if let Some(k) = self.at_any(
                    end,
                    &[
                        "or earlier",
                        "or older",
                        "or before",
                        "and earlier",
                        "and older",
                        "and before",
                    ],
                ) {
                    end += k;
                    (lo, hi) = (None, Some(y));
                }
                start -= self
                    .before_any(
                        start,
                        &[
                            "in",
                            "of",
                            "circa",
                            "released in",
                            "made in",
                            "came out in",
                            "year",
                            "the year",
                            "in the year",
                            "out in",
                        ],
                    )
                    .unwrap_or(0);
                self.set_years(lo, hi);
            }
            self.take(start, end - start);
            i = end;
        }
    }

    fn recency(&mut self) {
        use defaults::*;
        let now = self.now_year;
        // "last 10 years", "past decade".
        for i in 0..self.toks.len() {
            let Some(n) = self.at_any(
                i,
                &[
                    "last",
                    "past",
                    "the last",
                    "the past",
                    "from the last",
                    "from the past",
                    "of the last",
                    "of the past",
                    "in the last",
                    "in the past",
                    "within the last",
                    "within the past",
                ],
            ) else {
                continue;
            };
            let j = i + n;
            let (span, len) = if let Some(k) = self.at_any(j, &["decade", "ten years"]) {
                (10, k)
            } else if let Some(k) =
                self.at_any(j, &["couple of years", "couple years", "few years"])
            {
                (3, k)
            } else if let Some(k) = self.at_any(j, &["year"]) {
                (1, k)
            } else if let Some((v, k)) = self.number_at(j, false)
                && matches!(self.tok(j + k), "years" | "yrs" | "year")
            {
                (v as i32, k + 1)
            } else {
                continue;
            };
            self.take(i, n + len);
            self.set_years(Some(now - span), None);
        }
        const TABLE: &[(&str, i32)] = &[
            ("this year", 0),
            ("this years", 0),
            ("last year", 1),
            ("last years", 1),
            ("just came out", 1),
            ("just released", 1),
            ("just out", 1),
            ("brand new", 1),
            ("came out recently", RECENT_YEARS),
            ("released recently", RECENT_YEARS),
            ("new releases", NEW_YEARS),
            ("new release", NEW_YEARS),
            ("recent", RECENT_YEARS),
            ("recently", RECENT_YEARS),
            ("recentish", RECENT_YEARS),
            ("recent ish", RECENT_YEARS),
            ("newish", RECENT_YEARS),
            ("fairly recent", RECENT_YEARS),
            ("latest", NEW_YEARS),
            ("newest", NEW_YEARS),
            ("new", NEW_YEARS),
            ("newer", RECENT_YEARS),
            ("current", NEW_YEARS),
            ("fresh", NEW_YEARS),
            ("this decade", -1),
            ("modern", -2),
            ("contemporary", -2),
            ("modern day", -2),
        ];
        const OLD: &[(&str, i32)] = &[
            ("old", OLD_UNTIL),
            ("older", OLD_UNTIL),
            ("oldie", OLD_UNTIL),
            ("oldies", OLD_UNTIL),
            ("old school", OLD_UNTIL),
            ("oldschool", OLD_UNTIL),
            ("old timey", VINTAGE_UNTIL),
            ("vintage", VINTAGE_UNTIL),
            ("golden age", VINTAGE_UNTIL),
            ("classic hollywood", VINTAGE_UNTIL),
            ("old hollywood", VINTAGE_UNTIL),
            ("black and white", VINTAGE_UNTIL),
            ("from back in the day", OLD_UNTIL),
            ("back in the day", OLD_UNTIL),
        ];
        // An explicit year or decade already says when.
        let dated = self.out.year_min.is_some() || self.out.year_max.is_some();
        for i in 0..self.toks.len() {
            let best = TABLE
                .iter()
                .filter_map(|&(p, v)| self.at(i, p).map(|n| (n, v)))
                .max_by_key(|&(n, _)| n);
            // "newer" / "older" after an anchor are relative to it.
            if matches!(self.tok(i), "newer" | "older") && !self.out.like.is_empty() {
                continue;
            }
            if let Some((n, v)) = best {
                if self.tok(i) == "new" && n == 1 && NEW_PLACES.contains(&self.tok(i + 1)) {
                    continue;
                }
                // "not new", "nothing recent": leave it to the soft text.
                if i > 0 && matches!(self.tok(i - 1), "not" | "nothing" | "no" | "isnt" | "too") {
                    self.take(i, n);
                    continue;
                }
                self.take(i, n);
                if !dated {
                    let from = match v {
                        -1 => now - now.rem_euclid(10),
                        -2 => MODERN_FROM,
                        back => now - back,
                    };
                    self.set_years(Some(from), None);
                }
                continue;
            }
            let best = OLD
                .iter()
                .filter_map(|&(p, v)| self.at(i, p).map(|n| (n, v)))
                .max_by_key(|&(n, _)| n);
            if let Some((n, until)) = best {
                // "8 year old", "old man", "old favorites" are not eras.
                let age = i > 0
                    && matches!(
                        self.tok(i - 1),
                        "year" | "years" | "yr" | "month" | "months"
                    );
                let noun = matches!(
                    self.tok(i + n),
                    "man"
                        | "men"
                        | "woman"
                        | "women"
                        | "lady"
                        | "people"
                        | "person"
                        | "couple"
                        | "friend"
                        | "friends"
                        | "age"
                        | "west"
                        | "house"
                        | "dog"
                        | "guy"
                        | "folks"
                        | "enough"
                        | "favorite"
                        | "favourite"
                        | "favorites"
                        | "favourites"
                );
                if age || (n == 1 && noun) {
                    continue;
                }
                self.take(i, n);
                if !dated {
                    self.set_years(None, Some(until));
                }
            }
        }
    }

    // ---- runtime ----------------------------------------------------------

    /// A number at `i`: digits or number words. `article` lets "a"/"an" be 1.
    fn number_at(&self, i: usize, article: bool) -> Option<(f32, usize)> {
        if !self.free(i) {
            return None;
        }
        let t = self.tok(i);
        if t.as_bytes()[0].is_ascii_digit() {
            return t.parse().ok().map(|v| (v, 1));
        }
        let unit = |w: &str| -> Option<f32> {
            Some(match w {
                "one" => 1.0,
                "two" => 2.0,
                "three" => 3.0,
                "four" => 4.0,
                "five" => 5.0,
                "six" => 6.0,
                "seven" => 7.0,
                "eight" => 8.0,
                "nine" => 9.0,
                _ => return None,
            })
        };
        let tens = |w: &str| -> Option<f32> {
            Some(match w {
                "ten" => 10.0,
                "eleven" => 11.0,
                "twelve" => 12.0,
                "fifteen" => 15.0,
                "twenty" => 20.0,
                "thirty" => 30.0,
                "forty" | "fourty" => 40.0,
                "fifty" => 50.0,
                "sixty" => 60.0,
                "seventy" => 70.0,
                "eighty" => 80.0,
                "ninety" | "ninty" => 90.0,
                _ => return None,
            })
        };
        if let Some(v) = tens(t) {
            if v >= 20.0
                && let Some(u) = unit(self.tok(i + 1))
            {
                return Some((v + u, 2));
            }
            return Some((v, 1));
        }
        // "a hundred", "one hundred and twenty", "hundred".
        let (lead, k) = match t {
            "hundred" => (1.0, 0),
            "a" | "one" if self.tok(i + 1) == "hundred" => (1.0, 1),
            "two" if self.tok(i + 1) == "hundred" => (2.0, 1),
            _ => (0.0, 0),
        };
        if lead > 0.0 {
            let mut n = k + 1;
            let mut v = lead * 100.0;
            let j = if self.tok(i + n) == "and" {
                i + n + 1
            } else {
                i + n
            };
            if let Some(rest) = tens(self.tok(j)) {
                v += rest;
                n = j + 1 - i;
                if let Some(u) = unit(self.tok(j + 1)) {
                    v += u;
                    n += 1;
                }
            }
            return Some((v, n));
        }
        if let Some(v) = unit(t) {
            return Some((v, 1));
        }
        (article && matches!(t, "a" | "an")).then_some((1.0, 1))
    }

    fn is_hour(&self, i: usize) -> bool {
        let t = self.tok(i);
        self.free(i)
            && (matches!(
                t,
                "hour" | "hours" | "hr" | "hrs" | "hous" | "huors" | "horus"
            ) || (t == "h" && self.glued[i]))
    }

    fn is_minute(&self, i: usize) -> bool {
        let t = self.tok(i);
        self.free(i)
            && (matches!(t, "min" | "mins" | "mns" | "mn")
                || (t.starts_with("minu") && t.len() <= 9)
                || (t.len() >= 6 && text::edit_distance(t, "minutes", 2).is_some())
                || (t == "m" && self.glued[i]))
    }

    /// A duration at `i` in minutes, and its token count.
    fn duration_at(&self, i: usize) -> Option<(f32, usize)> {
        if let Some(n) = self.at_any(i, &["half an hour", "half hour", "a half hour"]) {
            return Some((30.0, n));
        }
        if let Some(n) = self.at_any(i, &["hour and a half", "hour and half", "hour and a bit"]) {
            return Some((90.0, n));
        }
        if let Some(n) = self.at_any(
            i,
            &[
                "a couple of hours",
                "couple of hours",
                "a couple hours",
                "couple hours",
            ],
        ) {
            return Some((120.0, n));
        }
        let (v, k) = self.number_at(i, true)?;
        let article = k == 1 && matches!(self.tok(i), "a" | "an");
        let mut j = i + k;
        // "two and a half hours".
        if self.at(j, "and a half").is_some() && self.is_hour(j + 3) {
            return Some((v * 60.0 + 30.0, k + 4));
        }
        if self.is_hour(j) {
            let mut mins = v * 60.0;
            j += 1;
            if let Some(n) = self.at_any(j, &["and a half", "and half", "and a bit"]) {
                mins += 30.0;
                j += n;
            } else {
                let and = usize::from(self.tok(j) == "and");
                if let Some((m, n)) = self.number_at(j + and, false)
                    && m < 60.0
                {
                    if self.is_minute(j + and + n) {
                        mins += m;
                        j += and + n + 1;
                    } else if and == 0 && (self.glued[j] || self.tok(j - 1) == "h") {
                        // "2h30".
                        mins += m;
                        j += n;
                    }
                }
            }
            return Some((mins, j - i));
        }
        if !article && self.is_minute(j) {
            return Some((v, k + 1));
        }
        None
    }

    fn runtime(&mut self) {
        use defaults::*;
        const BEFORE: &[(&str, Cmp)] = &[
            ("under", Cmp::Below),
            ("less than", Cmp::Below),
            ("below", Cmp::Below),
            ("shorter than", Cmp::Below),
            ("fewer than", Cmp::Below),
            ("inside", Cmp::Below),
            ("not over", Cmp::Max),
            ("no longer than", Cmp::Max),
            ("no more than", Cmp::Max),
            ("not more than", Cmp::Max),
            ("not longer than", Cmp::Max),
            ("at most", Cmp::Max),
            ("at the most", Cmp::Max),
            ("max", Cmp::Max),
            ("maximum", Cmp::Max),
            ("maximum of", Cmp::Max),
            ("max of", Cmp::Max),
            ("up to", Cmp::Max),
            ("within", Cmp::Max),
            ("nothing over", Cmp::Max),
            ("nothing longer than", Cmp::Max),
            ("doesnt exceed", Cmp::Max),
            ("not exceeding", Cmp::Max),
            ("capped at", Cmp::Max),
            ("only have", Cmp::Max),
            ("only got", Cmp::Max),
            ("weve only got", Cmp::Max),
            ("we only have", Cmp::Max),
            ("fits in", Cmp::Max),
            ("fit in", Cmp::Max),
            ("over", Cmp::Above),
            ("more than", Cmp::Above),
            ("longer than", Cmp::Above),
            ("above", Cmp::Above),
            ("exceeding", Cmp::Above),
            ("at least", Cmp::Min),
            ("minimum", Cmp::Min),
            ("min", Cmp::Min),
            ("minimum of", Cmp::Min),
            ("no less than", Cmp::Min),
            ("no shorter than", Cmp::Min),
            ("not shorter than", Cmp::Min),
            ("nothing under", Cmp::Min),
            ("nothing shorter than", Cmp::Min),
            ("about", Cmp::About),
            ("around", Cmp::About),
            ("roughly", Cmp::About),
            ("approximately", Cmp::About),
            ("approx", Cmp::About),
            ("close to", Cmp::About),
            ("nearly", Cmp::About),
            ("almost", Cmp::About),
        ];
        const AFTER: &[(&str, Cmp)] = &[
            ("or less", Cmp::Max),
            ("or under", Cmp::Max),
            ("or shorter", Cmp::Max),
            ("or fewer", Cmp::Max),
            ("or below", Cmp::Max),
            ("and under", Cmp::Max),
            ("and below", Cmp::Max),
            ("max", Cmp::Max),
            ("maximum", Cmp::Max),
            ("tops", Cmp::Max),
            ("at most", Cmp::Max),
            ("at the most", Cmp::Max),
            ("at the outside", Cmp::Max),
            ("limit", Cmp::Max),
            ("or more", Cmp::Min),
            ("or longer", Cmp::Min),
            ("or over", Cmp::Min),
            ("plus", Cmp::Min),
            ("and up", Cmp::Min),
            ("at least", Cmp::Min),
            ("minimum", Cmp::Min),
            ("and over", Cmp::Min),
            ("and longer", Cmp::Min),
            ("or so", Cmp::About),
            ("ish", Cmp::About),
            ("give or take", Cmp::About),
        ];
        const LEAD: &[&str] = &[
            "runtime",
            "running time",
            "run time",
            "thats",
            "that is",
            "which is",
            "lasting",
            "runs",
            "that runs",
            "clocking in",
            "clocking in at",
            "length",
            "that are",
            "thats only",
            "a runtime of",
            "runtime of",
            "running",
            "and",
            "for",
            "in",
            "is",
            "of",
            "its",
            "thats just",
            "just",
            "only",
            "to watch in",
            "to fill",
            "watchable in",
            "that fits",
            "that fit",
            "we",
            "i",
            "weve",
            "a",
        ];
        const TRAIL: &[&str] = &[
            "long",
            "runtime",
            "running time",
            "run time",
            "in length",
            "of runtime",
            "total",
            "to spare",
            "to kill",
            "free",
            "window",
            "slot",
        ];
        let mut i = 0;
        while i < self.toks.len() {
            // "between 90 and 120 minutes", "90 to 120 minutes", "90-120 min".
            if let Some((lo, k)) = self.number_at(i, false)
                && self.tok(i).as_bytes()[0].is_ascii_digit()
            {
                let between = i > 0 && self.tok(i - 1) == "between";
                let link = match self.tok(i + k) {
                    "to" => 1,
                    "and" | "or" if between => 1,
                    _ => 0,
                };
                if let Some((hi, n)) = self.duration_at(i + k + link)
                    && self.tok(i + k + link).as_bytes()[0].is_ascii_digit()
                    && (link == 1 || !self.glued[i + k])
                {
                    // "1 to 2 hours" scales the bare number like its partner.
                    let lo = if hi > 3.0 * lo && self.is_hour(i + k + link + 1) {
                        lo * 60.0
                    } else {
                        lo
                    };
                    if lo < hi {
                        let start = if between { i - 1 } else { i };
                        self.take(start, i + k + link + n - start);
                        self.out.runtime_min = Some(lo.ceil() as u32);
                        self.out.runtime_max = Some(hi.floor() as u32);
                        i += k + link + n;
                        continue;
                    }
                }
            }
            let Some((mins, n)) = self.duration_at(i) else {
                i += 1;
                continue;
            };
            let (mut start, mut end) = (i, i + n);
            let before = BEFORE
                .iter()
                .filter_map(|&(p, c)| {
                    let len = p.split(' ').count();
                    (len <= start && self.at(start - len, p).is_some()).then_some((len, c))
                })
                .max_by_key(|&(len, _)| len);
            let after = AFTER
                .iter()
                .filter_map(|&(p, c)| self.at(end, p).map(|len| (len, c)))
                .max_by_key(|&(len, _)| len);
            let cmp = match (before, after) {
                (Some((len, c)), _) if c != Cmp::About => {
                    start -= len;
                    c
                }
                (_, Some((len, c))) => {
                    end += len;
                    c
                }
                (Some((len, c)), None) => {
                    start -= len;
                    c
                }
                // "a 90 minute comedy": about that long, never much longer.
                (None, None) => Cmp::About,
            };
            let m = mins.round() as u32;
            let (lo, hi) = match cmp {
                Cmp::Below => (None, Some(m.saturating_sub(1))),
                Cmp::Max => (None, Some(m)),
                Cmp::Above => (Some(m + 1), None),
                Cmp::Min => (Some(m), None),
                Cmp::About => (Some(m.saturating_sub(15)), Some(m + 10)),
            };
            if let Some(lo) = lo {
                self.out.runtime_min = Some(self.out.runtime_min.map_or(lo, |v| v.max(lo)));
            }
            if let Some(hi) = hi {
                self.out.runtime_max = Some(self.out.runtime_max.map_or(hi, |v| v.min(hi)));
            }
            end += self.at_any(end, TRAIL).unwrap_or(0);
            start -= self.before_any(start, LEAD).unwrap_or(0);
            self.take(start, end - start);
            i = end;
        }

        const NOT_LONG: &[&str] = &[
            "not too long",
            "not long",
            "not very long",
            "not so long",
            "not super long",
            "nothing long",
            "nothing too long",
            "isnt too long",
            "isnt long",
            "not overly long",
            "doesnt drag",
            "reasonable length",
            "not that long",
            "not a long one",
            "not crazy long",
            "nothing super long",
            "wont take all night",
            "isnt super long",
            "not really long",
            "without being too long",
            "arent too long",
            "not three hours",
            "not 3 hours",
            "nothing epic length",
            "not too lengthy",
            "not lengthy",
        ];
        const SHORT_FILM: &[&str] = &["short film", "short films", "shorts", "short subject"];
        const SHORT: &[&str] = &[
            "short",
            "shortish",
            "quick",
            "brief",
            "on the short side",
            "on the shorter side",
            "shorter",
            "short and sweet",
            "quickie",
            "bite sized",
            "bitesized",
            "snappy",
            "doesnt take long",
            "wont take long",
            "not much time",
            "short on time",
        ];
        const LONG: &[&str] = &[
            "long movie",
            "long film",
            "long movies",
            "long films",
            "something long",
            "really long",
            "long one",
            "lengthy",
            "long epic",
            "long runtime",
            "nice and long",
            "super long",
            "very long",
            "extra long",
        ];
        const SHORT_NOUNS: &[&str] = &[
            "story", "stories", "term", "circuit", "bus", "cut", "cuts", "fuse", "lived",
        ];
        let explicit = self.out.runtime_min.is_some() || self.out.runtime_max.is_some();
        while let Some((i, n)) = self.find_any(NOT_LONG) {
            self.take(i, n);
            if !explicit {
                self.out.runtime_max = Some(NOT_LONG_MAX);
            }
        }
        while let Some((i, n)) = self.find_any(SHORT_FILM) {
            self.take(i, n);
            if !explicit {
                self.out.runtime_max = Some(SHORT_FILM_MAX);
            }
            self.out.kind.get_or_insert(Kind::Movie);
        }
        for i in 0..self.toks.len() {
            if let Some(n) = self.at_any(i, SHORT) {
                if n == 1 && SHORT_NOUNS.contains(&self.tok(i + 1)) {
                    continue;
                }
                // "shorter" after an anchor is resolved against it later.
                if self.tok(i) == "shorter" && !self.out.like.is_empty() {
                    continue;
                }
                self.take(i, n);
                if !explicit && self.out.runtime_max.is_none() {
                    self.out.runtime_max = Some(SHORT_MAX);
                }
            } else if let Some(n) = self.at_any(i, LONG) {
                // Keep the noun for the kind phase.
                let n = if matches!(self.tok(i + n - 1), "movie" | "film" | "movies" | "films") {
                    n - 1
                } else {
                    n
                };
                self.take(i, n);
                if !explicit {
                    self.out.runtime_min = Some(LONG_MIN);
                }
            }
        }
    }

    // ---- people -----------------------------------------------------------

    fn people(&mut self) {
        const CUES: &[&str] = &[
            "with",
            "starring",
            "stars",
            "featuring",
            "feat",
            "by",
            "directed by",
            "director",
            "from director",
            "actor",
            "actress",
            "has",
            "from",
            "written by",
            "made by",
            "starring in",
            "anything with",
            "something with",
            "movies with",
            "the one with",
            "that has",
            "that stars",
            "played by",
            "acted by",
            "led by",
        ];
        const AFTER: &[&str] = &[
            "movie", "movies", "film", "films", "flick", "flicks", "directed", "stars", "starring",
            "vehicle", "is in", "in it", "joint",
        ];
        let n = self.toks.len();
        let mut i = 0;
        while i < n {
            if !self.free(i) || !self.wordlike(i) {
                i += 1;
                continue;
            }
            let cue = self.before_any(i, CUES);
            let mut found: Option<(PersonRef, usize)> = None;
            for len in [3usize, 2] {
                if i + len <= n && (i..i + len).all(|k| self.free(k) && self.wordlike(k)) {
                    let key = self.toks[i..i + len].concat();
                    if let Some(p) = self.cat.person(&key, cue.is_some()) {
                        found = Some((p, len));
                        break;
                    }
                }
            }
            // "tom hancks": one of the two words is not a word anywhere.
            if found.is_none()
                && i + 2 <= n
                && self.free(i + 1)
                && self.wordlike(i + 1)
                && (self.cat.word_df(self.tok(i)) == 0 || self.cat.word_df(self.tok(i + 1)) == 0)
                && !self.in_lexicon(i)
                && !self.in_lexicon(i + 1)
            {
                let key = self.toks[i..i + 2].concat();
                if key.len() >= 7
                    && let Some(p) = self.cat.person_fuzzy(&key)
                {
                    found = Some((p, 2));
                }
            }
            // "a spielberg movie", "by tarantino", bare "hitchcock".
            if found.is_none() && self.tok(i).len() >= 4 && !self.in_lexicon(i) {
                let context = cue.is_some() || self.at_any(i + 1, AFTER).is_some();
                if (context || self.cat.word_df(self.tok(i)) < 40)
                    && let Some(p) = self.cat.surname(self.tok(i))
                {
                    found = Some((p, 1));
                }
            }
            match found {
                Some((p, len)) => {
                    if !self.out.people.iter().any(|q| q.idx == p.idx) {
                        self.out.people.push(p);
                    }
                    let start = i - cue.unwrap_or(0);
                    self.take(start, i + len - start);
                    i += len;
                }
                None => i += 1,
            }
        }
    }

    fn wordlike(&self, i: usize) -> bool {
        let t = self.tok(i);
        t.len() >= 2 && t.chars().all(char::is_alphabetic) && !FILLER.contains(&t)
    }

    fn in_lexicon(&self, i: usize) -> bool {
        phrase_table()
            .get(self.tok(i))
            .is_some_and(|v| v.iter().any(|(toks, _)| toks.len() == 1))
    }

    // ---- genres, tones, kinds, languages ----------------------------------

    fn concepts(&mut self) {
        const HARD_NEG: &[&str] = &[
            "anything but",
            "nothing too",
            "not too",
            "not so",
            "not very",
            "not overly",
            "not super",
            "not really",
            "not a",
            "not an",
            "not any",
            "no more",
            "dont want",
            "do not want",
            "dont like",
            "do not like",
            "not into",
            "not in the mood for",
            "sick of",
            "tired of",
            "hate",
            "hates",
            "skip the",
            "skip",
            "without any",
            "without the",
            "without",
            "minus the",
            "minus",
            "except for",
            "except",
            "excluding",
            "other than",
            "but not",
            "and not",
            "not",
            "no",
            "non",
            "nothing",
            "never",
            "nor",
            "isnt",
            "arent",
            "thats not",
            "that isnt",
            "zero",
            "free of",
            "avoid",
            "avoiding",
            "exclude",
            "nothing thats",
            "nothing that is",
            "not anything",
            "that isnt too",
            "isnt too",
            "arent too",
            "without being",
            "not be",
            "cant be",
            "shouldnt be",
            "cant stand",
            "doesnt like",
            "dont do",
            "not even",
            "nothing with",
            "no more of",
            "enough of",
            "anything except",
            "rather not",
        ];
        const SOFT_NEG: &[&str] = &[
            "less",
            "not as",
            "not quite as",
            "fewer",
            "less of",
            "not so much",
            "tamer than",
            "lighter on",
            "easier on the",
            "without all the",
            "without so much",
            "toned down",
            "with less",
            "but less",
            "but not as",
            "but not so",
            "but not quite as",
            "and not as",
            "just not as",
            "only not as",
            "but without all the",
            "but with less",
        ];
        // Words a negation reaches across: "no horror or gore", "nothing too scary".
        const CARRY: &[&str] = &[
            "or",
            "and",
            "nor",
            "too",
            "very",
            "really",
            "super",
            "overly",
            "a",
            "an",
            "any",
            "the",
            "that",
            "thats",
            "is",
            "its",
            "of",
            "anything",
            "stuff",
            "things",
            "much",
            "many",
            "so",
            "all",
            "kind",
            "particularly",
            "especially",
            "remotely",
            "please",
            "movies",
            "films",
            "shows",
        ];
        const FOREIGN: &[&str] = &[
            "foreign",
            "foreign language",
            "subtitled",
            "with subtitles",
            "international",
            "world cinema",
            "non english",
            "not in english",
            "foreign film",
            "foreign films",
            "not english",
            "non english language",
        ];
        // "we love", "kids love": the verb, not romance.
        const LOVE_SUBJECTS: &[&str] = &[
            "i", "we", "wed", "id", "would", "kids", "they", "you", "really", "will", "ill",
            "gonna", "to", "all", "who", "both", "also",
        ];
        const FAMILY_BEFORE: &[&str] = &[
            "a",
            "about",
            "his",
            "her",
            "their",
            "crime",
            "royal",
            "mafia",
            "dysfunctional",
            "my",
            "whose",
            "rich",
            "one",
            "mob",
        ];
        const FAMILY_AFTER: &[&str] = &[
            "drama", "saga", "secrets", "business", "feud", "reunion", "dynamics", "of", "man",
            "guy", "who", "that", "moves", "farm", "secret", "curse", "history", "member",
            "members", "ties",
        ];
        const KIDS_BEFORE: &[&str] = &[
            "about",
            "of",
            "two",
            "three",
            "four",
            "five",
            "some",
            "group",
            "when",
            "where",
            "school",
            "cool",
            "rich",
            "street",
            "lost",
            "neighborhood",
            "whose",
            "their",
            "his",
            "her",
            "has",
            "have",
            "these",
            "those",
            "young",
        ];
        const KIDS_AFTER: &[&str] = &[
            "who", "that", "in", "on", "find", "discover", "fight", "save", "go", "get", "are",
            "from", "have", "must", "at", "love", "like", "loved", "liked", "enjoy",
        ];

        let mut neg: Option<Neg> = None;
        // Has the running negation excluded anything yet?
        let mut neg_applied = false;
        let mut i = 0;
        while i < self.toks.len() {
            if !self.free(i) {
                // A consumed phrase ends a negation's reach.
                if self.used[i] {
                    neg = None;
                }
                i += 1;
                continue;
            }
            if let Some(n) = self.at_any(i, FOREIGN) {
                self.take(i, n);
                if neg.is_some() {
                    push_unique(&mut self.out.langs, "en");
                } else {
                    push_unique(&mut self.out.langs_not, "en");
                }
                i += n;
                continue;
            }
            let hard = self.at_any(i, HARD_NEG);
            let soft = self.at_any(i, SOFT_NEG);
            // "no subtitles" is a phrase of its own, not a negated word.
            let phrase_len = self.entry_at(i).map_or(0, |(n, _)| n);
            if hard.max(soft).is_some_and(|n| n >= phrase_len) {
                let (n, kind) = match (hard, soft) {
                    (Some(h), Some(s)) if s > h => (s, Neg::Soft),
                    (Some(h), _) => (h, Neg::Hard),
                    (None, Some(s)) => (s, Neg::Soft),
                    (None, None) => unreachable!("one of the two matched"),
                };
                self.take(i, n);
                neg = Some(kind);
                neg_applied = false;
                i += n;
                continue;
            }
            // Comparatives: "funnier", "less scary" (handled by the negator), "shorter".
            if let Some((n, done)) = self.comparative(i, neg) {
                if done {
                    i += n;
                    continue;
                }
            }
            let entry = self.entry_at(i);
            let Some((n, entry)) = entry else {
                let t = self.tok(i).to_string();
                if neg.is_some() && CARRY.contains(&t.as_str()) {
                    self.take(i, 1);
                } else {
                    if neg == Some(Neg::Hard)
                        && !neg_applied
                        && !FILLER.contains(&t.as_str())
                        && t.len() >= 3
                    {
                        // "no clowns": not in the lexicon, still a wish.
                        self.out.avoid_terms.push(t);
                        self.take(i, 1);
                    }
                    neg = None;
                }
                i += 1;
                continue;
            };
            match entry {
                Entry::Prior(p) => {
                    if neg.is_none() {
                        self.out.prior = *p;
                    }
                    self.take(i, n);
                }
                Entry::Concept(c) => {
                    let first = self.tok(i);
                    let prev = if i > 0 { self.tok(i - 1) } else { "" };
                    let next = self.tok(i + n);
                    let skip = n == 1
                        && match first {
                            "love" => LOVE_SUBJECTS.contains(&prev),
                            "family" => {
                                FAMILY_BEFORE.contains(&prev) || FAMILY_AFTER.contains(&next)
                            }
                            "kids" => KIDS_BEFORE.contains(&prev) || KIDS_AFTER.contains(&next),
                            "show" | "shows" => matches!(next, "me" | "us"),
                            "light" | "big" | "fun" | "smart" | "sweet" | "warm" | "clean"
                            | "dirty" | "slow" | "quiet" | "happy" | "grand" => {
                                // Adjectives that are tone only when they describe the pick.
                                matches!(prev, "the" | "his" | "her" | "their" | "of")
                                    && !next.is_empty()
                            }
                            _ => false,
                        };
                    if skip {
                        if first == "love" {
                            self.take(i, 1);
                        }
                        neg = None;
                        i += n;
                        continue;
                    }
                    self.apply(c, neg);
                    neg_applied = neg.is_some();
                    if c.keep && neg.is_none() {
                        for s in &mut self.seen[i..i + n] {
                            *s = true;
                        }
                    } else {
                        self.take(i, n);
                    }
                }
            }
            i += n;
        }
    }

    /// "funnier", "more romantic", "shorter", "newer": a concept or a filter
    /// relative to the anchor. Returns the tokens consumed and whether the
    /// caller is done with them.
    fn comparative(&mut self, i: usize, neg: Option<Neg>) -> Option<(usize, bool)> {
        let anchor = self.out.like.first().cloned();
        let t = self.tok(i).to_string();
        match t.as_str() {
            "shorter" | "longer" | "newer" | "older" => {
                self.take(i, 1);
                if let Some(a) = anchor {
                    match (t.as_str(), a.runtime, a.year) {
                        ("shorter", Some(r), _) if r > 1 => {
                            self.out.runtime_max =
                                Some(self.out.runtime_max.map_or(r - 1, |m| m.min(r - 1)));
                        }
                        ("longer", Some(r), _) => {
                            self.out.runtime_min =
                                Some(self.out.runtime_min.map_or(r + 1, |m| m.max(r + 1)));
                        }
                        ("newer", _, Some(y)) => self.set_years(Some(y + 1), None),
                        ("older", _, Some(y)) => self.set_years(None, Some(y - 1)),
                        _ => {}
                    }
                }
                Some((1, true))
            }
            _ => {
                let (phrase, n) = COMPARATIVES
                    .iter()
                    .find_map(|&(c, base)| self.at(i, c).map(|n| (base, n)))?;
                let c = CONCEPTS.iter().find(|c| c.phrases.contains(&phrase))?;
                self.apply(c, neg);
                self.take(i, n);
                Some((n, true))
            }
        }
    }

    /// The longest lexicon phrase at `i`, repairing a typo in a lone word.
    fn entry_at(&self, i: usize) -> Option<(usize, &'static Entry)> {
        if let Some(candidates) = phrase_table().get(self.tok(i)) {
            for (toks, entry) in candidates {
                if toks
                    .iter()
                    .enumerate()
                    .all(|(k, w)| self.free(i + k) && self.tok(i + k) == *w)
                {
                    return Some((toks.len(), entry));
                }
            }
        }
        // "commedy", "thiller", "docmentary": only for words the catalog has
        // never seen either, so real plot words are left alone.
        let t = self.tok(i);
        let budget = text::typo_budget(t.len()).min(1 + usize::from(t.len() >= 10));
        if budget == 0 || self.cat.word_df(t) > 2 {
            return None;
        }
        let (word, _) = single_words()
            .iter()
            .filter_map(|(w, _)| text::edit_distance(t, w, budget).map(|d| (*w, d)))
            .min_by_key(|&(w, d)| (d, w.len().abs_diff(t.len())))?;
        phrase_table()
            .get(word)?
            .iter()
            .find(|(toks, _)| toks.len() == 1)
            .map(|(_, e)| (1, e))
    }

    fn apply(&mut self, c: &'static Concept, neg: Option<Neg>) {
        let o = &mut self.out;
        match neg {
            None => {
                for &g in c.require {
                    push_unique(&mut o.genres, g);
                }
                for &(g, w) in c.lean {
                    add_lean(&mut o.lean, g, w);
                }
                for &g in c.require {
                    add_lean(&mut o.lean, g, 1.0);
                }
                for k in c.keywords {
                    push_unique(&mut o.keywords, *k);
                }
                if let Some(k) = c.kind {
                    o.kind.get_or_insert(k);
                }
                for l in c.langs {
                    push_unique(&mut o.langs, *l);
                }
                if let Some(m) = c.cert_max {
                    o.cert_max = Some(o.cert_max.map_or(m, |v| v.min(m)));
                }
            }
            Some(Neg::Hard) => {
                for &g in c.require.iter().chain(c.avoid) {
                    push_unique(&mut o.genres_not, g);
                }
                for &(g, w) in c.lean {
                    add_lean(&mut o.lean, g, -w);
                }
                for k in c.keywords {
                    push_unique(&mut o.keywords_not, *k);
                }
                if let Some(k) = c.kind {
                    o.kind = Some(match k {
                        Kind::Movie => Kind::Tv,
                        Kind::Tv => Kind::Movie,
                    });
                }
                for l in c.langs {
                    push_unique(&mut o.langs_not, *l);
                }
            }
            Some(Neg::Soft) => {
                for &(g, w) in c.lean {
                    add_lean(&mut o.lean, g, -w);
                }
                for &g in c.require {
                    add_lean(&mut o.lean, g, -1.0);
                }
                for k in c.keywords {
                    push_unique(&mut o.keywords_not, *k);
                }
            }
        }
    }

    // ---- what is left -----------------------------------------------------

    fn finish(&mut self) {
        let o = &mut self.out;
        // "no horror" beats a horror implied elsewhere; an excluded language
        // cannot also be required.
        let not = o.genres_not.clone();
        o.genres.retain(|g| !not.contains(g));
        let langs_not = o.langs_not.clone();
        o.langs.retain(|l| !langs_not.contains(l));
        o.lean.retain(|(_, w)| w.abs() > 1e-6);
        let keywords_not = o.keywords_not.clone();
        o.keywords.retain(|k| !keywords_not.contains(k));
        if let (Some(lo), Some(hi)) = (o.runtime_min, o.runtime_max)
            && lo > hi
        {
            o.runtime_min = None;
        }
        if let (Some(lo), Some(hi)) = (o.year_min, o.year_max)
            && lo > hi
        {
            o.year_min = None;
        }

        let raw: Vec<&str> = (0..self.toks.len())
            .filter(|&i| !self.used[i])
            .map(|i| self.toks[i].as_str())
            .collect();
        // Tone phrases stay whole ("feel good"); the rest loses its filler.
        let soft: Vec<&str> = (0..self.toks.len())
            .filter(|&i| !self.used[i])
            .map(|i| (self.toks[i].as_str(), self.seen[i]))
            .filter(|&(t, seen)| {
                seen || (!FILLER.contains(&t)
                    && !(t.len() == 1 && t.chars().all(char::is_alphabetic)))
            })
            .map(|(t, _)| t)
            .collect();
        o.soft = soft.join(" ");
        // The leftover may itself name a title: "jurasic park we own".
        if o.title.is_none() && o.like.is_empty() && !raw.is_empty() && raw.len() <= 6 {
            let leftover: Vec<&str> = (0..self.toks.len())
                .filter(|&i| !self.used[i] && !self.seen[i])
                .map(|i| self.toks[i].as_str())
                .collect();
            let trimmed: Vec<&str> = {
                let skip = leftover
                    .iter()
                    .take_while(|t| FILLER.contains(t) && **t != "the")
                    .count();
                let keep = leftover.len()
                    - leftover
                        .iter()
                        .rev()
                        .take_while(|t| FILLER.contains(t))
                        .count();
                if skip < keep {
                    leftover[skip..keep].to_vec()
                } else {
                    Vec::new()
                }
            };
            let key = text::squash(&trimmed.join(" "));
            if key.len() >= 2 && !trimmed.is_empty() {
                o.title = self.cat.title(&key).or_else(|| {
                    let unknown = trimmed.iter().any(|t| self.cat.word_df(t) == 0);
                    (key.len() >= 5 && (unknown || trimmed.len() >= 2))
                        .then(|| self.cat.title_fuzzy(&key))
                        .flatten()
                });
            }
        }
    }
}

fn push_unique<T: PartialEq>(v: &mut Vec<T>, x: T) {
    if !v.contains(&x) {
        v.push(x);
    }
}

fn add_lean(lean: &mut Vec<(Genre, f32)>, g: Genre, w: f32) {
    match lean.iter_mut().find(|(have, _)| *have == g) {
        // A negative verdict sticks: "funny but not scary" never leans horror.
        Some((_, have)) => {
            *have = if *have < 0.0 || w < 0.0 {
                have.min(w)
            } else {
                have.max(w)
            }
        }
        None => lean.push((g, w)),
    }
}

#[cfg(test)]
mod tests;
