//! Token-based release-name parser: a whole path in, one reading out.
//!
//! [`parse_path`] takes a path as a library or a download client names it
//! (`/` or `\` separated, folders included, with or without an extension, or
//! a bare release name) and answers with a [`ParsedRelease`]: movie or
//! episode, a clean title, the year, the season and the episode.
//!
//! The work is done in three steps, none of which knows a title by name:
//!
//! 1. **Tokenize** each path segment: split on spaces, dots, underscores and
//!    brackets, remember what separated two tokens (a spaced dash, a hyphen
//!    inside a word, a bracket), and split hyphenated words unless the pair
//!    is one technical term (`WEB-DL`, `DTS-HD`).
//! 2. **Classify** every token: year, resolution/source/codec/audio
//!    (`Tech`), tags that only count when written loudly (`PROPER`, `US`,
//!    `LiMiTED`), languages, episode markers (`S01E02`, `2x05`, `Season 2
//!    Episode 5` in several languages, `第3集`), dates, websites, checksums.
//! 3. **Choose the title span**: the run of tokens from the first one that is
//!    not a leading tag up to the first marker, technical token, year or
//!    bracket, minus trailing languages and edition names.
//!
//! Folders fill what the file name leaves out: the show folder and the
//! `Season 2` folder above a bare `E13 - Title.mkv`, the `Title (Year)` folder
//! above an abbreviated scene file, the release folder above an obfuscated
//! one. Nothing is invented: an episode whose season is written nowhere has
//! `season: None`, an episode whose show is named nowhere (`S01E02.mkv` in a
//! generic folder) has an empty title, and a name with nothing usable is
//! `Unknown`. A show's year is returned in `year`, never inside the title.

use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};

/// What a path names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReleaseKind {
    Movie,
    Episode,
    Unknown,
}

/// The reading of one path. `title` is the film title or the show name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedRelease {
    pub kind: ReleaseKind,
    pub title: String,
    pub year: Option<i64>,
    pub season: Option<i64>,
    pub episode: Option<i64>,
}

impl ParsedRelease {
    fn unknown() -> Self {
        Self {
            kind: ReleaseKind::Unknown,
            title: String::new(),
            year: None,
            season: None,
            episode: None,
        }
    }
}

// ---------------------------------------------------------------------------
// Tokens
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    /// Anything not recognised: title material.
    Word,
    Number,
    Year,
    /// Resolution, source, codec, audio: always ends a title.
    Tech,
    /// Release tags that are also plain words; they count when shouted.
    Loud,
    /// A language written out.
    Lang,
    /// A two or three letter language code.
    Code,
    /// A token that states a season, an episode, or both.
    Marker,
    /// A token consumed by a neighbouring marker (`Episode` of `Episode 5`).
    Part,
    /// `-x02-`: a numbered extra of the main feature.
    Extra,
    /// `-f17-`: the number of a film in a series; the title follows it.
    FilmNo,
    Site,
    Date,
    Crc,
}

#[derive(Debug, Clone)]
struct Tok {
    /// As written.
    text: String,
    /// Accent-folded, lowercased, apostrophes and edge punctuation removed.
    low: String,
    class: Class,
    num: Option<i64>,
    digits: usize,
    /// `07v2`: a number with a release version.
    versioned: bool,
    depth: u8,
    /// Bracket group id, 0 outside brackets.
    group: u32,
    /// A free-standing dash precedes the token.
    dash: bool,
    /// Joined to the previous token by a hyphen inside one word.
    hyph: bool,
    dot: bool,
    space: bool,
    season: Option<i64>,
    episode: Option<i64>,
    /// A leading `09.03.08`: read as a date only when a title follows.
    soft: bool,
    /// Inside round brackets.
    round: bool,
    /// A marker whose episode is a bare number (`S2 - 07`).
    bare: bool,
}

#[derive(Default, Clone, Copy)]
struct Sep {
    dash: bool,
    dot: bool,
    space: bool,
}

fn fold(s: &str) -> String {
    s.nfkd()
        .filter(|c| !is_combining_mark(*c))
        .flat_map(char::to_lowercase)
        .collect()
}

fn lookup_form(s: &str) -> String {
    let folded: String = fold(s)
        .chars()
        .filter(|c| !matches!(c, '\'' | '’' | '`'))
        .collect();
    // `№9` folds to `no9`.
    let folded = if s.contains('№') {
        folded.replace("no", "")
    } else {
        folded
    };
    folded
        .trim_matches(|c: char| !c.is_alphanumeric())
        .to_string()
}

/// Is `word` one of the space-separated words of `list`?
fn listed(list: &str, word: &str) -> bool {
    list.split_ascii_whitespace().any(|w| w == word)
}

fn all_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// Leading digits of `s`: `(value, digit count, rest)`.
fn take_digits(s: &str) -> Option<(i64, usize, &str)> {
    let n = s.bytes().take_while(u8::is_ascii_digit).count();
    if n == 0 || n > 9 {
        return None;
    }
    Some((s[..n].parse().ok()?, n, &s[n..]))
}

/// A plausible release year: 1900 up to next year. The clock is read once;
/// without one the bound is fixed.
fn is_year(n: i64) -> bool {
    static NEXT_YEAR: OnceLock<i64> = OnceLock::new();
    let max = *NEXT_YEAR.get_or_init(|| {
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        // Mean Gregorian year; a day's error at New Year does not matter.
        (1970 + secs / 31_556_952) as i64 + 1
    });
    (1900..=max.max(2027)).contains(&n)
}

fn is_resolution(low: &str) -> bool {
    if matches!(low, "4k" | "8k" | "uhd" | "ultrahd" | "fhd" | "qhd") {
        return true;
    }
    let Some((_, d, rest)) = take_digits(low) else {
        return false;
    };
    if !(3..=4).contains(&d) {
        return false;
    }
    if rest == "p" || rest == "i" {
        return true;
    }
    if let Some(r) = rest.strip_prefix('p') {
        return r.len() == 2 && all_digits(r);
    }
    if let Some(r) = rest.strip_prefix(['x', '*']) {
        // 2016x231 is an episode of a season named by its year.
        return (3..=4).contains(&r.len())
            && all_digits(r)
            && r.parse::<i64>().is_ok_and(|h| h >= 240);
    }
    false
}

/// Shapes that are technical whatever the digits say: `DD5`, `448kbps`,
/// `10bit`, `CD1`, `x264`.
fn is_tech_shape(low: &str) -> bool {
    if is_resolution(low) {
        return true;
    }
    for p in [
        "ddp", "dd", "aac", "flac", "atmos", "dts", "ac3", "eac3", "truehd", "hevc", "cd", "dvd",
        "x", "h",
    ] {
        if let Some(rest) = low.strip_prefix(p)
            && all_digits(rest)
            && (rest.len() <= 2 || (rest.len() == 3 && matches!(p, "x" | "h")))
            && !(matches!(p, "x" | "h") && rest.len() < 3)
        {
            return true;
        }
    }
    if let Some((_, _, rest)) = take_digits(low) {
        return [
            "mb", "gb", "mib", "gib", "kbps", "kbit", "fps", "mbits", "mbps", "bit", "bits", "ch",
            "cd",
        ]
        .contains(&rest);
    }
    false
}

fn is_tech_word(low: &str) -> bool {
    listed(
        "bluray bdrip brrip bdremux bdmux brmux bdripmux brripmux dvdrip dvdr dvdscr \
         dvdscreener dvdivx dvd hdtv pdtv sdtv ahdtv hdtvrip hdtvmux dsr dsrip dvb dvbrip \
         tvrip tvriphd hdrip webrip webdl webdlrip webcap webhd webuhd hddvd vhsrip ldrip \
         laserdisc hdcam hdts telesync hdtc telecine r5 screener remux dmrip hdlight mhd \
         microhd netflixuhd netflixuhdrip ituneshd hditunes amazonhd dlmux amzn xvid divx \
         avc hevc mpeg2 mpg2 vc1 vp8 vp9 hi10p hi10 dxva ac3 ac3d aac dts dtshd dtses \
         dtsx dd51 eac3 flac truehd mp3 lpcm ddex heaac vostfr truefrench subforced \
         fastsub nlsubs readnfo nfofix samplefix prooffix hdr10 hdr10p dovi 2in1 bdrc \
         uhdrip hdtvrip720p",
        low,
    ) || is_tech_shape(low)
}

/// Tags that double as ordinary words. They end a title only when shouted
/// (`PROPER`, `LiMiTED`), never when written like prose (`The Convert`).
fn is_loud_word(low: &str) -> bool {
    listed(
        "proper repack rerip limited internal unrated uncut extended remastered restored \
         complete subbed dubbed dl ws fs dual 3d imax hdr sdr dv hfr docu doku festival \
         colorized theatrical convert criterion xxx ntsc pal hq hc ld md stv retail \
         custom final fix real proof sample se dc om ee us uk au nz vhs bd web hr ts cam \
         tc scr nf hulu nfo qc dirfix preair hd sd oar eur hybrid upscaled mux subs sub \
         esub hebsubs swesub opus atmos dolby av1 mkv mp4 avi wmv oad ova ona oav ncop \
         nced alternative integral dublado legendado bdmv iso pack ppv raw v0 v1 v2 v3 v4 vr sbs hsbs \
         end",
        low,
    )
}

fn is_lang_word(low: &str) -> bool {
    listed(
        "french german english spanish italian japanese korean chinese russian hindi \
         dutch swedish danish norwegian finnish polish portuguese turkish arabic hebrew \
         czech hungarian greek thai catalan castellano espanol latino francais deutsch \
         italiano flemish swissgerman telugu tamil multi vff vfq vf2 vof vo vf vost vfi \
         subfrench nordic ukrainian romanian bulgarian vietnamese",
        low,
    )
}

fn is_lang_code(low: &str) -> bool {
    [
        "fr", "en", "eng", "es", "esp", "spa", "de", "ger", "ita", "nl", "pt", "ru", "rus", "jp",
        "jap", "jpn", "kor", "pl", "cz", "hun", "swe", "heb", "ukr", "fre", "lat", "chi", "chs",
        "cht", "hin", "tam", "tel", "nor", "dan", "fin",
    ]
    .contains(&low)
}

const SEASON_WORDS: [&str; 11] = [
    "сезон",
    "сезона",
    "season",
    "saison",
    "staffel",
    "temporada",
    "stagione",
    "seizoen",
    "sezon",
    "temp",
    "tem",
];

fn is_episode_word(low: &str) -> bool {
    listed(
        "episode episodio episodul ep eps epi capitulo cap folge aflevering afl bolum серия \
         серии эпизод сер эп",
        low,
    )
}

/// Words written after the number: `2.sezon`, `8.sez`.
fn is_season_suffix(low: &str) -> bool {
    matches!(low, "sezon" | "sez" | "сезон")
}

/// `7.bolum`, `22.seria`, `21.ser`, `5 серия`.
fn is_episode_suffix(low: &str) -> bool {
    listed("bolum blm seria seriya ser серия сер", low)
}

fn is_count_connector(low: &str) -> bool {
    matches!(
        low,
        "of" | "de" | "di" | "von" | "van" | "din" | "из" | "iz"
    )
}

fn is_tld(low: &str) -> bool {
    [
        "com", "org", "net", "ru", "tv", "me", "io", "cc", "to", "party", "vip", "show", "pics",
        "mx", "info", "biz", "xyz", "club", "site",
    ]
    .contains(&low)
}

/// Two halves of a hyphenated word that are one technical term.
fn is_compound(a: &str, b: &str) -> bool {
    let (a, b) = (a.to_ascii_lowercase(), b.to_ascii_lowercase());
    matches!(
        (a.as_str(), b.as_str()),
        ("web", "dl" | "dlrip" | "rip")
            | ("blu", "ray")
            | ("dts", "hd" | "x" | "es" | "ma")
            | ("dd", "ex")
            | ("dvd", "r" | "rip" | "scr")
            | ("hd", "dvd" | "ma" | "tv")
            | ("micro", "hd")
            | ("he", "aac")
            | ("vc", "1")
            | ("bd" | "br" | "dvb" | "vhs" | "tv", "rip")
            | ("h" | "x", "264" | "265")
    )
}

/// Written the way scene tags are: all capitals, or capitals in the wrong
/// places (`LiMiTED`, `iNTERNAL`). `Limited` and `limited` are prose.
fn shouty(text: &str) -> bool {
    let (mut upper, mut lower) = (0, 0);
    for c in text.chars().filter(|c| c.is_alphabetic()) {
        if c.is_uppercase() {
            upper += 1;
        } else {
            lower += 1;
        }
    }
    upper > 0 && (lower == 0 || (upper >= 2 && upper >= lower))
}

fn cjk_numeral(s: &str) -> Option<i64> {
    if all_digits(s) {
        return s.parse().ok();
    }
    let (mut total, mut cur, mut seen) = (0i64, 0i64, false);
    for c in s.chars() {
        let d = match c {
            '零' | '〇' => 0,
            '一' => 1,
            '二' | '两' => 2,
            '三' => 3,
            '四' => 4,
            '五' => 5,
            '六' => 6,
            '七' => 7,
            '八' => 8,
            '九' => 9,
            '十' => {
                total += if cur == 0 { 10 } else { cur * 10 };
                cur = 0;
                seen = true;
                continue;
            }
            '百' => {
                total += if cur == 0 { 100 } else { cur * 100 };
                cur = 0;
                seen = true;
                continue;
            }
            _ => return None,
        };
        cur = d;
        seen = true;
    }
    seen.then_some(total + cur)
}

enum Piece {
    Text(String),
    Season(i64),
    Episode(i64),
}

/// Cut `第二季`, `第3集`, `第195話` and `シーズン2` out of a word.
fn split_cjk(word: &str) -> Vec<Piece> {
    let chars: Vec<char> = word.chars().collect();
    let mut out = Vec::new();
    let mut text = String::new();
    let mut i = 0;
    while i < chars.len() {
        let rest: String = chars[i..].iter().collect();
        if let Some(after) = rest.strip_prefix("シーズン")
            && let Some((n, d, _)) = take_digits(after)
        {
            if !text.is_empty() {
                out.push(Piece::Text(std::mem::take(&mut text)));
            }
            out.push(Piece::Season(n));
            i += 4 + d;
            continue;
        }
        if chars[i] == '第' {
            let mut j = i + 1;
            while j < chars.len()
                && (chars[j].is_ascii_digit() || "零〇一二两三四五六七八九十百".contains(chars[j]))
            {
                j += 1;
            }
            let numeral: String = chars[i + 1..j].iter().collect();
            if j < chars.len()
                && let Some(n) = cjk_numeral(&numeral)
            {
                let piece = match chars[j] {
                    '季' | '期' => Some(Piece::Season(n)),
                    '话' | '話' | '集' | '回' => Some(Piece::Episode(n)),
                    _ => None,
                };
                if let Some(piece) = piece {
                    if !text.is_empty() {
                        out.push(Piece::Text(std::mem::take(&mut text)));
                    }
                    out.push(piece);
                    i = j + 1;
                    continue;
                }
            }
        }
        text.push(chars[i]);
        i += 1;
    }
    if !text.is_empty() {
        out.push(Piece::Text(text));
    }
    out
}

