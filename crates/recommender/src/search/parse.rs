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
    /// The title with exactly this key released in `year` (give or take one:
    /// festival and release years differ).
    fn title_dated(&self, key: &str, year: i32) -> Option<TitleRef>;
    /// A title within a typo of this key; `year` picks among namesakes.
    fn title_fuzzy(&self, key: &str, year: Option<i32>) -> Option<TitleRef>;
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
    /// "horror or thriller", "one of animation / sci-fi": of each group, at
    /// least one.
    pub genres_any: Vec<Vec<Genre>>,
    pub genres_not: Vec<Genre>,
    /// Certification bounds on the parental severity scale.
    pub cert_min: Option<u8>,
    pub cert_max: Option<u8>,
    pub owned: Option<bool>,
    /// Some(false): not yet watched by `watchers`, or by the asking
    /// member(s) when the request names nobody.
    pub watched: Option<bool>,
    /// Household members the request names: "that sam hasn't seen".
    pub watchers: Vec<String>,
    pub langs: Vec<&'static str>,
    pub langs_not: Vec<&'static str>,
    pub people: Vec<PersonRef>,
    /// "like <title>" anchors; never returned themselves.
    pub like: Vec<TitleRef>,
    // ---- soft ----
    /// The request names this title: it leads when it passes the filters.
    pub title: Option<TitleRef>,
    /// A long description rather than a request: nothing in it was read as
    /// a hard filter, and the titles it mentions are only hints.
    pub descriptive: bool,
    /// The description is of one half-remembered title ("can't remember the
    /// name"), not a call for recommendations: fame is no evidence then.
    pub recall: bool,
    /// Tone / theme / plot words, for the embedder.
    pub soft: String,
    /// `soft` without the mood words: what is worth matching literally.
    pub words: String,
    /// Genre leanings from tone words; negative for "less scary".
    pub lean: Vec<(Genre, f32)>,
    pub keywords: Vec<&'static str>,
    pub keywords_not: Vec<&'static str>,
    /// Words after a negation that are not in the lexicon ("no clowns").
    pub avoid_terms: Vec<String>,
    pub prior: Prior,
    /// Words that usually state a limit ("minutes", "own", "before",
    /// "rated") and that no rule consumed. The limit they were part of was
    /// not applied; the caller should say so rather than let the member
    /// believe it was.
    pub unread: Vec<String>,
}