fn new_tok(text: &str, depth: u8, group: u32, sep: Sep, hyph: bool) -> Tok {
    let low = lookup_form(text);
    let mut tok = Tok {
        text: text.to_string(),
        low,
        class: Class::Word,
        num: None,
        digits: 0,
        versioned: false,
        depth,
        group,
        dash: sep.dash,
        hyph,
        dot: sep.dot,
        space: sep.space,
        season: None,
        episode: None,
        soft: false,
        round: false,
        bare: false,
    };
    // `2006г.` is a year the Russian way.
    if let Some(y) = tok.low.strip_suffix('г')
        && y.len() == 4
        && all_digits(y)
    {
        tok.low = y.to_string();
    }
    let low = tok.low.as_str();
    if all_digits(low) && low.len() <= 9 {
        let n: i64 = low.parse().unwrap_or(0);
        tok.num = Some(n);
        tok.digits = low.len();
        tok.class = if low.len() == 4 && is_year(n) {
            Class::Year
        } else {
            Class::Number
        };
    } else if let Some((n, d, rest)) = take_digits(low)
        && let Some(v) = rest.strip_prefix('v')
        && v.len() == 1
        && all_digits(v)
        && d <= 4
    {
        tok.num = Some(n);
        tok.digits = d;
        tok.versioned = true;
        tok.class = Class::Number;
    } else if let Some((n, d, rest)) = take_digits(low)
        && (2..=4).contains(&d)
        && matches!(rest, "a" | "b" | "c")
    {
        // 107b: one half of a double episode.
        tok.num = Some(n);
        tok.digits = d;
        tok.versioned = true;
        tok.class = Class::Number;
    } else if depth > 0 && low.len() == 8 && low.bytes().all(|b| b.is_ascii_hexdigit()) {
        tok.class = Class::Crc;
    } else if is_tech_word(low) {
        tok.class = Class::Tech;
    } else if is_lang_word(low) {
        tok.class = Class::Lang;
    } else if is_lang_code(low) {
        tok.class = Class::Code;
    } else if is_loud_word(low) {
        tok.class = Class::Loud;
    }
    tok
}

fn emit_word(word: &str, depth: u8, group: u32, sep: &mut Sep, out: &mut Vec<Tok>) {
    if word.chars().all(|c| c == '-') {
        sep.dash = true;
        return;
    }
    for piece in split_cjk(word) {
        let text = match piece {
            Piece::Text(t) => t,
            Piece::Season(n) | Piece::Episode(n) => {
                let mut tok = new_tok("", depth, group, *sep, false);
                tok.class = Class::Marker;
                if matches!(piece, Piece::Season(_)) {
                    tok.season = Some(n);
                } else {
                    tok.episode = Some(n);
                }
                out.push(tok);
                *sep = Sep {
                    space: true,
                    ..Sep::default()
                };
                continue;
            }
        };
        // `B----`: hyphens that end a word are part of it.
        let stem = text.trim_end_matches('-');
        if text.len() - stem.len() >= 2 && !stem.is_empty() && !stem.contains('-') {
            out.push(new_tok(&text, depth, group, *sep, false));
            *sep = Sep::default();
            continue;
        }
        for (k, chunk) in text.split("--").enumerate() {
            if k > 0 {
                sep.dash = true;
            }
            let parts: Vec<&str> = chunk.split('-').collect();
            let mut hyph = false;
            let mut i = 0;
            while i < parts.len() {
                let part = parts[i];
                if part.is_empty() {
                    hyph = true;
                    i += 1;
                    continue;
                }
                let joined;
                let mut text = part;
                if i + 1 < parts.len() && is_compound(part, parts[i + 1]) {
                    joined = format!("{part}{}", parts[i + 1]);
                    text = &joined;
                    i += 1;
                }
                let tok = new_tok(text, depth, group, *sep, hyph);
                // Punctuation on its own is dropped, except an ampersand.
                if !tok.low.is_empty() || tok.text == "&" {
                    out.push(tok);
                    *sep = Sep::default();
                }
                hyph = true;
                i += 1;
            }
        }
    }
}

fn tokenize(seg: &str) -> Vec<Tok> {
    let mut out = Vec::new();
    let mut word = String::new();
    let mut depth = 0u8;
    let mut next_group = 0u32;
    let mut stack: Vec<u32> = Vec::new();
    let mut round_groups: Vec<u32> = Vec::new();
    let mut sep = Sep::default();
    for c in seg.chars() {
        let c = match c {
            '–' | '—' | '‐' | '−' => '-',
            '×' if word.ends_with(|c: char| c.is_ascii_digit()) => 'x',
            '【' | '（' | '「' | '『' => '[',
            '】' | '）' | '」' | '』' => ']',
            c => c,
        };
        let group = stack.last().copied().unwrap_or(0);
        let delimiter = match c {
            '[' | '(' | '{' | ']' | ')' | '}' | '.' | '_' | '+' | '~' | '=' | '|' | '/' => true,
            ',' => depth > 0,
            c => c.is_whitespace(),
        };
        if !delimiter {
            word.push(c);
            continue;
        }
        if !word.is_empty() {
            emit_word(&word, depth, group, &mut sep, &mut out);
            word.clear();
        }
        match c {
            '[' | '(' | '{' => {
                depth = depth.saturating_add(1);
                next_group += 1;
                stack.push(next_group);
                if c == '(' {
                    round_groups.push(next_group);
                }
            }
            ']' | ')' | '}' => {
                depth = depth.saturating_sub(1);
                stack.pop();
            }
            '.' => sep.dot = true,
            _ => sep.space = true,
        }
    }
    if !word.is_empty() {
        let group = stack.last().copied().unwrap_or(0);
        emit_word(&word, depth, group, &mut sep, &mut out);
    }
    for t in &mut out {
        t.round = round_groups.contains(&t.group);
    }
    out
}

// ---------------------------------------------------------------------------
// Markers
// ---------------------------------------------------------------------------

/// `s01e02`, `s06xe01`, `s01x02`, `s6ep5`, `s2014e18`: `(season, episode, more)`.
fn parse_sxe(low: &str) -> Option<(i64, i64, bool)> {
    // `T01E02`: temporada.
    let rest = low.strip_prefix('s').or_else(|| low.strip_prefix('t'))?;
    let (season, sd, rest) = take_digits(rest)?;
    if sd > 4 {
        return None;
    }
    let after_x = rest.strip_prefix('x');
    let rest = after_x.unwrap_or(rest);
    let rest = rest
        .strip_prefix("ep")
        .or_else(|| rest.strip_prefix('e'))
        .or(after_x)?;
    let (episode, ed, rest) = take_digits(rest)?;
    if ed > 5 {
        return None;
    }
    // S02E01v2, S06E01b
    let version = rest.strip_prefix('v').is_some_and(all_digits);
    if rest.is_empty() || version || matches!(rest, "a" | "b" | "c" | "d") {
        return Some((season, episode, false));
    }
    let more = rest
        .strip_prefix('e')
        .is_some_and(|r| take_digits(r).is_some());
    more.then_some((season, episode, true))
}

/// `2x05`, `01x02`, `1940x01`, `02x03x04`.
fn parse_nxm(low: &str) -> Option<(i64, i64)> {
    let (season, sd, rest) = take_digits(low)?;
    let rest = rest.strip_prefix('x')?;
    let (episode, ed, mut rest) = take_digits(rest)?;
    // 02x03x04x15: more episodes follow the first.
    while let Some((_, d, r)) = rest.strip_prefix('x').and_then(take_digits) {
        if d > 3 {
            return None;
        }
        rest = r;
    }
    if !rest.is_empty() || ed > 3 {
        return None;
    }
    match sd {
        1 | 2 if ed <= 2 || season > 0 => Some((season, episode)),
        4 if is_year(season) => Some((season, episode)),
        _ => None,
    }
}

/// `s03`, `s2`.
fn parse_s(low: &str) -> Option<i64> {
    let (n, d, rest) = take_digits(low.strip_prefix('s')?)?;
    (rest.is_empty() && d <= 2).then_some(n)
}

/// `e13`, `ep5`, `e01v2`, `e1e3`.
fn parse_e(low: &str) -> Option<i64> {
    let rest = low
        .strip_prefix("epi")
        .or_else(|| low.strip_prefix("ep"))
        .or_else(|| low.strip_prefix('e'))?;
    let (n, d, rest) = take_digits(rest)?;
    let version = rest
        .strip_prefix('v')
        .is_some_and(|v| v.len() == 1 && all_digits(v));
    let more = rest
        .strip_prefix('e')
        .is_some_and(|r| take_digits(r).is_some_and(|(_, _, r)| r.is_empty()));
    (d <= 5 && (rest.is_empty() || version || more)).then_some(n)
}

/// `3of9`, `3iz6`.
fn parse_of(low: &str) -> Option<i64> {
    let (n, d, rest) = take_digits(low)?;
    let rest = rest
        .strip_prefix("of")
        .or_else(|| rest.strip_prefix("iz"))?;
    let (m, md, rest) = take_digits(rest)?;
    (rest.is_empty() && d <= 3 && md <= 3 && n <= m).then_some(n)
}

/// `temporada1`.
fn parse_glued_season(low: &str) -> Option<i64> {
    SEASON_WORDS.iter().find_map(|w| {
        let (n, d, rest) = take_digits(low.strip_prefix(w)?)?;
        (rest.is_empty() && d <= 2).then_some(n)
    })
}

fn is_plain_number(t: &Tok, max_digits: usize) -> bool {
    t.class == Class::Number && !t.versioned && t.digits <= max_digits
}

fn mark(tok: &mut Tok, season: Option<i64>, episode: Option<i64>) {
    tok.class = Class::Marker;
    tok.season = season;
    tok.episode = episode;
}

/// Sites, technical pairs split by the tokenizer, dates.
fn classify_sequences(toks: &mut [Tok]) {
    let n = toks.len();
    // `www Name tld - Title`, `www,Name.tld - Title`, `ww.Name.tld - Title`:
    // whatever follows a leading www up to the dash is the site.
    if n > 1
        && toks[0].depth == 0
        && (toks[0].low == "ww" || toks[0].low.starts_with("www"))
        && let Some(d) = (1..n.min(4)).find(|&j| toks[j].dash && toks[j].depth == 0)
    {
        for t in &mut toks[..d] {
            t.class = Class::Site;
        }
    }
    for i in 0..n {
        // www.site.tld
        if toks[i].low == "www" {
            // A known ending, or simply `www.name.word` written with dots.
            let dotted = |j: usize| j < n && toks[j].dot && !toks[j].space && !toks[j].dash;
            let end = (i + 1..n.min(i + 4))
                .find(|&j| is_tld(&toks[j].low))
                .or_else(|| (dotted(i + 1) && dotted(i + 2)).then_some(i + 2));
            if let Some(end) = end {
                for t in &mut toks[i..=end] {
                    t.class = Class::Site;
                }
            }
        }
        // 23.976 FPS
        if toks[i].low == "fps" {
            for j in (i.saturating_sub(2)..i).rev() {
                if toks[j].class != Class::Number {
                    break;
                }
                toks[j].class = Class::Tech;
            }
            toks[i].class = Class::Tech;
        }
        if i + 1 >= n {
            continue;
        }
        let (a, b) = (toks[i].low.clone(), toks[i + 1].low.clone());
        let pair = matches!(
            (a.as_str(), b.as_str()),
            ("h" | "x", "264" | "265" | "263" | "262")
                | ("blu", "ray")
                | ("web", "dl" | "rip")
                | ("dvd", "rip")
                | ("bt", "2020" | "709" | "2100" | "601")
        ) || (toks[i].class == Class::Number && toks[i].digits == 1 && b == "cd")
            || (toks[i].class == Class::Number
                && matches!(a.as_str(), "480" | "540" | "576" | "720" | "1080" | "2160")
                && toks[i + 1].class == Class::Tech
                && toks[i].depth == toks[i + 1].depth);
        if pair && (toks[i].class != Class::Word || toks[i].low.len() <= 3) {
            toks[i].class = Class::Tech;
            if !matches!(toks[i + 1].class, Class::Tech) {
                toks[i + 1].class = Class::Tech;
            }
        }
    }
    // Dates.
    for i in 0..n {
        let t = &toks[i];
        if t.class == Class::Number && t.digits == 8 {
            let v = t.num.unwrap_or(0);
            let (y, m, d) = (v / 10000, v / 100 % 100, v % 100);
            if is_year(y) && (1..=12).contains(&m) && (1..=31).contains(&d) {
                toks[i].class = Class::Date;
            }
            continue;
        }
        if i + 2 >= n {
            continue;
        }
        let small = |t: &Tok, max: i64| {
            t.class == Class::Number
                && !t.versioned
                && t.digits <= 2
                && (1..=max).contains(&t.num.unwrap_or(0))
        };
        let joined = |t: &Tok| !t.dash && (t.hyph || (t.dot && !t.space));
        let (a, b, c) = (&toks[i], &toks[i + 1], &toks[i + 2]);
        if !joined(b) || !joined(c) {
            continue;
        }
        let two = |t: &Tok| t.digits == 2;
        let ymd = a.class == Class::Year && small(b, 12) && small(c, 31) && two(b) && two(c);
        let dmy = small(a, 31) && small(b, 12) && c.class == Class::Year && two(a) && two(b);
        let soft = i == 0
            && a.depth == 0
            && [a, b, c]
                .iter()
                .all(|t| t.class == Class::Number && t.digits == 2 && !t.versioned);
        if ymd || dmy || soft {
            for t in &mut toks[i..i + 3] {
                t.class = Class::Date;
                t.soft = soft;
            }
        }
    }
}

/// Turn every token that states a season or an episode into a `Marker`.
fn classify_markers(toks: &mut [Tok], season_words: bool) {
    let n = toks.len();
    let mut i = 0;
    while i < n {
        let low = toks[i].low.clone();
        let class = toks[i].class;
        // Se.1 afl.2
        if season_words
            && low == "se"
            && i + 2 < n
            && is_plain_number(&toks[i + 1], 2)
            && is_episode_word(&toks[i + 2].low)
        {
            let s = toks[i + 1].num;
            mark(&mut toks[i], s, None);
            toks[i + 1].class = Class::Part;
            i += 2;
            continue;
        }
        if class != Class::Word && class != Class::Number && class != Class::Code {
            i += 1;
            continue;
        }
        if class == Class::Word {
            if let Some((s, e, _)) = parse_sxe(&low) {
                mark(&mut toks[i], Some(s), Some(e));
                i += 1;
                continue;
            }
            // `5.1x2` counts audio tracks.
            let decimal = i > 0
                && toks[i].dot
                && !toks[i].space
                && toks[i - 1].class == Class::Number
                && toks[i - 1].digits == 1;
            if !decimal && let Some((s, e)) = parse_nxm(&low) {
                mark(&mut toks[i], Some(s), Some(e));
                // Ep 2x03
                if i > 0 && is_episode_word(&toks[i - 1].low) {
                    toks[i - 1].class = Class::Part;
                }
                i += 1;
                continue;
            }
            // `DD5.1-S56`: a group named like a season, after the tags.
            let group_name = toks[i].hyph && toks[..i].iter().any(|t| t.class == Class::Tech);
            if !group_name && let Some(s) = parse_s(&low) {
                // S01.E03, S16 - E29, s03-e01, S2 (Ep 6), (S4-24), S2 - 01
                if i + 1 < n {
                    let next = &toks[i + 1];
                    if let Some(e) = parse_e(&next.low).filter(|_| next.class == Class::Word) {
                        mark(&mut toks[i], Some(s), Some(e));
                        toks[i + 1].class = Class::Part;
                        i += 2;
                        continue;
                    }
                    if is_episode_word(&next.low) && i + 2 < n && toks[i + 2].class == Class::Number
                    {
                        let e = toks[i + 2].num;
                        mark(&mut toks[i], Some(s), e);
                        toks[i + 1].class = Class::Part;
                        toks[i + 2].class = Class::Part;
                        i += 3;
                        continue;
                    }
                    if is_plain_number(next, 3) && (next.hyph || next.dash) {
                        let (e, bare) = (next.num, next.dash);
                        mark(&mut toks[i], Some(s), e);
                        toks[i].bare = bare;
                        toks[i + 1].class = Class::Part;
                        i += 2;
                        continue;
                    }
                    // S01.E.01
                    if next.low == "e" && i + 2 < n && is_plain_number(&toks[i + 2], 3) {
                        let e = toks[i + 2].num;
                        mark(&mut toks[i], Some(s), e);
                        toks[i + 1].class = Class::Part;
                        toks[i + 2].class = Class::Part;
                        i += 3;
                        continue;
                    }
                    // S02 01, s06.01, and the absolute S21 999
                    let same_place = next.depth == toks[i].depth && (next.space || next.dot);
                    let closes = i + 2 >= n || toks[i + 2].class != Class::Word;
                    if is_plain_number(next, 4) && same_place && closes {
                        let (e, bare) = (next.num, next.digits >= 3);
                        mark(&mut toks[i], Some(s), e);
                        toks[i].bare = bare;
                        toks[i + 1].class = Class::Part;
                        i += 2;
                        continue;
                    }
                }
                mark(&mut toks[i], Some(s), None);
                i += 1;
                continue;
            }
            if toks[i].hyph && low.len() == 3 && low.starts_with('x') && all_digits(&low[1..]) {
                toks[i].class = Class::Extra;
                i += 1;
                continue;
            }
            if toks[i].hyph
                && i + 1 < n
                && toks[i + 1].hyph
                && (2..=4).contains(&low.len())
                && low.starts_with('f')
                && all_digits(&low[1..])
            {
                toks[i].class = Class::FilmNo;
                i += 1;
                continue;
            }
            if let Some(e) = parse_of(&low) {
                mark(&mut toks[i], None, Some(e));
                i += 1;
                continue;
            }
            if season_words && let Some(s) = parse_glued_season(&low) {
                mark(&mut toks[i], Some(s), None);
                i += 1;
                continue;
            }
            // 2nd Season
            if season_words
                && i + 1 < n
                && SEASON_WORDS.contains(&toks[i + 1].low.as_str())
                && let Some((s, d, rest)) = take_digits(&low)
                && d <= 2
                && matches!(
                    rest,
                    "st" | "nd" | "rd" | "th" | "o" | "a" | "ao" | "e" | "er"
                )
            {
                mark(&mut toks[i], Some(s), None);
                toks[i + 1].class = Class::Part;
                i += 2;
                continue;
            }
            if season_words && SEASON_WORDS.contains(&low.as_str()) && i + 1 < n {
                let next = &toks[i + 1];
                // Season 11 01
                if is_plain_number(next, 2)
                    && !next.dash
                    && i + 2 < n
                    && is_plain_number(&toks[i + 2], 3)
                    && toks[i + 2].depth == next.depth
                    && !toks[i + 2].dash
                    && !toks[i + 2].hyph
                    && toks[i + 2].space
                    && !toks[i + 2].dot
                {
                    let (s, e) = (next.num, toks[i + 2].num);
                    mark(&mut toks[i], s, e);
                    toks[i + 1].class = Class::Part;
                    toks[i + 2].class = Class::Part;
                    i += 3;
                    continue;
                }
                if is_plain_number(next, 2) && !next.dash {
                    let s = next.num;
                    mark(&mut toks[i], s, None);
                    toks[i + 1].class = Class::Part;
                    i += 2;
                    continue;
                }
                // Season.2of5
                if let Some(s) = parse_of(&next.low) {
                    mark(&mut toks[i], Some(s), None);
                    toks[i + 1].class = Class::Part;
                    i += 2;
                    continue;
                }
            }
            // Series 2 Part 11
            if season_words
                && low == "series"
                && i + 3 < n
                && is_plain_number(&toks[i + 1], 2)
                && matches!(toks[i + 2].low.as_str(), "part" | "episode" | "ep")
                && is_plain_number(&toks[i + 3], 3)
            {
                let (s, e) = (toks[i + 1].num, toks[i + 3].num);
                mark(&mut toks[i], s, e);
                for t in &mut toks[i + 1..=i + 3] {
                    t.class = Class::Part;
                }
                i += 4;
                continue;
            }
            // Episode 1.22
            if is_episode_word(&low)
                && i + 2 < n
                && is_plain_number(&toks[i + 1], 2)
                && is_plain_number(&toks[i + 2], 3)
                && toks[i + 2].digits >= 2
                && toks[i + 2].dot
                && !toks[i + 2].space
            {
                let (s, e) = (toks[i + 1].num, toks[i + 2].num);
                mark(&mut toks[i], s, e);
                toks[i + 1].class = Class::Part;
                toks[i + 2].class = Class::Part;
                i += 3;
                continue;
            }
            if is_episode_word(&low) && i + 1 < n && toks[i + 1].class == Class::Number {
                let next = &toks[i + 1];
                let v = next.num.unwrap_or(0);
                if low == "cap" && (3..=4).contains(&next.digits) {
                    mark(&mut toks[i], Some(v / 100), Some(v % 100));
                } else if next.digits <= 5 {
                    mark(&mut toks[i], None, Some(v));
                } else {
                    i += 1;
                    continue;
                }
                toks[i + 1].class = Class::Part;
                i += 2;
                continue;
            }
            if let Some(e) = parse_e(&low) {
                mark(&mut toks[i], None, Some(e));
                i += 1;
                continue;
            }
        }
        if toks[i].class == Class::Number
            && !toks[i].versioned
            && toks[i].digits <= 2
            && i + 1 < n
            && is_plain_number(&toks[i + 1], 3)
            && toks[i + 1].digits >= 2
            && !toks[i + 1].dash
            && !toks[i + 1].hyph
        {
            let (a, b) = (&toks[i], &toks[i + 1]);
            // [5.134]: season and episode alone in square brackets.
            let boxed = a.depth > 0
                && !a.round
                && a.group == b.group
                && b.dot
                && !b.space
                && (i == 0 || toks[i - 1].group != a.group)
                && (i + 2 >= n || toks[i + 2].group != a.group);
            // 02_17, 02.10: a padded pair that is not part of a date.
            let lone = |j: usize| j >= n || toks[j].class != Class::Number || toks[j].dash;
            let padded_pair = a.depth == 0
                && b.depth == 0
                && a.digits == 2
                && b.digits == 2
                && a.text.starts_with('0')
                && i > 0
                && (toks[i - 1].class == Class::Word
                    || (toks[i - 1].class == Class::Year && a.hyph))
                && !a.dash
                && lone(i + 2)
                && !toks[..i].iter().any(|t| t.class == Class::Tech);
            if boxed || padded_pair {
                let (s, e) = (a.num, b.num);
                mark(&mut toks[i], s, e);
                toks[i + 1].class = Class::Part;
                i += 2;
                continue;
            }
        }
        if toks[i].class == Class::Number && !toks[i].versioned && toks[i].digits <= 3 && i + 1 < n
        {
            let v = toks[i].num;
            let next_low = toks[i + 1].low.clone();
            // 2.Sezon, 7.Bolum, 5.серия
            if season_words && is_season_suffix(&next_low) {
                mark(&mut toks[i], v, None);
                toks[i + 1].class = Class::Part;
                i += 2;
                continue;
            }
            // 10 th season
            if season_words
                && i + 2 < n
                && matches!(next_low.as_str(), "st" | "nd" | "rd" | "th")
                && SEASON_WORDS.contains(&toks[i + 2].low.as_str())
            {
                mark(&mut toks[i], v, None);
                toks[i + 1].class = Class::Part;
                toks[i + 2].class = Class::Part;
                i += 3;
                continue;
            }
            if is_episode_suffix(&next_low) {
                mark(&mut toks[i], None, v);
                toks[i + 1].class = Class::Part;
                i += 2;
                continue;
            }
            if i + 2 < n && is_plain_number(&toks[i + 2], 3) {
                // 14 of 21
                if is_count_connector(&next_low) && toks[i + 2].num >= v {
                    mark(&mut toks[i], None, v);
                    toks[i + 1].class = Class::Part;
                    toks[i + 2].class = Class::Part;
                    i += 3;
                    continue;
                }
                // 1 x 03
                if next_low == "x" && toks[i].digits <= 2 && toks[i + 2].digits == 2 {
                    let e = toks[i + 2].num;
                    mark(&mut toks[i], v, e);
                    toks[i + 1].class = Class::Part;
                    toks[i + 2].class = Class::Part;
                    i += 3;
                    continue;
                }
            }
        }
        i += 1;
    }
}

// ---------------------------------------------------------------------------
// One path segment
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct Opts {
    /// A folder name: only explicit markers, no bare-number episodes.
    folder: bool,
    /// Read `Season 2` as a season.
    season_words: bool,
    /// Read a bare number as an episode where the shape supports it.
    weak_numbers: bool,
    /// The file sits in a season folder or in a show's folder.
    tv: bool,
    /// The file sits in a season folder or under a shows root.
    show_root: bool,
}

#[derive(Debug, Default, Clone)]
struct Seg {
    title: String,
    /// The title that follows a leading marker (`01 - Name`).
    alt: String,
    year: Option<i64>,
    season: Option<i64>,
    episode: Option<i64>,
    /// Season and episode are both written out.
    strong: bool,
    /// The marker names several episodes (`S01E01-E10`).
    range: bool,
    /// The season came from a word (`Season 2`), not from `S02`.
    season_word: bool,
    tech: bool,
    /// Carries a full air date (`2015.07.21`).
    dated: bool,
    sample: bool,
    /// The year written between the show name and the marker.
    show_year: Option<i64>,
    /// The three or four digits a season+episode split was made from.
    raw: Option<i64>,
    /// The episode was read from a bare number, not from a marker.
    bare: bool,
    /// Looks like a hash, not a name.
    junk: bool,
    /// Space/dot separated words in the title.
    words: usize,
    /// The whole segment, letters and digits only.
    key: String,
}

fn key_of(s: &str) -> String {
    fold(s).chars().filter(|c| c.is_alphanumeric()).collect()
}

fn is_article(low: &str) -> bool {
    [
        "the", "a", "an", "le", "la", "les", "der", "die", "das", "el", "los", "las", "il",
    ]
    .contains(&low)
}

fn is_edition_head(low: &str) -> bool {
    matches!(low, "edition" | "cut" | "version" | "collection")
}

fn is_edition_alone(low: &str) -> bool {
    matches!(
        low,
        "extended" | "unrated" | "uncut" | "remastered" | "criterion" | "imax"
    )
}

fn is_edition_word(low: &str) -> bool {
    is_edition_head(low)
        || is_edition_alone(low)
        || listed(
            "special collector collectors director directors ultimate alternative alternate \
         theatrical final limited integral anniversary deluxe definitive fan restored \
         international complete",
            low,
        )
}

fn sole_in_group(toks: &[Tok], i: usize) -> bool {
    let g = toks[i].group;
    toks[i].depth > 0
        && (i == 0 || toks[i - 1].group != g)
        && (i + 1 >= toks.len() || toks[i + 1].group != g)
}

fn is_noise(t: &Tok) -> bool {
    matches!(
        t.class,
        Class::Tech | Class::Loud | Class::Lang | Class::Code | Class::Crc | Class::Site
    )
}

struct Scan<'a> {
    toks: &'a [Tok],
    /// Index of the first season/episode marker.
    marker: Option<usize>,
    /// No lowercase letter anywhere: capitals say nothing.
    caseless: bool,
    weak: bool,
}

impl Scan<'_> {
    /// The end of the title that starts at `ts`.
    fn title_end(&self, ts: usize) -> usize {
        let toks = self.toks;
        let n = toks.len();
        for i in ts..n {
            let t = &toks[i];
            let first = i == ts;
            if t.depth > 0 {
                return i;
            }
            if !first && t.dash {
                return i;
            }
            match t.class {
                Class::Marker
                | Class::Part
                | Class::Extra
                | Class::FilmNo
                | Class::Site
                | Class::Crc
                | Class::Date => return i,
                Class::Tech => {
                    // `my 720p show S01E02`: words between a technical token
                    // and the marker keep the title going.
                    let keeps = !first
                        && self.marker.is_some_and(|m| {
                            m > i + 1
                                && toks[i + 1..m]
                                    .iter()
                                    .all(|t| t.class == Class::Word && t.depth == 0 && !t.dash)
                        });
                    if !keeps {
                        return i;
                    }
                }
                Class::Loud | Class::Lang | Class::Code => {
                    // `Name 3D (2012)`: the library's way of writing a title
                    // that ends in 3D.
                    let titled_3d = t.low == "3d"
                        && i + 1 < n
                        && toks[i + 1].class == Class::Year
                        && toks[i + 1].round
                        && sole_in_group(toks, i + 1);
                    if !first && !self.caseless && shouty(&t.text) && !titled_3d {
                        return i;
                    }
                }
                Class::Year => {
                    if !first {
                        // `Name 1999 2005`, `Name 2001 (2013)`: the later
                        // year is the year, the earlier one is title.
                        let next_is_year = i + 1 < n
                            && toks[i + 1].class == Class::Year
                            && toks[i + 1].num != t.num
                            && !toks[i + 1].hyph
                            && !toks[i + 1].dash
                            && (toks[i + 1].depth == 0
                                || (sole_in_group(toks, i + 1) && self.marker.is_none()));
                        // `Name 1939-1945 2019`: a range before the year.
                        let range_then_year = i + 2 < n
                            && toks[i + 1].class == Class::Year
                            && toks[i + 1].hyph
                            && toks[i + 2].class == Class::Year
                            && !toks[i + 2].hyph;
                        let closes_range = i > ts
                            && t.hyph
                            && toks[i - 1].class == Class::Year
                            && i + 1 < n
                            && toks[i + 1].class == Class::Year
                            && !toks[i + 1].hyph;
                        if !next_is_year && !range_then_year && !closes_range {
                            return i;
                        }
                    }
                }
                Class::Number => {
                    // Show.05.Episode.Name: a zero-padded number inside a
                    // name is the episode.
                    if !first
                        && self.weak
                        && self.marker.is_none()
                        && !t.hyph
                        && !t.versioned
                        && (2..=3).contains(&t.digits)
                        && t.text.starts_with('0')
                        && !(i + 1 < n && toks[i + 1].hyph && toks[i + 1].class == Class::Number)
                    {
                        return i;
                    }
                }
                Class::Word => {}
            }
        }
        n
    }

    /// Drop trailing languages and edition names from `[ts, end)`.
    fn trim(&self, ts: usize, mut end: usize) -> usize {
        let toks = self.toks;
        let mut followed = end < toks.len()
            && (toks[end].class == Class::Tech
                || (toks[end].depth == 0
                    && matches!(toks[end].class, Class::Loud | Class::Lang | Class::Code)
                    && (shouty(&toks[end].text) || self.caseless)));
        loop {
            if end <= ts + 1 {
                break;
            }
            let t = &toks[end - 1];
            if matches!(t.class, Class::Lang | Class::Code) && followed {
                let rest_is_article = end - 1 == ts + 1 && is_article(&toks[ts].low);
                if !rest_is_article {
                    end -= 1;
                    continue;
                }
            }
            // Name Audio Latino DVDRip
            if followed && t.low == "audio" && t.class == Class::Word {
                end -= 1;
                continue;
            }
            // Name.vol.3.720p, Name.vol127.1080p: a volume before the tags.
            if followed {
                let glued = t
                    .low
                    .strip_prefix("vol")
                    .is_some_and(|d| all_digits(d) && t.class == Class::Word);
                if glued {
                    end -= 1;
                    continue;
                }
                if t.class == Class::Number && end - 2 > ts && toks[end - 2].low == "vol" {
                    end -= 2;
                    continue;
                }
            }
            let mut k = end;
            let (mut head, mut alone) = (false, false);
            while k > ts + 1 && is_edition_word(&toks[k - 1].low) && !toks[k - 1].hyph {
                head |= is_edition_head(&toks[k - 1].low);
                alone |= is_edition_alone(&toks[k - 1].low);
                k -= 1;
            }
            let run = end - k;
            let rest_is_article = is_article(&toks[k - 1].low);
            if run > 0 && !rest_is_article && (alone || (head && run >= 2)) {
                end = k;
                followed = true;
                continue;
            }
            break;
        }
        end
    }
}

fn build_title(toks: &[Tok]) -> String {
    // A name written twice, in CJK and in Latin script, keeps the Latin one.
    let cjk = |t: &Tok| {
        t.text
            .chars()
            .any(|c| c as u32 >= 0x2E80 && c.is_alphabetic())
    };
    let latin = |t: &Tok| t.text.chars().any(|c| c.is_ascii_alphabetic());
    let mixed = toks.iter().any(|t| latin(t) && !cjk(t)) && toks.iter().any(cjk);
    let kept: Vec<&Tok> = toks.iter().filter(|t| !mixed || !cjk(t)).collect();
    let single = |t: &Tok| t.text.chars().count() == 1 && t.text.chars().all(char::is_alphabetic);
    // 2.5 and 1.2.3 keep their dots.
    let number = |t: &Tok| all_digits(&t.text);
    let mut out = String::new();
    for (i, t) in kept.iter().enumerate() {
        if i > 0 {
            let prev = kept[i - 1];
            if t.dash {
                out.push_str(" - ");
            } else if t.hyph {
                out.push('-');
            } else if t.dot
                && !t.space
                && ((single(prev) && single(t)) || (number(prev) && number(t)))
            {
                out.push('.');
            } else {
                out.push(' ');
            }
        }
        out.push_str(&t.text);
    }
    // "Simpsons, The" → "The Simpsons"
    if kept.len() >= 2 {
        let last = kept[kept.len() - 1];
        let before = kept[kept.len() - 2];
        if is_article(&last.low)
            && before.text.ends_with(',')
            && let Some(cut) = out.rfind(',')
        {
            out = format!("{} {}", last.text, &out[..cut]);
        }
    }
    out.trim_matches(|c: char| c.is_whitespace() || matches!(c, ',' | '-' | ':' | ';'))
        .to_string()
}