impl Parsed {
    pub fn has_hard_filter(&self) -> bool {
        self.runtime_min.is_some()
            || self.runtime_max.is_some()
            || self.year_min.is_some()
            || self.year_max.is_some()
            || self.kind.is_some()
            || !self.genres.is_empty()
            || !self.genres_any.is_empty()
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
        if !self.genres_any.is_empty() {
            put(
                "genres_any",
                self.genres_any.iter().map(|g| genres(g)).collect(),
            );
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
        if !self.watchers.is_empty() {
            put("watched_by", json!(self.watchers));
        }
        if self.descriptive {
            put("descriptive", json!(true));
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
        if !self.unread.is_empty() {
            put("not_understood", json!(self.unread));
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
    pub const RECENT_YEARS: i32 = 3;
    /// "new", "latest".
    pub const NEW_YEARS: i32 = 1;
    /// "modern".
    pub const MODERN_FROM: i32 = 2010;
    /// "old", "older".
    pub const OLD_UNTIL: i32 = 1979;
    /// "golden age", "vintage".
    pub const VINTAGE_UNTIL: i32 = 1969;
}

/// What follows a year or decade to open it downward or upward.
const YEAR_OR_EARLIER: &[&str] = &[
    "or earlier",
    "or older",
    "or before",
    "and earlier",
    "and older",
    "and before",
    "or prior",
    "and prior",
    "at the latest",
    "at latest",
    "or sooner",
    "and back",
    "and backwards",
    "backwards",
    "and further back",
];
const YEAR_OR_LATER: &[&str] = &[
    "or later",
    "or newer",
    "or after",
    "and later",
    "and newer",
    "and after",
    "onwards",
    "onward",
    "and up",
    "and on",
    "and beyond",
    "or more recent",
    "and more recent",
    "at the earliest",
    "and upwards",
    "upwards",
    "plus",
    "to now",
    "to today",
    "to present",
    "to the present",
    "until now",
    "til now",
    "till now",
    "and since",
    "forward",
    "and forward",
    "going forward",
];

/// Every word this grammar and the lexicon are written in: the words inside
/// the string literals of their own source. Collected that way so a phrase
/// added to any table is covered by typo repair without anyone remembering
/// to list it twice.
fn vocabulary() -> &'static std::collections::HashSet<&'static str> {
    static WORDS: OnceLock<std::collections::HashSet<&'static str>> = OnceLock::new();
    WORDS.get_or_init(|| {
        let mut words = std::collections::HashSet::new();
        for source in [include_str!("parse.rs"), include_str!("lexicon.rs")] {
            for line in source.lines() {
                if line.trim_start().starts_with("//") {
                    continue;
                }
                // The string literals of the line: quotes toggle, except an
                // escaped one and the char literal of a quote.
                let bytes = line.as_bytes();
                let (mut open, mut i) = (None, 0);
                while i < bytes.len() {
                    match bytes[i] {
                        b'\\' if open.is_some() => i += 1,
                        b'"' if i > 0
                            && bytes[i - 1] == b'\''
                            && bytes.get(i + 1) == Some(&b'\'') => {}
                        b'"' => match open.take() {
                            Some(start) => {
                                for w in line[start..i].split(|c: char| !c.is_ascii_lowercase()) {
                                    if w.len() >= 4 {
                                        words.insert(w);
                                    }
                                }
                            }
                            None => open = Some(i + 1),
                        },
                        _ => {}
                    }
                    i += 1;
                }
            }
        }
        words
    })
}

/// The grammar word `t` is a typo of, if it is one: a word of five letters
/// or more that neither the grammar nor the catalog knows (or that the
/// catalog knows only because the stemmer folds it onto its correction),
/// exactly one edit from a grammar word.
fn repair(t: &str, cat: &dyn Catalog, short: bool) -> Option<&'static str> {
    if t.len() < 5 || !t.chars().all(|c| c.is_ascii_lowercase()) {
        return None;
    }
    let vocab = vocabulary();
    if vocab.contains(t) || FILLER.contains(&t) {
        return None;
    }
    let known = cat.word_df(t) > 0;
    let mut best: Option<(u8, &'static str)> = None;
    for &w in vocab {
        if w.len().abs_diff(t.len()) > 1 || text::edit_distance(t, w, 1).is_none() {
            continue;
        }
        if known && text::stem(t) != text::stem(w) {
            continue;
        }
        // Only the slips fingers make: two letters swapped, a letter
        // doubled, or (in a long word) one dropped. A changed or added
        // letter turns too many real words and names into grammar words
        // ("smith" is not "smth").
        let (a, b): (Vec<char>, Vec<char>) = (t.chars().collect(), w.chars().collect());
        let class = match a.len().cmp(&b.len()) {
            std::cmp::Ordering::Equal if a.iter().zip(&b).filter(|(x, y)| x != y).count() == 2 => 0,
            std::cmp::Ordering::Greater
                if (1..a.len())
                    .any(|i| a[i] == a[i - 1] && a[..i].iter().chain(&a[i + 1..]).eq(b.iter())) =>
            {
                1
            }
            std::cmp::Ordering::Less if t.len() >= 6 => 2,
            // One wrong letter, in a word long enough that the rest pins it
            // down ("nothang", "higaest").
            std::cmp::Ordering::Equal
                if (t.len() >= 6 || (t.len() == 5 && !short))
                    && a.iter().zip(&b).filter(|(x, y)| x != y).count() == 1 =>
            {
                3
            }
            _ => continue,
        };
        if best.is_none_or(|(c, b)| (class, w) < (c, b)) {
            best = Some((class, w));
        }
    }
    best.map(|(_, w)| w)
}

enum Entry {
    Concept(&'static Concept),
    Prior(Prior),
}

/// Lexicon phrases sharing a first token, each as (tokens, meaning).
type Phrases = Vec<(Vec<&'static str>, Entry)>;

/// Every lexicon phrase by its first token, longest first.
fn phrase_table() -> &'static HashMap<&'static str, Phrases> {
    static TABLE: OnceLock<HashMap<&'static str, Phrases>> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut map: HashMap<&'static str, Phrases> = HashMap::new();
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
    /// A clause boundary (comma, bracket, lone dash, sentence end) between
    /// this token and the one before. Phrases do not reach across one, and
    /// neither does a negation.
    brk: Vec<bool>,
    /// That boundary was a slash.
    slash: Vec<bool>,
    used: Vec<bool>,
    /// Tone words: understood, but left in the soft text.
    seen: Vec<bool>,
    /// The seen words that are moods, not themes.
    mood: Vec<bool>,
    /// Tokens matched, un-negated, as part of a multi-word lexicon phrase.
    in_phrase: Vec<bool>,
    cat: &'a dyn Catalog,
    now_year: i32,
    /// Folded household member names.
    members: Vec<String>,
    out: Parsed,
}

/// What a request is read against besides the catalog.
#[derive(Clone, Copy, Debug)]
pub struct Context<'a> {
    /// Anchors "recent" and "new".
    pub now_year: i32,
    /// Household member names, so "that sam hasn't seen" finds its subject.
    pub members: &'a [String],
}

/// Past this many words a request is a description (a forum post, a
/// half-remembered plot), not a command: its "90s" and "horror" are colour,
/// and reading them as hard limits would filter out the very title sought.
const DESCRIPTIVE_WORDS: usize = 24;
const DESCRIPTIVE_EMBED_WORDS: usize = 40;

/// Parse `query` against `cat`.
pub fn parse(query: &str, cat: &dyn Catalog, ctx: &Context) -> Parsed {
    let words = text::words(query);
    let mut p = Parser::new(query, cat, ctx);
    p.run();
    // The request as the parser read it, typos repaired ("scary omvie").
    let read = p.toks;
    let out = p.out;
    // Prose, not a list of limits: long, and in sentences. A long request
    // that is one run of clauses ("pg-13 or under, neither kid nor sam has
    // seen, italian, shorter than ...") keeps every limit.
    let sentences = query
        .split(". ")
        .flat_map(|s| s.split("? "))
        .flat_map(|s| s.split("! "))
        .filter(|s| s.split_whitespace().count() >= 3)
        .count();
    // Requests that lay down rules ("must:", "condition -", "one rule") are
    // lists of limits however many sentences they take.
    let flat = format!(" {} ", words.join(" "));
    let directive = [
        " must ",
        " requirement ",
        " condition ",
        " one rule ",
        " important ",
        " note ",
        " rule out ",
        " has to be ",
        " needs to be ",
    ]
    .iter()
    .any(|d| flat.contains(d));
    // So are requests that state what only a request states: what is owned,
    // who has not seen it, a rating ceiling.
    let asks = out.owned.is_some() || out.watched == Some(false) || out.cert_max.is_some();
    if words.len() > DESCRIPTIVE_WORDS
        && ((sentences >= 2 && !directive && !asks) || words.len() > DESCRIPTIVE_WORDS * 5 / 2)
    {
        return describe(query, cat, out);
    }
    // Limits no title is made of ("we own", "under 90 minutes", "not seen")
    // mean the request is an ask, whatever its other words spell.
    let limited = out.owned.is_some()
        || out.watched.is_some()
        || out.runtime_min.is_some()
        || out.runtime_max.is_some()
        || out.cert_min.is_some()
        || out.cert_max.is_some()
        || !out.langs.is_empty()
        || !out.langs_not.is_empty()
        || !out.genres_not.is_empty()
        || out.year_min != out.year_max;
    // The whole request, word for word (give or take a slip), is a known
    // title of several words: that is no coincidence, whatever limits its
    // words spell ("No Country for Old Men").
    let whole = text::squash(&read.join(" "));
    let spelled_out = (read.len() >= 2 && whole.len() >= 8 && words.len() <= 12)
        .then(|| {
            cat.title(&whole)
                .filter(|t| t.votes >= 150)
                .or_else(|| cat.title_fuzzy(&whole, None).filter(|t| t.votes >= 1000))
        })
        .flatten()
        .filter(|_| out.like.is_empty() && out.people.is_empty());
    if let Some(title) = spelled_out {
        let soft = read.join(" ");
        return Parsed {
            title: Some(title),
            words: soft.clone(),
            soft,
            ..Parsed::default()
        };
    }
    if out.like.is_empty()
        && out.people.is_empty()
        && !limited
        && let Some((title, soft)) = named_title(&read, cat, &out)
    {
        // The request is a catalog title, maybe with "find ..." around it or
        // a year after it. A title query has no filters: "Scary Movie" and
        // "Home Alone" are titles first.
        return Parsed {
            // "carnival of souls movie": the noun still holds if it fits.
            kind: out.kind.filter(|&k| k == title.kind),
            title: Some(title),
            words: soft.clone(),
            soft,
            ..Parsed::default()
        };
    }
    out
}

/// Words that wrap a title without being part of the ask: "find", "play",
/// "is ... on here", "that movie called ...".
#[rustfmt::skip]
const WRAPPERS: &[&str] = &[
    "play", "find", "watch", "called", "named", "titled", "here", "stream", "streaming",
    "available", "movie", "film", "flick", "show", "series", "version", "where", "can", "i", "we",
    "is", "on", "do", "you", "have", "got", "the", "that", "me", "please", "pls", "for", "search",
    "look", "up", "put", "does", "it", "one", "anyone", "know", "get", "want", "to", "see", "a",
    "us", "lets", "let", "show", "pull", "queue", "start", "open", "hey", "hi", "ok", "there",
    "any", "copy", "of", "did", "add", "need", "looking", "whats", "what", "about", "how",
];

fn is_year(w: &str) -> Option<i32> {
    (w.len() == 4)
        .then(|| w.parse::<i32>().ok())
        .flatten()
        .filter(|y| (1900..=2035).contains(y))
}

/// The catalog title a short request names, with the text to rank the rest
/// by. Tries the request with less and less wrapping stripped, the year
/// first as part of the title ("Fantasia 2000") and then as a hint
/// ("Savior 1998"), exact before typo'd.
fn named_title(
    words: &[String],
    cat: &dyn Catalog,
    general: &Parsed,
) -> Option<(TitleRef, String)> {
    if words.is_empty() || words.len() > 12 {
        return None;
    }
    let n = words.len();
    let lead = words
        .iter()
        .take_while(|w| WRAPPERS.contains(&w.as_str()))
        .count();
    let trail = words
        .iter()
        .rev()
        .take_while(|w| WRAPPERS.contains(&w.as_str()))
        .count();
    // What the general parse made of the request decides how much proof a
    // title needs: "thriller" or "pirates" is an ask unless the title is big.
    let understood =
        general.has_hard_filter() || !general.lean.is_empty() || !general.keywords.is_empty();
    let filters_only = general.soft.is_empty() && general.has_hard_filter();
    let accept = |t: &TitleRef, span: &[String], dated: bool, wrapped: bool| -> bool {
        // "a submarine flick" asks for a theme; "Submarine" would not be
        // typed with an article.
        let article = span.len() == 2 && matches!(span[0].as_str(), "a" | "an" | "any" | "some");
        if article {
            return t.votes >= 2000 && !understood;
        }
        if span.len() >= 2 {
            return if filters_only {
                t.votes >= 500
            } else {
                !general.has_hard_filter() || general.genres.is_empty() || t.votes >= 150
            };
        }
        let rare = cat.word_df(&span[0]) < 50;
        dated || t.votes >= 2000 || (!understood && (rare || !wrapped))
    };
    let mut spans: Vec<(usize, usize)> = Vec::new();
    for a in 0..=lead.min(n - 1) {
        for b in 0..=trail.min(n - 1 - a) {
            spans.push((a, n - b));
        }
    }
    spans.sort_by_key(|&(a, b)| std::cmp::Reverse(b - a));
    let dated = |a: usize, b: usize| -> Option<(usize, i32)> {
        // "<title> 1998", "<title> from 1992", "<title> (2010)".
        let y = is_year(&words[b - 1])?;
        let mut end = b - 1;
        while end > a && matches!(words[end - 1].as_str(), "from" | "in" | "of" | "circa") {
            end -= 1;
        }
        (end > a).then_some((end, y))
    };
    for &(a, b) in &spans {
        let wrapped = a > 0 || b < n;
        let span = &words[a..b];
        if let Some(t) = cat.title(&text::squash(&span.join(" ")))
            && accept(&t, span, false, wrapped)
        {
            return Some((t, span.join(" ")));
        }
        if let Some((end, y)) = dated(a, b) {
            let span = &words[a..end];
            if let Some(t) = cat.title_dated(&text::squash(&span.join(" ")), y)
                && accept(&t, span, true, wrapped)
            {
                return Some((t, span.join(" ")));
            }
        }
    }
    // Typos: only when the general parse found nothing firmer than a year
    // or a kind to hold on to, and only on the least-stripped spans.
    let firm = general.has_hard_filter()
        && !(general.genres.is_empty()
            && general.genres_not.is_empty()
            && general.runtime_max.is_none()
            && general.runtime_min.is_none()
            && general.cert_max.is_none()
            && general.owned.is_none()
            && general.watched.is_none()
            && general.langs.is_empty()
            && general.langs_not.is_empty());
    if firm {
        return None;
    }
    // A request the lexicon also reads ("intersteller" is one edit from the
    // space word and from the film) names the title only if it is a
    // well-known one.
    let read_otherwise = !general.lean.is_empty() || !general.genres.is_empty();
    for &(a, b) in spans.iter().take(4) {
        let (end, year) = match dated(a, b) {
            Some((end, y)) => (end, Some(y)),
            None => (b, None),
        };
        let span = &words[a..end];
        let key = text::squash(&span.join(" "));
        // A real title spelled exactly this way was already considered.
        if cat.title(&key).is_some() {
            continue;
        }
        let unknown = span.iter().any(|w| cat.word_df(w) == 0);
        // "tlhe matrix": a slip in the article is still an article.
        let key = match span.split_first() {
            Some((first, rest))
                if !rest.is_empty()
                    && first != "the"
                    && text::edit_distance(first, "the", 1).is_some() =>
            {
                text::squash(&rest.join(" "))
            }
            _ => key,
        };
        if key.len() >= 5
            && (unknown || year.is_some() || span.len() >= 2)
            && let Some(t) = cat.title_fuzzy(&key, year)
            // A typo'd title still has to look like the request.
            && (year.is_some() || unknown)
            && (!read_otherwise || t.votes >= 2000)
        {
            return Some((t, span.join(" ")));
        }
    }
    None
}

/// A long description: keep what steers ranking, drop every hard filter,
/// and take the titles it mentions ("movies like The Thing or Sphere") as
/// hints of what the writer already knows.
fn describe(query: &str, cat: &dyn Catalog, parsed: Parsed) -> Parsed {
    let mut out = Parsed {
        descriptive: true,
        lean: parsed.lean,
        keywords: parsed.keywords,
        like: parsed.like,
        ..Parsed::default()
    };
    // Stated genres become leanings; excluded ones lean away.
    for g in parsed.genres {
        add_lean(&mut out.lean, g, 1.0);
    }
    for g in parsed.genres_not {
        add_lean(&mut out.lean, g, -0.5);
    }
    for g in parsed.genres_any.into_iter().flatten() {
        add_lean(&mut out.lean, g, 1.0);
    }
    let words = text::words(query);
    #[rustfmt::skip]
    const RECALL: &[&str] = &[
        "remember", "forgot", "forget", "recall", "tomt", "trailer", "vhs", "childhood",
        "blockbuster", "cable", "watched it", "saw it", "seen it", "i saw", "i watched", "ago",
        "name of", "the name", "what movie", "what film", "what was", "trying to find", "there was",
        "there is this", "theres this", "one scene", "a scene", "ends with", "at the end",
    ];
    let flat = format!(" {} ", words.join(" "));
    out.recall = RECALL.iter().any(|cue| flat.contains(&format!(" {cue} ")));
    // The encoder reads the opening: a post's title and first sentences say
    // what it is about, and a short text keeps the answer fast.
    out.soft = query
        .split_whitespace()
        .take(DESCRIPTIVE_EMBED_WORDS)
        .collect::<Vec<_>>()
        .join(" ");
    // Forum talk about films in general says nothing about this one.
    #[rustfmt::skip]
    const TALK: &[&str] = &[
        "movie", "movies", "film", "films", "watched", "watching", "saw", "seen", "remember",
        "think", "know", "scene", "scenes", "looking", "recommend", "recommendations",
        "suggestions", "suggest", "good", "great", "best", "really", "pretty", "like", "liked",
        "love", "loved", "name", "called", "title", "years", "year", "ago", "old", "new", "kid",
        "maybe", "sure", "believe", "trying", "find", "something", "anything", "thing", "lot",
        "many", "much", "also", "even", "would", "could", "main", "character", "characters",
        "guy", "girl", "man", "woman", "people", "plot", "story", "ending", "end", "starts",
        "start", "part", "around", "came", "made", "seem", "seems", "wanted", "want", "going",
        "gets", "get", "got", "one", "two", "first", "last", "back", "way", "kind", "show",
        "shows", "tv", "series", "video", "youtube", "netflix", "reddit", "edit", "hello",
        "please", "thanks", "appreciated", "suggestion", "preferably", "types", "type", "genre",
        "genres", "similar", "style", "interesting", "amp", "lt", "gt", "quot", "nbsp",
    ];
    out.words = words
        .iter()
        .filter(|w| !FILLER.contains(&w.as_str()) && !TALK.contains(&w.as_str()))
        .cloned()
        .collect::<Vec<_>>()
        .join(" ");
    // Capitalised runs and quoted strings that are catalog titles.
    let quoted: Vec<String> = query
        .split(['"', '“', '”'])
        .skip(1)
        .step_by(2)
        .map(str::to_string)
        .collect();
    let n_quoted = quoted.len();
    let mut runs: Vec<String> = Vec::new();
    let mut run: Vec<&str> = Vec::new();
    let mut sentence_start = true;
    let capitals = query
        .split_whitespace()
        .filter(|w| w.chars().next().is_some_and(char::is_uppercase))
        .count();
    let shouting = capitals * 2 > query.split_whitespace().count();
    for raw in query.split_whitespace() {
        let word = raw.trim_matches(|c: char| !c.is_alphanumeric());
        let capital = word
            .chars()
            .next()
            .is_some_and(|c| c.is_uppercase() || c.is_ascii_digit());
        let joiner = matches!(
            word,
            "of" | "the" | "and" | "a" | "in" | "to" | "on" | "for" | "from" | "with" | "&"
        );
        if !shouting
            && !word.is_empty()
            && (capital || (joiner && !run.is_empty()))
            && !(sentence_start && run.is_empty() && FILLER.contains(&text::fold(word).as_str()))
        {
            run.push(word);
        } else if !run.is_empty() {
            runs.push(run.join(" "));
            run.clear();
        }
        // A run also ends at punctuation: "Sphere, but any genre".
        if raw.ends_with([',', '.', '!', '?', ';', ':', ')']) && !run.is_empty() {
            runs.push(run.join(" "));
            run.clear();
        }
        sentence_start = raw.ends_with(['.', '!', '?']);
    }
    if !run.is_empty() {
        runs.push(run.join(" "));
    }
    for (at, mention) in quoted.into_iter().chain(runs).enumerate() {
        if out.like.len() >= 3 {
            break;
        }
        let is_quoted = at < n_quoted;
        let mut words = text::words(&mention);
        let year = words.last().and_then(|w| is_year(w));
        if year.is_some() && words.len() > 1 {
            words.pop();
        }
        // Longest sub-run first; trailing joiners never end a title mention.
        'spans: for len in (1..=words.len().min(7)).rev() {
            for start in 0..=words.len() - len {
                let span = &words[start..start + len];
                let key = text::squash(&span.join(" "));
                let hit = year
                    .and_then(|y| cat.title_dated(&key, y))
                    .or_else(|| cat.title(&key));
                // One capitalised word is usually just a word ("It", "Up",
                // "Living"); a lone title has to come in quotes.
                let content = span
                    .iter()
                    .filter(|w| !matches!(w.as_str(), "the" | "a" | "an" | "of" | "and"))
                    .count();
                if let Some(t) = hit
                    && t.votes >= 150
                    && (content >= 2 || (is_quoted && key.len() >= 3))
                {
                    if !out.like.iter().any(|l| l.doc == t.doc) {
                        out.like.push(t);
                    }
                    break 'spans;
                }
            }
        }
    }
    out
}

#[rustfmt::skip]
const FILLER: &[&str] = &[
    "something", "anything", "somethin", "sth", "smth", "a", "an", "the", "some", "any", "we", "i",
    "us", "me", "my", "our", "want", "wanna", "wants", "wanted", "need", "to", "watch", "watching",
    "see", "find", "looking", "look", "for", "give", "get", "recommend", "recommendation",
    "recommendations", "recommended", "suggest", "suggestion", "suggestions", "please", "pls",
    "plz", "can", "could", "you", "would", "should", "id", "wed", "tonight", "today", "now",
    "this", "evening", "weekend", "that", "thats", "which", "is", "are", "be", "with", "and", "or",
    "but", "of", "in", "on", "from", "about", "one", "ones", "thing", "things", "stuff", "stuf", "kind", "move", "moves", "like", "era", "lol", "am", "guys", "hey", "thanks", "thank", "anyone", "everyone", "ideas", "idea", "else", "welcome", "add", "bored", "gimme", "thinking", "help", "been", "being", "im", "ive", "weve", "youve", "dont", "cant", "lol", "pls", "sth", "into", "time", "times", "favorite", "favourite",
    "kinda", "sort", "sorta", "type", "maybe", "just", "really", "very", "pretty", "quite", "bit",
    "little", "im", "were", "mood", "feel", "feeling", "hey", "hi", "hello", "ok", "okay", "what",
    "whats", "whatever", "got", "have", "has", "pick", "picks", "ideas", "idea", "options",
    "option", "titles", "title", "also", "ideally", "preferably", "though", "too", "so", "more",
    "most", "lets", "let", "do", "does", "there", "where", "who", "its", "it", "show", "tell",
    "search", "set", "featuring", "involving", "themed", "based", "vibe", "vibes", "ish", "type",
    "style", "all", "both", "either", "night", "put", "play", "by", "at", "if", "possible", "than",
    "as", "not", "no", "only", "ones", "will", "them", "they", "he", "she", "enjoy", "nice",
    "fancy", "after", "how", "other", "such", "bunch", "few", "lot", "lots", "plenty", "tho",
    "yet", "still", "ever", "been",
];

/// Common words that open place names; "new" before these is not recency.
#[rustfmt::skip]
const NEW_PLACES: &[&str] = &[
    "york", "zealand", "orleans", "jersey", "mexico", "year", "years", "england", "hampshire",
    "world", "girl", "hope", "kid", "moon", "guy", "neighbor", "neighbors", "neighbour",
];

/// Words after a denial that say it is about owning or watching, not about
/// the number that follows.
#[rustfmt::skip]
const OTHER_BUSINESS_WORDS: &[&str] = &[
    "have", "own", "owned", "got", "had", "watched", "seen", "see", "watch", "one", "we", "i",
    "ive", "weve",
];

impl<'a> Parser<'a> {
    fn new(query: &str, cat: &'a dyn Catalog, ctx: &Context) -> Self {
        // "sam's watch history": the name, not a new word. Done before the
        // apostrophes go.
        let mut named = query.to_lowercase().replace('’', "'");
        for m in ctx.members {
            let m = m.to_lowercase();
            named = named.replace(&format!("{m}'s"), &m);
        }
        // "2011–2019" is a range, not two clauses.
        let dashed: Vec<char> = named.chars().collect();
        let named: String = dashed
            .iter()
            .enumerate()
            .map(|(i, &c)| {
                let digit = |at: Option<&char>| at.is_some_and(char::is_ascii_digit);
                if matches!(c, '–' | '—')
                    && i > 0
                    && digit(dashed.get(i - 1))
                    && digit(dashed.get(i + 1))
                {
                    '-'
                } else {
                    c
                }
            })
            .collect();
        let mut folded = text::fold(&named)
            .replace("<=", " at most ")
            .replace(">=", " at least ")
            .replace('<', " under ")
            .replace('>', " over ")
            .replace('≤', " at most ")
            .replace('≥', " at least ")
            .replace('~', " about ")
            .replace(" b4 ", " before ");
        // "1:45" is a duration and "90+" a floor; both lose their sign to the
        // tokenizer unless spelled out first.
        let raw: Vec<char> = folded.chars().collect();
        let mut spelled = String::with_capacity(folded.len());
        for (i, &c) in raw.iter().enumerate() {
            let digit_before = i > 0 && raw[i - 1].is_ascii_digit();
            let digit_after = raw.get(i + 1).is_some_and(char::is_ascii_digit);
            match c {
                ':' if digit_before && digit_after => spelled.push('h'),
                '+' if i > 0 && raw[i - 1].is_alphanumeric() => spelled.push_str(" plus "),
                _ => spelled.push(c),
            }
        }
        folded = spelled;
        let mut toks: Vec<String> = Vec::new();
        let mut glued = Vec::new();
        let mut brk = Vec::new();
        // The boundary before this token was a slash: between two genres
        // that is "or" ("horror / family"), elsewhere just a separator.
        let mut slash = Vec::new();
        let mut slashed = false;
        // A clause boundary seen since the last token: a comma, a bracket, a
        // dash standing on its own, the end of a sentence.
        let mut boundary = false;
        // 0 separator, 1 letters, 2 digits.
        let mut prev = 0u8;
        let chars: Vec<char> = folded.chars().collect();
        for (i, &c) in chars.iter().enumerate() {
            let spaced = |at: Option<&char>| at.is_none_or(|n| n.is_whitespace());
            boundary |= matches!(
                c,
                ',' | ';' | '(' | ')' | '[' | ']' | '!' | '?' | '–' | '—' | '/' | '|' | '+'
            ) || (matches!(c, '.' | ':') && spaced(chars.get(i + 1)))
                || (c == '-'
                    && spaced(chars.get(i + 1))
                    && (i == 0 || chars[i - 1].is_whitespace()));
            slashed |= c == '/';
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
                    brk.push(boundary);
                    slash.push(slashed);
                    boundary = false;
                    slashed = false;
                }
            }
            prev = class;
        }
        // "moovie", "wiithout", "shlef": a word the catalog has never seen,
        // one edit from a word this grammar reads, is that word.
        // Never a word of somebody's name: "hanks" is not "thanks".
        for i in 0..toks.len() {
            let named = |a: usize, b: usize| {
                b < toks.len()
                    && cat
                        .person(&format!("{}{}", toks[a], toks[b]), true)
                        .is_some()
            };
            if (i > 0 && named(i - 1, i)) || named(i, i + 1) || cat.surname(&toks[i]).is_some() {
                continue;
            }
            // A request of a few words is more likely a title, where a
            // five-letter slip belongs to the title ("home aloen").
            if let Some(fixed) = repair(&toks[i], cat, toks.len() < 5) {
                toks[i] = fixed.to_string();
            }
        }
        let n = toks.len();
        Parser {
            toks,
            glued,
            brk,
            slash,
            used: vec![false; n],
            seen: vec![false; n],
            mood: vec![false; n],
            in_phrase: vec![false; n],
            cat,
            now_year: ctx.now_year,
            members: ctx.members.iter().map(|m| text::fold(m)).collect(),
            out: Parsed::default(),
        }
    }

    fn run(&mut self) {
        // Occasions, not asks: "movie night" is no request for a movie.
        const OCCASIONS: &[&str] = &[
            "movie night",
            "film night",
            "movie night tonight",
            "movie marathon",
            "movie time",
            "for movie night",
            "rainy sunday",
            "rainy day",
            "lazy sunday",
        ];
        while let Some((i, n)) = self.find_any(OCCASIONS) {
            self.take(i, n);
        }
        self.anchors();
        // Durations first: "we've got 90 minutes" is no claim of ownership,
        // and "PG max 95 minutes" gives its "max" to the minutes.
        self.decades();
        self.runtime();
        self.runtime_leftovers();
        self.membership();
        self.ownership();
        self.certification();
        self.years();
        self.recency();
        self.people();
        self.postfix_negations();
        self.concepts();
        self.sweep_genres();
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
            if !self.free(i + k) || self.toks[i + k] != w || (k > 0 && self.brk[i + k]) {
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
        // Never across a clause boundary: "2 hours max, rated PG".
        if self.brk.get(end) == Some(&true) {
            return None;
        }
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
        #[rustfmt::skip]
        const TRIGGERS: &[&str] = &[
            "similar to", "in the vein of", "along the lines of", "reminds me of",
            "reminiscent of", "in the style of", "same vibe as", "same vibes as", "same feel as",
            "a la", "something like", "movies like", "movie like", "films like", "film like",
            "shows like", "show like", "stuff like", "more like", "anything like", "kind of like",
            "sort of like", "comparable to", "if we liked", "if i liked", "we liked", "i liked",
            "we loved", "i loved", "fans of", "just watched", "just saw", "just finished",
            "just rewatched", "we just watched", "i just watched", "to watch after",
            "watch after", "watch next after", "my favorite is", "my favourite is",
            "our favorite is", "our favourite is", "my favorite movie is", "we enjoyed",
            "i enjoyed", "really liked", "really loved", "we really liked", "i really liked",
            "obsessed with", "cant get enough of", "big fan of", "huge fan of", "in the mood of",
            "close to", "akin to", "resembling", "that resemble", "the same as", "liked", "loved",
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
            "more", "set", "starring", "and", "find", "want", "no", "max", "in", "to",
        ];
        // What trails a title in "just watched X and want more of that".
        #[rustfmt::skip]
        const TAILS: &[&str] = &[
            "and want more of that", "and want more of it", "and want more like it",
            "and want more like that", "and want more", "and wanted more", "and loved it",
            "and liked it", "and want something similar", "and need more", "want more like it",
            "find me similar ones", "find similar ones", "similar ones", "something similar",
            "more like it", "more like that", "more of that", "more of the same",
            "and want something like it", "and want similar", "what next", "whats next",
        ];
        // "<title> but something else", "<title> vibes": the anchor comes first.
        #[rustfmt::skip]
        const AFTER: &[&str] = &[
            "but something else", "but something different", "but different", "but not that",
            "vibes", "vibe", "esque", "type movies", "type films", "type movie", "type stuff",
            "style movies", "style films", "kind of movie", "kind of film", "kind of thing",
            "type of movie", "type of film", "or similar", "or something similar",
            "or something like it", "and similar", "and the like", "again but different",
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
                end += self.at_any(end, TAILS).unwrap_or(0);
                // "shows like X" still says shows: leave the noun for its
                // own match.
                let noun = matches!(
                    self.tok(i),
                    "movies" | "movie" | "films" | "film" | "shows" | "show"
                );
                let from = i + usize::from(noun);
                self.take(from, end - from);
            }
            i = end.max(i + 1);
        }
        if !self.out.like.is_empty() {
            return;
        }
        for i in 1..self.toks.len() {
            let Some(n) = self.at_any(i, AFTER) else {
                continue;
            };
            // The longest exact title ending right before the phrase.
            let hit = (i.saturating_sub(7)..i).find_map(|start| {
                (start..i)
                    .all(|k| self.free(k))
                    .then(|| self.cat.title(&self.key(start, i)))
                    .flatten()
                    .filter(|t| t.votes >= 50)
                    .map(|t| (start, t))
            });
            if let Some((start, t)) = hit {
                self.out.like.push(t);
                self.take(start, i + n - start);
                break;
            }
        }
    }

    /// The longest run of tokens from `start` that names a catalog title:
    /// exact keys first (titles contain "with", "for", "but"), then a typo'd
    /// one up to the first word that usually ends a title mention. A year
    /// right after the title picks among namesakes ("Haunted Mansion (2023)")
    /// and is consumed with it.
    fn title_span(&self, start: usize, stops: &[&str]) -> Option<(usize, TitleRef)> {
        let limit = (start + 12).min(self.toks.len());
        let year_at = |k: usize| {
            self.free(k)
                .then(|| is_year(self.tok(k)))
                .flatten()
                .filter(|_| self.glued.get(k + 1) != Some(&true))
        };
        for end in (start + 1..=limit).rev() {
            if !(start..end).all(|k| self.free(k)) {
                continue;
            }
            let key = self.key(start, end);
            if let Some(y) = year_at(end)
                && let Some(t) = self.cat.title_dated(&key, y)
            {
                return Some((end + 1 - start, t));
            }
            if let Some(t) = self.cat.title(&key)
                && t.votes >= 20
            {
                return Some((end - start, t));
            }
        }
        let stop = (start..limit)
            .find(|&k| !self.free(k) || stops.contains(&self.tok(k)) || year_at(k).is_some())
            .unwrap_or(limit);
        for end in (start + 1..=stop).rev() {
            let key = self.key(start, end);
            let year = year_at(end);
            if key.len() >= 5
                && let Some(t) = self.cat.title_fuzzy(&key, year)
            {
                return Some((end - start + usize::from(year.is_some()), t));
            }
        }
        None
    }

    // ---- watched / owned --------------------------------------------------

    fn membership(&mut self) {
        #[rustfmt::skip]
        const SUBJECT: &[&str] = &[
            "we", "i", "that", "which", "weve", "ive", "the", "kids", "family", "of", "us", "none",
            "nobody", "noone", "one", "no", "any", "anyone", "ones", "stuff", "things", "titles",
            "something", "anything", "and", "but", "ours", "they", "theyve", "both", "nor", "or",
            "neither", "either", "all", "me", "myself", "ourselves", "you", "he", "she", "has",
            "have", "had", "ever", "still", "would", "be", "is", "thats", "who",
        ];
        #[rustfmt::skip]
        const NOT_OWNED: &[&str] = &[
            "dont own", "do not own", "dont have", "do not have", "dont already have",
            "dont already own", "dont yet own", "dont yet have", "havent got",
            "not in our library", "not in the library", "not in my library", "not in library",
            "isnt in our library", "isnt in the library", "arent in our library",
            "not yet in our library", "not already in our library", "not owned", "unowned",
            "missing from our library", "missing from the library", "outside our library",
            "to add", "to download", "to request", "to buy", "to grab", "to acquire",
            "worth adding", "should add", "could add", "we should get", "add to our library",
            "add to the library", "to add to our library", "to add to the library", "not on plex",
            "not on the server", "not on our server", "new additions", "dont own yet",
            "dont have yet", "not in our collection", "not in my collection", "we lack",
            "we are missing", "were missing", "not one we have", "not ones we have",
            "not something we have", "not one we own", "not ones we own",
            "to add to our collection", "for the library", "not have", "not own",
        ];
        #[rustfmt::skip]
        const OWNED: &[&str] = &[
            "we own", "i own", "we already own", "we already have", "weve got", "ive got",
            "one we have", "ones we have", "stuff we have", "something we have",
            "anything we have", "movies we have", "films we have", "shows we have",
            "in our library", "in my library", "in the library",
            "in library", "in our collection", "in my collection", "in the collection",
            "on our server", "on the server", "on my server", "on our plex", "on plex",
            "on the nas", "already downloaded", "downloaded", "that we have", "already have",
            "already own", "from our library", "from the library", "from my library",
            "from our collection", "our library", "my library", "available now",
            "ready to watch", "we can watch right now", "on hand", "that we own",
            "weve already got", "on the shelf", "we already got", "from what we have",
            "from what we own", "out of what we have", "out of what we own", "of ours",
        ];
        #[rustfmt::skip]
        const UNWATCHED: &[&str] = &[
            "unwatched", "unseen", "new to us", "new to me", "new for us", "new for me",
            "first time viewing",
            "still need to watch", "still need to see", "not seen", "never seen", "not watched",
            "never watched", "not yet seen", "not yet watched", "havent gotten to",
            "havent got to", "havent got round to", "missed", "havent gotten around to",
            "new to the family", "fresh to us", "none of us have seen", "none of us has seen",
            "nobody has seen", "no one has seen", "noone has seen", "none of us have watched",
            "nobody has watched", "no one has watched", "nobody here has seen",
            "neither of us has seen", "neither of us have seen",
        ];
        #[rustfmt::skip]
        const WATCHED: &[&str] = &[
            "rewatch", "re watch", "rewatchable", "watch again", "see again", "seen before",
            "weve seen", "we have seen", "already seen", "already watched", "we watched",
            "ive seen", "i watched", "weve watched", "ive watched", "to revisit", "revisit",
            "weve already seen", "weve already watched", "ive already seen", "we saw",
            "watched before", "i have seen", "i saw", "old favorite", "old favourite",
            "old favorites", "old favourites",
        ];
        #[rustfmt::skip]
        const NEGATOR: &[&str] = &[
            "havent", "have not", "hasnt", "has not", "didnt", "did not", "never", "aint", "havnt",
            "hadnt", "have never", "has never", "havent ever", "not",
        ];
        const BETWEEN: &[&str] = &["yet", "ever", "already", "all", "both", "actually", "even"];
        const SEE: &[&str] = &["seen", "watched", "watch", "see", "caught", "viewed", "saw"];

        // "new to sam", "new for kid".
        for i in 0..self.toks.len() {
            if self
                .at_any(i, &["new to", "new for", "fresh to", "fresh for"])
                .is_some()
                && self.free(i + 2 + usize::from(self.tok(i + 2) == "both"))
                && self
                    .members
                    .iter()
                    .any(|m| m == self.tok(i + 2 + usize::from(self.tok(i + 2) == "both")))
            {
                let mut end = i + 2 + usize::from(self.tok(i + 2) == "both");
                while self.free(end)
                    && (self.members.iter().any(|m| m == self.tok(end))
                        || matches!(self.tok(end), "and" | "or"))
                {
                    let t = self.tok(end).to_string();
                    if self.members.contains(&t) && !self.out.watchers.contains(&t) {
                        self.out.watchers.push(t);
                    }
                    end += 1;
                }
                self.take(i, end - i);
                self.take_subject(i, SUBJECT);
                self.out.watched = Some(false);
            }
        }
        // Whole phrases first: "new to me (not watched)" must not lose its
        // "me" to the negation that follows it.
        while let Some((i, n)) = self.find_any(UNWATCHED) {
            self.take(i, n);
            self.take_subject(i, SUBJECT);
            self.watchers_after(i + n);
            self.out.watched = Some(false);
        }
        // "haven't seen", "has never watched", "didn't see"; also the typos
        // people make of the contraction ("hanst", "havnt").
        for i in 0..self.toks.len() {
            let typo = self.free(i) && {
                let t = self.tok(i);
                (5..=7).contains(&t.len())
                    && self.cat.word_df(t) == 0
                    && ["havent", "hasnt", "didnt"]
                        .iter()
                        .any(|w| text::edit_distance(t, w, 1).is_some())
            };
            let Some(n) = self.at_any(i, NEGATOR).or(typo.then_some(1)) else {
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
                // "haven't seen before", but not "haven't seen, before 1960".
                while matches!(self.tok(end), "yet" | "before" | "already")
                    && !self.brk[end]
                    && !(self.tok(end) == "before"
                        && (self.tok(end + 1) == "the"
                            || self
                                .tok(end + 1)
                                .as_bytes()
                                .first()
                                .is_some_and(u8::is_ascii_digit)))
                {
                    end += 1;
                }
                self.take(i, end - i);
                self.take_subject(i, SUBJECT);
                self.watchers_after(end);
                self.out.watched = Some(false);
            }
        }
        // "neither kid nor sam has seen", "none of us have watched".
        const SEEN: &[&str] = &[
            "has seen",
            "have seen",
            "has watched",
            "have watched",
            "has ever seen",
            "have ever seen",
            "saw",
            "watched",
        ];
        for i in 0..self.toks.len() {
            let Some(n) = self.at_any(i, SEEN) else {
                continue;
            };
            // Within the clause: a "none of that" before the comma is not
            // this clause's subject.
            let Some(start) = (i.saturating_sub(7)..i)
                .rev()
                .take_while(|&k| !self.brk[k + 1])
                .find(|&k| {
                    self.free(k) && matches!(self.tok(k), "neither" | "none" | "nobody" | "noone")
                })
            else {
                continue;
            };
            self.take(i, n);
            self.take_subject(i, SUBJECT);
            self.take(start, 1);
            self.out.watched = Some(false);
        }
        // The nouns and "skip what ... watched" first: "skip what sam already
        // watched" is no wish for a rewatch.
        self.watch_cues();
        while let Some((i, n)) = self.find_any(WATCHED) {
            self.take(i, n);
            self.take_subject(i, SUBJECT);
            self.out.watched.get_or_insert(true);
        }
        for (table, value) in [(NOT_OWNED, false), (OWNED, true)] {
            while let Some((i, n)) = self.find_any(table) {
                // "not already in the library", "new to our collection":
                // a denial just before the phrase turns it around.
                const DENIAL: &[&str] = &[
                    "not",
                    "isnt",
                    "arent",
                    "never",
                    "nothing",
                    "absent",
                    "missing",
                    "new",
                    "no",
                    "without",
                    "outside",
                    "beyond",
                    "dont",
                    "doesnt",
                    "wasnt",
                    "non",
                    "leave",
                    "leaving",
                    "omit",
                    "omitting",
                    "skip",
                    "skipping",
                    "exclude",
                    "excluding",
                    "drop",
                    "dropping",
                    "avoid",
                    "avoiding",
                    "minus",
                    "except",
                    "ignore",
                    "ignoring",
                ];
                const BETWEEN: &[&str] = &[
                    "out",
                    "anything",
                    "everything",
                    "whatever",
                    "whats",
                    "stuff",
                    "things",
                    "titles",
                    "any",
                    "all",
                    "the",
                    "already",
                    "want",
                    "wanna",
                    "need",
                    "have",
                    "going",
                    "we",
                    "i",
                    "yet",
                    "currently",
                    "something",
                    "one",
                    "ones",
                    "a",
                    "that",
                    "thats",
                    "is",
                    "its",
                    "really",
                    "actually",
                    "still",
                    "even",
                    "to",
                    "be",
                ];
                // Only through function words: "no horror in our library"
                // denies the horror, not the library.
                let mut k = i;
                let mut denied = None;
                while k > 0 && i - k < 4 && self.free(k - 1) {
                    let w = self.tok(k - 1);
                    if DENIAL.contains(&w) {
                        denied = Some(k - 1);
                        break;
                    }
                    if !BETWEEN.contains(&w) {
                        break;
                    }
                    k -= 1;
                }
                // Either way round: "not in our library" is not owned, "we
                // don't want to download anything" is owned.
                let real = |k: usize| {
                    matches!(
                        self.tok(k),
                        "not" | "dont" | "doesnt" | "never" | "no" | "without"
                    )
                };
                let (i, n, value) = match denied {
                    Some(k) if value => (k, i + n - k, false),
                    // "something new to acquire" is not a denial of acquiring.
                    Some(k) if real(k) => (k, i + n - k, true),
                    _ => (i, n, value),
                };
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

    /// Consume the subject words leading up to a phrase ("that none of
    /// us"), noting any household member named among them ("sam and alex
    /// both").
    fn take_subject(&mut self, i: usize, subject: &[&str]) {
        let mut k = i;
        while k > 0 && self.free(k - 1) {
            let t = self.tok(k - 1).to_string();
            let member = self.members.contains(&t);
            if !member && !subject.contains(&t.as_str()) {
                break;
            }
            // "sam has | not seen": the auxiliary only right at the phrase.
            if matches!(t.as_str(), "has" | "have" | "had")
                && !(k == i && matches!(self.tok(i), "not" | "never" | "seen" | "watched"))
            {
                break;
            }
            // A clause boundary ends the subject: "we own, sam hasn't seen".
            if self.brk[k] && k != i {
                break;
            }
            // "for the kids we haven't seen": the kids are the audience
            // there, not the ones who have not seen it.
            let audience = |at: usize| matches!(self.tok(at), "kids" | "family");
            if (audience(k - 1)
                && k >= 2
                && (matches!(self.tok(k - 2), "for" | "with")
                    || (k >= 3
                        && matches!(self.tok(k - 2), "the" | "my" | "our")
                        && matches!(self.tok(k - 3), "for" | "with"))))
                || (matches!(t.as_str(), "the" | "my" | "our")
                    && k >= 2
                    && matches!(self.tok(k - 2), "for" | "with")
                    && audience(k))
            {
                break;
            }
            if member && !self.out.watchers.contains(&t) {
                self.out.watchers.insert(0, t);
            }
            k -= 1;
            self.take(k, 1);
        }
    }

    /// "not seen by sam", "unwatched by kid and alex".
    fn watchers_after(&mut self, end: usize) {
        if self.tok(end) != "by" {
            return;
        }
        let mut k = end + 1;
        let mut found = false;
        while self.free(k) {
            let t = self.tok(k).to_string();
            if self.members.contains(&t) {
                if !self.out.watchers.contains(&t) {
                    self.out.watchers.push(t);
                }
                found = true;
            } else if !matches!(t.as_str(), "and" | "or" | "nor" | "either" | "both" | "by") {
                break;
            }
            k += 1;
        }
        if found {
            self.take(end, k - end);
        }
    }

    // ---- certification ----------------------------------------------------

    fn certification(&mut self) {
        #[rustfmt::skip]
        const CEIL_AFTER: &[&str] = &[
            "or under", "or below", "or lower", "or less", "and under", "and below", "and lower",
            "or younger", "or milder", "max", "maximum", "at most", "at the most", "tops",
            "or tamer", "or gentler", "or softer", "or cleaner",
        ];
        #[rustfmt::skip]
        const CEIL_BEFORE: &[&str] = &[
            "up to", "max", "maximum", "no higher than", "nothing above", "nothing over",
            "at most", "not above", "no more than", "nothing higher than", "capped at",
            "nothing rated above", "nothing rated higher than", "not over", "no worse than",
            "nothing higher than", "nothing rated over", "rated no higher than", "not rated above",
            "not rated higher than", "nothing more than", "no more than a", "not higher than",
            "nothing worse than", "nothing stronger than",
        ];
        #[rustfmt::skip]
        const EXCLUDE_BEFORE: &[&str] = &[
            "below", "under", "lower than", "milder than", "rated below", "rated under",
            "no", "not", "nothing", "non", "not rated", "nothing rated", "no rated", "isnt",
            "isnt rated", "arent rated", "not an", "not a",
        ];
        const FLOOR_AFTER: &[&str] = &["or above", "or higher", "and above", "and up", "or over"];
        let mut i = 0;
        while i < self.toks.len() {
            let Some((sev, n)) = self.rating_at(i) else {
                i += 1;
                continue;
            };
            if let Some((from, to)) = self.rating_by_cue(i, n, sev) {
                self.take(from, to - from);
                i = to;
                continue;
            }
            let (mut start, mut end) = (i, i + n);
            // "rated PG", "PG rated", "PG-rated", "a PG rating".
            let rated_before = self.before_any(start, &["rated", "rating", "certificate", "cert"]);
            let rated_after = self.at_any(end, &["rated", "rating", "ratings", "certificate"]);
            // A bare "g" or "r" is a letter, not a rating.
            let in_list =
                matches!(self.tok(i + 1), "or" | "and") && matches!(self.tok(i + 2), "pg" | "pg13");
            if n == 1
                && matches!(self.tok(i), "g" | "r")
                && rated_before.is_none()
                && rated_after.is_none()
                && !in_list
            {
                i += 1;
                continue;
            }
            start -= rated_before.unwrap_or(0);
            end += rated_after.unwrap_or(0);
            // "PG or G", "G and PG": a list of ratings is the range it spans.
            let listed = matches!(self.tok(end), "or" | "and")
                .then(|| self.rating_at(end + 1))
                .flatten()
                .filter(|&(_, k)| k > 1 || !matches!(self.tok(end + 1), "r") || n > 1);
            if let Some((other, k)) = listed {
                end += 1 + k;
                end += self
                    .at_any(end, &["rated", "rating", "ratings"])
                    .unwrap_or(0);
                let (lo, hi) = (sev.min(other), sev.max(other));
                self.out.cert_min = Some(lo);
                self.out.cert_max = Some(self.out.cert_max.map_or(hi, |m| m.min(hi)));
                // "PG or G" down to G is simply a ceiling.
                if lo == 0 {
                    self.out.cert_min = None;
                }
            } else {
                // A bound can sit before the rating, after it, or both
                // ("nothing above PG-13 at most"); a suffix that is really
                // the start of a duration ("PG max 95 minutes") is not ours.
                let numbered = |at: usize| self.duration_at(at).is_some();
                let ceil_after = self.at_any(end, CEIL_AFTER).filter(|&k| !numbered(end + k));
                let floor_after = self
                    .at_any(end, FLOOR_AFTER)
                    .filter(|&k| !numbered(end + k));
                let ceil_before = self.before_any(start, CEIL_BEFORE);
                let exclude_before = self.before_any(start, EXCLUDE_BEFORE);
                let cap = |max: &mut Option<u8>, v: u8| *max = Some(max.map_or(v, |m| m.min(v)));
                let mut bounded = false;
                if let Some(k) = ceil_after {
                    end += k;
                    cap(&mut self.out.cert_max, sev);
                    bounded = true;
                } else if let Some(k) = floor_after {
                    end += k;
                    self.out.cert_min = Some(sev);
                    bounded = true;
                }
                if let Some(k) = ceil_before {
                    start -= k;
                    cap(&mut self.out.cert_max, sev);
                    bounded = true;
                } else if let Some(k) = exclude_before {
                    start -= k;
                    // "nothing R-rated": everything milder. With "or under"
                    // after it the rating itself was already allowed.
                    if !bounded && sev > 0 {
                        cap(&mut self.out.cert_max, sev - 1);
                    }
                    bounded = true;
                }
                if !bounded {
                    // "a PG-13 action movie" means that rating; the stricter reading.
                    self.out.cert_min = Some(sev);
                    cap(&mut self.out.cert_max, sev);
                }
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

    /// A rating bounded by the words around it rather than by a set phrase:
    /// "tamer than PG-13", "G is the limit", "tops out at R", "whose rating
    /// doesn't go over PG", "R at the highest", "a G or a softer rating".
    /// Sets the bound and returns the token span to consume, or None when
    /// the clause says nothing about direction.
    fn rating_by_cue(&mut self, i: usize, n: usize, sev: u8) -> Option<(usize, usize)> {
        const MILDER: &[&str] = &[
            "tamer", "softer", "milder", "gentler", "lower", "below", "under", "beneath", "weaker",
            "cleaner", "less", "lighter",
        ];
        const STRONGER: &[&str] = &[
            "higher", "above", "stronger", "harder", "over", "worse", "past",
        ];
        #[rustfmt::skip]
        const CEILING: &[&str] = &[
            "tops", "top", "max", "maximum", "limit", "highest", "ceiling", "capped", "cap",
            "most", "strongest", "upper", "keep", "within",
        ];
        const ABOUT_RATING: &[&str] = &[
            "rating",
            "rated",
            "ratings",
            "certificate",
            "certification",
            "cert",
            "classification",
        ];
        // Small words that belong to such a phrase and go with it.
        #[rustfmt::skip]
        const GLUE: &[&str] = &[
            "a", "an", "the", "than", "or", "at", "is", "for", "to", "out", "no", "not",
            "nothing", "doesnt", "dont", "go", "goes", "got", "with", "whose", "that", "and",
            "it", "its", "be", "of", "as", "too", "strong", "anything", "any", "thats", "should",
            "must", "up",
        ];
        let glue = |k: usize| {
            let t = self.tok(k);
            self.free(k)
                && (GLUE.contains(&t)
                    || MILDER.contains(&t)
                    || STRONGER.contains(&t)
                    || CEILING.contains(&t)
                    || ABOUT_RATING.contains(&t))
        };
        let mut from = i;
        while from > 0 && i - from < 6 && !self.brk[from] && glue(from - 1) {
            from -= 1;
        }
        let mut to = i + n;
        let compares = |k: usize| {
            k < self.toks.len()
                && (MILDER.contains(&self.tok(k)) || STRONGER.contains(&self.tok(k)))
        };
        while to < self.toks.len() && to - (i + n) < 5 && !self.brk[to] && glue(to) {
            // A denial after the rating opens the next wish ("PG-13 or below
            // no cartoons") unless it compares ("PG, nothing higher").
            let denial = matches!(
                self.tok(to),
                "no" | "not" | "nothing" | "dont" | "doesnt" | "anything" | "any"
            );
            if denial && !compares(to + 1) {
                break;
            }
            to += 1;
        }
        // Joining words left dangling at the end join something else.
        while to > i + n
            && matches!(
                self.tok(to - 1),
                "and"
                    | "or"
                    | "with"
                    | "that"
                    | "a"
                    | "an"
                    | "the"
                    | "for"
                    | "to"
                    | "it"
                    | "its"
                    | "whose"
                    | "as"
                    | "of"
                    | "at"
                    | "must"
                    | "should"
                    | "be"
                    | "is"
                    | "thats"
            )
        {
            to -= 1;
        }
        let before: Vec<&str> = (from..i).map(|k| self.tok(k)).collect();
        let after: Vec<&str> = (i + n..to).map(|k| self.tok(k)).collect();
        let any = |list: &[&str]| before.iter().chain(after.iter()).any(|w| list.contains(w));
        // A lone "g" or "r" is a rating only in a clause that talks ratings.
        let lone = n == 1 && matches!(self.tok(i), "g" | "r");
        if lone && !(any(ABOUT_RATING) || any(CEILING) || any(MILDER) || any(STRONGER)) {
            return None;
        }
        let denied = before
            .iter()
            .any(|w| matches!(*w, "no" | "not" | "nothing" | "doesnt" | "dont"));
        // What stands before the rating compares against it; what follows
        // "or" after it extends it.
        let milder_before = before.iter().any(|w| MILDER.contains(w));
        let stronger_before = before.iter().any(|w| STRONGER.contains(w));
        let or_after = after.first() == Some(&"or") || after.first() == Some(&"and");
        let milder_after = or_after && after.iter().any(|w| MILDER.contains(w));
        let stronger_after = or_after && after.iter().any(|w| STRONGER.contains(w));
        let too_strong = after.windows(2).any(|w| w == ["too", "strong"]);
        // "R at the highest", also when the last word is beyond repair.
        let at_the = after.len() >= 2 && after[0] == "at" && after[1] == "the";
        let cap = |max: &mut Option<u8>, v: u8| *max = Some(max.map_or(v, |m| m.min(v)));
        if (milder_before && !denied) || too_strong {
            // "tamer than PG-13", "below an R", "PG-13 is too strong".
            if sev == 0 {
                return None;
            }
            cap(&mut self.out.cert_max, sev - 1);
        } else if (stronger_before && denied) || milder_after || any(CEILING) || at_the {
            // "no higher than R", "R or tamer", "G is the limit".
            cap(&mut self.out.cert_max, sev);
        } else if stronger_after {
            self.out.cert_min = Some(sev);
        } else {
            // "stronger than PG" with no denial in sight is more likely a
            // mangled "nothing stronger than PG" than a wish for R: leave
            // it to the exact reading, which is never too lax.
            return None;
        }
        Some((from, to))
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
        #[rustfmt::skip]
        const WORDS: &[(&str, i32)] = &[
            ("twenties", 1920), ("thirties", 1930), ("forties", 1940), ("fourties", 1940),
            ("fifties", 1950), ("sixties", 1960), ("seventies", 1970), ("eighties", 1980),
            ("nineties", 1990), ("ninties", 1990), ("noughties", 2000), ("aughts", 2000),
            ("naughties", 2000), ("oughts", 2000), ("teens", 2010), ("tens", 2010),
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
                } else if i > 0
                    && self.tok(i - 1) == "twenty"
                    && matches!(t, "twenties" | "tens" | "teens")
                {
                    // "the twenty-twenties".
                    hit = Some((if t == "twenties" { 2020 } else { 2010 }, 1));
                } else if t == "thousands" && i > 0 && self.tok(i - 1) == "two" {
                    hit = Some((2000, 1));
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
            // "80s or earlier", "90s onwards".
            let (decade_lo, decade_hi) = (lo, hi);
            let after = if let Some(k) = self.at_any(end, YEAR_OR_EARLIER) {
                end += k;
                Some(Cmp::Max)
            } else if let Some(k) = self
                .at_any(end, YEAR_OR_LATER)
                // "the 80s and up to PG": the "up" is the rating's.
                .filter(|&k| self.tok(end + k) != "to")
                .or_else(|| {
                    // "from the 90s on", but not "90s on the shelf".
                    self.at(end, "on")
                        .filter(|_| !self.free(end + 1) || self.brk[end + 1])
                })
            {
                end += k;
                Some(Cmp::Min)
            } else {
                None
            };
            let bound = self.bound_before(start).filter(|&(k, _)| {
                !(k == 1
                    && matches!(
                        self.tok(start - 1),
                        "from" | "under" | "below" | "over" | "above" | "past" | "by"
                    ))
            });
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
            let (lo, hi) = match after {
                Some(Cmp::Max) => (None, Some(decade_hi)),
                Some(_) => (Some(decade_lo), None),
                None => (lo, hi),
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
        if self.brk.get(start) == Some(&true) {
            return None;
        }
        #[rustfmt::skip]
        const TABLE: &[(&str, Cmp)] = &[
            ("before", Cmp::Below), ("pre", Cmp::Below), ("prior to", Cmp::Below),
            ("older than", Cmp::Below), ("earlier than", Cmp::Below), ("until", Cmp::Max),
            ("up to", Cmp::Max), ("through", Cmp::Max), ("no later than", Cmp::Max),
            ("not after", Cmp::Max), ("up until", Cmp::Max), ("or earlier", Cmp::Max),
            ("after", Cmp::Above), ("post", Cmp::Above), ("newer than", Cmp::Above),
            ("later than", Cmp::Above), ("since", Cmp::Min), ("from", Cmp::Min),
            ("not before", Cmp::Min), ("no earlier than", Cmp::Min), ("starting", Cmp::Min),
            ("starting from", Cmp::Min), ("made before", Cmp::Below),
            ("released before", Cmp::Below), ("made after", Cmp::Above),
            ("released after", Cmp::Above), ("made since", Cmp::Min), ("released since", Cmp::Min),
            ("nothing after", Cmp::Max), ("nothing before", Cmp::Min),
            ("nothing newer than", Cmp::Max), ("nothing older than", Cmp::Min),
            ("came out before", Cmp::Below), ("b4", Cmp::Below), ("befor", Cmp::Below),
            ("bfore", Cmp::Below), ("preceding", Cmp::Below), ("predating", Cmp::Below),
            ("that predate", Cmp::Below), ("under", Cmp::Below), ("below", Cmp::Below),
            ("out before", Cmp::Below), ("from before", Cmp::Below), ("dated before", Cmp::Below),
            ("anything before", Cmp::Below), ("something before", Cmp::Below),
            ("no newer than", Cmp::Max), ("not newer than", Cmp::Max), ("at most", Cmp::Max),
            ("no more recent than", Cmp::Max), ("not later than", Cmp::Max),
            ("nothing later than", Cmp::Max), ("nothing past", Cmp::Max), ("not past", Cmp::Max),
            ("til", Cmp::Max), ("till", Cmp::Max), ("ending", Cmp::Max), ("ending in", Cmp::Max),
            ("by", Cmp::Max), ("as late as", Cmp::Max), ("stopping at", Cmp::Max),
            ("over", Cmp::Above), ("above", Cmp::Above), ("past", Cmp::Above),
            ("from after", Cmp::Above), ("out after", Cmp::Above), ("anything after", Cmp::Above),
            ("something after", Cmp::Above), ("more recent than", Cmp::Above),
            ("aftr", Cmp::Above), ("afer", Cmp::Above), ("following", Cmp::Above),
            ("not older than", Cmp::Min), ("no older than", Cmp::Min), ("at least", Cmp::Min),
            ("sinse", Cmp::Min), ("sicne", Cmp::Min), ("beginning", Cmp::Min),
            ("beginning in", Cmp::Min), ("starting in", Cmp::Min), ("starting with", Cmp::Min),
            ("as early as", Cmp::Min), ("made from", Cmp::Min), ("dating from", Cmp::Min),
            ("as of", Cmp::Min), ("nothing earlier than", Cmp::Min), ("came out after", Cmp::Above),
        ];
        TABLE
            .iter()
            .filter_map(|&(p, c)| {
                let n = p.split(' ').count();
                (n <= start
                    && self.at(start - n, p).is_some()
                    && !(n == 1 && self.closes_previous(start - 1)))
                .then_some((n, c))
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
            // The second year of a range, across "to", "up to", "and",
            // "through": at most two small words away.
            const RANGE: &[&str] = &[
                "to", "up", "and", "through", "thru", "until", "till", "upto",
            ];
            let second = (1..=3).find_map(|off| {
                ((1..off).all(|k| RANGE.contains(&self.tok(i + k)) && !self.brk[i + k])
                    && !self.brk.get(i + off).copied().unwrap_or(true))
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
                        let c = match (self.denied_before(start), c) {
                            (Some(d), Cmp::Below) => {
                                start = d;
                                Cmp::Min
                            }
                            (Some(d), Cmp::Above) => {
                                start = d;
                                Cmp::Max
                            }
                            _ => c,
                        };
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
                    // No bound next to it: the clause may still say which
                    // way ("skip anything predating 2008").
                    None => match self.bound_in_clause(start, end, true) {
                        Cmp::Below => (None, Some(y - 1)),
                        Cmp::Max => (None, Some(y)),
                        Cmp::Above => (Some(y + 1), None),
                        Cmp::Min => (Some(y), None),
                        Cmp::About => (Some(y), Some(y)),
                    },
                };
                let (mut lo, mut hi) = (lo, hi);
                if let Some(k) = self.at_any(end, YEAR_OR_LATER).or_else(|| {
                    // "from 2010 on", but not "2010 on the shelf".
                    self.at(end, "on")
                        .filter(|_| !self.free(end + 1) || self.brk[end + 1])
                }) {
                    end += k;
                    (lo, hi) = (Some(y), None);
                } else if let Some(k) = self.at_any(end, YEAR_OR_EARLIER) {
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
        #[rustfmt::skip]
        const TABLE: &[(&str, i32)] = &[
            ("this year", 0), ("this years", 0), ("last year", 1), ("last years", 1),
            ("just came out", 1), ("just released", 1), ("just out", 1), ("brand new", 1),
            ("came out recently", RECENT_YEARS), ("released recently", RECENT_YEARS),
            ("new releases", NEW_YEARS), ("new release", NEW_YEARS), ("recent", RECENT_YEARS),
            ("recently", RECENT_YEARS), ("recentish", RECENT_YEARS), ("recent ish", RECENT_YEARS),
            ("newish", RECENT_YEARS), ("fairly recent", RECENT_YEARS), ("latest", NEW_YEARS),
            ("newest", NEW_YEARS), ("new", NEW_YEARS), ("newer", RECENT_YEARS),
            ("current", NEW_YEARS), ("fresh", NEW_YEARS), ("this decade", -1), ("modern", -2),
            ("contemporary", -2), ("modern day", -2),
        ];
        #[rustfmt::skip]
        const OLD: &[(&str, i32)] = &[
            ("old", OLD_UNTIL), ("older", OLD_UNTIL), ("oldie", OLD_UNTIL), ("oldies", OLD_UNTIL),
            ("old school", OLD_UNTIL), ("oldschool", OLD_UNTIL), ("old timey", VINTAGE_UNTIL),
            ("vintage", VINTAGE_UNTIL), ("golden age", VINTAGE_UNTIL),
            ("classic hollywood", VINTAGE_UNTIL), ("old hollywood", VINTAGE_UNTIL),
            ("black and white", VINTAGE_UNTIL), ("from back in the day", OLD_UNTIL),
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
            ) || (t == "h" && self.glued[i])
                || (t.len() >= 4
                    && (text::edit_distance(t, "hours", 1).is_some()
                        || text::edit_distance(t, "hour", 1).is_some())
                    && !matches!(
                        t,
                        "your" | "four" | "pour" | "tour" | "house" | "sour" | "hurt"
                    )))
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
                    } else if and == 0
                        && (self.glued[j]
                            || self.tok(j - 1) == "h"
                            || (m >= 5.0 && m % 5.0 == 0.0 && self.tok(j + n) != "s"))
                    {
                        // "2h30", "1 hr 30".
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
        #[rustfmt::skip]
        const BEFORE: &[(&str, Cmp)] = &[
            ("under", Cmp::Below), ("less than", Cmp::Below), ("below", Cmp::Below),
            ("shorter than", Cmp::Below), ("fewer than", Cmp::Below), ("inside", Cmp::Below),
            ("not over", Cmp::Max), ("no longer than", Cmp::Max), ("no more than", Cmp::Max),
            ("not more than", Cmp::Max), ("not longer than", Cmp::Max), ("at most", Cmp::Max),
            ("at the most", Cmp::Max), ("max", Cmp::Max), ("maximum", Cmp::Max),
            ("maximum of", Cmp::Max), ("max of", Cmp::Max), ("up to", Cmp::Max),
            ("within", Cmp::Max), ("nothing over", Cmp::Max), ("nothing longer than", Cmp::Max),
            ("doesnt exceed", Cmp::Max), ("not exceeding", Cmp::Max), ("capped at", Cmp::Max),
            ("only have", Cmp::Max), ("only got", Cmp::Max), ("weve only got", Cmp::Max),
            ("we only have", Cmp::Max), ("fits in", Cmp::Max), ("fit in", Cmp::Max),
            ("over", Cmp::Above), ("more than", Cmp::Above), ("longer than", Cmp::Above),
            ("above", Cmp::Above), ("exceeding", Cmp::Above), ("at least", Cmp::Min),
            ("minimum", Cmp::Min), ("min", Cmp::Min), ("minimum of", Cmp::Min),
            ("no less than", Cmp::Min), ("no shorter than", Cmp::Min),
            ("not shorter than", Cmp::Min), ("nothing under", Cmp::Min),
            ("nothing shorter than", Cmp::Min), ("about", Cmp::About), ("around", Cmp::About),
            ("roughly", Cmp::About), ("approximately", Cmp::About), ("approx", Cmp::About),
            ("close to", Cmp::About), ("nearly", Cmp::About), ("almost", Cmp::About),
        ];
        #[rustfmt::skip]
        const AFTER: &[(&str, Cmp)] = &[
            ("or less", Cmp::Max), ("or under", Cmp::Max), ("or shorter", Cmp::Max),
            ("or fewer", Cmp::Max), ("or below", Cmp::Max), ("and under", Cmp::Max),
            ("and below", Cmp::Max), ("max", Cmp::Max), ("maximum", Cmp::Max), ("tops", Cmp::Max),
            ("at most", Cmp::Max), ("at the most", Cmp::Max), ("at the outside", Cmp::Max),
            ("limit", Cmp::Max), ("or more", Cmp::Min), ("or longer", Cmp::Min),
            ("or over", Cmp::Min), ("plus", Cmp::Min), ("and up", Cmp::Min),
            ("at least", Cmp::Min), ("minimum", Cmp::Min), ("and over", Cmp::Min),
            ("and longer", Cmp::Min), ("or so", Cmp::About), ("ish", Cmp::About),
            ("give or take", Cmp::About),
        ];
        #[rustfmt::skip]
        const LEAD: &[&str] = &[
            "runtime", "running time", "run time", "thats", "that is", "which is", "lasting",
            "runs", "that runs", "clocking in", "clocking in at", "length", "that are",
            "thats only", "a runtime of", "runtime of", "running", "and", "for", "in", "is", "of",
            "its", "thats just", "just", "only", "to watch in", "to fill", "watchable in",
            "that fits", "that fit", "we", "i", "weve", "a",
        ];
        #[rustfmt::skip]
        const TRAIL: &[&str] = &[
            "long", "runtime", "running time", "run time", "in length", "of runtime", "total",
            "to spare", "to kill", "free", "window", "slot",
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
                    && !self.brk[i + k]
                    && !(i > 0 && matches!(self.tok(i - 1), "pg" | "nc"))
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
            // "150+ minutes": the plus sits between the number and its unit.
            if let Some((v, k)) = self.number_at(i, false)
                && self.tok(i + k) == "plus"
                && (self.is_minute(i + k + 1) || self.is_hour(i + k + 1))
            {
                let mins = if self.is_hour(i + k + 1) { v * 60.0 } else { v };
                let lo = mins.round() as u32;
                self.out.runtime_min = Some(self.out.runtime_min.map_or(lo, |m| m.max(lo)));
                self.take(i, k + 2);
                i += k + 2;
                continue;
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
                    (len <= start
                        && !self.brk[start]
                        && self.at(start - len, p).is_some()
                        && !(len == 1 && self.closes_previous(start - 1)))
                    .then_some((len, c))
                })
                .max_by_key(|&(len, _)| len);
            let after = AFTER
                .iter()
                .filter_map(|&(p, c)| self.at(end, p).map(|len| (len, c)))
                .max_by_key(|&(len, _)| len);
            let cmp = match (before, after) {
                (Some((len, c)), _) if c != Cmp::About => {
                    start -= len;
                    match (self.denied_before(start), c) {
                        (Some(k), Cmp::Below) => {
                            start = k;
                            Cmp::Min
                        }
                        (Some(k), Cmp::Above) => {
                            start = k;
                            Cmp::Max
                        }
                        // "below 135 minutes is too short".
                        (None, Cmp::Below) if self.ruled_out_after(end) => Cmp::Min,
                        (None, Cmp::Above) if self.ruled_out_after(end) => Cmp::Max,
                        _ => c,
                    }
                }
                (_, Some((len, c))) => {
                    end += len;
                    c
                }
                (Some((len, c)), None) => {
                    start -= len;
                    c
                }
                // No comparison right next to it: read the clause.
                (None, None) => self.bound_in_clause(start, end, false),
            };
            let m = mins.round() as u32;
            let (lo, hi) = match cmp {
                Cmp::Below => (None, Some(m.saturating_sub(1))),
                Cmp::Max => (None, Some(m)),
                Cmp::Above => (Some(m + 1), None),
                Cmp::Min => (Some(m), None),
                Cmp::About => (Some(m.saturating_sub(20)), Some(m + 5)),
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

        #[rustfmt::skip]
        const NOT_LONG: &[&str] = &[
            "not too long", "not long", "not very long", "not so long", "not super long",
            "nothing long", "nothing too long", "isnt too long", "isnt long", "not overly long",
            "doesnt drag", "reasonable length", "not that long", "not a long one",
            "not crazy long", "nothing super long", "wont take all night", "isnt super long",
            "not really long", "without being too long", "arent too long", "not three hours",
            "not 3 hours", "nothing epic length", "not too lengthy", "not lengthy",
        ];
        const SHORT_FILM: &[&str] = &["short film", "short films", "shorts", "short subject"];
        #[rustfmt::skip]
        const SHORT: &[&str] = &[
            "short", "shortish", "quick", "brief", "on the short side", "on the shorter side",
            "shorter", "short and sweet", "quickie", "bite sized", "bitesized", "snappy",
            "doesnt take long", "wont take long", "not much time", "short on time",
        ];
        #[rustfmt::skip]
        const LONG: &[&str] = &[
            "long movie", "long film", "long movies", "long films", "something long",
            "really long", "long one", "lengthy", "long epic", "long runtime", "nice and long",
            "super long", "very long", "extra long",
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
                // "isn't very long" is the wish for the opposite.
                if (i.saturating_sub(2)..i).any(|k| {
                    matches!(
                        self.tok(k),
                        "not" | "isnt" | "arent" | "nothing" | "no" | "never"
                    )
                }) {
                    self.take(i, n);
                    if !explicit {
                        self.out.runtime_max = Some(NOT_LONG_MAX);
                    }
                    continue;
                }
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

    /// Is the comparison starting at `at` denied from just before it?
    /// "nothing released past 1960", "skip anything predating 2008", "not a
    /// minute over 75": the bound then means its opposite. Comparisons that
    /// carry their own negation ("no more than") are not asked about.
    fn denied_before(&self, at: usize) -> Option<usize> {
        const DENY: &[&str] = &[
            "nothing",
            "skip",
            "skipping",
            "exclude",
            "excluding",
            "without",
            "never",
            "not",
            "no",
            "wont",
            "doesnt",
            "dont",
            "cant",
            "shouldnt",
            "anything",
        ];
        #[rustfmt::skip]
        const FILL: &[&str] = &[
            "be", "is", "are", "any", "anything", "go", "goes", "going", "run", "runs",
            "running", "last", "lasts", "lasting", "it", "that", "thats", "to", "a", "want",
            "in", "at", "one", "ones", "thing", "things", "movie", "movies", "film", "films",
            "stuff", "which", "should", "can", "will", "must", "come", "comes", "clock", "minute", "second", "bit", "moment",
            "clocks", "clocking", "made", "released", "from", "dated", "out", "came",
        ];
        if matches!(self.tok(at), "nothing" | "no" | "not" | "never") {
            return None;
        }
        let mut k = at;
        while k > 0 && at - k < 4 && !self.brk[k] && self.free(k - 1) {
            k -= 1;
            // "anything past 100 min is out" needs its "is out"; a bare
            // "anything" denies nothing.
            // "we don't have", "not one we own": that denial is spoken for.
            if OTHER_BUSINESS_WORDS.contains(&self.tok(k)) {
                return None;
            }
            if DENY.contains(&self.tok(k)) && self.tok(k) != "anything" {
                return Some(k);
            }
            // Only small words may stand between a denial and what it
            // denies: "no horror under 2 hours" denies the horror.
            if !FILL.contains(&self.tok(k)) {
                return None;
            }
        }
        None
    }

    /// The bound just stated is what is not wanted.
    fn ruled_out_after(&self, end: usize) -> bool {
        const OUT: &[&str] = &[
            "is out",
            "are out",
            "is too short",
            "is too long",
            "too short",
            "too long",
            "is too much",
            "is off the table",
        ];
        (end..end + 2).any(|k| self.at_any(k, OUT).is_some())
    }

    /// A direction word that closes the phrase before it ("PG-13 or under 2
    /// hours": the "under" is the rating's).
    fn closes_previous(&self, k: usize) -> bool {
        k > 0
            && self.tok(k - 1) == "or"
            && matches!(
                self.tok(k),
                "under" | "below" | "over" | "above" | "lower" | "higher"
            )
    }

    /// Which way a number is meant when no comparison sits right next to it,
    /// from the words of its clause: a direction ("past", "beneath"), turned
    /// around by a negation ("nothing beneath 3 hrs" is a floor, "anything
    /// past 100 min is out" a ceiling), or a word that only ever caps or
    /// floors ("tops", "before bed", "to kill"). `year` picks the vocabulary.
    /// With no cue at all a duration is a ceiling (the common wish, and the
    /// one whose miss a member notices) and a year is that year.
    fn bound_in_clause(&self, start: usize, end: usize, year: bool) -> Cmp {
        const LOW: &[&str] = &[
            "under",
            "below",
            "beneath",
            "less",
            "shorter",
            "briefer",
            "south",
            "within",
            "inside",
            "fewer",
            "lower",
            "before",
            "pre",
            "predating",
            "predate",
            "prior",
            "older",
            "earlier",
            "preceding",
        ];
        const HIGH: &[&str] = &[
            "over",
            "above",
            "past",
            "longer",
            "north",
            "upwards",
            "upward",
            "more",
            "exceed",
            "exceeding",
            "exceeds",
            "beyond",
            "further",
            "higher",
            "after",
            "post",
            "newer",
            "later",
            "following",
            "since",
        ];
        const NEG: &[&str] = &[
            "nothing",
            "no",
            "not",
            "dont",
            "doesnt",
            "wont",
            "never",
            "isnt",
            "cant",
            "without",
            "skip",
            "skipping",
            "exclude",
            "excluding",
            "shouldnt",
            "mustnt",
            "none",
            "anything",
        ];
        const CAP: &[&str] = &[
            "tops", "max", "maximum", "most", "limit", "limited", "cap", "capped", "ceiling",
            "bed", "bedtime", "then", "only", "upper", "newest", "latest", "outside",
        ];
        const FLOOR: &[&str] = &[
            "least",
            "minimum",
            "kill",
            "fill",
            "stretching",
            "plus",
            "oldest",
            "earliest",
            "onwards",
            "onward",
        ];
        let mut lo = start;
        while lo > 0 && start - lo < 7 && !self.brk[lo] {
            lo -= 1;
        }
        let mut hi = end;
        while hi < self.toks.len() && hi - end < 7 && !self.brk[hi] {
            hi += 1;
        }
        let before: Vec<&str> = (lo..start).map(|k| self.tok(k)).collect();
        let after: Vec<&str> = (end..hi).map(|k| self.tok(k)).collect();
        let all = || before.iter().chain(after.iter());
        // "around 90 minutes"; a stray "lying around" further off is not it.
        let near = &before[before.len().saturating_sub(2)..];
        if !year
            && near
                .iter()
                .any(|w| matches!(*w, "about" | "around" | "roughly" | "approximately"))
        {
            return Cmp::About;
        }
        // "we have 2 hours to kill so nothing shorter", "bedtime is in 110
        // min so it must be over by then": these words settle it alone.
        if all().any(|w| matches!(*w, "kill" | "fill" | "least" | "minimum" | "stretching")) {
            return Cmp::Min;
        }
        if !year
            && all().any(|w| {
                matches!(
                    *w,
                    "bed" | "bedtime" | "then" | "tops" | "ceiling" | "limit"
                )
            })
        {
            return Cmp::Max;
        }
        // A year's direction word sits right before it ("predating 2008");
        // what follows it is another limit's business.
        let (before, after): (Vec<&str>, Vec<&str>) = if year {
            (
                before[before.len().saturating_sub(3)..].to_vec(),
                Vec::new(),
            )
        } else {
            (before, after)
        };
        let all = || before.iter().chain(after.iter());
        // The nearest direction word before the number, else after it.
        let dir_before = before
            .iter()
            .enumerate()
            .rposition(|(i, w)| {
                (LOW.contains(w) || HIGH.contains(w)) && !self.closes_previous(lo + i)
            })
            .map(|i| {
                // A denial counts unless it belongs to owning or watching
                // ("that we have not watched and under 2 hours").
                let from = before[..i]
                    .iter()
                    .rposition(|w| OTHER_BUSINESS_WORDS.contains(w))
                    .map_or(0, |j| j + 1);
                (before[i], before[from..i].iter().any(|w| NEG.contains(w)))
            });
        let dir_after = after
            .iter()
            .position(|w| LOW.contains(w) || HIGH.contains(w))
            .map(|i| (after[i], false));
        let out = after.windows(2).any(|w| {
            matches!(
                w,
                ["is", "out"]
                    | ["are", "out"]
                    | ["too", "short"]
                    | ["too", "long"]
                    | ["too", "much"]
            )
        });
        if let Some((word, negated)) = dir_before.or(dir_after) {
            let low = LOW.contains(&word);
            // After the number ("90 mins or lower") the bound is inclusive.
            let inclusive = dir_before.is_none();
            return match (low, negated || out) {
                (true, false) if inclusive => Cmp::Max,
                (true, false) => Cmp::Below,
                (true, true) => Cmp::Min,
                (false, false) if inclusive => Cmp::Min,
                (false, false) => Cmp::Above,
                (false, true) => Cmp::Max,
            };
        }
        if all().any(|w| FLOOR.contains(w)) {
            return Cmp::Min;
        }
        if year {
            // "with 1975 as the newest allowed year"; otherwise no cue: the
            // caller keeps the year exact.
            let hi = (end..self.toks.len()).take(4).take_while(|&k| !self.brk[k]);
            let mut words = hi.map(|k| self.tok(k));
            return match words.find(|w| matches!(*w, "newest" | "latest" | "oldest" | "earliest")) {
                Some("newest" | "latest") => Cmp::Max,
                Some(_) => Cmp::Min,
                None => Cmp::About,
            };
        }
        let _ = CAP;
        Cmp::Max
    }

    /// What the unit-bound rules leave: "under 100" and "runtime 95 max"
    /// with no unit (a count in film range is minutes), and a bare "long".
    fn runtime_leftovers(&mut self) {
        use defaults::*;
        const UPPER: &[&str] = &[
            "under",
            "less than",
            "below",
            "shorter than",
            "at most",
            "max",
            "maximum",
            "no more than",
            "no longer than",
            "up to",
            "within",
            "runtime under",
            "runtime below",
            "runtime of at most",
            "runtime max",
            "not over",
            "nothing over",
            "tops",
        ];
        const LOWER: &[&str] = &[
            "over",
            "more than",
            "longer than",
            "at least",
            "minimum",
            "no less than",
            "runtime over",
            "runtime above",
            "nothing under",
        ];
        const NOT_MINUTES: &[&str] = &[
            "years", "year", "yrs", "s", "k", "percent", "votes", "stars", "seasons", "episodes",
            "people", "kids", "dollars", "bucks", "titles", "movies", "films", "shows", "results",
            "options", "picks",
        ];
        if self.out.runtime_min.is_none() && self.out.runtime_max.is_none() {
            for i in 0..self.toks.len() {
                let (n, upper) = match (self.at_any(i, UPPER), self.at_any(i, LOWER)) {
                    (Some(n), _) => (n, true),
                    (None, Some(n)) => (n, false),
                    _ => continue,
                };
                let j = i + n;
                let Ok(v) = self.tok(j).parse::<u32>() else {
                    continue;
                };
                if !self.free(j)
                    || self.brk[j]
                    || !(30..=300).contains(&v)
                    || NOT_MINUTES.contains(&self.tok(j + 1))
                {
                    continue;
                }
                // Strict words keep their strictness: "under 100" is < 100.
                let strict = matches!(
                    self.tok(i),
                    "under" | "less" | "below" | "shorter" | "over" | "more" | "longer"
                ) || matches!(self.tok(i + 1), "under" | "below" | "over" | "above");
                if upper {
                    self.out.runtime_max = Some(v - u32::from(strict));
                } else {
                    self.out.runtime_min = Some(v + u32::from(strict));
                }
                self.take(i, n + 1);
                break;
            }
        }
        // "a long comedy", "long tv show": any free "long" that is not part
        // of another idiom.
        const LONG_IDIOMS: &[&str] = &[
            "distance", "lost", "time", "ago", "term", "way", "live", "island", "shot", "weekend",
            "before", "enough", "as", "story", "road", "night", "day", "haul", "con", "walk",
            "goodbye", "kiss", "journey", "trip", "run", "game", "arm", "hair", "john", "beach",
        ];
        for i in 0..self.toks.len() {
            // "isn't very long" is the opposite wish: leave it unread
            // rather than read it backwards.
            let denied = (i.saturating_sub(3)..i).any(|k| {
                matches!(
                    self.tok(k),
                    "not"
                        | "isnt"
                        | "arent"
                        | "nothing"
                        | "no"
                        | "without"
                        | "too"
                        | "less"
                        | "never"
                        | "dont"
                        | "doesnt"
                        | "wont"
                        | "shouldnt"
                        | "cant"
                )
            });
            if self.free(i)
                && !denied
                && matches!(self.tok(i), "long" | "longish" | "longer")
                && !LONG_IDIOMS.contains(&self.tok(i + 1))
                && !(i > 0
                    && matches!(
                        self.tok(i - 1),
                        "how"
                            | "so"
                            | "as"
                            | "all"
                            | "life"
                            | "year"
                            | "week"
                            | "day"
                            | "night"
                            | "month"
                            | "feature"
                    ))
                && !(self.tok(i) == "longer" && !self.out.like.is_empty())
            {
                self.take(i, 1);
                if self.out.runtime_min.is_none() && self.out.runtime_max.is_none() {
                    self.out.runtime_min = Some(LONG_MIN);
                }
            }
        }
    }

    /// Watch state said by its nouns rather than by "haven't seen": "a first
    /// watch for kid and for sam", "outside alex's watch history", "skip
    /// what kid has seen", "sam is yet to see". All of them ask for the
    /// unwatched; who is meant is whichever members the clause names, or the
    /// askers when it names none ("each of us", "my watch history").
    fn watch_cues(&mut self) {
        #[rustfmt::skip]
        const SKIP: &[&str] = &[
            "skip", "skipping", "exclude", "excluding", "except", "without", "minus", "not",
            "outside", "beyond", "ignore", "ignoring", "omit", "omitting", "leave", "leaving",
            "drop", "dropping", "avoid", "avoiding", "no", "nothing",
        ];
        // Words that may sit between the cue and the names.
        #[rustfmt::skip]
        const LINK: &[&str] = &[
            "a", "an", "the", "for", "and", "or", "nor", "both", "each", "of", "us", "what", "has",
            "have", "had", "already", "ive", "i", "im", "my", "me", "myself", "is", "are", "to",
            "by", "in", "on", "it", "one", "ones", "that", "which", "whatever", "anything",
            "everything", "stuff", "watch", "watched", "seen", "see", "list", "also", "any",
            "weve", "we", "our", "ours", "them", "all", "everyone", "everybody", "who", "been",
            "yet", "still", "ever", "never", "so", "far", "before",
        ];
        for i in 0..self.toks.len() {
            if !self.free(i) {
                continue;
            }
            let prev = |k: usize| if i >= k { self.tok(i - k) } else { "" };
            let cue = match self.tok(i) {
                // The watch history, not the genre: it is somebody's.
                "history" | "histories" => {
                    (matches!(prev(1), "watch" | "viewing" | "watched" | "my" | "our")
                        && !(prev(1) == "watch" && matches!(prev(2), "to" | "wanna" | "lets")))
                        || self.members.iter().any(|m| m == prev(1))
                }
                "list" => prev(1) == "watched" || prev(1) == "seen",
                // "a first watch", "first-time watch".
                "watch" => prev(1) == "first" || (prev(1) == "time" && prev(2) == "first"),
                // "yet to see", "has yet to watch".
                "see" | "watch_" => prev(1) == "to" && prev(2) == "yet",
                // "skip what kid has seen", "not one I've already watched".
                "watched" | "seen" => (i.saturating_sub(7)..i)
                    .rev()
                    .take_while(|&k| !self.brk[k + 1])
                    .any(|k| SKIP.contains(&self.tok(k)) || self.tok(k) == "never"),
                _ => false,
            } || (self.tok(i) == "watch" && prev(1) == "to" && prev(2) == "yet");
            if !cue {
                continue;
            }
            // The clause around the cue, as far as its link words and names go.
            let is_member = |k: usize| self.members.iter().any(|m| m == self.tok(k));
            let linked = |k: usize| {
                self.free(k)
                    && (LINK.contains(&self.tok(k)) || SKIP.contains(&self.tok(k)) || is_member(k))
            };
            let mut from = i;
            while from > 0 && !self.brk[from] && linked(from - 1) {
                from -= 1;
            }
            let mut to = i + 1;
            while to < self.toks.len() && !self.brk[to] && linked(to) {
                to += 1;
            }
            // Trailing link words that start the next phrase stay free.
            while to > i + 1
                && !is_member(to - 1)
                && !matches!(self.tok(to - 1), "us" | "me" | "myself" | "list" | "ours")
            {
                to -= 1;
            }
            for k in from..to {
                let t = self.tok(k).to_string();
                if self.members.contains(&t) && !self.out.watchers.contains(&t) {
                    self.out.watchers.push(t);
                }
            }
            self.take(from, to - from);
            self.out.watched = Some(false);
        }
    }

    // ---- ownership, by pattern --------------------------------------------

    /// Ownership phrasings the phrase tables miss. The cues are few (a word
    /// for the library, "own", "have/got" after "we", a verb of acquiring)
    /// and what decides between owned and not is a negation or an acquiring
    /// verb just before them.
    fn ownership(&mut self) {
        #[rustfmt::skip]
        const LIBRARY: &[&str] = &[
            "library", "libary", "librairy", "libray", "libraries", "collection", "colection",
            "collections", "shelf", "shelves", "server", "plex", "nas", "catalog", "catalogue",
            "stash", "archive", "jellyfin", "emby", "lib", "harddrive", "drive", "disk", "disc",
            "box", "house", "household", "titles", "local", "locally", "stored", "downloaded",
            "added", "there",
        ];
        // Verbs of going to get something: wanting to is "not owned",
        // refusing to ("no requests", "without downloading anything") is
        // "only what we own".
        #[rustfmt::skip]
        const FETCH: &[&str] = &[
            "download", "downloading", "request", "requests", "requesting", "acquisition",
            "acquisitions", "get", "fetching",
        ];
        #[rustfmt::skip]
        const NEGATION: &[&str] = &[
            "not", "dont", "doesnt", "isnt", "arent", "never", "havent", "hasnt", "aint", "no",
            "without", "missing", "lack", "lacking", "outside", "beyond", "absent", "non",
            "nobody", "noone", "none",
            "wont", "cant", "nothing", "neither", "nor", "exclude", "excluding", "except",
            "skip", "skipping", "ignore", "ignoring", "minus", "leave", "leaving", "omit",
            "omitting", "drop", "dropping", "avoid", "avoiding",
        ];
        #[rustfmt::skip]
        const ACQUIRE: &[&str] = &[
            "add", "adding", "addition", "additions", "buy", "buying", "download", "downloading",
            "request", "requesting", "grab", "grabbing", "acquire", "acquiring", "order",
            "purchase", "purchasing", "obtain", "import", "importing", "wishlist", "rip",
            "ripping", "rent", "renting", "expand", "expanding", "grow", "growing", "fill",
            "filling", "round", "rounding",
        ];
        // Words that may stand between a negation or an acquiring verb and
        // the cue. Function words only: a noun here ("movies", "horror")
        // belongs to another limit and ends the reach.
        #[rustfmt::skip]
        const LINK: &[&str] = &[
            "we", "i", "weve", "ive", "that", "which", "what", "whatever", "already",
            "currently", "do", "actually", "still", "the", "our", "my", "in", "on", "from", "out",
            "of", "is", "are", "its", "thats", "it", "them", "yet", "be", "been", "to", "into",
            "stuff", "things", "ones", "one", "something", "anything", "should", "could", "lets",
            "wanna", "want", "need", "gonna", "can", "might", "must", "worth", "a", "yet",
            "go", "wed", "id", "have", "had", "has", "everything", "all", "just", "new", "any",
            "every", "so", "far", "previously", "right", "now", "own", "hard", "media",
            "existing", "and", "only", "whats", "press", "play", "available", "among", "marked",
            "as", "sitting", "present", "stored", "listed", "under",
        ];
        let mut i = 0;
        while i < self.toks.len() {
            if !self.free(i) {
                i += 1;
                continue;
            }
            let t = self.tok(i).to_string();
            let prev = if i > 0 {
                self.tok(i - 1).to_string()
            } else {
                String::new()
            };
            // The run of function words, negations and acquiring verbs that
            // leads straight up to the cue. A negation further back, past a
            // content word, is about something else ("no horror, in our
            // library").
            let mut from = i;
            while from > 0 && i - from < 7 && self.free(from - 1) && !self.brk[from] {
                let w = self.tok(from - 1);
                let new_to = w == "new" && matches!(self.tok(from), "to" | "for");
                let for_it = w == "for" && matches!(self.tok(from), "the" | "our" | "my");
                if !(LINK.contains(&w)
                    || NEGATION.contains(&w)
                    || ACQUIRE.contains(&w)
                    || new_to
                    || for_it)
                {
                    break;
                }
                from -= 1;
            }
            let before: Vec<&str> = (from..i).map(|k| self.tok(k)).collect();
            // A denial can also follow: "the NAS doesn't have", "owned = no".
            let next_free = |k: usize| {
                if self.free(k) && !self.brk[k] {
                    self.tok(k)
                } else {
                    ""
                }
            };
            let denied_after = matches!(next_free(i + 1), "doesnt" | "dont" | "isnt" | "lacks")
                || (next_free(i + 1) == "no"
                    && (i + 2 >= self.toks.len() || self.brk[i + 2] || !self.free(i + 2)));
            // Two denials cancel: "nothing we don't own" is rare, but "no
            // new acquisitions" and "without requesting it" are not.
            let denials =
                before.iter().filter(|w| NEGATION.contains(w)).count() + usize::from(denied_after);
            let negated = denials % 2 == 1;
            let acquiring = before.iter().any(|w| ACQUIRE.contains(w));
            // Everyday words that mean the library only in the right company.
            let has = |w: &str| before.contains(&w);
            let in_company = match t.as_str() {
                "drive" => matches!(prev.as_str(), "the" | "our" | "my" | "hard" | "own"),
                // "from the crime shelf" is a genre's shelf.
                "shelf" | "shelves" => matches!(prev.as_str(), "the" | "our" | "my" | "own"),
                "box" => prev == "the" && has("on"),
                "house" => prev == "the" && has("in"),
                "titles" => matches!(prev.as_str(), "our" | "existing" | "library" | "own"),
                "there" => matches!(prev.as_str(), "whats" | "already"),
                "added" => matches!(
                    prev.as_str(),
                    "already"
                        | "previously"
                        | "yet"
                        | "been"
                        | "has"
                        | "have"
                        | "is"
                        | "not"
                        | "was"
                ),
                "get" => has("need") || has("go") || (has("have") && has("to")) || has("still"),
                _ => true,
            };
            // "have it = yes", "owned: no": a form filled in.
            let answer = {
                let k = if self.tok(i + 1) == "it" {
                    i + 2
                } else {
                    i + 1
                };
                match self.tok(k) {
                    "yes" | "true" => Some((true, k)),
                    "no" | "false" => Some((false, k)),
                    _ => None,
                }
            };
            let verdict: Option<bool> = if let Some((yes, k)) = answer
                && matches!(t.as_str(), "have" | "got" | "own" | "owned")
                && self.free(k)
                && (yes || k == i + 2)
            {
                Some(yes)
            } else if !in_company {
                None
            } else if FETCH.contains(&t.as_str()) {
                Some(negated)
            } else if LIBRARY.contains(&t.as_str()) {
                // "set in a library" is a place in the story.
                if matches!(prev.as_str(), "a" | "an" | "public" | "school" | "old") {
                    None
                } else {
                    let new_to = before
                        .windows(2)
                        .any(|w| w == ["new", "to"] || w == ["new", "for"]);
                    let for_it = prev == "for"
                        || (prev == "the" || prev == "our")
                            && before.iter().rev().nth(1) == Some(&"for");
                    Some(!(negated || acquiring || new_to || for_it))
                }
            } else if matches!(t.as_str(), "own" | "owned" | "owns" | "owning" | "possess") {
                Some(!negated)
            } else if matches!(t.as_str(), "unowned" | "wishlist")
                || ACQUIRE.contains(&t.as_str())
                    && (matches!(
                        prev.as_str(),
                        "to" | "worth"
                            | "should"
                            | "could"
                            | "lets"
                            | "wanna"
                            | "can"
                            | "might"
                            | "must"
                            | "new"
                            | "possible"
                            | "potential"
                            | "future"
                    ) || matches!(self.tok(i + 1), "it" | "them" | "next" | "later" | "to"))
            {
                Some(false)
            } else if matches!(t.as_str(), "have" | "got" | "hold" | "holds")
                && matches!(
                    prev.as_str(),
                    "we" | "i"
                        | "weve"
                        | "ive"
                        | "already"
                        | "currently"
                        | "dont"
                        | "not"
                        | "havent"
                        | "yet"
                        | "still"
                )
            {
                let next = self.tok(i + 1);
                let question = before
                    .iter()
                    .rev()
                    .nth(1)
                    .is_some_and(|w| matches!(*w, "do" | "does" | "did"))
                    || before.first() == Some(&"what") && before.contains(&"do");
                let other_object = matches!(
                    next,
                    "to" | "a"
                        | "an"
                        | "any"
                        | "some"
                        | "kids"
                        | "time"
                        | "seen"
                        | "watched"
                        | "not"
                        | "no"
                        | "about"
                        | "around"
                        | "only"
                        | "enough"
                        | "guests"
                        | "company"
                ) || next.as_bytes().first().is_some_and(u8::is_ascii_digit);
                if negated {
                    Some(false)
                } else if question || other_object {
                    None
                } else {
                    // "comedies we have", "that we have", "what we've got".
                    let pointed = before.iter().any(|w| {
                        matches!(
                            *w,
                            "that"
                                | "which"
                                | "what"
                                | "whatever"
                                | "stuff"
                                | "ones"
                                | "one"
                                | "something"
                                | "anything"
                                | "already"
                        )
                    }) || (from > 0
                        && self.free(from - 1)
                        && !matches!(
                            self.tok(from - 1),
                            "if" | "when"
                                | "because"
                                | "since"
                                | "tonight"
                                | "today"
                                | "and"
                                | "so"
                                | "but"
                        ));
                    let closing = !self.free(i + 1)
                        || matches!(
                            next,
                            "" | "already"
                                | "here"
                                | "pls"
                                | "please"
                                | "lol"
                                | "on"
                                | "in"
                                | "at"
                                | "now"
                        );
                    (pointed || closing).then_some(true)
                }
            } else if t == "missing"
                && matches!(
                    prev.as_str(),
                    "were" | "are" | "is" | "we" | "still" | "thats" | "its"
                )
            {
                Some(false)
            } else if t == "ours" {
                Some(!negated)
            } else {
                None
            };
            if let Some(owned) = verdict {
                // Take the cue with the run that belongs to it.
                let start = from;
                if denied_after {
                    self.take(i + 1, 1 + usize::from(next_free(i + 2) == "have"));
                }
                let mut end = match answer {
                    Some((yes, k)) if yes == owned && self.free(k) => k + 1,
                    _ => i + 1,
                };
                while matches!(
                    self.tok(end),
                    "already"
                        | "yet"
                        | "currently"
                        | "only"
                        | "pls"
                        | "please"
                        | "lol"
                        | "right"
                        | "now"
                        | "atm"
                ) && self.free(end)
                {
                    end += 1;
                }
                // "download anything new", "request it": the object goes too.
                while self.free(end)
                    && !self.brk[end]
                    && matches!(
                        self.tok(end),
                        "anything" | "new" | "else" | "more" | "it" | "them"
                    )
                {
                    end += 1;
                }
                self.take(start, end - start);
                self.out.owned.get_or_insert(owned);
                i = end;
            } else {
                i += 1;
            }
        }
    }

    // ---- people -----------------------------------------------------------

    fn people(&mut self) {
        #[rustfmt::skip]
        const CUES: &[&str] = &[
            "with", "starring", "stars", "featuring", "feat", "by", "directed by", "director",
            "from director", "actor", "actress", "has", "from", "written by", "made by",
            "starring in", "anything with", "something with", "movies with", "the one with",
            "that has", "that stars", "played by", "acted by", "led by",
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
        #[rustfmt::skip]
        const HARD_NEG: &[&str] = &[
            "hold the", "leave out", "leave out the", "leaving out", "lay off the", "lay off",
            "steer clear of", "stay away from", "pass on", "pass on the", "spare me the",
            "spare us the", "not another", "no more of that", "none of that", "none of those",
            "as long as its not", "as long as it isnt", "provided its not", "just not",
            "just no", "but no", "and no", "plus no", "with no", "also no", "definitely no",
            "definitely not", "absolutely no", "please no", "sans", "kein", "keine", "ban",
            "ditch the", "ditch", "drop the", "lose the", "nix the", "nix", "forget", "forget the",
            "fed up with", "bored of", "done with", "over the", "had enough of", "cant do",
            "wont watch", "wont do", "refuse to watch", "not keen on", "not a fan of",
            "not fans of", "no fan of", "dislike", "dislikes", "loathe", "despise", "allergic to",
            "instead of", "rather than", "as opposed to", "unlike", "not counting",
            "leaving aside", "barring", "bar", "save for", "apart from", "aside from", "outside of",
            "thats not a", "thats not an", "which isnt", "which isnt a", "which is not",
            "that is not", "that is not a", "that are not", "that arent", "isnt a", "isnt an",
            "not one of those", "nothing in the way of", "no such thing as", "not looking for",
            "dont need", "dont give me", "dont show me", "dont show", "dont suggest", "no way",
            "anything thats not", "anything not", "something thats not", "something not",
            "something that isnt", "anything that isnt", "nothing resembling", "nope to",
            "rule out", "ruling out", "rules out", "ruled out", "neither", "everything but",
            "every genre bar", "every genre but", "every genre except", "all genres but",
            "all genres except", "avoids", "that avoids", "skip both", "excluding both",
            "as long as it isnt", "as long as its not", "so long as it isnt", "cant be",
            "can not be", "must not be", "anything but", "nothing too", "not too", "not so", "not very", "not overly",
            "not super", "not really", "not a", "not an", "not any", "no more", "dont want",
            "do not want", "dont like", "do not like", "not into", "not in the mood for",
            "sick of", "tired of", "hate", "hates", "skip the", "skip", "without any",
            "without the", "without", "minus the", "minus", "except for", "except", "excluding",
            "other than", "but not", "and not", "not", "no", "non", "nothing", "never", "nor",
            "isnt", "arent", "thats not", "that isnt", "zero", "free of", "avoid", "avoiding",
            "exclude", "nothing thats", "nothing that is", "not anything", "that isnt too",
            "isnt too", "arent too", "without being", "not be", "cant be", "shouldnt be",
            "cant stand", "doesnt like", "dont do", "not even", "nothing with", "no more of",
            "enough of", "anything except", "rather not",
        ];
        #[rustfmt::skip]
        const SOFT_NEG: &[&str] = &[
            "less", "not as", "not quite as", "fewer", "less of", "not so much", "tamer than",
            "lighter on", "easier on the", "without all the", "without so much", "toned down",
            "with less", "but less", "but not as", "but not so", "but not quite as", "and not as",
            "just not as", "only not as", "but without all the", "but with less",
        ];
        // Words a negation reaches across: "no horror or gore", "nothing too scary".
        #[rustfmt::skip]
        const CARRY: &[&str] = &[
            "or", "both", "either", "every", "and", "nor", "too", "very", "really", "super", "overly", "a", "an", "any",
            "the", "that", "thats", "is", "its", "of", "anything", "stuff", "things", "much",
            "many", "so", "all", "kind", "particularly", "especially", "remotely", "please",
            "movies", "films", "shows",
        ];
        #[rustfmt::skip]
        const FOREIGN: &[&str] = &[
            "foreign", "foreign language", "subtitled", "with subtitles", "international",
            "world cinema", "non english", "not in english", "foreign film", "foreign films",
            "not english", "non english language",
        ];
        // "we love", "kids love": the verb, not romance.
        const LOVE_SUBJECTS: &[&str] = &[
            "i", "we", "wed", "id", "would", "kids", "they", "you", "really", "will", "ill",
            "gonna", "to", "all", "who", "both", "also",
        ];
        #[rustfmt::skip]
        const FAMILY_BEFORE: &[&str] = &[
            "a", "about", "his", "her", "their", "crime", "royal", "mafia", "dysfunctional", "my",
            "whose", "rich", "one", "mob",
        ];
        const FAMILY_AFTER: &[&str] = &[
            "drama", "saga", "secrets", "business", "feud", "reunion", "dynamics", "of", "man",
            "guy", "who", "that", "moves", "farm", "secret", "curse", "history", "member",
            "members", "ties",
        ];
        #[rustfmt::skip]
        const KIDS_BEFORE: &[&str] = &[
            "about", "of", "two", "three", "four", "five", "some", "group", "when", "where",
            "school", "cool", "rich", "street", "lost", "neighborhood", "whose", "their", "his",
            "her", "has", "have", "these", "those", "young",
        ];
        const KIDS_AFTER: &[&str] = &[
            "who", "that", "in", "on", "find", "discover", "fight", "save", "go", "get", "are",
            "from", "have", "must", "at", "love", "like", "loved", "liked", "enjoy",
        ];

        let mut neg: Option<Neg> = None;
        // Has the running negation excluded anything yet?
        let mut neg_applied = false;
        // Did "or" / "nor" just extend it to one more target?
        let mut neg_listed = false;
        // Where the last positively stated single genre ended, and the
        // any-of group it belongs to, for "horror or thriller".
        let mut last_genre: Option<usize> = None;
        let mut last_group: Option<usize> = None;
        let mut i = 0;
        while i < self.toks.len() {
            // A consumed phrase ends a negation's reach, and so does a
            // clause boundary once the negation has had its target.
            if !self.free(i) {
                if self.used[i] {
                    neg = None;
                }
                i += 1;
                continue;
            }
            if self.brk[i] && neg_applied {
                // "rule out war, and sci-fi too" goes on past its comma.
                let and_too = self.tok(i) == "and"
                    && self
                        .stated_genre_at(i + 1)
                        .is_some_and(|n| self.tok(i + 1 + n) == "too");
                if !and_too {
                    neg = None;
                }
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
            if let Some(n) = self.comparative(i, neg) {
                i += n;
                continue;
            }
            let entry = self.entry_at(i);
            let Some((n, entry)) = entry else {
                let t = self.tok(i).to_string();
                // Before its first target a negation reaches across small
                // words ("nothing too scary"); after one, only across a
                // list: "no horror or musicals", and the nouns that trail a
                // genre ("no fantasy stuff").
                // A connector carries the negation on when another stated
                // genre follows it: "rule out crime and action too",
                // "avoids family as well as adventure".
                const LIST: &[&str] = &["or", "nor", "and", "as", "well", "plus", "also", "both"];
                let lists_on = LIST.contains(&t.as_str()) && {
                    let mut j = i + 1;
                    while LIST.contains(&self.tok(j)) && !self.brk[j] {
                        j += 1;
                    }
                    self.stated_genre_at(j).is_some()
                };
                let carries = if neg_applied {
                    lists_on
                        || matches!(
                            t.as_str(),
                            "stuff" | "things" | "movies" | "films" | "shows" | "flicks" | "too"
                        )
                } else {
                    CARRY.contains(&t.as_str())
                };
                if neg.is_some() && carries {
                    neg_listed |= lists_on;
                    self.take(i, 1);
                } else {
                    if neg == Some(Neg::Hard)
                        && !neg_applied
                        && !FILLER.contains(&t.as_str())
                        && t.len() >= 3
                    {
                        // "no clowns": not in the lexicon, still a wish. A
                        // list may go on past it: "avoids musc as well as
                        // crime" still excludes crime.
                        self.out.avoid_terms.push(t);
                        self.take(i, 1);
                        neg_applied = true;
                        i += 1;
                        continue;
                    }
                    neg = None;
                }
                i += 1;
                continue;
            };
            let mut advance = n;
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
                    // A negation ends with its target unless a list goes on:
                    // "no westerns, sci-fi" asks for sci-fi.
                    if neg.is_some() && neg_applied && !neg_listed {
                        neg = None;
                    }
                    // "horror or thriller", "one of animation / sci-fi",
                    // "could be action, could be horror": alternatives, not
                    // a film that is all of them.
                    let alternative = neg.is_none()
                        && !c.require.is_empty()
                        && c.require.len() == 1
                        && self.alternative_to(last_genre, i);
                    if alternative {
                        let g = c.require[0];
                        let o = &mut self.out;
                        match last_group {
                            Some(at) => push_unique(&mut o.genres_any[at], g),
                            None => {
                                // The genre before it joins the group.
                                let first = o.genres.pop().into_iter().chain([g]).collect();
                                o.genres_any.push(first);
                                last_group = Some(o.genres_any.len() - 1);
                            }
                        }
                        add_lean(&mut o.lean, g, 1.0);
                        for k in c.keywords {
                            push_unique(&mut o.keywords, *k);
                        }
                    } else {
                        if neg.is_none() && !c.require.is_empty() {
                            last_group = None;
                        }
                        self.apply(c, neg);
                    }
                    if neg.is_none() && c.require.len() == 1 {
                        last_genre = Some(i + n);
                    }
                    neg_applied = neg.is_some();
                    neg_listed = false;
                    // "war movie", "family film": the noun still says what
                    // kind, so leave it for its own match.
                    // Under a negation only a singular noun is: "not a horror
                    // movie" still wants a movie, "no horror movies" just
                    // wants no horror.
                    let n = if n > 1
                        && match self.tok(i + n - 1) {
                            "movie" | "film" | "show" | "series" => true,
                            "movies" | "films" | "shows" => neg.is_none(),
                            _ => false,
                        } {
                        n - 1
                    } else {
                        n
                    };
                    advance = n;
                    if neg.is_none() && n > 1 {
                        for k in i..i + n {
                            self.in_phrase[k] = true;
                        }
                    }
                    if c.keep && neg.is_none() {
                        for k in i..i + n {
                            self.seen[k] = true;
                            self.mood[k] = !c.literal;
                        }
                    } else {
                        self.take(i, n);
                    }
                }
            }
            i += advance;
        }
    }

    /// "horror-free", "musicals excluded", "westerns are out": the negation
    /// follows its genres.
    fn postfix_negations(&mut self) {
        const AFTER: &[&str] = &[
            "free",
            "excluded",
            "less",
            "not allowed",
            "are out",
            "is out",
            "is off the table",
            "are off the table",
            "need not apply",
            "not welcome",
            "is a no",
            "are a no",
            "is banned",
            "are banned",
            "is a no go",
            "are a no go",
            "is not ok",
            "not wanted",
            "is out of the question",
            "are out of the question",
            "can stay home",
            "off limits",
            "is off limits",
            "are off limits",
            "excepted",
            "aside",
            "so none of that",
            "none of that",
            "so no thanks",
            "is a no thanks",
            "need not apply",
        ];
        for i in 1..self.toks.len() {
            let Some(n) = self.at_any(i, AFTER) else {
                continue;
            };
            // Every stated genre of the clause so far is what is denied:
            // "animation/documentary need not apply", "war gives the little
            // one nightmares so none of that". A slash inside a genre list
            // does not end the clause.
            let mut from = i;
            while from > 0 && i - from < 9 && (!self.brk[from] || self.slash[from]) {
                from -= 1;
            }
            let mut denied = false;
            let mut j = from;
            while j < i {
                match self.stated_genre_at(j) {
                    Some(len) if j + len <= i => {
                        if let Some((_, Entry::Concept(c))) = self.entry_at(j) {
                            self.apply(c, Some(Neg::Hard));
                        }
                        self.take(j, len);
                        denied = true;
                        j += len;
                    }
                    _ => j += 1,
                }
            }
            if denied {
                self.take(i, n);
            }
        }
    }

    /// Is the genre at `i` an alternative to the one that ended at `last`?
    /// Yes when only words of choosing stand between them ("or", "or else",
    /// "could be"), or a slash, or the list was opened as a choice ("either",
    /// "one of", "could be").
    fn alternative_to(&self, last: Option<usize>, i: usize) -> bool {
        const CHOICE: &[&str] = &[
            "or",
            "else",
            "either",
            "could",
            "be",
            "maybe",
            "perhaps",
            "possibly",
            "alternatively",
            "otherwise",
            "also",
        ];
        let Some(last) = last else {
            return false;
        };
        if i < last || i - last > 4 {
            return false;
        }
        let between: Vec<&str> = (last..i).map(|k| self.tok(k)).collect();
        let chosen = between
            .iter()
            .any(|w| matches!(*w, "or" | "could" | "maybe" | "perhaps"));
        let slashed = between.is_empty() && self.slash[i];
        // "one of horror / family", "either drama or war": look just before
        // the first genre of the list.
        let opened = (last.saturating_sub(5)..last).any(|k| {
            matches!(self.tok(k), "either" | "could")
                || (self.tok(k) == "one" && self.tok(k + 1) == "of")
        });
        (between.iter().all(|w| CHOICE.contains(w)) && (chosen || slashed))
            || (opened && between.iter().all(|w| CHOICE.contains(w)) && (self.brk[i] || chosen))
    }

    /// The length of the stated-genre phrase at `i` ("horror", "sci fi"), if
    /// one is there: a lexicon entry that requires a genre and says nothing
    /// about kind or language.
    fn stated_genre_at(&self, i: usize) -> Option<usize> {
        match self.entry_at(i) {
            Some((n, Entry::Concept(c)))
                if !c.require.is_empty() && c.kind.is_none() && c.langs.is_empty() =>
            {
                Some(n)
            }
            _ => None,
        }
    }

    /// Genre words inside a longer phrase still state their genre: "dark
    /// comedy" is a comedy, "murder mystery" a mystery, "true crime" crime.
    /// The phrase keeps its own meaning; this adds the hard part back.
    fn sweep_genres(&mut self) {
        #[rustfmt::skip]
        const GENRE_WORDS: &[(&str, Genre)] = &[
            ("comedy", Genre::Comedy), ("comedies", Genre::Comedy), ("drama", Genre::Drama),
            ("dramas", Genre::Drama), ("horror", Genre::Horror), ("thriller", Genre::Thriller),
            ("thrillers", Genre::Thriller), ("mystery", Genre::Mystery),
            ("mysteries", Genre::Mystery), ("crime", Genre::Crime), ("western", Genre::Western),
            ("westerns", Genre::Western), ("fantasy", Genre::Fantasy),
            ("romance", Genre::Romance), ("documentary", Genre::Documentary),
            ("documentaries", Genre::Documentary), ("musical", Genre::Music),
            ("musicals", Genre::Music), ("animated", Genre::Animation),
            ("animation", Genre::Animation), ("adventure", Genre::Adventure),
            ("action", Genre::Action), ("war", Genre::War),
        ];
        for i in 0..self.toks.len() {
            if !self.in_phrase[i] {
                continue;
            }
            if let Some(&(_, g)) = GENRE_WORDS.iter().find(|(w, _)| *w == self.toks[i])
                && !self.out.genres_not.contains(&g)
            {
                push_unique(&mut self.out.genres, g);
            }
        }
    }

    /// "funnier", "more romantic", "shorter", "newer": a concept or a filter
    /// relative to the anchor. Returns the tokens consumed.
    fn comparative(&mut self, i: usize, neg: Option<Neg>) -> Option<usize> {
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
                Some(1)
            }
            _ => {
                let (phrase, n) = COMPARATIVES
                    .iter()
                    .find_map(|&(c, base)| self.at(i, c).map(|n| (base, n)))?;
                let c = CONCEPTS.iter().find(|c| c.phrases.contains(&phrase))?;
                self.apply(c, neg);
                self.take(i, n);
                Some(n)
            }
        }
    }

    /// The longest lexicon phrase at `i`, repairing a typo in a lone word.
    fn entry_at(&self, i: usize) -> Option<(usize, &'static Entry)> {
        if let Some(candidates) = phrase_table().get(self.tok(i)) {
            for (toks, entry) in candidates {
                if toks.iter().enumerate().all(|(k, w)| {
                    self.free(i + k) && self.tok(i + k) == *w && !(k > 0 && self.brk[i + k])
                }) {
                    return Some((toks.len(), entry));
                }
            }
        }
        // "commedy", "thiller", "docmentary": only for words the catalog has
        // never seen either, so real plot words are left alone.
        let t = self.tok(i);
        let budget = text::typo_budget(t.len()).min(1 + usize::from(t.len() >= 10));
        if budget == 0 || FILLER.contains(&t) || self.cat.word_df(t) > 2 {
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
        for group in &mut o.genres_any {
            group.retain(|g| !not.contains(g));
        }
        o.genres_any.retain(|g| !g.is_empty());
        // A group of one is simply required.
        let (single, groups): (Vec<_>, Vec<_>) = std::mem::take(&mut o.genres_any)
            .into_iter()
            .partition(|g| g.len() == 1);
        o.genres_any = groups;
        for g in single.into_iter().flatten() {
            push_unique(&mut o.genres, g);
        }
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
        let kept: Vec<usize> = (0..self.toks.len())
            .filter(|&i| !self.used[i])
            .filter(|&i| {
                let t = self.toks[i].as_str();
                self.seen[i]
                    || (!FILLER.contains(&t)
                        && !(t.len() == 1 && t.chars().all(char::is_alphabetic)))
            })
            .collect();
        let join = |keep: &dyn Fn(usize) -> bool| -> String {
            let words: Vec<&str> = kept
                .iter()
                .filter(|&&i| keep(i))
                .map(|&i| self.toks[i].as_str())
                .collect();
            words.join(" ")
        };
        #[rustfmt::skip]
        const LIMIT_WORDS: &[&str] = &[
            "minutes", "minute", "mins", "hours", "hour", "hrs", "runtime", "own", "owned",
            "library", "collection", "seen", "watched", "unwatched", "before", "after", "since",
            "until", "between", "rated", "rating", "without", "except", "under", "over",
            "least", "shorter", "longer", "older", "newer", "earlier", "later", "max", "minimum",
            "maximum", "decade", "century",
        ];
        for &i in &kept {
            let t = self.toks[i].as_str();
            if !self.seen[i] && LIMIT_WORDS.contains(&t) && !o.unread.iter().any(|u| u == t) {
                o.unread.push(t.to_string());
            }
        }
        o.soft = join(&|_| true);
        o.words = join(&|i| !self.mood[i]);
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
                        .then(|| self.cat.title_fuzzy(&key, None))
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