/// One segment on its way from tokens to a [`Seg`]. [`analyze`] runs the
/// steps in order; each fills in a little more.
struct Draft {
    toks: Vec<Tok>,
    o: Opts,
    seg: Seg,
    /// Index of the first season/episode marker.
    marker: Option<usize>,
    /// The title is `toks[ts..end]`.
    ts: usize,
    end: usize,
    /// No lowercase letter anywhere: capitals say nothing.
    caseless: bool,
    /// A fansub name: a leading `[Group]`, a checksum, a fansub tag.
    anime: bool,
    /// Carries a source only films come from (`BluRay`, `CAM`, `PPV`).
    film_source: bool,
    /// The name starts with its episode number.
    lead_episode: bool,
    /// The name starts with its year (`2009.some.title.dvd`).
    lead_year: Option<i64>,
    /// The episode was read from a bare number, not from a marker.
    bare_episode: bool,
}

/// Read one path segment (a file stem or a folder name).
fn analyze(text: &str, o: Opts) -> Seg {
    let mut toks = tokenize(text);
    promote_bracket_title(&mut toks);
    classify_sequences(&mut toks);
    classify_markers(&mut toks, o.season_words);
    let mut d = Draft::new(text, toks, o);
    if d.toks.is_empty() {
        return d.seg;
    }
    d.keep_closing_date();
    d.read_markers();
    d.find_title_start();
    d.skip_group_prefix();
    d.read_leading_number();
    d.find_title_end();
    d.read_bare_numbers();
    d.keep_season_tag();
    d.pick_year();
    d.finish()
}

/// `[Group][Title Words][01][1080p]`: a name written wholly in brackets,
/// or with nothing but CJK text outside them, has its title in the bracket
/// group with the most Latin words (the second one when that does not
/// decide), or in the only one.
fn promote_bracket_title(toks: &mut [Tok]) {
    let cjk = |t: &Tok| t.text.chars().any(|c| c as u32 >= 0x2E80);
    if toks.is_empty() || toks.iter().any(|t| t.depth == 0 && !cjk(t)) {
        return;
    }
    let mut groups: Vec<u32> = Vec::new();
    for t in toks.iter().filter(|t| t.depth > 0) {
        if groups.last() != Some(&t.group) {
            groups.push(t.group);
        }
    }
    if groups.is_empty() {
        return;
    }
    let wordy = |g: u32| {
        let mut words = 0;
        for t in toks.iter().filter(|t| t.group == g) {
            match t.class {
                Class::Word | Class::Lang | Class::Code | Class::Loud => {
                    words += usize::from(t.text.chars().any(|c| c.is_ascii_alphabetic()));
                }
                Class::Year => {}
                _ => return None,
            }
        }
        Some(words)
    };
    let free = toks.iter().any(|t| t.depth == 0);
    let pick = if groups.len() == 1 && !free {
        Some(groups[0])
    } else {
        let best = groups.iter().filter_map(|&g| wordy(g)).max().unwrap_or(0);
        let candidates: Vec<u32> = groups
            .iter()
            .copied()
            .filter(|&g| wordy(g) == Some(best) && (best > 0 || !free))
            .collect();
        match candidates.as_slice() {
            [] => None,
            [only] => Some(*only),
            [first, second, ..] if *first == groups[0] => Some(*second),
            [first, ..] => Some(*first),
        }
    };
    let Some(pick) = pick else {
        return;
    };
    // The CJK text outside the brackets steps back behind them.
    for t in toks.iter_mut().filter(|t| t.depth == 0) {
        t.depth = 1;
        t.group = u32::MAX;
    }
    for t in toks.iter_mut().filter(|t| t.group == pick) {
        t.depth = 0;
        t.group = 0;
    }
}

/// 307 is season 3, episode 7.
fn split_number(seg: &mut Seg, v: i64) {
    seg.season = Some(v / 100);
    seg.episode = Some(v % 100);
    seg.raw = Some(v);
}

impl Draft {
    fn new(text: &str, toks: Vec<Tok>, o: Opts) -> Self {
        let anime = toks.first().is_some_and(|t| t.depth > 0) && toks.iter().any(|t| t.depth == 0)
            || toks
                .iter()
                .any(|t| t.class == Class::Crc || matches!(t.low.as_str(), "vostfr" | "fansub"));
        let film_source = toks.iter().any(|t| {
            listed(
                "bluray bdrip brrip bdremux remux bdmux brmux hdcam telesync hdts dvdscr \
                 screener r5 hddvd ppv",
                &t.low,
            )
        });
        let seg = Seg {
            key: key_of(text),
            tech: toks.iter().any(|t| t.class == Class::Tech),
            sample: toks
                .iter()
                .any(|t| matches!(t.low.as_str(), "sample" | "proof")),
            ..Seg::default()
        };
        Self {
            caseless: !text.chars().any(char::is_lowercase),
            anime,
            film_source,
            toks,
            o,
            seg,
            marker: None,
            ts: 0,
            end: 0,
            lead_episode: false,
            lead_year: None,
            bare_episode: false,
        }
    }

    fn scan(&self) -> Scan<'_> {
        Scan {
            toks: &self.toks,
            marker: self.marker,
            caseless: self.caseless,
            weak: self.weak(),
        }
    }

    /// Bare numbers may still be read as the episode.
    fn weak(&self) -> bool {
        self.o.weak_numbers && !self.o.folder && self.seg.episode.is_none()
    }

    /// `My Film 2013-12-09`: a date that closes a name (or is followed only
    /// by the year) belongs to the title. A date in the middle of a name is
    /// an air date.
    fn keep_closing_date(&mut self) {
        let toks = &mut self.toks;
        let is_date = |t: &Tok| t.class == Class::Date && !t.soft && t.depth == 0;
        if let Some(last) = toks.iter().rposition(is_date) {
            let first = toks.iter().position(is_date).unwrap_or(last);
            let rest: Vec<&Tok> = toks[last + 1..].iter().filter(|t| t.depth == 0).collect();
            let closes = rest.is_empty() || (rest.len() == 1 && rest[0].class == Class::Year);
            let plain = toks.iter().all(|t| t.class != Class::Marker);
            if closes && plain && first > 0 && toks[..first].iter().all(|t| t.class == Class::Word)
            {
                for t in toks.iter_mut().filter(|t| is_date(t)) {
                    t.class = Class::Word;
                }
            }
        }
        self.seg.dated = toks.iter().any(is_date);
    }

    /// Season and episode from explicit markers: the first of each.
    fn read_markers(&mut self) {
        let n = self.toks.len();
        for i in 0..n {
            let t = &self.toks[i];
            if t.class != Class::Marker {
                continue;
            }
            self.marker.get_or_insert(i);
            if self.seg.episode.is_some() {
                continue;
            }
            if t.episode.is_some() {
                self.seg.episode = t.episode;
                self.bare_episode = t.bare;
                if t.season.is_some() {
                    self.seg.season = t.season;
                    self.seg.strong = true;
                    let next_is_episode = i + 1 < n
                        && parse_e(&self.toks[i + 1].low).is_some()
                        && self.toks[i + 1].class != Class::Number;
                    self.seg.range = next_is_episode || parse_sxe(&t.low).is_some_and(|m| m.2);
                } else if self.seg.season.is_some() {
                    self.seg.strong = true;
                }
            } else if self.seg.season.is_none() {
                self.seg.season = t.season;
                self.seg.season_word = parse_s(&t.low).is_none();
            }
        }
    }

    /// Where the title starts: after leading brackets, sites and tags.
    fn find_title_start(&mut self) {
        let toks = &mut self.toks;
        let n = toks.len();
        let mut ts = 0;
        while ts < n {
            let t = &toks[ts];
            // `(500) Days`: a number in round brackets that opens the name
            // is its first word; `(1)Name` with nothing between is an index.
            // `(2000) Name - Second Name`
            if ts == 0 && t.class == Class::Year && t.round && sole_in_group(toks, ts) && n > 1 {
                self.lead_year = t.num;
                ts += 1;
                continue;
            }
            let opens_title = t.round
                && t.class == Class::Number
                && ts == 0
                && ts + 1 < n
                && toks[ts + 1].depth == 0
                && toks[ts + 1].class == Class::Word
                && (toks[ts + 1].dot || toks[ts + 1].space);
            if opens_title {
                toks[ts].depth = 0;
                toks[ts].group = 0;
                toks[ts].text = format!("({})", toks[ts].text);
                break;
            }
            if t.depth > 0 || t.class == Class::Site {
                ts += 1;
                continue;
            }
            // `HD 720p: Name`
            if t.class == Class::Loud
                && shouty(&t.text)
                && ts + 2 < n
                && toks[ts + 1].class == Class::Tech
                && toks[ts + 1].depth == 0
            {
                ts += 1;
                continue;
            }
            // `221208 Name ep11`: a recording date in front of the name.
            if t.class == Class::Number && t.digits == 6 && ts + 1 < n {
                let v = t.num.unwrap_or(0);
                let next = &toks[ts + 1];
                if (1..=12).contains(&(v / 100 % 100))
                    && (1..=31).contains(&(v % 100))
                    && next.depth == 0
                    && next.class == Class::Word
                    && !next.dash
                {
                    ts += 1;
                    continue;
                }
            }
            if matches!(t.class, Class::Tech | Class::Lang | Class::Code) {
                // `Fr - Title`, `h265 - HEVC Title`
                let mut j = ts + 1;
                while j < n && toks[j].depth == 0 && !toks[j].dash && is_noise(&toks[j]) {
                    j += 1;
                }
                if j < n && toks[j].depth == 0 && toks[j].dash {
                    ts = j;
                    continue;
                }
                if t.class == Class::Tech && ts + 1 < n {
                    ts += 1;
                    continue;
                }
            }
            if t.class == Class::Date && t.soft {
                let after = ts + 3;
                if after < n && toks[after].class == Class::Word && toks[after].depth == 0 {
                    ts = after;
                    continue;
                }
                for t in &mut toks[ts..(ts + 3).min(n)] {
                    t.class = Class::Number;
                }
            }
            break;
        }
        if let Some(k) = toks.iter().position(|t| t.class == Class::FilmNo)
            && k + 1 < n
        {
            ts = k + 1;
        }
        // `Название (Latin Name) 1992`: a name in another script followed by
        // its Latin form in round brackets is read by the Latin form.
        let latin = |t: &Tok| t.text.chars().any(|c| c.is_ascii_alphabetic());
        if let Some(open) = (ts..n).find(|&i| toks[i].depth > 0)
            && open > ts
            && toks[open].round
            && toks[ts..open]
                .iter()
                .all(|t| t.class == Class::Word && !latin(t))
        {
            let g = toks[open].group;
            let close = (open..n).find(|&i| toks[i].group != g).unwrap_or(n);
            let inner = &toks[open..close];
            if inner.len() >= 2 && inner.iter().all(|t| t.class == Class::Word && latin(t)) {
                for t in &mut toks[open..close] {
                    t.depth = 0;
                    t.group = 0;
                }
                ts = open;
            }
        }
        // A year that opens the name, with words after it and no other year
        // anywhere, is the year and not the first word.
        if ts + 1 < n
            && toks[ts].class == Class::Year
            && toks[ts].depth == 0
            && toks[ts + 1].class == Class::Word
            && toks[ts + 1].depth == 0
            && !toks[ts + 1].dash
            && !toks[ts + 1].hyph
            && toks.iter().filter(|t| t.class == Class::Year).count() == 1
        {
            self.lead_year = toks[ts].num;
            ts += 1;
        }
        self.ts = ts;
    }

    /// A scene file carries its group in front:
    /// `grp-the.long.title.2016.1080p.x264`. A hyphenated first word of a
    /// title (`Iron-Hand.2018`) is told apart by its capital, by a group at
    /// the end of the name, or by being all there is to the title.
    fn skip_group_prefix(&mut self) {
        let (ts, n) = (self.ts, self.toks.len());
        if ts + 1 >= n || self.toks[ts].class != Class::Word || self.toks[ts].depth > 0 {
            return;
        }
        let toks = &self.toks;
        let (prefix, next) = (&toks[ts], &toks[ts + 1]);
        let title_case = {
            let mut cs = prefix.text.chars();
            cs.next().is_some_and(char::is_uppercase) && cs.all(char::is_lowercase)
        };
        let last_free = toks.iter().rposition(|t| t.depth == 0);
        let group_at_end = last_free.is_some_and(|l| toks[l].hyph && l > ts + 1);
        let words_after = self.scan().title_end(ts + 1) - (ts + 1);
        if next.hyph
            && next.depth == 0
            && matches!(next.class, Class::Word | Class::Loud)
            && (2..=6).contains(&prefix.text.chars().count())
            && prefix.text.chars().all(|c| c.is_ascii_alphanumeric())
            && self.seg.tech
            && !group_at_end
            && !title_case
            && !prefix.dash
            && words_after >= 2
        {
            self.ts += 1;
            self.toks[ts + 1].hyph = false;
        }
    }

    /// `01 - Name`, `003. Name`, `03-Name`, `[Group] 06 Name`, a lone `01`,
    /// and under a season folder `1 Name` and `4-12 - Name`.
    fn read_leading_number(&mut self) {
        let (ts, n) = (self.ts, self.toks.len());
        if !self.weak() || ts >= n {
            return;
        }
        let toks = &self.toks;
        let t = &toks[ts];
        if t.class != Class::Number || t.depth > 0 || t.hyph || t.digits > 3 {
            return;
        }
        let padded = t.text.starts_with('0') && t.digits >= 2;
        // 4-12 - Name
        if self.o.show_root
            && ts + 2 < n
            && t.digits <= 2
            && is_plain_number(&toks[ts + 1], 2)
            && toks[ts + 1].digits == 2
            && toks[ts + 1].hyph
            && toks[ts + 2].dash
        {
            self.seg.season = t.num;
            self.seg.episode = toks[ts + 1].num;
            self.seg.strong = true;
            self.lead_episode = true;
            self.ts += 2;
            return;
        }
        // `4-13 Name`: season and episode in front of the name.
        if ts + 2 < n
            && t.digits <= 2
            && is_plain_number(&toks[ts + 1], 2)
            && toks[ts + 1].digits == 2
            && toks[ts + 1].hyph
            && toks[ts + 1].num != t.num.map(|a| a + 1)
            && toks[ts + 2].depth == 0
            && toks[ts + 2].class == Class::Word
            && toks[ts + 2].space
            && !toks[ts + 2].hyph
        {
            self.seg.season = t.num;
            self.seg.episode = toks[ts + 1].num;
            self.seg.strong = true;
            self.lead_episode = true;
            self.ts += 2;
            return;
        }
        // `611-612 - Name`: two episodes in front of the name.
        let mut skip = 1;
        if ts + 2 < n
            && toks[ts + 1].hyph
            && is_plain_number(&toks[ts + 1], 3)
            && toks[ts + 1].num == t.num.map(|a| a + 1)
        {
            skip = 2;
        }
        let has_year = toks.iter().any(|t| t.class == Class::Year);
        let rest_free = toks[ts + skip..]
            .iter()
            .any(|t| t.depth == 0 && !is_noise(t));
        let ok = if !rest_free {
            padded || t.versioned || self.o.tv
        } else {
            let next = &toks[ts + skip];
            let wordy = matches!(
                next.class,
                Class::Word | Class::Lang | Class::Code | Class::Loud
            );
            // `1. Name. 1988.` numbers a film in a list; `003. Name` an episode.
            let listed_episode = next.dot && next.space && (padded || !has_year);
            next.depth == 0
                && ((self.o.tv && (wordy || next.dash))
                    || (wordy
                        && (next.dash
                            || (next.hyph && skip == 1)
                            || listed_episode
                            || (ts > 0 && padded))))
        };
        if !ok {
            return;
        }
        self.seg.episode = t.num;
        if t.digits == 3 && !padded {
            self.seg.raw = t.num;
        }
        self.lead_episode = true;
        self.ts += skip;
        if self.ts < n {
            self.toks[self.ts].hyph = false;
        }
    }

    /// Where the title ends, with a film's ` - Subtitle` kept when a year
    /// follows it, and trailing languages and editions dropped.
    fn find_title_end(&mut self) {
        let scan = self.scan();
        let toks = &self.toks;
        let n = toks.len();
        let ts = self.ts;
        let mut end = scan.title_end(ts);
        while self.marker.is_none() && end > ts && end < n {
            let t = &toks[end];
            // `Name - 07 (2016)` is an episode; `Name - 2 (2013)` a sequel.
            let episode_like =
                t.class == Class::Number && (t.digits >= 2 || t.versioned) && self.o.weak_numbers;
            if !t.dash || t.depth > 0 || episode_like {
                break;
            }
            if !matches!(t.class, Class::Word | Class::Number) {
                break;
            }
            let e2 = scan.title_end(end);
            let year_follows = e2 > end
                && ((e2 < n && toks[e2].class == Class::Year && sole_in_group(toks, e2))
                    || (self.lead_year.is_some() && (e2 >= n || toks[e2].depth > 0)));
            if !year_follows {
                break;
            }
            end = e2;
        }
        // `Name - Second Name - S01E01`: both names are the show's.
        if let Some(m) = self.marker
            && end > ts
            && end < m
            && toks[m].dash
            && toks[m].season.is_some()
            && toks[m].episode.is_some()
            && toks[end].dash
            && toks[end..m]
                .iter()
                .all(|t| t.depth == 0 && t.class == Class::Word)
        {
            end = m;
        }
        self.end = scan.trim(ts, end);
    }

    /// Bare numbers as episodes, where the shape of the name supports it.
    fn read_bare_numbers(&mut self) {
        if !self.weak() || self.lead_episode {
            return;
        }
        let before = self.seg.episode;
        self.bracketed_number();
        if self.seg.episode.is_none() {
            self.dashed_number();
        }
        if self.seg.episode.is_none() {
            self.closing_number();
        }
        if self.seg.episode.is_none() {
            self.number_after_year();
        }
        if self.seg.episode.is_none() {
            self.padded_number();
        }
        if self.seg.episode.is_none() {
            self.number_with_air_date();
        }
        if self.seg.episode.is_none() {
            self.lowercase_number();
        }
        self.bare_episode |= before.is_none() && self.seg.episode.is_some();
    }

    /// `Name [05]`, `Name {01}`, `Name [401]`: a number alone in square or
    /// curly brackets right after the name.
    fn bracketed_number(&mut self) {
        let toks = &self.toks;
        let n = toks.len();
        let mut j = self.end;
        while j < n
            && ((toks[j].class == Class::Marker
                && toks[j].episode.is_none()
                && parse_s(&toks[j].low).is_some())
                || (toks[j].class == Class::Year && sole_in_group(toks, j)))
        {
            j += 1;
        }
        if j >= n || j <= self.ts || self.end <= self.ts {
            return;
        }
        let t = &toks[j];
        if !sole_in_group(toks, j) || t.round || !is_plain_number(t, 4) || t.digits < 2 {
            return;
        }
        if toks[..j].iter().any(|t| t.class == Class::Tech) {
            return;
        }
        let v = t.num.unwrap_or(0);
        let padded = t.text.starts_with('0');
        if t.digits == 2 || padded {
            self.seg.episode = Some(v);
        } else {
            split_number(&mut self.seg, v);
        }
    }

    /// `Name - 05`, `Name - 101 (01)`.
    fn dashed_number(&mut self) {
        let n = self.toks.len();
        for j in self.end..n {
            let toks = &self.toks;
            let t = &toks[j];
            if t.class == Class::Tech {
                break;
            }
            if t.depth > 0 || t.class != Class::Number || !t.dash || t.digits > 4 || j == self.ts {
                continue;
            }
            let v = t.num.unwrap_or(0);
            let terminal = j + 1 >= n
                || toks[j + 1].depth > 0
                || toks[j + 1].dash
                || is_noise(&toks[j + 1])
                || matches!(toks[j + 1].class, Class::Number | Class::Date | Class::Year);
            let sequel = t.digits == 1 && !t.versioned && !self.anime && !self.o.tv;
            if (t.digits == 4 && v >= 1900) || !terminal || sequel {
                continue;
            }
            let confirmed = t.digits == 3
                && j + 1 < n
                && sole_in_group(toks, j + 1)
                && toks[j + 1].num == Some(v % 100);
            let digits = t.digits;
            // `Name - Second Name - 05`: all of it names the show.
            if j > self.end
                && self.end > self.ts
                && toks[self.end..j]
                    .iter()
                    .all(|t| t.depth == 0 && matches!(t.class, Class::Word | Class::Number))
            {
                self.end = j;
            }
            self.seg.episode = Some(v);
            if confirmed {
                let season = self.seg.season;
                split_number(&mut self.seg, v);
                self.seg.season = season.or(self.seg.season);
            } else if digits >= 3 {
                self.seg.raw = Some(v);
            }
            break;
        }
    }

    /// `Name 05 <tags>`, `name.117.hdtv`, `Name.103.104.720p`,
    /// `Name.10708.hdtv`, `[Group]Name-01[720p]`.
    fn closing_number(&mut self) {
        let toks = &self.toks;
        let (ts, end, n) = (self.ts, self.end, toks.len());
        if end <= ts + 1 {
            return;
        }
        let t = &toks[end - 1];
        let stop_ok = end >= n
            || toks[end].depth > 0
            || (is_noise(&toks[end]) && !toks[end].dash)
            || toks[end].hyph
            // [Group] Name 34 - Episode Name
            || (self.anime
                && t.digits >= 2
                && toks[end].dash
                && toks[end].class == Class::Word);
        let only_article = end == ts + 2 && is_article(&toks[ts].low);
        // `Name 13 (1995)` is a film with a number in its name.
        let year_follows = end < n && toks[end].class == Class::Year;
        if t.class != Class::Number || t.depth > 0 || !stop_ok || only_article || year_follows {
            return;
        }
        let v = t.num.unwrap_or(0);
        let padded = t.text.starts_with('0');
        // `Name 03-20`: season and episode; `Name 316-317`: two episodes.
        if t.hyph && end >= ts + 3 && is_plain_number(t, 3) && t.digits >= 2 {
            let p = &toks[end - 2];
            let a = p.num.unwrap_or(0);
            if is_plain_number(p, 3) && !p.hyph && p.depth == 0 {
                if v == a + 1 && p.digits == t.digits {
                    self.seg.episode = Some(a);
                    self.end -= 2;
                    return;
                }
                if p.digits <= 2 && t.digits == 2 && !self.film_source {
                    self.seg.season = Some(a);
                    self.seg.episode = Some(v);
                    self.seg.strong = true;
                    self.end -= 2;
                    return;
                }
            }
        }
        if t.hyph {
            // Name-01[720p]; `Adam-12` is a title.
            if padded && (2..=3).contains(&t.digits) && self.anime {
                self.seg.episode = Some(v);
                self.end -= 1;
            }
            return;
        }
        // A film source says a plain number is part of the title.
        if self.film_source && !self.anime && !self.o.tv && !padded && !t.versioned {
            return;
        }
        let absolute = self.anime || self.o.tv;
        // Two episodes in a row: 103.104, 10708, 010910.
        let pair = |a: i64, b: i64| a / 100 == b / 100 && b == a + 1;
        if t.digits == 3 && end >= ts + 3 {
            let p = &toks[end - 2];
            if is_plain_number(p, 3) && p.digits == 3 && pair(p.num.unwrap_or(0), v) {
                let first = p.num.unwrap_or(0);
                split_number(&mut self.seg, first);
                self.end -= 2;
                return;
            }
        }
        if (5..=6).contains(&t.digits) && !t.versioned && v % 100 == v / 100 % 100 + 1 {
            self.seg.season = Some(v / 10000);
            self.seg.episode = Some(v / 100 % 100);
            self.end -= 1;
            return;
        }
        if t.versioned {
            self.seg.episode = Some(v);
        } else {
            match t.digits {
                2 => self.seg.episode = Some(v),
                3 if padded || self.anime => self.seg.episode = Some(v),
                3 => {
                    let season = self.seg.season;
                    split_number(&mut self.seg, v);
                    self.seg.season = season.or(self.seg.season);
                }
                4 if padded => split_number(&mut self.seg, v),
                4 if absolute && !is_year(v) => self.seg.episode = Some(v),
                // 1013 is season 10, episode 13.
                4 if ((1000..1900).contains(&v) || (2100..4000).contains(&v))
                    && (1..=40).contains(&(v % 100)) =>
                {
                    split_number(&mut self.seg, v)
                }
                _ => return,
            }
            if t.digits >= 3 {
                self.seg.raw = Some(v);
            }
        }
        self.end -= 1;
    }

    /// `some_name_209_episode_name`: in a name with no capital at all, three
    /// digits between the words are season and episode.
    fn lowercase_number(&mut self) {
        let toks = &self.toks;
        let lowercase = !toks.iter().any(|t| t.text.chars().any(char::is_uppercase));
        if !lowercase || self.film_source || self.seg.year.is_some() {
            return;
        }
        if toks.iter().any(|t| t.class == Class::Year) {
            return;
        }
        let hit = (self.ts + 1..self.end.saturating_sub(1)).find(|&j| {
            let v = toks[j].num.unwrap_or(0);
            is_plain_number(&toks[j], 3)
                && toks[j].digits == 3
                && !toks[j].hyph
                && v >= 101
                && (1..=40).contains(&(v % 100))
        });
        if let Some(j) = hit {
            let v = toks[j].num.unwrap_or(0);
            split_number(&mut self.seg, v);
            self.end = j;
        }
    }

    /// `Name.2005.211`, `Name 2018 06 720p`.
    fn number_after_year(&mut self) {
        let toks = &self.toks;
        let (ts, end, n) = (self.ts, self.end, toks.len());
        if end + 1 >= n || end <= ts || toks[end].class != Class::Year || toks[end].depth > 0 {
            return;
        }
        let t = &toks[end + 1];
        if !is_plain_number(t, 3) || t.depth > 0 || t.dash {
            return;
        }
        let v = t.num.unwrap_or(0);
        if t.digits == 3 {
            split_number(&mut self.seg, v);
            self.seg.show_year = toks[end].num;
        } else if t.digits == 2
            && t.text.starts_with('0')
            && (end + 2 >= n || toks[end + 2].class == Class::Tech)
        {
            self.seg.episode = Some(v);
            self.seg.show_year = toks[end].num;
        }
    }

    /// `Name.05.Episode.Name` and `Name.(Tag).01.Episode.Name`.
    fn padded_number(&mut self) {
        let toks = &self.toks;
        let (ts, end, n) = (self.ts, self.end, toks.len());
        if end >= n || end <= ts {
            return;
        }
        let mut j = end;
        while j < n && toks[j].depth > 0 {
            j += 1;
        }
        if j < n {
            let t = &toks[j];
            if t.class == Class::Number
                && !t.versioned
                && !t.hyph
                && (2..=3).contains(&t.digits)
                && t.text.starts_with('0')
            {
                self.seg.episode = t.num;
            }
        }
    }

    /// `Name.101.Title.2010.11.23`: an air date makes the number an episode.
    fn number_with_air_date(&mut self) {
        if !self.seg.dated {
            return;
        }
        let hit = (self.ts + 1..self.end)
            .find(|&j| is_plain_number(&self.toks[j], 3) && self.toks[j].digits == 3);
        if let Some(j) = hit {
            let v = self.toks[j].num.unwrap_or(0);
            split_number(&mut self.seg, v);
            self.end = j;
        }
    }

    /// `Name S2 - 07`, `Name S21 999`, `Name S2 [05]`: a season tag followed
    /// by a bare (often absolute) number is how the release names the show;
    /// it stays in the title, and the season is still reported.
    fn keep_season_tag(&mut self) {
        let (ts, end) = (self.ts, self.end);
        if !self.bare_episode || end <= ts || end >= self.toks.len() {
            return;
        }
        let t = &self.toks[end];
        if t.class == Class::Marker && t.depth == 0 && !t.dash && parse_s(&t.low).is_some() {
            self.toks[end].class = Class::Word;
            self.end += 1;
        }
    }

    /// One alone in brackets, else the last one before the technical part,
    /// else the first one after it.
    fn pick_year(&mut self) {
        let toks = &self.toks;
        let (ts, end, n) = (self.ts, self.end, toks.len());
        let limit = (end..n)
            .find(|&i| matches!(toks[i].class, Class::Tech | Class::Extra))
            .unwrap_or(n);
        let years = |from: usize, to: usize| (from..to).filter(|&i| toks[i].class == Class::Year);
        let pick = years(end, limit)
            .find(|&i| sole_in_group(toks, i))
            .or_else(|| years(end, limit).next_back())
            .or_else(|| years(limit, n).next());
        self.seg.year = pick.and_then(|i| toks[i].num).or(self.lead_year);
        if self.seg.show_year.is_none()
            && end < n
            && end > ts
            && toks[end].class == Class::Year
            && self.marker.is_some_and(|m| end < m)
        {
            self.seg.show_year = toks[end].num;
        }
    }

    fn finish(mut self) -> Seg {
        self.seg.bare = self.bare_episode || (self.lead_episode && !self.seg.strong);
        let title_toks = &self.toks[self.ts.min(self.end)..self.end];
        let title = build_title(title_toks);
        self.seg.words = title_toks.iter().filter(|t| !t.hyph).count();
        self.seg.junk = !title_toks.is_empty()
            && title_toks.iter().all(|t| {
                t.low.len() >= 6
                    && t.low.chars().any(|c| c.is_ascii_digit())
                    && t.low.chars().any(char::is_alphabetic)
            });
        // `[5.01] Name`: what follows a marker that opens the name is the
        // episode's name.
        let after_marker = self.seg.strong && self.marker.is_some_and(|m| m < self.ts);
        if self.lead_episode || after_marker {
            self.seg.alt = title;
        } else {
            self.seg.title = title;
        }
        self.seg
    }
}

// ---------------------------------------------------------------------------
// The whole path
// ---------------------------------------------------------------------------

const EXTENSIONS: [&str; 34] = [
    "mkv", "avi", "mp4", "m4v", "mov", "wmv", "mpg", "mpeg", "ts", "m2ts", "webm", "ogm", "flv",
    "divx", "srt", "sub", "idx", "ass", "ssa", "vtt", "nfo", "strm", "nzb", "torrent", "jpg",
    "jpeg", "png", "txt", "mk3d", "iso", "vob", "rmvb", "3gp", "ogv",
];

fn strip_extension(name: &str) -> &str {
    match name.rsplit_once('.') {
        Some((stem, ext))
            if !stem.is_empty() && EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()) =>
        {
            stem
        }
        _ => name,
    }
}

/// Split on `/` and `\`, but not inside brackets (`[720p/MKV]`).
fn split_path(path: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let (mut depth, mut start) = (0i32, 0usize);
    for (i, c) in path.char_indices() {
        match c {
            '[' | '(' | '{' => depth += 1,
            ']' | ')' | '}' => depth -= 1,
            '/' | '\\' if depth == 0 => {
                out.push(&path[start..i]);
                start = i + c.len_utf8();
            }
            _ => {}
        }
    }
    out.push(&path[start..]);
    if depth != 0 {
        out = path.split(['/', '\\']).collect();
    }
    out.into_iter().filter(|s| !s.trim().is_empty()).collect()
}

/// What a camera or a phone calls its files: `IMG_2031`, `DSC01234`,
/// `VID_20190102_120000`. Not a title, and the digits are not a year.
fn is_camera_name(stem: &str) -> bool {
    let letters = stem.chars().take_while(char::is_ascii_alphabetic).count();
    let (prefix, rest) = stem.split_at(letters);
    listed(
        "IMG DSC DSCN DSCF VID MOV MVI PXL GOPR GX GH PANO WP",
        prefix,
    ) && rest.chars().filter(char::is_ascii_digit).count() >= 3
        && rest
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, '_' | '-' | ' '))
}

fn folder_key(name: &str) -> String {
    fold(name).replace(['_', '.', '-'], " ").trim().to_string()
}

fn is_movie_root(key: &str) -> bool {
    matches!(key, "movies" | "movie" | "films" | "film")
}

fn is_show_root(key: &str) -> bool {
    matches!(
        key,
        "series" | "tv" | "tv shows" | "tvshows" | "tv series" | "shows" | "anime" | "tv show"
    )
}

/// Folders that never name a title.
fn is_generic_folder(name: &str) -> bool {
    let key = folder_key(name);
    is_movie_root(&key)
        || is_show_root(&key)
        || listed(
            "video videos media downloads download complete completed incoming torrents mnt \
         home public share data nas tmp temp folder sample samples subs subtitles extras \
         proof usr srv volume1 library",
            key.as_str(),
        )
        || (key.len() == 2 && key.ends_with(':'))
}

const FILE: Opts = Opts {
    folder: false,
    season_words: true,
    weak_numbers: true,
    tv: false,
    show_root: false,
};
const FOLDER: Opts = Opts {
    folder: true,
    season_words: true,
    weak_numbers: false,
    tv: false,
    show_root: false,
};

fn episode(
    title: &str,
    year: Option<i64>,
    season: Option<i64>,
    episode: Option<i64>,
) -> ParsedRelease {
    ParsedRelease {
        kind: ReleaseKind::Episode,
        title: title.to_string(),
        year,
        season,
        episode,
    }
}

fn movie(title: &str, year: Option<i64>) -> ParsedRelease {
    if title.is_empty() {
        return ParsedRelease::unknown();
    }
    ParsedRelease {
        kind: ReleaseKind::Movie,
        title: title.to_string(),
        year,
        season: None,
        episode: None,
    }
}

/// Read a media path: movie or episode, title, year, season, episode.
pub fn parse_path(path: &str) -> ParsedRelease {
    let segs = split_path(path);
    let Some((name, parents)) = segs.split_last() else {
        return ParsedRelease::unknown();
    };
    let stem = strip_extension(name.trim());
    if is_camera_name(stem) {
        return ParsedRelease::unknown();
    }
    let movie_hint = parents.iter().any(|p| is_movie_root(&folder_key(p)));
    let show_hint = parents.iter().any(|p| is_show_root(&folder_key(p)));
    // Folders, nearest first.
    let near: Vec<(bool, Seg)> = parents
        .iter()
        .rev()
        .take(4)
        .map(|p| (is_generic_folder(p), analyze(p.trim(), FOLDER)))
        .collect();
    let folders: Vec<&Seg> = near.iter().filter(|(g, _)| !g).map(|(_, f)| f).collect();
    // The show folder: the one the file is in, or the one above its season
    // folder. A generic folder (`Temp`, `Series`) names no show.
    let show_title = near
        .iter()
        .find(|(_, f)| !(f.season.is_some() && f.episode.is_none() && f.title.is_empty()))
        .filter(|(generic, f)| !generic && !f.junk)
        .map(|(_, f)| f.title.as_str())
        .unwrap_or("");
    let folder_season = folders
        .iter()
        .find(|f| f.season.is_some() && f.episode.is_none())
        .and_then(|f| f.season);
    let file_opts = Opts {
        weak_numbers: !movie_hint,
        tv: !movie_hint && (folder_season.is_some() || (show_hint && !show_title.is_empty())),
        show_root: !movie_hint && (folder_season.is_some() || show_hint),
        ..FILE
    };
    let file = analyze(stem, file_opts);
    // A release folder that names one episode, directly above the file or
    // above a folder with no name of its own.
    let folder_episode = folders
        .iter()
        .take_while(|f| f.strong || f.title.is_empty() || f.junk)
        .find(|f| f.strong && f.episode.is_some() && !f.range && !f.title.is_empty());

    if file.strong && file.episode.is_some() {
        if file.sample
            && let Some(f) = folder_episode
        {
            return episode(&f.title, f.show_year, f.season, f.episode);
        }
        // What follows a leading `S01E02` is the episode's name, not the
        // show's: without a show folder the title stays empty.
        let title = if file.title.is_empty() {
            show_title
        } else {
            &file.title
        };
        let season = file.season.or(folder_season);
        return episode(title, file.show_year, season, file.episode);
    }
    if let Some(f) = folder_episode {
        return episode(&f.title, f.show_year, f.season, f.episode);
    }
    if file.episode.is_some() {
        let mut season = file.season.or(folder_season);
        let mut number = file.episode;
        // 401 under "Season 4" is episode 1.
        if let (Some(raw), Some(fs)) = (file.raw, folder_season)
            && raw / 100 == fs
            && raw >= 100
        {
            season = Some(fs);
            number = Some(raw % 100);
        }
        // In a season folder what follows a leading number is the episode's
        // name; elsewhere (`01 - Name`) it is all the name there is.
        let alt = if folder_season.is_some() {
            ""
        } else {
            &file.alt
        };
        let title = [&file.title, show_title, alt]
            .into_iter()
            .find(|t| !t.is_empty())
            .unwrap_or("");
        // A bare number with neither a name nor a season folder is nothing.
        if title.is_empty() && folder_season.is_none() && file.bare {
            return ParsedRelease::unknown();
        }
        return episode(title, file.show_year, season, number);
    }

    // No episode anywhere: a film, or a season pack named by `S02` alone.
    // Under a films folder `Open Season 2 (2008)` is a title.
    let file = if file.season.is_some() && file.season_word && movie_hint {
        analyze(
            stem,
            Opts {
                season_words: false,
                ..file_opts
            },
        )
    } else {
        file
    };
    if file.season.is_some() && file.episode.is_none() {
        let title = if file.title.is_empty() {
            show_title
        } else {
            &file.title
        };
        if !title.is_empty() || file.season_word {
            return episode(title, file.show_year, file.season, None);
        }
    }
    // A dated broadcast (`Show.2015.07.21.Guest`) is an episode with no number.
    if file.dated && file.year.is_none() && !movie_hint && !file.title.is_empty() {
        return episode(&file.title, None, None, None);
    }
    if file.year.is_some() && !file.title.is_empty() && !file.junk {
        return movie(&file.title, file.year);
    }
    let movie_folder = near
        .iter()
        .zip(parents.iter().rev())
        .filter(|((generic, _), _)| !generic)
        .take(2)
        .map(|(_, p)| {
            analyze(
                p.trim(),
                Opts {
                    season_words: false,
                    ..FOLDER
                },
            )
        })
        .find(|f| !f.title.is_empty() && !f.junk);
    if let Some(f) = movie_folder {
        let shares_word = f
            .title
            .split_whitespace()
            .map(key_of)
            .any(|w| w.chars().count() >= 4 && file.key.contains(&w));
        let anchored = f.year.is_some() || f.tech;
        let abbreviated = file.words <= 1 || file.junk || file.title.is_empty();
        let folder_key = key_of(&f.title);
        let named = folder_key.chars().count() >= 4 && file.key.contains(&folder_key);
        if (anchored && (shares_word || abbreviated)) || named {
            return movie(&f.title, f.year.or(file.year));
        }
    }
    if file.junk && file.words == 1 && file.key.len() >= 16 {
        return ParsedRelease::unknown();
    }
    movie(&file.title, file.year)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ep(path: &str) -> (String, Option<i64>, Option<i64>) {
        let p = parse_path(path);
        assert_eq!(p.kind, ReleaseKind::Episode, "{path} -> {p:?}");
        (p.title, p.season, p.episode)
    }

    fn film(path: &str) -> (String, Option<i64>) {
        let p = parse_path(path);
        assert_eq!(p.kind, ReleaseKind::Movie, "{path} -> {p:?}");
        (p.title, p.year)
    }

    fn e(title: &str, season: Option<i64>, episode: i64) -> (String, Option<i64>, Option<i64>) {
        (title.to_string(), season, Some(episode))
    }

    fn m(title: &str, year: Option<i64>) -> (String, Option<i64>) {
        (title.to_string(), year)
    }

    #[test]
    fn scene_movie_names() {
        assert_eq!(
            film("The.Quiet.Harbor.2014.1080p.BluRay.DTS.x264-GRP.mkv"),
            m("The Quiet Harbor", Some(2014))
        );
        assert_eq!(film("Night Ferry (1987).mkv"), m("Night Ferry", Some(1987)));
        assert_eq!(
            film("Night_Ferry_[1987]_DVDRip.avi"),
            m("Night Ferry", Some(1987))
        );
        assert_eq!(film("The_Glass_Orchard.mkv"), m("The Glass Orchard", None));
        assert_eq!(
            film("some.small.film.720p.bluray.x264-grp"),
            m("some small film", None)
        );
    }

    #[test]
    fn a_year_that_is_the_title_stays_in_the_title() {
        assert_eq!(film("1984.mkv"), m("1984", None));
        assert_eq!(film("1984.1956.720p.BluRay.mkv"), m("1984", Some(1956)));
        assert_eq!(
            film("2010.A.Second.Voyage.1984.mkv"),
            m("2010 A Second Voyage", Some(1984))
        );
        assert_eq!(
            film("Harvest.1999.2004.Remastered.1080p"),
            m("Harvest 1999", Some(2004))
        );
        assert_eq!(ep("1984.S01E03.mkv"), e("1984", Some(1), 3));
    }

    #[test]
    fn release_tags_leave_the_title() {
        assert_eq!(
            film("Der.Lange.Weg.German.DL.1080p.BluRay.x264-GRP"),
            m("Der Lange Weg", None)
        );
        assert_eq!(
            film("Le.Grand.Soir.FRENCH.DVDRiP.XViD-GRP"),
            m("Le Grand Soir", None)
        );
        assert_eq!(film("Harbor.SE.1991.BDRip.1080p"), m("Harbor", Some(1991)));
        assert_eq!(
            film("Harbor_Criterion_Edition_(1991).avi"),
            m("Harbor", Some(1991))
        );
        assert_eq!(
            film("The.Ferryman.CONVERT.720p.HDTV.x264-GRP"),
            m("The Ferryman", None)
        );
        assert_eq!(
            film("Harbor EXTENDED (1991) 2160p"),
            m("Harbor", Some(1991))
        );
        assert_eq!(
            film("Tin Roof Unrated Director Cut French 1080p DTS.mkv"),
            m("Tin Roof", None)
        );
    }

    #[test]
    fn prose_words_that_look_like_tags_stay() {
        assert_eq!(
            film("The.Convert.2024.1080p.mkv"),
            m("The Convert", Some(2024))
        );
        assert_eq!(
            film("Stay.With.Us.2021.1080p.mkv"),
            m("Stay With Us", Some(2021))
        );
        assert_eq!(
            film("French.Lessons.2011.DVDRip"),
            m("French Lessons", Some(2011))
        );
        assert_eq!(
            film("something.opus.2025.1080p.web-dl"),
            m("something opus", Some(2025))
        );
        assert_eq!(
            ep("The.English.S01E01.1080p.mkv"),
            e("The English", Some(1), 1)
        );
        assert_eq!(ep("Extras.2005.S01E01.mkv"), e("Extras", Some(1), 1));
    }

    #[test]
    fn leading_tags_and_sites_are_skipped() {
        assert_eq!(
            film("[site.org] Tin.Roof.2016.FRENCH.DVDRiP.XViD-GRP.avi"),
            m("Tin Roof", Some(2016))
        );
        assert_eq!(
            film("www.Example.party - The Long Road (2021) 720p x264"),
            m("The Long Road", Some(2021))
        );
        assert_eq!(
            film("[h265 - HEVC] Tin Roof French 1080p DTS."),
            m("Tin Roof", None)
        );
        assert_eq!(
            film("grp-tin.roof.2016.1080p.bluray.x264.mkv"),
            m("tin roof", Some(2016))
        );
        assert_eq!(
            film("Iron-Hand.and.the.Moth.2018.1080p.WEB-DL.H.264-GRP.mkv"),
            m("Iron-Hand and the Moth", Some(2018))
        );
    }

    #[test]
    fn inverted_article_and_dotted_initials() {
        assert_eq!(
            ep("Harbors,.The.12x08.Title.FR.avi"),
            e("The Harbors", Some(12), 8)
        );
        assert_eq!(ep("A.B.C.D.S01E06.720p.HDTV.mkv").0, "A.B.C.D");
    }

    #[test]
    fn episode_markers() {
        let want = e("Tin Roof", Some(3), 2);
        for name in [
            "Tin.Roof.S03E02.720p.HDTV.x264-GRP.mkv",
            "Tin Roof - S03E02 - Title.mkv",
            "Tin Roof - 3x02 - Title.mkv",
            "Tin Roof - [03x02] - Title.mp4",
            "Tin_Roof-s03-e02-Title.mkv",
            "Tin Roof S03 - E02 - 1280*720 HDTV.mkv",
            "Tin Roof - S03.E02 - Title",
            "Tin Roof - S03xE02.avi",
            "Tin.Roof.S3.Ep2.X265.mp4",
            "Tin Roof Season 3 Episode 2 Title",
            "Tin Roof Saison 3 Épisode 2 FRENCH 1080p",
            "Tin.Roof.Staffel.3.Folge.2.German.1080p",
            "Tin.Roof.3.Sezon.2.Bolum.1080p.WEB-DL",
            "Tin Roof - Temporada 3 [HDTV][Cap.302][Castellano]",
            "Tin Roof 3 x 02 HDTV.avi",
            "Tin Roof 3×02.mkv",
            "Tin Roof (2015) s03e02 - Title.mkv",
            "Tin.Roof.2015.S03E02.1080p.WEB-DL.mkv",
        ] {
            assert_eq!(ep(name), want, "{name}");
        }
        assert_eq!(
            ep("Tin.Roof.S2014E18.720p.HDTV.x264-GRP"),
            e("Tin Roof", Some(2014), 18)
        );
        assert_eq!(ep("Tin.Roof.S013E018.mkv"), e("Tin Roof", Some(13), 18));
    }

    #[test]
    fn episode_without_a_season_has_none() {
        assert_eq!(
            ep("Tin.Roof.E576.VOSTFR.720p.HDTV.x264-GRP.mkv"),
            e("Tin Roof", None, 576)
        );
        assert_eq!(
            ep("Tin Roof Episode 366v2 VOSTFR.avi"),
            e("Tin Roof", None, 366)
        );
        assert_eq!(
            ep("Tin.Roof.Capitulo.5.de.12.HDTV.x264-GRP"),
            e("Tin Roof", None, 5)
        );
        assert_eq!(
            ep("Tin Roof 4 of 6 - Title HDTV x264"),
            e("Tin Roof", None, 4)
        );
        assert_eq!(ep("Tin Roof 第195話.mkv"), e("Tin Roof", None, 195));
    }

    #[test]
    fn fansub_names() {
        assert_eq!(
            ep("[Group] Tin Roof - 05 [720p][32DD560E].mkv"),
            e("Tin Roof", None, 5)
        );
        assert_eq!(
            ep("[Group]_Tin_Roof_14_[DVD][1C98686A].mkv"),
            e("Tin Roof", None, 14)
        );
        assert_eq!(
            ep("[Group] Tin Roof 312v1 [720p]"),
            e("Tin Roof", None, 312)
        );
        assert_eq!(
            ep("[Group] 01 - Tin Roof [BD][720p][AAC].mp4"),
            e("Tin Roof", None, 1)
        );
        assert_eq!(
            ep("[Group] Tin Roof 100 - 09 [1080p].mkv"),
            e("Tin Roof 100", None, 9)
        );
        assert_eq!(
            ep("[Group] Tin Roof - 1080 [x264].mkv"),
            e("Tin Roof", None, 1080)
        );
        assert_eq!(
            ep("[Group] Tin Roof - Second Name - 11 [1080p]"),
            e("Tin Roof - Second Name", None, 11)
        );
        assert_eq!(
            ep("Tin Roof - Livre V - Ep 23 - Name.avi"),
            e("Tin Roof", None, 23)
        );
        assert_eq!(
            ep("[Group] Tin Roof Season 3 - 11 (BD 1080p)"),
            e("Tin Roof", Some(3), 11)
        );
        assert_eq!(
            ep("[Group] Tin Roof - S2 - 01 [1080p].mkv"),
            e("Tin Roof", Some(2), 1)
        );
    }

    #[test]
    fn digits_that_hold_season_and_episode() {
        assert_eq!(ep("tin.roof.117.hdtv-grp.mp4"), e("tin roof", Some(1), 17));
        assert_eq!(ep("Tin.Roof.0307.PDTV-GRP"), e("Tin Roof", Some(3), 7));
        assert_eq!(
            ep("tin.roof.2014.208.hdtv-grp.mkv"),
            e("tin roof", Some(2), 8)
        );
        assert_eq!(ep("Tin.Roof.07.PDTV-GRP"), e("Tin Roof", None, 7));
        // One digit is a sequel number, not an episode.
        assert_eq!(film("Tin Roof 2 1080i.ts"), m("Tin Roof 2", None));
    }

    #[test]
    fn plain_numbers_under_a_season_folder() {
        assert_eq!(
            ep("TV/Tin Roof/Season 1/01 Pilot.mkv"),
            e("Tin Roof", Some(1), 1)
        );
        assert_eq!(
            ep("TV/Tin Roof/Season 2/205.mkv"),
            e("Tin Roof", Some(2), 5)
        );
        assert_eq!(
            ep("[Group] Tin Roof 2nd Season - 05 [720p].mkv"),
            e("Tin Roof", Some(2), 5)
        );
        assert_eq!(parse_path("Tin.Roof.2015.S03E02.mkv").year, Some(2015));
        let dated = parse_path("The.Late.Hour.2015.07.21.Some.Guest.720p.HDTV.x264-GRP");
        assert_eq!((dated.kind, dated.episode), (ReleaseKind::Episode, None));
        assert_eq!(dated.title, "The Late Hour");
    }

    #[test]
    fn decimals_and_ranges_are_not_dates_or_titles() {
        assert_eq!(
            film("Tin.Roof.2.5.2007.DVDRip.x264-GRP"),
            m("Tin Roof 2.5", Some(2007))
        );
        assert_eq!(ep("Tin Roof 2011-2017 S01E01"), e("Tin Roof", Some(1), 1));
        assert_eq!(
            film("Tin.Roof.HDR.1080p.HEVC.10bit.BT.2020.DTS-HD.MA.7.1-GRP"),
            m("Tin Roof", None)
        );
        assert_eq!(
            film("Mise à Jour (Some Director, 1967) [Vhs.Rip]"),
            m("Mise à Jour", Some(1967))
        );
    }

    #[test]
    fn a_film_keeps_its_subtitle_when_a_year_follows() {
        assert_eq!(
            film("Tin Roof - The Long Rain (2004) 1080p.mkv"),
            m("Tin Roof - The Long Rain", Some(2004))
        );
        assert_eq!(
            film("Tin Roof - 2 (2013).mkv"),
            m("Tin Roof - 2", Some(2013))
        );
        assert_eq!(
            film("Tin Roof - The Final Cut (1982).mkv").0,
            "Tin Roof - The Final Cut"
        );
        // Without a year what follows the dash is anyone's guess.
        assert_eq!(
            film("Tin Roof - Some Actor Multi 1080p BluRay x264.mkv").0,
            "Tin Roof"
        );
        assert_eq!(
            film("Tin Roof - 2016 - WEBDL-1080p - x264 AC3.mkv"),
            m("Tin Roof", Some(2016))
        );
        // A padded number after the dash is still an episode.
        assert_eq!(
            ep("Tin.Roof.-.07.(2016).[Group][WEBRip]"),
            e("Tin Roof", None, 7)
        );
    }

    #[test]
    fn an_earlier_year_before_the_bracketed_one_is_title() {
        assert_eq!(
            film("Tin Roof 2001 (2013).mkv"),
            m("Tin Roof 2001", Some(2013))
        );
        assert_eq!(
            film("/srv/Movies/Harbor (2007)/Harbor (2006).mkv"),
            m("Harbor", Some(2006))
        );
    }

    #[test]
    fn numbers_in_names_that_look_like_films() {
        assert_eq!(
            film("Lunar.13.1080p.BluRay.x264-GRP.mkv"),
            m("Lunar 13", None)
        );
        assert_eq!(film("Lunar 13 (1995).mkv"), m("Lunar 13", Some(1995)));
        assert_eq!(
            film("Cage.Night.179.PPV.HDTV.x264-GRP"),
            m("Cage Night 179", None)
        );
        // The same shape from a broadcast source is an episode.
        assert_eq!(ep("Lunar.13.HDTV.x264-GRP"), e("Lunar", None, 13));
    }

    #[test]
    fn a_closing_date_is_title_and_a_date_inside_is_an_air_date() {
        assert_eq!(
            film("My Recital 2013-12-09"),
            m("My Recital 2013-12-09", None)
        );
        assert_eq!(
            film("My Recital 2013.12.09 2013"),
            m("My Recital 2013.12.09", Some(2013))
        );
        assert_eq!(film("My Recital 20131209.mp4").1, None);
        let p = parse_path("The.Late.Hour.2015.07.21.Some.Guest.720p.HDTV.x264-GRP");
        assert_eq!(
            (p.kind, p.title.as_str()),
            (ReleaseKind::Episode, "The Late Hour")
        );
    }

    #[test]
    fn camera_files_are_not_titles() {
        for name in [
            "IMG_2031.MOV",
            "DSC_1999.MOV",
            "VID_20190102_120000.mp4",
            "PXL_20230101.mp4",
        ] {
            assert_eq!(parse_path(name).kind, ReleaseKind::Unknown, "{name}");
        }
        assert_eq!(film("Imogen 1999.mkv"), m("Imogen", Some(1999)));
    }

    #[test]
    fn group_prefix_or_hyphenated_title() {
        assert_eq!(
            film("grp-the.tin.roof.2016.1080p.bluray.x264.mkv").0,
            "the tin roof"
        );
        // One word after the hyphen is the rest of a title, not a title.
        assert_eq!(film("iron-hand.2002.1080p.bluray.x264.mkv").0, "iron-hand");
        assert_eq!(
            film("Iron-Hand.Comes.Home.2021.1080p.BluRay.x264.mkv").0,
            "Iron-Hand Comes Home"
        );
    }

    #[test]
    fn names_written_wholly_in_brackets() {
        assert_eq!(
            ep("[Group][Tin_Roof_no_Yane][04][BDRIP][1920x1080][x264_AAC][7620E503].mp4"),
            e("Tin Roof no Yane", None, 4)
        );
        assert_eq!(
            ep("[Group][某剧 Tin Roof][03][1080p][HEVC].mkv"),
            e("Tin Roof", None, 3)
        );
        assert_eq!(
            ep("[Group] 某剧 Tin Roof - 05 [1080p].mkv"),
            e("Tin Roof", None, 5)
        );
        assert_eq!(film("[tin].mkv"), m("tin", None));
    }

    #[test]
    fn a_number_alone_in_square_or_curly_brackets() {
        assert_eq!(
            ep("[Group] Tin Roof [21][Ma10p_1080p][x265_flac].mkv"),
            e("Tin Roof", None, 21)
        );
        assert_eq!(
            ep("Tin_Roof_2_[01]_[Group]_[WEBRip_1080p]"),
            e("Tin Roof 2", None, 1)
        );
        assert_eq!(
            ep("Tin Roof (2010) {01} Some Name.hdtv-720p"),
            e("Tin Roof", None, 1)
        );
        assert_eq!(
            ep("[Group]Tin_Roof-01[1280x720][122E6EF8]"),
            e("Tin Roof", None, 1)
        );
        // After the technical part a bracketed number is not an episode.
        assert_eq!(
            film("Tin.Roof.2006.Blu-Ray.x264.720p.AC3-grp[42].mkv"),
            m("Tin Roof", Some(2006))
        );
    }

    #[test]
    fn a_season_tag_before_a_bare_number_stays_in_the_title() {
        assert_eq!(
            ep("[Group] Tin Roof S2 - 07 [720p]"),
            e("Tin Roof S2", Some(2), 7)
        );
        assert_eq!(ep("Tin Roof S21 999"), e("Tin Roof S21", Some(21), 999));
        assert_eq!(
            ep("[Group] Tin Roof S2 [05][HEVC 1080p]"),
            e("Tin Roof S2", Some(2), 5)
        );
        // With a dash before the tag, or a real episode marker, it does not.
        assert_eq!(
            ep("[Group] Tin Roof - S2 - 07 [720p]"),
            e("Tin Roof", Some(2), 7)
        );
        assert_eq!(ep("Tin Roof S02 - E07 - HDTV"), e("Tin Roof", Some(2), 7));
        assert_eq!(
            ep(r"C:\Shelf\Tin Roof\Tin Roof S02 10.mkv"),
            e("Tin Roof", Some(2), 10)
        );
    }

    #[test]
    fn more_marker_shapes() {
        assert_eq!(
            ep("Season 1/tinroof S01x02 blah.avi"),
            e("tinroof", Some(1), 2)
        );
        assert_eq!(
            ep("Tin Roof - 02x03x04x15 - Name.mp4"),
            e("Tin Roof", Some(2), 3)
        );
        assert_eq!(
            ep("Tin Roof - [02x01x02] - Name"),
            e("Tin Roof", Some(2), 1)
        );
        assert_eq!(
            ep("Season 2009/Tin Roof - 2009x03 - Name.mp4"),
            e("Tin Roof", Some(2009), 3)
        );
        assert_eq!(
            ep("Tin Roof.S6.E1E3.Name.1080p.WEB-DL"),
            e("Tin Roof", Some(6), 1)
        );
        assert_eq!(
            ep("Tin Roof - S42 Ep10718 - Ep10722"),
            e("Tin Roof", Some(42), 10718)
        );
        assert_eq!(ep("Tin Roof Se.3 afl.3 en 4"), e("Tin Roof", Some(3), 3));
        assert_eq!(
            ep("Tin Roof 69. Blm (29.10.2023) 1080p WebDL"),
            e("Tin Roof", None, 69)
        );
        assert_eq!(
            ep("Tin.Roof.103.104.720p.HDTV.X264-GRP"),
            e("Tin Roof", Some(1), 3)
        );
        assert_eq!(ep("Tin.Roof.10708.hdtv-grp.mp4"), e("Tin Roof", Some(1), 7));
        assert_eq!(ep("Tin Roof 2018 06 720p x265.mp4"), e("Tin Roof", None, 6));
        assert_eq!(
            ep("[Group] Tin Roof 1004 [E63F2984].mkv"),
            e("Tin Roof", None, 1004)
        );
    }

    #[test]
    fn an_episode_without_a_show_folder_has_an_empty_title() {
        assert_eq!(ep("/srv/Temp/S01E02 foo.mp4"), e("", Some(1), 2));
        assert_eq!(ep("Series/4x12 - The Name.mp4"), e("", Some(4), 12));
        assert_eq!(ep("Series/4-12 - The Name.mp4"), e("", Some(4), 12));
        assert_eq!(ep("Season 2/Episode 16.avi"), e("", Some(2), 16));
        assert_eq!(ep("Season 2/7 - 12 Angry Jurors.avi"), e("", Some(2), 7));
        assert_eq!(ep("Season 21/Tin Roof 1001"), e("Tin Roof", Some(21), 1001));
        assert_eq!(
            ep(r"C:\Shelf\Tin Roof\Season 01\1 Pilot (1080p HD).mkv"),
            e("Tin Roof", Some(1), 1)
        );
        assert_eq!(
            ep(r"z:\tv shows\Tin Roof\Season 2\05 Name.mkv"),
            e("Tin Roof", Some(2), 5)
        );
    }

    #[test]
    fn round_three_marker_shapes() {
        assert_eq!(
            ep("Tin.Roof.S01.E.01.English.AC3.DL.1080p.BluRay-GRP"),
            e("Tin Roof", Some(1), 1)
        );
        assert_eq!(
            ep("Tin.Roof.s06.01.1999.BDRip.1080p.Ukr.Eng.AC3"),
            e("Tin Roof", Some(6), 1)
        );
        assert_eq!(
            ep("[Group] Tin Roof - S02E01v2 (NF WEB 1080p AVC AAC)"),
            e("Tin Roof", Some(2), 1)
        );
        assert_eq!(
            ep("Tin.Roof.S06E01b.Some.Name.1080p.WEB-DL.H.264-GRP"),
            e("Tin Roof", Some(6), 1)
        );
        assert_eq!(ep("Tin Roof - 2016x231"), e("Tin Roof", Some(2016), 231));
        assert_eq!(
            ep("Tin.Roof.and.Rain.1013.720p.HDTV.X264-GRP"),
            e("Tin Roof and Rain", Some(10), 13)
        );
        assert_eq!(
            ep("Tin Roof (2024/S01E07/WEB-DL/1080p/ESP/EAC3 5.1/SUBS) GRP"),
            e("Tin Roof", Some(1), 7)
        );
        assert_eq!(
            ep("[ Tin Roof S02E10 1080p AMZN WEB-DL DD+ 2.0 x264-GRP ]"),
            e("Tin Roof", Some(2), 10)
        );
        assert_eq!(
            ep("[Group] Tin Roof 34 - At the End of Rain [781219F1].mkv"),
            e("Tin Roof", None, 34)
        );
        assert_eq!(
            ep("Tin Roof - Road to the Rain - S01E01 - Part 1"),
            e("Tin Roof - Road to the Rain", Some(1), 1)
        );
        assert_eq!(
            ep("[Group] Tin Roof - 05 - S01E05 - Name (BD 1080p)"),
            e("Tin Roof", Some(1), 5)
        );
        assert_eq!(
            ep("221208 Tin Roof Season 39 ep11.mp4"),
            e("Tin Roof", Some(39), 11)
        );
        assert_eq!(
            ep("HD 720p: Tin roof.S03E16.Name.Three"),
            e("Tin roof", Some(3), 16)
        );
    }

    #[test]
    fn round_three_film_titles() {
        // Only a bracketed year keeps what follows the dash.
        assert_eq!(
            film("Tin Roof - Drama 2011 Eng Rus 720p [H264-mp4]"),
            m("Tin Roof", Some(2011))
        );
        assert_eq!(
            film("Tin Roof - International Cut (2018) 720p WEB Rip"),
            m("Tin Roof", Some(2018))
        );
        assert_eq!(
            film("The Tin Roofers Complete Collection"),
            m("The Tin Roofers", None)
        );
        assert_eq!(
            film("Tin.Roof.Imax.2018.1080p.AMZN.WEB-DL.H.264-GRP"),
            m("Tin Roof", Some(2018))
        );
        assert_eq!(
            film("www.SomeSite.world - Tin Roof (2024) HQ HDRip - 400MB - x264.mkv"),
            m("Tin Roof", Some(2024))
        );
        assert_eq!(
            film("(500).Tin.Roofs.(2009).DTS.1080p.BluRay.x264"),
            m("(500) Tin Roofs", Some(2009))
        );
        assert_eq!(
            film("2009.tin.roof.rain.multi.dvd9.pal"),
            m("tin roof rain", Some(2009))
        );
        assert_eq!(film("Tin Roof 23.976 FPS"), m("Tin Roof", None));
        assert_eq!(
            film("Tin.Roof.vol127.1080p.x264-GRP.mkv"),
            m("Tin Roof", None)
        );
        assert_eq!(
            film("Tin.Roof.vol.3.720p.x264-GRP.mkv"),
            m("Tin Roof", None)
        );
        assert_eq!(
            film("Tin Roof - Vol 1 (2003).mkv"),
            m("Tin Roof - Vol 1", Some(2003))
        );
        assert_eq!(film("Tin.Roof.VR.180.LR.1080p.mkv"), m("Tin Roof", None));
        assert_eq!(film("Tin.Roof.SBS.HDTV.x264-GRP.mkv"), m("Tin Roof", None));
    }

    #[test]
    fn season_packs_report_their_season() {
        for (name, season) in [
            ("Tin Roof: 1st Season", 1),
            ("Tin Roof 10 th season", 10),
            ("Tin Roof 3rd Season [720p]", 3),
            ("Los Tejados Temp 7 DVDrip Espanol", 7),
            ("Tejado - Temporada 1", 1),
            ("3º Temporada Tejado de Lata Pt-Br", 3),
            ("Tin Roof Season 1 (1988 - 89) fiveofseven", 1),
            ("Tin.Roof.S04.1080p.WEB-DL.x264-GRP", 4),
            (
                "Жестяная крыша / Tin Roof / Сезон: 2 / Серии: 1-24 из 24 [1994, BDRip 720p]",
                2,
            ),
        ] {
            let p = parse_path(name);
            assert_eq!(
                (p.kind, p.season),
                (ReleaseKind::Episode, Some(season)),
                "{name}"
            );
        }
        // Under a films folder the same words are a title.
        assert_eq!(
            film("/Movies/Open Range Season 2 (2008)/Open Range Season 2 (2008).mkv"),
            m("Open Range Season 2", Some(2008))
        );
    }

    #[test]
    fn russian_season_and_episode_words() {
        assert_eq!(ep("Жесть. Сезон №9. Серия №180.avi").1, Some(9));
        assert_eq!(ep("Жесть. Сезон №9. Серия №180.avi").2, Some(180));
        assert_eq!(
            ep("Крыша – Сезон 3, Эпизод 21 – Имя [1080p].mkv").1,
            Some(3)
        );
        assert_eq!(
            ep("Крыша. Tin Roof. Сезон 15. Эпизод 09. Имя (2015).avi").2,
            Some(9)
        );
        assert_eq!(ep("Сезон 5/Серия 11.mkv"), e("", Some(5), 11));
        assert_eq!(ep("Серия 11.mkv"), e("", None, 11));
        assert_eq!(
            ep("Krysha.(08.seriya).2012.WEB-DLRip.mkv"),
            e("Krysha", None, 8)
        );
        assert_eq!(ep("Крыша (05 сер.) - webrip1080p.mkv").2, Some(5));
        assert_eq!(
            ep("Zhestyanaya.Krysha.3.sezon.22.seria.iz.22.XviD.HDRip.avi"),
            e("Zhestyanaya Krysha", Some(3), 22)
        );
        assert_eq!(
            ep("Zhestyanaya.krysha.(8.sez.21.ser.iz.23).2012.XviD.HDTVRip.avi"),
            e("Zhestyanaya krysha", Some(8), 21)
        );
        assert_eq!(
            ep("Tin roof.3iz6.Name.DVDRip.Xvid.avi"),
            e("Tin roof", None, 3)
        );
        assert_eq!(
            ep("Жесть / Tin Roof / Сезон 4 / Серии 1-6 (6) [2017, WEBRip 1080p] MVO"),
            e("Tin Roof", Some(4), 1)
        );
    }

    #[test]
    fn temporada_markers_and_number_pairs() {
        assert_eq!(ep("Tin Roof ESP T01XE08.mkv"), e("Tin Roof", Some(1), 8));
        assert_eq!(ep("Tin Roof - O Telhado - T02E22.mp4").1, Some(2));
        assert_eq!(ep("tin.roof.t03e04.hdtv.mkv"), e("tin roof", Some(3), 4));
        // Season and episode as a pair of numbers. In front of the name
        // they are followed by the episode's name, not the show's.
        assert_eq!(ep("4-13 Tin Roof (HD).m4v"), e("", Some(4), 13));
        assert_eq!(ep("Жестяная крыша 03-20.mkv").1, Some(3));
        assert_eq!(ep("Tin Roof 11-13.avi"), e("Tin Roof", Some(11), 13));
        assert_eq!(ep("Tin.Rf.02.10.F.avi"), e("Tin Rf", Some(2), 10));
        assert_eq!(ep("Tin-Roof-2017-01_13-F.avi").2, Some(13));
        assert_eq!(ep("Tn.of.Rf-02_17.F.avi").2, Some(17));
        assert_eq!(
            ep("Tin Roof [5.134] Some Name.mp4"),
            e("Tin Roof", Some(5), 134)
        );
        assert_eq!(ep("[5.01] Some Name.avi"), e("", Some(5), 1));
        assert_eq!(
            ep("Tin Roof - Episode 1.22 - Some Name.avi"),
            e("Tin Roof", Some(1), 22)
        );
        // Two episodes in a row are not season and episode.
        assert_eq!(ep("611-612 - Some Name, Other Name.mp4").2, Some(611));
        assert_eq!(
            ep("Tin Roof - 107b - Some Name (720p.x264) [449].mkv"),
            e("Tin Roof", None, 107)
        );
        // A date is not a pair.
        assert_eq!(
            ep("Tin Roof 2016 02 25 S20E142"),
            e("Tin Roof", Some(20), 142)
        );
    }

    #[test]
    fn season_then_number_and_series_part() {
        assert_eq!(ep("Tin Roof Season 11 01.mp4"), e("Tin Roof", Some(11), 1));
        assert_eq!(
            ep("Tin Roof Season 2 14 720p.mkv"),
            e("Tin Roof", Some(2), 14)
        );
        assert_eq!(
            ep("Tin Roof Series 2 Part 11 HDTV.mkv"),
            e("Tin Roof", Some(2), 11)
        );
        assert_eq!(
            ep("Tin.Roof.Series.4.Episode.03.720p.mkv"),
            e("Tin Roof", Some(4), 3)
        );
        assert_eq!(ep("Tin Roof S3 Eps.05-08.mp4"), e("Tin Roof", Some(3), 5));
        assert_eq!(ep("Tin Roof Ep 2x03 Name.mkv"), e("Tin Roof", Some(2), 3));
        assert_eq!(ep("Tin Roof - Ep 4x11.mkv"), e("Tin Roof", Some(4), 11));
    }

    #[test]
    fn numbers_and_hyphens_inside_a_title() {
        assert_eq!(
            ep("Tin.Roof.Code.23.S01E01.720p.mkv"),
            e("Tin Roof Code 23", Some(1), 1)
        );
        assert_eq!(ep("Room 104 S02E05.mkv"), e("Room 104", Some(2), 5));
        assert_eq!(ep("B---- in Tin Roof S01E02.mkv").0, "B---- in Tin Roof");
        assert_eq!(film("Sh-- Happens (2019).mkv").0, "Sh-- Happens");
        assert_eq!(ep("tin_roof_209_some_name.avi"), e("tin roof", Some(2), 9));
        assert_eq!(
            ep("my_tin_roof_114_another_name.mkv"),
            e("my tin roof", Some(1), 14)
        );
        assert_eq!(
            ep("the.tin.roof.2401.hdtv-grp.mkv"),
            e("the tin roof", Some(24), 1)
        );
        // With a capital, or a year, the digits are part of a title.
        assert_eq!(film("Room_237--A_Study.mkv").0, "Room 237");
    }

    #[test]
    fn titles_in_brackets_beside_cjk_text() {
        assert_eq!(
            ep("【4月/某字幕社】[SOME-SUBS][某剧][Tin Roof no Yane!][04][1080p AVC_AAC][简繁]"),
            e("Tin Roof no Yane!", None, 4)
        );
        assert_eq!(
            ep("[GRP-Team][国漫][某剧之篇][The Tin Roof Ⅱ][2019][17][AVC][GB][1080P]").2,
            Some(17)
        );
        assert_eq!(
            ep("【某字幕屋】★01月新番★[Tinroof][01][720p][简体]"),
            e("Tinroof", None, 1)
        );
        assert_eq!(
            ep("【某字幕屋】★01月新番★[某剧/Tin Roof ni wa Te wo Dasu na!][01][1080p][繁體]").0,
            "Tin Roof ni wa Te wo Dasu na!"
        );
        assert_eq!(
            film("[Tin Roof 1998] [BDRemux Sometracker.org].mkv"),
            m("Tin Roof", Some(1998))
        );
        assert_eq!(
            ep("[NC-Raws] 某剧 / TIN×ROOF - 04 (1920x1080 HEVC AAC MKV)").0,
            "TIN×ROOF"
        );
    }

    #[test]
    fn film_names_from_trackers() {
        assert_eq!(
            film("www TinBlasters tel - Tin Roof (2023) [English - 720p HQ HDRip]"),
            m("Tin Roof", Some(2023))
        );
        assert_eq!(
            film("www,1TinMV.phd - Tin Roof 2 (2023) Tamil TRUE WEB-DL - 4K.mkv"),
            m("Tin Roof 2", Some(2023))
        );
        assert_eq!(
            film("ww.Tinblasters.sbs - 8 Bit Roof (2021) HQ HDRip - x264.mkv"),
            m("8 Bit Roof", Some(2021))
        );
        // A group named like a season, after the tags.
        assert_eq!(
            film("Tin Roof 2024 PL 1080p WEB-DL H264 DD5.1-S56"),
            m("Tin Roof", Some(2024))
        );
        assert_eq!(
            film("Tin Roof 13 (1995) [1080p] [WEB-DL] [x264] [E-AC3-S78] [Lektor PL]"),
            m("Tin Roof 13", Some(1995))
        );
        // Audio track counts are not markers.
        assert_eq!(
            film(
                "Tin Roof (2000) (BDRip x265 HEVC TrueHD, FLACx3, AC3 5.1x2+2.0x3)(Triple Audio).mkv"
            ),
            m("Tin Roof", Some(2000))
        );
        assert_eq!(
            film("Tin Roof 3D (2012) [3D.BLU-RAY] [1080p 3D] [HSBS]"),
            m("Tin Roof 3D", Some(2012))
        );
        assert_eq!(
            film("Tin.Roof.3D.2013.COMPLETE.BLURAY-GRP"),
            m("Tin Roof", Some(2013))
        );
        assert_eq!(
            film("Tin Roof (2019) Multi Audio [Hindi + Eng] 720p.mkv"),
            m("Tin Roof", Some(2019))
        );
        assert_eq!(
            film("3 Жестяная крыша 3 2006г. BDRip 1080p.mkv").1,
            Some(2006)
        );
        assert_eq!(
            parse_path("1. Жестяная крыша. 1988. 1080p. HEVC.mkv").kind,
            ReleaseKind::Movie
        );
        assert_eq!(
            film("Жестяная крыша (Of Tin and Roof) 1992 BDRip 1080p.mkv"),
            m("Of Tin and Roof", Some(1992))
        );
        assert_eq!(
            film("(2000) Il tetto di latta - The Tin Roof (DvdRip Ita Eng AC3 5.1).avi"),
            m("Il tetto di latta - The Tin Roof", Some(2000))
        );
        assert_eq!(
            film("Tin Roof 1939-1945 2019 1080p WEB.mkv"),
            m("Tin Roof 1939-1945", Some(2019))
        );
        let heidi = parse_path("Tin Audio Latino DVDRip [cap. 3 Al 18]");
        assert_eq!((heidi.title.as_str(), heidi.episode), ("Tin", Some(3)));
    }

    #[test]
    fn chinese_and_japanese_markers() {
        assert_eq!(ep("某剧 第二季 第3集.mp4").1, Some(2));
        assert_eq!(ep("某剧第十一季 第二十三集.mkv"), e("某剧", Some(11), 23));
        assert_eq!(ep("某剧第2季/01.mp4"), e("某剧", Some(2), 1));
        assert_eq!(ep("アニメ シーズン2 第3話.mkv"), e("アニメ", Some(2), 3));
        assert_eq!(
            ep("某剧.Tin.Roof.S01E01.2160p.WEB-DL.mkv"),
            e("Tin Roof", Some(1), 1)
        );
    }

    #[test]
    fn folders_name_the_show_and_the_season() {
        assert_eq!(
            ep("/mnt/tv/Tin Roof/Season 06/E13 - The Last One.mkv"),
            e("Tin Roof", Some(6), 13)
        );
        assert_eq!(
            ep("series/Tin Roof/Season 1/Episode 4 - A Friend.srt"),
            e("Tin Roof", Some(1), 4)
        );
        assert_eq!(
            ep("/tv/Tin Roof/S02E06 - Title.mp4"),
            e("Tin Roof", Some(2), 6)
        );
        assert_eq!(
            ep("Tin Roof S03/Tin Roof - 07 - Title.mkv"),
            e("Tin Roof", Some(3), 7)
        );
        assert_eq!(
            ep("series/Tin Roof/Season 4/Tin Roof [401] Title.avi"),
            e("Tin Roof", Some(4), 1)
        );
        assert_eq!(
            ep("Series/Tin Roof/2x05 - Tin Roof - Title.avi"),
            e("Tin Roof", Some(2), 5)
        );
        assert_eq!(
            ep("video/tin roof/01 - Some Title.mkv"),
            e("tin roof", None, 1)
        );
        assert_eq!(
            ep("Series/Tin Roof (2005)/Season 06/Tin Roof (2005) - S06E01 - Title (1).avi"),
            e("Tin Roof", Some(6), 1)
        );
    }

    #[test]
    fn release_folder_above_an_obfuscated_file() {
        assert_eq!(
            ep("Tin.Roof.S08E09.1080p.HEVC.x265-GRP/afaae96ae7a140e0981ced2a79221751.mkv"),
            e("Tin Roof", Some(8), 9)
        );
        assert_eq!(
            ep("Tin.Roof.S02E03.720p/sample/Tin.Roof.S01E01.sample.mkv").1,
            Some(2)
        );
        assert_eq!(
            ep("Tin.Roof.S01E01-E10.720p/Tin.Roof.S01E05.mkv"),
            e("Tin Roof", Some(1), 5)
        );
        assert_eq!(
            ep("Tin.Roof.S02E03/Tin.Roof.S01E09.mkv"),
            e("Tin Roof", Some(1), 9)
        );
    }

    #[test]
    fn movie_folder_fills_title_and_year() {
        assert_eq!(
            film("Movies/Tin Roof (1995)/Tin Roof [HDTV 720p English-Spanish].mkv"),
            m("Tin Roof", Some(1995))
        );
        assert_eq!(
            film("movies/Tin.Roof.And.Rain.DVDRip.XviD-GRP/grp-trar.avi"),
            m("Tin Roof And Rain", None)
        );
        assert_eq!(
            film("Movies/Tin.Roof.2012.LiMiTED.720p.BluRay.x264-GRP/grp-tr.720p.mkv"),
            m("Tin Roof", Some(2012))
        );
        assert_eq!(
            film("Movies/Tin Roof/video_ts-tin roof.srt"),
            m("Tin Roof", None)
        );
        // A file with its own year keeps its own title.
        assert_eq!(
            film("movies/A Trilogy (2009) BRrip/(1)Tin Roof (2009) BRrip 720 AAC x264.mkv"),
            m("Tin Roof", Some(2009))
        );
        assert_eq!(film("/Movies/Open Season 2 (2008)/x.mkv").1, Some(2008));
    }

    #[test]
    fn a_season_of_four_digits_is_a_year() {
        assert_eq!(film("Tin.Roof.Season.2025.1080p.WEB-DL.mkv").1, Some(2025));
    }

    #[test]
    fn never_guesses_wildly() {
        assert_eq!(parse_path("").kind, ReleaseKind::Unknown);
        assert_eq!(parse_path("[1080p].mkv").kind, ReleaseKind::Unknown);
        assert_eq!(
            parse_path("c48db7d2aeb040e8a920a9fd6effcbf4.mkv").kind,
            ReleaseKind::Unknown
        );
        assert_eq!(parse_path("05.mkv").kind, ReleaseKind::Unknown);
        assert_eq!(parse_path("IMG_2031.MOV").kind, ReleaseKind::Unknown);
        // A numbered title followed by words is not an episode.
        assert_eq!(film("Agent_117--A_Nest_of_Spies.mkv"), m("Agent 117", None));
        assert_eq!(
            film("12.Angry.Jurors.1957.mkv"),
            m("12 Angry Jurors", Some(1957))
        );
    }

    #[test]
    fn windows_paths_and_brackets_with_slashes() {
        assert_eq!(
            ep(r"D:\TV\Tin Roof\Season 07\Tin Roof - S07E22 - 2000 Light Years.mkv"),
            e("Tin Roof", Some(7), 22)
        );
        assert_eq!(
            ep("[Group] Tin Roof 312v1 [720p/MKV]"),
            e("Tin Roof", None, 312)
        );
    }
}
