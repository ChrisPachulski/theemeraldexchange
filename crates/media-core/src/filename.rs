//! Filename → title/year or show/season/episode parsing. Pure and
//! exhaustively unit-testable.
//!
//! Handles the common real-world shapes: `Movie Title (2021).mkv`,
//! `Movie.Title.2021.1080p.BluRay.x264.mkv`, `Show Name - S02E05 - Title.mkv`,
//! `Show.Name.S02E05.720p.mkv`, `Show 2x05.mkv`. Strips scene/quality/codec
//! noise via `strip_tags`, extracts a movie year as the *last* plausible
//! 1900–2099 token (so a leading-numeric title like `1917` is not eaten),
//! exposes a canonical [`normalize_show_name`] dedup key, and is library-root
//! aware via [`classify`]: a file under a `Shows` root never becomes a movie
//! and a file under a `Movies` root never becomes an episode. Returns
//! `Unknown` rather than guessing wildly.

use std::path::Path;
use std::sync::OnceLock;

use regex::Regex;
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedName {
    Movie {
        title: String,
        year: Option<i64>,
    },
    Episode {
        show: String,
        season: i64,
        episode: i64,
    },
    Unknown,
}

/// The kind of library root a file was found under. The root is authoritative:
/// classification trusts it over a fragile filename regex.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RootKind {
    /// A movies/films root: never yields an episode.
    Movies,
    /// A tv/shows/series root: never yields a movie.
    Shows,
    /// Unknown root: fall back to pure filename heuristics.
    Auto,
}

fn episode_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        // `S02E05` (case-insensitive) or `2x05`.
        Regex::new(r"(?i)s(\d{1,2})e(\d{1,3})|(\d{1,2})x(\d{1,3})").unwrap()
    })
}

/// A season marker that is a year: `(year, episode)` of "MythBusters -
/// S2006E25 - Firearms Folklore", Sonarr's name for a show TVDB numbers by
/// year. The plain marker reads at most two season digits, so such a name
/// numbers nothing on its own; the year names a "Season 2006" folder, not a
/// season of the series.
pub fn year_season_marker(name: &str) -> Option<(i64, i64)> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[^a-z0-9])s((?:19|20)\d\d)e(\d{1,3})(?:[^0-9]|$)").unwrap()
    });
    let caps = re.captures(name)?;
    let year = caps.get(1)?.as_str().parse().ok()?;
    let episode: i64 = caps.get(2)?.as_str().parse().ok()?;
    (episode > 0).then_some((year, episode))
}

/// A season and episode the adjacent `SxxEyy` form misses: "S1 EP10",
/// "S01.EP08", "S01.E08", and "S2 - 01 - Food" (the episode between dashes).
/// A bare "S01.5.1" (season pack, 5.1 audio) is not one.
fn loose_marker_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?:^|[^a-z0-9])s(\d{1,2})(?:[ ._]*ep?[ ._]?(\d{1,3})(?:[^a-z0-9]|$)|\s+-\s+(\d{1,3})\s+-)",
        )
        .unwrap()
    })
}

/// An episode number with no season: "Fullmetal.Alchemist.E02",
/// "Show EP7 Title", "Show - E12v2".
fn episode_only_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[ ._\-\[])ep?(\d{1,3})(?:v\d+)?(?:[ ._\-\])]|$)").unwrap()
    })
}

/// "Episode 01 - Title" at the start of a name. Elsewhere ("LCAW Episode 2 -
/// Animals (Episode 3 and Episode 4)") the word is too loose to number by.
fn leading_episode_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^episode[ ._-]*(\d{1,3})(?:[ ._-]|$)").unwrap())
}

/// An absolute (series-wide) number after a dash, the anime release form:
/// `"One Piece - 517 [1080p]"`, "Dragonball.Z.-.038.-.1080p",
/// `"[Group] My Hero Academia - 01v2 - Title"`.
fn absolute_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?:^|[ ._])-[ ._]*(\d{2,4})(?:v\d+)?(?:[ ._]+-|[ ._]*[\[(]|[ ._]*$)").unwrap()
    })
}

/// A season-pack token in a release folder name ("Doctor.Who.2005.S09.1080p"):
/// an `S` and a season number standing alone, no episode after it.
fn pack_season_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)(?:^|[ ._-])s(\d{1,2})(?:[ ._-]|$)").unwrap())
}

/// Matches a *reversed* `(YYYY)` year group — a close-paren immediately
/// wrapping four digits then an open-paren (`)5991(`) — left behind when a
/// movie basename like `Heat (1995)` is byte/char-reversed upstream to
/// `)5991( taeH`. A forward, healthy name never contains `)DDDD(` (years are
/// written `(YYYY)`), so this catches reversed MOVIE names, which carry no
/// episode marker in either direction and so slip past [`episode_re`].
fn reversed_year_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\)\d{4}\(").unwrap())
}

/// Case-insensitive matcher for the first scene/quality/codec/audio/HDR noise
/// token. Everything from that token to end-of-string is dropped.
fn noise_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?ix)
            (?:^|\s)                     # token boundary
            (?:
              # resolution
              \d{3,4}[pi] | 2160p | 4k | uhd
              # source
              | blu-?ray | brrip | bdrip | web-?rip | web-?dl | webdl | hdtv | dvdrip | remux
              # codec
              | x\.?26[45] | h\.?26[45] | hevc | avc | av1 | xvid | divx | 10bit
              # audio
              | true-?hd | atmos | dts(?:-?hd)? | ddp?5?\.?1 | ac3 | e-?ac3 | aac | flac
              | 7\s?1 | 5\s?1 | 2\s?0
              # HDR
              | dovi | dv | hdr10\+? | hdr | sdr
              # misc release flags
              | proper | repack | internal | extended | uncut | remastered | imax
            )
            (?:\b|$)
            ",
        )
        .unwrap()
    })
}

/// Strip a trailing file extension (e.g. `.mkv`) from a name, if present.
fn strip_extension(name: &str) -> &str {
    match name.rfind('.') {
        // Treat as an extension only when it is short and alphanumeric, so we
        // don't lop off part of a title like "1.5" or a trailing tag.
        Some(idx) if idx > 0 => {
            let ext = &name[idx + 1..];
            if !ext.is_empty() && ext.len() <= 4 && ext.chars().all(|c| c.is_ascii_alphanumeric()) {
                &name[..idx]
            } else {
                name
            }
        }
        _ => name,
    }
}

/// Replace separator punctuation with spaces, collapse whitespace, trim, and
/// drop dangling bracket punctuation left over from year/marker removal.
fn clean(text: &str) -> String {
    let replaced: String = text
        .chars()
        .map(|c| match c {
            '.' | '_' | '-' => ' ',
            other => other,
        })
        .collect();
    let joined = replaced.split_whitespace().collect::<Vec<_>>().join(" ");
    let named = strip_leading_group(&joined);
    let mut out = named
        .trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | '{' | '}'))
        .trim()
        .to_string();
    // Trimming wrapper brackets also cut the closer of a trailing year:
    // "Lost in Space (2018) - S01E01" became the show "Lost in Space (2018",
    // which TMDB's search answers with nothing. Give back the closer an opener
    // inside the name still needs, and the opener a closer does ("[REC] 2").
    for (open, close) in [('(', ')'), ('[', ']'), ('{', '}')] {
        let opens = out.matches(open).count();
        let closes = out.matches(close).count();
        out.extend(std::iter::repeat_n(close, opens.saturating_sub(closes)));
        let front: String = std::iter::repeat_n(open, closes.saturating_sub(opens)).collect();
        out.insert_str(0, &front);
    }
    out
}

/// Drop a leading release-group tag (`"[Sokudo] Land of the Lustrous"` ->
/// "Land of the Lustrous"); trimming only its "[" left "Sokudo] Land of the
/// Lustrous", a name no TMDB search matches. Kept when nothing with a letter
/// would remain (`"[REC] 2"`).
fn strip_leading_group(text: &str) -> &str {
    let Some(rest) = text.strip_prefix('[') else {
        return text;
    };
    let Some(end) = rest.find(']') else {
        return text;
    };
    let after = rest[end + 1..].trim_start();
    if after.chars().any(char::is_alphabetic) {
        after
    } else {
        text
    }
}

/// Drop quality/release/codec noise: everything from the first noise token to
/// the end of the (already separator-cleaned, space-delimited) string. Applied
/// to both movie titles and show names. Operates on a cleaned string so a
/// dotted release name has already become spaces.
fn strip_tags(cleaned: &str) -> String {
    cut_tags(cleaned, false)
}

/// [`strip_tags`] for the title a year follows ("Internal.Affairs.1990"):
/// release flags come after the year, so a flag word before it is part of the
/// title ("A Proper Job 2010"). Resolution, source and codec tokens still cut.
fn strip_title_tags(cleaned: &str) -> String {
    cut_tags(cleaned, true)
}

/// Release flags that are also ordinary title words.
const FLAG_WORDS: &[&str] = &[
    "proper",
    "repack",
    "internal",
    "extended",
    "uncut",
    "remastered",
    "imax",
];

fn cut_tags(cleaned: &str, before_year: bool) -> String {
    let prefixed = format!(" {cleaned}");
    // A match starts at its leading boundary (space or start). One at 0 is the
    // name's first word, never a tag: "Uncut Gems", "Internal Affairs".
    // Before the year a flag word is a tag only when it opens an edition name
    // ("Avatar Extended Collectors Cut 2009").
    let edition = |rest: &str| {
        rest.split_whitespace()
            .any(|w| matches!(w.to_lowercase().as_str(), "cut" | "edition" | "version"))
    };
    let tag = noise_re().find_iter(&prefixed).find(|m| {
        let flag = FLAG_WORDS.contains(&m.as_str().trim().to_lowercase().as_str());
        m.start() > 0 && !(before_year && flag && !edition(&prefixed[m.end()..]))
    });
    match tag {
        Some(m) => prefixed[..m.start()].trim().to_string(),
        None => cleaned.trim().to_string(),
    }
}

/// Strip a single trailing 4-digit 1900–2099 year token from a cleaned string.
fn strip_trailing_year(cleaned: &str) -> String {
    let trimmed = cleaned.trim_end();
    if trimmed.split_whitespace().count() > 1
        && let Some(last) = trimmed.rsplit(' ').next()
        && last.len() == 4
        && last.chars().all(|c| c.is_ascii_digit())
        && let Ok(y) = last.parse::<i64>()
        && (1900..=2099).contains(&y)
    {
        let cut = trimmed.len() - last.len();
        return trimmed[..cut].trim_end().to_string();
    }
    trimmed.to_string()
}

/// Match Swift's join-key folding: case/diacritic insensitive, `&` expanded
/// to `and`, and every non-alphanumeric character treated as a separator.
///
/// Keep this distinct from [`clean`]. `clean` prepares human-readable display
/// titles and release-tag parsing; this function deliberately produces a more
/// lossy cross-client identity key.
pub(crate) fn fold_join_key(text: &str) -> String {
    let folded: String = text
        .to_lowercase()
        .nfd()
        .filter(|c| !is_combining_mark(*c))
        .collect::<String>()
        .replace('&', "and");

    folded
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Canonical dedup key for a show: lowercase, separators→space, strip a single
/// trailing year, strip quality/release tokens, collapse whitespace. Two
/// filename variants of the same series (`Adventure Time` vs
/// `Adventure Time 2008` vs `adventure.time.2008.1080p.bluray.x265`) map to the
/// same key (`adventure time`).
pub fn normalize_show_name(raw: &str) -> String {
    let cleaned = clean(raw).to_lowercase();
    let no_tags = strip_tags(&cleaned);
    let no_year = strip_trailing_year(&no_tags);
    fold_join_key(&no_year)
}

/// Extract `(season, episode)` from a captured episode marker.
fn marker_to_se(caps: &regex::Captures) -> Option<(i64, i64)> {
    if let (Some(s), Some(e)) = (caps.get(1), caps.get(2)) {
        Some((s.as_str().parse().ok()?, e.as_str().parse().ok()?))
    } else {
        let s = caps.get(3)?.as_str().parse().ok()?;
        let e = caps.get(4)?.as_str().parse().ok()?;
        Some((s, e))
    }
}

/// The first `SxxEyy` / `NxNN` marker in `stem`: `(start, season, episode)`.
/// An `NxNN` touching another digit is a resolution, not a marker: the regex
/// alone read "640x480" as season 40, episode 480.
fn find_marker(stem: &str) -> Option<(usize, i64, i64)> {
    let bytes = stem.as_bytes();
    for caps in episode_re().captures_iter(stem) {
        let Some(m) = caps.get(0) else {
            continue;
        };
        if caps.get(3).is_some() {
            let before = m.start().checked_sub(1).map(|i| bytes[i]);
            let after = bytes.get(m.end()).copied();
            if before.is_some_and(|b| b.is_ascii_digit())
                || after.is_some_and(|b| b.is_ascii_digit())
            {
                continue;
            }
        }
        if let Some((season, episode)) = marker_to_se(&caps) {
            return Some((m.start(), season, episode));
        }
    }
    None
}

/// The text after a name's `SxxEyy` / `NxNN` marker, where a release
/// puts the episode's title ("Dora.the.Explorer.S02E01.The.Big.Storm.576p"
/// gives ".The.Big.Storm.576p"); None for a name without a marker. A title
/// matched there cannot be the show's own name before the marker ("The
/// Seven Deadly Sins" is also an episode of The Seven Deadly Sins).
pub fn after_marker(name: &str) -> Option<&str> {
    let bytes = name.as_bytes();
    for caps in episode_re().captures_iter(name) {
        let m = caps.get(0)?;
        if caps.get(3).is_some() {
            let before = m.start().checked_sub(1).map(|i| bytes[i]);
            let after = bytes.get(m.end()).copied();
            if before.is_some_and(|b| b.is_ascii_digit())
                || after.is_some_and(|b| b.is_ascii_digit())
            {
                continue;
            }
        }
        if marker_to_se(&caps).is_some() {
            return Some(&name[m.end()..]);
        }
    }
    None
}

/// Try to parse `stem` as an episode. Returns the show display name (cleaned,
/// tag-stripped) plus season/episode.
fn try_episode(stem: &str) -> Option<(String, i64, i64)> {
    let (start, season, episode) = find_marker(stem)?;
    let show = strip_tags(&clean(&stem[..start]));
    if show.is_empty() {
        return None;
    }
    Some((show, season, episode))
}

/// The numbers a name carries when it is not `Show SxxEyy`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Numbering {
    /// Season and episode both in the name ("S01E02 - Title" with no show
    /// before it, "S1 EP10", "S2 - 01 - Food").
    Full(i64, i64),
    /// An episode of the season its folder names ("Show.E02", "Episode 01").
    InSeason(i64),
    /// A series-wide number ("Show - 517").
    Absolute(i64),
}

/// The [`Numbering`] of a name the plain `Show SxxEyy` parse missed, and the
/// show text before it (possibly empty).
fn other_numbering(stem: &str) -> Option<(Numbering, String)> {
    let prefix = |end: usize| strip_tags(&clean(&stem[..end]));
    if let Some((start, season, episode)) = find_marker(stem) {
        return Some((Numbering::Full(season, episode), prefix(start)));
    }
    if let Some(caps) = loose_marker_re().captures(stem) {
        let season = caps.get(1)?.as_str().parse().ok()?;
        let episode = caps.get(2).or(caps.get(3))?.as_str().parse().ok()?;
        return Some((
            Numbering::Full(season, episode),
            prefix(caps.get(0)?.start()),
        ));
    }
    if let Some(caps) = leading_episode_re().captures(stem) {
        let episode = caps.get(1)?.as_str().parse().ok()?;
        return Some((Numbering::InSeason(episode), String::new()));
    }
    if let Some(caps) = episode_only_re().captures(stem) {
        let episode = caps.get(1)?.as_str().parse().ok()?;
        return Some((Numbering::InSeason(episode), prefix(caps.get(0)?.start())));
    }
    if let Some(caps) = absolute_re().captures(stem) {
        let digits = caps.get(1)?.as_str();
        let number: i64 = digits.parse().ok()?;
        // A four-digit year after a dash is a date, not episode 2019.
        if digits.len() == 4 && (1900..=2099).contains(&number) {
            return None;
        }
        return Some((Numbering::Absolute(number), prefix(caps.get(0)?.start())));
    }
    None
}

/// Lists the season numbers of the "Season N" folders directly inside a show
/// folder (specials excluded); `None` when the folder cannot be read.
pub type SeasonDirs<'a> = &'a dyn Fn(&Path) -> Option<Vec<i64>>;

/// [`SeasonDirs`] over the real filesystem.
fn fs_season_dirs(folder: &Path) -> Option<Vec<i64>> {
    let entries = std::fs::read_dir(folder).ok()?;
    let mut seasons: Vec<i64> = entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| crate::show_match::season_dir_number(e.file_name().to_str()?))
        .filter(|s| *s > 0)
        .collect();
    seasons.sort_unstable();
    seasons.dedup();
    Some(seasons)
}

/// Season and episode for a [`Numbering`] of the file at `path`. An
/// in-season number takes its folder's season ("Season 3/Show.E05" is S03E05;
/// a file loose in a show folder without season folders is season 1). An
/// absolute number equals the episode only when the show has one season, so
/// it is read as S01Enn when the show folder holds just "Season 1" (or no
/// season folder at all); for a long-running show ("One Piece/Season 15/One
/// Piece - 517") it stays unnumbered rather than guessed.
fn resolve_numbering(
    path: &Path,
    numbering: Numbering,
    season_dirs: SeasonDirs,
) -> Option<(i64, i64)> {
    let parent = path.parent();
    let folder_season = parent
        .and_then(|p| p.file_name()?.to_str())
        .and_then(crate::show_match::season_dir_number);
    let show_folder = match folder_season {
        Some(_) => parent.and_then(Path::parent),
        None => parent,
    };
    match numbering {
        Numbering::Full(season, episode) => Some((season, episode)),
        Numbering::InSeason(episode) => match folder_season {
            Some(season) => Some((season, episode)),
            None => season_dirs(show_folder?)?
                .is_empty()
                .then_some((1, episode)),
        },
        Numbering::Absolute(number) => {
            let seasons = season_dirs(show_folder?)?;
            let single = match folder_season {
                Some(1) => seasons == [1],
                Some(_) => false,
                None => seasons.is_empty(),
            };
            single.then_some((1, number))
        }
    }
}

/// Try to parse `stem` as a movie: locate a plausible year and use the cleaned
/// text before it as the title, picking the *last* 1900–2099 token whose
/// preceding title is non-empty (so a leading numeric title like `1917` is not
/// consumed as the year). Falls back to a year-less movie when no qualifying
/// year exists.
fn parse_movie(stem: &str) -> ParsedName {
    // Scan every 4-digit run with non-digit boundaries on both sides. Using
    // byte positions directly (rather than `captures_iter`, which cannot match
    // two space-separated years like "1917 2019" because the first match
    // consumes the shared boundary) lets adjacent year tokens both be seen.
    // All candidate checks happen on raw bytes; `stem` is only sliced once the
    // run is confirmed all-ASCII-digit, which guarantees `i` and `i + 4` are
    // char boundaries — a `&stem[i..i + 4]` probe at an arbitrary byte offset
    // panics on non-ASCII stems like "Amélie (2001)".
    let bytes = stem.as_bytes();
    let mut chosen: Option<(usize, i64)> = None;
    let mut i = 0;
    // A year token must not touch a letter on either side: release-group tags
    // like `-EDGE2020` or version markers like `v2021` embed a year-shaped run
    // that the old digit-only boundary accepted — every `…-edge2020` rip got
    // year 2020 and a title still containing the real year, which then never
    // matched TMDB. Standalone years are always delimited by `. _ - ( )` or
    // whitespace.
    let boundary_ok = |b: u8| !b.is_ascii_digit() && !b.is_ascii_alphabetic();
    while i + 4 <= bytes.len() {
        let before_ok = i == 0 || boundary_ok(bytes[i - 1]);
        let after_ok = i + 4 == bytes.len() || boundary_ok(bytes[i + 4]);
        let run = &bytes[i..i + 4];
        let is_year = before_ok
            && after_ok
            && run.iter().all(u8::is_ascii_digit)
            && (run.starts_with(b"19") || run.starts_with(b"20"));
        if is_year {
            let year: i64 = stem[i..i + 4].parse().unwrap();
            let preceding = strip_title_tags(&clean(&stem[..i]));
            if !preceding.is_empty() {
                chosen = Some((i, year));
            }
            i += 4;
        } else {
            i += 1;
        }
    }

    if let Some((start, year)) = chosen {
        let title = strip_title_tags(&clean(&stem[..start]));
        if !title.is_empty() {
            return ParsedName::Movie {
                title,
                year: Some(year),
            };
        }
    }

    let title = strip_tags(&clean(stem));
    if title.is_empty() {
        ParsedName::Unknown
    } else {
        ParsedName::Movie { title, year: None }
    }
}

/// `true` when the *reversed* stem matches an episode marker but the forward
/// stem does not — i.e. the basename was reversed upstream (the live
/// `010E70S yhcranA fo snoS` corruption). Surfaces the upstream bug instead of
/// silently classifying the garbage as a movie.
fn looks_reversed(stem: &str) -> bool {
    if find_marker(stem).is_some() {
        return false;
    }
    let reversed: String = stem.chars().rev().collect();
    if find_marker(&reversed).is_some() {
        return true;
    }
    // A reversed MOVIE name (`)5991( taeH`) has no episode marker in either
    // direction, so the check above misses it — but its `(YYYY)` year group
    // reversed to `)DDDD(`, a shape a forward/healthy basename never carries.
    // Catch it so a corrupt movie name is refused (and counted) rather than
    // silently indexed as a garbage-titled movie.
    reversed_year_re().is_match(stem)
}

/// `true` when `name` (with or without a file extension) is a byte/char-reversed
/// basename that [`classify`]/[`parse_filename`] deliberately refuse to
/// classify (returning [`ParsedName::Unknown`] under every root). Refusing is
/// safe, but it left the affected files — e.g. Sons of Anarchy's byte-reversed
/// final season — silently and permanently absent from the library, with the
/// only trace a WARN in ephemeral container logs. Exposing the predicate lets
/// the scanner COUNT and SURFACE these files as an actionable library-health
/// item (rename on disk + rescan) instead of losing them to the log.
pub fn is_corrupt_reversed(name: &str) -> bool {
    looks_reversed(strip_extension(name))
}

/// Parse a file name (with or without extension) into a [`ParsedName`] using
/// pure filename heuristics (no library-root authority).
pub fn parse_filename(name: &str) -> ParsedName {
    let stem = strip_extension(name);

    if looks_reversed(stem) {
        tracing::warn!("reversed/corrupt media basename, refusing to classify: {name:?}");
        return ParsedName::Unknown;
    }

    if let Some((show, season, episode)) = try_episode(stem) {
        return ParsedName::Episode {
            show,
            season,
            episode,
        };
    }

    parse_movie(stem)
}

/// Derive a show display name from a file's parent directory, falling back to
/// the grandparent when the immediate parent is a `Season NN` folder. A
/// season-pack release folder ("Doctor.Who.2005.S09.1080p.BluRay") names the
/// show before its season token and the season itself: `("Doctor Who 2005",
/// Some(9))`. Read whole it became a show of its own, "Doctor Who 2005 S09".
fn show_from_parent(path: &Path) -> Option<(String, Option<i64>)> {
    let parent = path.parent()?;
    let name = parent.file_name()?.to_str()?;
    let cleaned = strip_tags(&clean(name));
    let looks_seasonish = {
        let lower = cleaned.to_lowercase();
        lower.starts_with("season") || lower.starts_with("series") || lower.starts_with("specials")
    };
    if cleaned.is_empty() || looks_seasonish {
        let gp = parent.parent()?;
        let gname = gp.file_name()?.to_str()?;
        let g = strip_tags(&clean(gname));
        return if g.is_empty() { None } else { Some((g, None)) };
    }
    if let Some((show, season)) = split_pack_name(&cleaned) {
        return Some((show, Some(season)));
    }
    Some((cleaned, None))
}

/// A cleaned season-pack folder name split into its show and season
/// ("Doctor Who 2005 S09" -> ("Doctor Who 2005", 9)); `None` for any other
/// name, or a pack token with no show before it.
fn split_pack_name(cleaned: &str) -> Option<(String, i64)> {
    let caps = pack_season_re().captures(cleaned)?;
    let start = caps.get(0)?.start();
    let season = caps.get(1)?.as_str().parse().ok()?;
    let show = cleaned[..start].trim();
    (!show.is_empty()).then(|| (show.to_string(), season))
}

/// The series-wide episode number a file is named by ("One Piece - 517
/// `[1080p]`", `"[ZetaRebel] My Hero Academia - 01v2 - Title"`): `Some` only
/// for a name with no season marker that reads as an absolute number.
pub fn absolute_number(name: &str) -> Option<i64> {
    match other_numbering(strip_extension(name))? {
        (Numbering::Absolute(number), _) => Some(number),
        _ => None,
    }
}

/// The numbers standing alone in a name, in order and once each ("A. 1
/// Anthony's Friend": 1; "family.ties.121.dvdrip": 121). A number joined to
/// letters ("1080p", "x264") is not one; a four-digit year is left out.
pub fn bare_numbers(name: &str) -> Vec<i64> {
    let mut numbers = Vec::new();
    for token in strip_extension(name).split(|c: char| !c.is_alphanumeric()) {
        if token.is_empty() || token.len() > 4 || !token.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(number) = token.parse::<i64>() else {
            continue;
        };
        if token.len() == 4 && (1900..=2099).contains(&number) {
            continue;
        }
        if !numbers.contains(&number) {
            numbers.push(number);
        }
    }
    numbers
}

/// The episode a lone three-digit number names in `season` when its first
/// digit is that season, the DVD-rip `NEE` form ("family.ties.121" in
/// "Season 1" is episode 21). `None` for any other `numbers`.
pub fn season_digits_episode(numbers: &[i64], season: i64) -> Option<i64> {
    match numbers {
        [n] if (100..=999).contains(n) && n / 100 == season && n % 100 > 0 => Some(n % 100),
        _ => None,
    }
}

/// `true` when a name carries a `WxH` resolution ("640x480", "1920x1080"),
/// the token the `NxNN` marker used to read as a season and episode.
pub fn has_resolution_token(name: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?:^|[^0-9])\d{3,4}x\d{3,4}(?:[^0-9]|$)").unwrap())
        .is_match(name)
}

/// `true` for a season-pack release folder name
/// ("Brooklyn.Nine-Nine.S06.Bluray.AAC.5.1.1080p.x265-SiQ"): a show's
/// season, unpacked inside the show's own folder.
pub fn is_season_pack_folder(name: &str) -> bool {
    split_pack_name(&strip_tags(&clean(name))).is_some()
}

/// Root-aware classification. The library root is authoritative for kind:
/// - `Shows`: parse `SxxExx`/`NxNN`; on a miss read the other numberings
///   (`other_numbering`: a bare "S01E02 - Title", "S1 EP10", "Show.E02",
///   "Show - 517"), with the show from the folder, and emit an `Episode`
///   (season/episode 0 when no number resolves), or `Unknown` — but NEVER a
///   `Movie`. A name in which none of those reads a number at all is read
///   once more by the path parser (`reparsed_episode`).
/// - `Movies`: emit `Movie{title,year}` and NEVER an `Episode`, even when a
///   spurious `SxxExx` is present in the name.
/// - `Auto`: identical to [`parse_filename`].
///
/// Reads the show folder's season folders for an episode-only or absolute
/// number ([`classify_with`] takes them as an argument).
pub fn classify(kind: RootKind, path: &Path, name: &str) -> ParsedName {
    classify_with(kind, path, name, &fs_season_dirs)
}

/// [`classify`] with the show folder's season folders listed by `season_dirs`.
pub fn classify_with(
    kind: RootKind,
    path: &Path,
    name: &str,
    season_dirs: SeasonDirs,
) -> ParsedName {
    classify_inner(kind, path, name, season_dirs, true)
}

/// [`classify`] without the path parser's second reading
/// (`reparsed_episode`): what a name parsed to before that reading
/// existed. The scanner files a name by it wherever the second reading may
/// not act (a file that already holds a numbered slot, a show an admin
/// bound), and its passes that place unnumbered files through TMDB take
/// their candidates from it.
pub fn classify_without_fallback(kind: RootKind, path: &Path, name: &str) -> ParsedName {
    classify_without_fallback_with(kind, path, name, &fs_season_dirs)
}

/// [`classify_without_fallback`] with the season folders listed by
/// `season_dirs`.
pub fn classify_without_fallback_with(
    kind: RootKind,
    path: &Path,
    name: &str,
    season_dirs: SeasonDirs,
) -> ParsedName {
    classify_inner(kind, path, name, season_dirs, false)
}

/// The episode the path parser ([`crate::release_name::parse_path`]) reads
/// in a file under a Shows root whose name the readings above found no
/// number in ([`other_numbering`] is `None`): `(show, season, episode)`.
/// `folder` is [`show_from_parent`]'s answer for the file. `None` leaves the
/// file unnumbered, as before, for the scanner's placement passes.
///
/// Only ever called for such a name, so a number this module read is never
/// replaced, and a number it read but would not place (an absolute "Show -
/// 517" in a show with several seasons, a "Show.E05" loose beside season
/// folders) stays with the scanner's absolute-number pass. Taken only when
/// the path parser says episode, with an episode number above 0, and:
///
/// - the name is not a year-season one ([`year_season_marker`]): the
///   scanner maps "S2006E25" onto the season its folder's rows have;
/// - a season and episode split out of one number ("show.517": S05E17) are
///   backed by the pack folder's season ("Show.S05.720p/"); alone they are
///   a guess a series-wide 517 would be misfiled by;
/// - in a "Season N" folder (N > 0), where the scanner places unnumbered
///   files by their bare numbers against TMDB's season orders: its season
///   is N, the episode is below 100 (a larger number there is the `NEE`
///   form or a series-wide number, both that pass's to read), and no other
///   number stands alone in the name ([`bare_numbers`]), so that pass could
///   only have picked the same episode;
/// - in a "Specials" or "Season 0" folder: never (no season to take);
/// - anywhere else, the season is the path parser's, else the pack folder's
///   ("Show.S02.1080p/"), else season 1 when the show folder has no season
///   folders (as an episode-only number is read); with season folders, or a
///   folder that cannot be listed, the file stays unnumbered.
///
/// The show is the folder's when there is one, else the path parser's title.
fn reparsed_episode(
    path: &Path,
    name: &str,
    folder: Option<&(String, Option<i64>)>,
    season_dirs: SeasonDirs,
) -> Option<(String, i64, i64)> {
    use crate::release_name::{ReleaseKind, parse_path};
    if year_season_marker(name).is_some() {
        return None;
    }
    let read = parse_path(path.to_str()?);
    if read.kind != ReleaseKind::Episode {
        return None;
    }
    let episode = read.episode.filter(|e| *e > 0)?;
    let pack = folder.and_then(|f| f.1);
    let bare = bare_numbers(name);
    let split = read
        .season
        .is_some_and(|s| bare.iter().any(|n| *n >= 100 && *n == s * 100 + episode));
    if split && read.season != pack {
        return None;
    }
    let parent = path.parent().and_then(|p| p.file_name()?.to_str());
    let season = match parent.and_then(crate::show_match::season_dir_number) {
        Some(season) if season > 0 => {
            let alone = bare.iter().all(|n| *n == episode);
            (read.season == Some(season) && episode < 100 && alone).then_some(season)?
        }
        Some(_) => return None,
        None if parent.is_some_and(|p| p.trim().eq_ignore_ascii_case("specials")) => return None,
        None => match read.season.filter(|s| *s >= 0).or(pack) {
            Some(season) => season,
            None => resolve_numbering(path, Numbering::InSeason(episode), season_dirs)?.0,
        },
    };
    let show = match folder {
        Some((show, _)) => show.clone(),
        None => read.title.trim().to_string(),
    };
    (!show.is_empty()).then_some((show, season, episode))
}

fn classify_inner(
    kind: RootKind,
    path: &Path,
    name: &str,
    season_dirs: SeasonDirs,
    fallback: bool,
) -> ParsedName {
    let stem = strip_extension(name);

    match kind {
        RootKind::Auto => parse_filename(name),
        RootKind::Movies => {
            if looks_reversed(stem) {
                tracing::warn!("reversed/corrupt movie basename: {name:?}");
                return ParsedName::Unknown;
            }
            parse_movie(stem)
        }
        RootKind::Shows => {
            if looks_reversed(stem) {
                tracing::warn!("reversed/corrupt show basename: {name:?}");
                return ParsedName::Unknown;
            }
            if let Some((show, season, episode)) = try_episode(stem) {
                return ParsedName::Episode {
                    show,
                    season,
                    episode,
                };
            }
            // Regex miss under a Shows root: trust the root. The folder names
            // the show (a hand-named "S01E02 - Title", "Show.E02" or "Group
            // Show - 01" file is the folder's; the text before the number is
            // not a better name), and a number the folder cannot place leaves
            // an Episode with unknown season/episode rather than ever
            // producing a movies row.
            let read = other_numbering(stem);
            let unread = read.is_none();
            let numbered = read
                .and_then(|(n, prefix)| Some((resolve_numbering(path, n, season_dirs)?, prefix)));
            let folder = show_from_parent(path);
            match (numbered, folder) {
                (Some(((season, episode), _)), Some((show, _))) => ParsedName::Episode {
                    show,
                    season,
                    episode,
                },
                (Some(((season, episode), show)), None) if !show.is_empty() => {
                    ParsedName::Episode {
                        show,
                        season,
                        episode,
                    }
                }
                (_, folder) => {
                    // No number was read in the name at all: the path
                    // parser's reading, where it may act.
                    if fallback
                        && unread
                        && let Some((show, season, episode)) =
                            reparsed_episode(path, name, folder.as_ref(), season_dirs)
                    {
                        return ParsedName::Episode {
                            show,
                            season,
                            episode,
                        };
                    }
                    match folder {
                        Some((show, pack)) => ParsedName::Episode {
                            show,
                            season: pack.unwrap_or(0),
                            episode: 0,
                        },
                        None => ParsedName::Unknown,
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    // "Lost in Space (2018) - S01E01" parsed as "Lost in Space (2018" (the
    // wrapper trim took the closer) and "[Sokudo] Land of the Lustrous" as
    // "Sokudo] Land of the Lustrous"; TMDB's search finds neither, so both
    // stayed unmatched rows beside the matched ones.
    #[test]
    fn show_names_keep_a_year_paren_and_drop_a_leading_group() {
        for (name, show) in [
            (
                "Lost in Space (2018) - S01E01 - Impact WEBRip-2160p.mkv",
                "Lost in Space (2018)",
            ),
            (
                "Archer (2009) S01E01 Mole Hunt (1080p BluRay x265).mkv",
                "Archer (2009)",
            ),
            (
                "[Sokudo] Land of the Lustrous - S01E01 [1080p].mkv",
                "Land of the Lustrous",
            ),
            (
                "Lost.In.Space.S03E01.Three.Little.Birds.1080p.mkv",
                "Lost In Space",
            ),
        ] {
            match parse_filename(name) {
                ParsedName::Episode { show: got, .. } => assert_eq!(got, show, "{name}"),
                other => panic!("{name}: {other:?}"),
            }
        }
        // The dedup key is unchanged by the closer: parens are separators.
        assert_eq!(
            normalize_show_name("Lost in Space (2018)"),
            normalize_show_name("Lost in Space (2018")
        );
        // A bracketed title with nothing after it keeps its brackets' text.
        assert_eq!(clean("[REC] 2"), "[REC] 2");
    }

    #[test]
    fn table_driven_cases() {
        let cases: &[(&str, ParsedName)] = &[
            (
                "Movie Title (2021).mkv",
                ParsedName::Movie {
                    title: "Movie Title".to_string(),
                    year: Some(2021),
                },
            ),
            (
                "Movie.Title.2021.1080p.BluRay.x264.mkv",
                ParsedName::Movie {
                    title: "Movie Title".to_string(),
                    year: Some(2021),
                },
            ),
            (
                "Show Name - S02E05 - Ep Title.mkv",
                ParsedName::Episode {
                    show: "Show Name".to_string(),
                    season: 2,
                    episode: 5,
                },
            ),
            (
                "Show.Name.S02E05.720p.mkv",
                ParsedName::Episode {
                    show: "Show Name".to_string(),
                    season: 2,
                    episode: 5,
                },
            ),
            (
                "Show 2x05.mkv",
                ParsedName::Episode {
                    show: "Show".to_string(),
                    season: 2,
                    episode: 5,
                },
            ),
            (
                "Plain Title.mp4",
                ParsedName::Movie {
                    title: "Plain Title".to_string(),
                    year: None,
                },
            ),
            ("", ParsedName::Unknown),
            ("   ", ParsedName::Unknown),
            ("...___---", ParsedName::Unknown),
        ];

        for (input, expected) in cases {
            assert_eq!(parse_filename(input), *expected, "input: {input:?}");
        }
    }

    #[test]
    fn lowercase_episode_marker() {
        assert_eq!(
            parse_filename("the.expanse.s01e03.mkv"),
            ParsedName::Episode {
                show: "the expanse".to_string(),
                season: 1,
                episode: 3,
            }
        );
    }

    #[test]
    fn episode_takes_priority_over_year() {
        // A year-like token should not derail TV detection, and the normalized
        // dedup key must be identical with or without the embedded year.
        let with_year = parse_filename("Show.Name.2024.S01E01.mkv");
        let without_year = parse_filename("Show.Name.S01E01.mkv");
        match (&with_year, &without_year) {
            (ParsedName::Episode { show: a, .. }, ParsedName::Episode { show: b, .. }) => {
                assert_eq!(normalize_show_name(a), normalize_show_name(b));
                assert_eq!(normalize_show_name(a), "show name");
            }
            other => panic!("expected two episodes, got {other:?}"),
        }
        assert!(matches!(
            with_year,
            ParsedName::Episode {
                season: 1,
                episode: 1,
                ..
            }
        ));
    }

    #[test]
    fn movie_without_extension() {
        assert_eq!(
            parse_filename("Some Movie (1999)"),
            ParsedName::Movie {
                title: "Some Movie".to_string(),
                year: Some(1999),
            }
        );
    }

    #[test]
    fn year_out_of_range_treated_as_plain_title() {
        // 1850 is outside 1900–2099, so no year is extracted.
        assert_eq!(
            parse_filename("Year 1850 Drama.mkv"),
            ParsedName::Movie {
                title: "Year 1850 Drama".to_string(),
                year: None,
            }
        );
    }

    // ── New invariants ────────────────────────────────────────────────────

    #[test]
    fn parse_never_returns_the_reversed_input() {
        // Property: the cleaned reversal of the input must never appear as the
        // emitted title/show. Locks the invariant the stale binary violated.
        let inputs = [
            "Sons of Anarchy S07E010.mkv",
            "Movie.Title.2021.1080p.BluRay.x264.mkv",
            "The Wire - S02E05.mkv",
            "Adventure Time 2008 S01E01.mkv",
        ];
        for input in inputs {
            let stem = strip_extension(input);
            let reversed: String = clean(stem).chars().rev().collect();
            let parsed = parse_filename(input);
            let emitted = match &parsed {
                ParsedName::Movie { title, .. } => title.clone(),
                ParsedName::Episode { show, .. } => show.clone(),
                ParsedName::Unknown => String::new(),
            };
            assert_ne!(emitted, reversed, "input: {input:?}");
        }
    }

    #[test]
    fn three_digit_episode_is_episode_not_movie() {
        assert_eq!(
            parse_filename("Sons.of.Anarchy.S07E010.mkv"),
            ParsedName::Episode {
                show: "Sons of Anarchy".to_string(),
                season: 7,
                episode: 10,
            }
        );
    }

    #[test]
    fn leading_numeric_title_keeps_its_name_and_year() {
        // The '1917' title token must NOT be eaten as the year; '2019' wins,
        // and all the quality/audio/HDR/codec/release tokens are stripped.
        assert_eq!(
            parse_filename("1917 2019 UHD BluRay 2160p TrueHD 7 1 Atmos DV HDR10 AV1 RandH.mkv"),
            ParsedName::Movie {
                title: "1917".to_string(),
                year: Some(2019),
            }
        );
    }

    #[test]
    fn non_ascii_titles_parse_without_panicking() {
        // Regression: the year scan advanced a raw byte index and sliced
        // `&stem[i..i + 4]`, panicking on any non-char-boundary offset — one
        // accented/CJK/emoji filename killed the whole scan task.
        assert_eq!(
            parse_filename("Amélie (2001).mkv"),
            ParsedName::Movie {
                title: "Amélie".to_string(),
                year: Some(2001),
            }
        );
        assert_eq!(
            parse_filename("Léon The Professional 1994.mkv"),
            ParsedName::Movie {
                title: "Léon The Professional".to_string(),
                year: Some(1994),
            }
        );
        assert_eq!(
            parse_filename("千と千尋の神隠し (2001).mkv"),
            ParsedName::Movie {
                title: "千と千尋の神隠し".to_string(),
                year: Some(2001),
            }
        );
        assert_eq!(
            parse_filename("🎬 Movie Night 2020.mkv"),
            ParsedName::Movie {
                title: "🎬 Movie Night".to_string(),
                year: Some(2020),
            }
        );
        // Year-less non-ASCII drives the scan loop across every (multi-byte)
        // char position to end-of-string.
        assert_eq!(
            parse_filename("こんにちは.mkv"),
            ParsedName::Movie {
                title: "こんにちは".to_string(),
                year: None,
            }
        );
    }

    #[test]
    fn classify_handles_non_ascii_under_both_roots() {
        let movie_path = PathBuf::from("/media/Movies/Amélie (2001).mkv");
        assert_eq!(
            classify(RootKind::Movies, &movie_path, "Amélie (2001).mkv"),
            ParsedName::Movie {
                title: "Amélie".to_string(),
                year: Some(2001),
            }
        );
        let show_path = PathBuf::from("/media/tv_shows/Élite/Élite S01E01.mkv");
        assert_eq!(
            classify(RootKind::Shows, &show_path, "Élite S01E01.mkv"),
            ParsedName::Episode {
                show: "Élite".to_string(),
                season: 1,
                episode: 1,
            }
        );
    }

    #[test]
    fn release_group_year_tag_is_not_the_year() {
        // The live `-EDGE2020` failure class: a year-shaped run embedded in a
        // release-group tag must not win over the real standalone year. The
        // old parse yielded title "WarGames 1983" + year 2020 → no TMDB match
        // → no playback button for every rip from this group.
        assert_eq!(
            parse_filename("WarGames.1983.1080p.BluRay.DDP.5.1.x265-edge2020.mkv"),
            ParsedName::Movie {
                title: "WarGames".to_string(),
                year: Some(1983),
            }
        );
        assert_eq!(
            parse_filename("Tag.2018.1080p.BluRay.DDP.5.1.x265-edge2020.mkv"),
            ParsedName::Movie {
                title: "Tag".to_string(),
                year: Some(2018),
            }
        );
        // Version markers (`v2021`) are equally not years.
        assert_eq!(
            parse_filename("Pokemon - Mewtwo Returns 2000 [WEB-DL.1080p.v2021.09].mkv"),
            ParsedName::Movie {
                title: "Pokemon Mewtwo Returns".to_string(),
                year: Some(2000),
            }
        );
    }

    #[test]
    fn quality_tokens_are_stripped_from_movie_titles() {
        assert_eq!(
            parse_filename("Heat.1995.1080p.BluRay.x265.HEVC.DTS.mkv"),
            ParsedName::Movie {
                title: "Heat".to_string(),
                year: Some(1995),
            }
        );
    }

    #[test]
    fn normalize_collapses_year_and_quality_variants() {
        assert_eq!(normalize_show_name("Adventure Time"), "adventure time");
        assert_eq!(normalize_show_name("Adventure Time 2008"), "adventure time");
        assert_eq!(
            normalize_show_name("adventure.time.2008.1080p.bluray.x265"),
            "adventure time"
        );
        assert_eq!(normalize_show_name("Altered Carbon"), "altered carbon");
        assert_eq!(normalize_show_name("Altered Carbon 2018"), "altered carbon");
    }

    #[test]
    fn normalize_preserves_interior_year() {
        // Only a TRAILING year is stripped; an interior one stays.
        assert_eq!(
            normalize_show_name("2001 A Space Odyssey"),
            "2001 a space odyssey"
        );
    }

    #[test]
    fn is_corrupt_reversed_flags_reversed_basenames_only() {
        // S0 item 5: the predicate the scanner uses to SURFACE reversed/corrupt
        // files as a library-health item. The live Sons of Anarchy corruption:
        // stem byte-reversed, extension intact.
        assert!(is_corrupt_reversed("010E70S yhcranA fo snoS.mkv"));
        // ...and without an extension too (predicate strips it first).
        assert!(is_corrupt_reversed("010E70S yhcranA fo snoS"));
        // Healthy forward names (episode or movie) are never flagged.
        assert!(!is_corrupt_reversed("Sons of Anarchy S07E010.mkv"));
        assert!(!is_corrupt_reversed("The Wire - S02E05.mkv"));
        assert!(!is_corrupt_reversed("Blade Runner (1982).mkv"));
        // No episode marker in either direction: not "reversed", just unparsed.
        assert!(!is_corrupt_reversed("random clip.mkv"));
    }

    #[test]
    fn is_corrupt_reversed_flags_reversed_movie_names() {
        // A reversed MOVIE basename carries no S/E marker in either direction —
        // the episode-only predicate missed it and it was silently indexed as a
        // gibberish-titled movie while files_refused_corrupt stayed 0. Its
        // reversed `(YYYY)` group (`)5991(` from `Heat (1995)`) is the tell.
        assert!(is_corrupt_reversed(")5991( taeH.mkv"));
        assert!(is_corrupt_reversed(")5991( taeH"));
        assert!(is_corrupt_reversed(")9102( recalP eht"));
        // Under a Movies root the corrupt name is refused, never a Movie row.
        let path = PathBuf::from("/media/Movies/)5991( taeH.mkv");
        let parsed = classify(RootKind::Movies, &path, ")5991( taeH.mkv");
        assert_eq!(parsed, ParsedName::Unknown);
        assert!(!matches!(parsed, ParsedName::Movie { .. }));
        // Healthy forward movie names (year in `(YYYY)` form or bare) stay clean.
        assert!(!is_corrupt_reversed("Blade Runner (1982).mkv"));
        assert!(!is_corrupt_reversed("Heat (1995).mkv"));
        assert!(!is_corrupt_reversed("1917.mkv"));
        assert!(!is_corrupt_reversed("2001 A Space Odyssey (1968).mkv"));
    }

    #[test]
    fn classify_shows_root_reversed_is_unknown_never_movie() {
        let path = PathBuf::from("/media/tv_shows/Sons of Anarchy/010E70S yhcranA fo snoS.mkv");
        let parsed = classify(RootKind::Shows, &path, "010E70S yhcranA fo snoS.mkv");
        assert_eq!(parsed, ParsedName::Unknown);
        assert!(!matches!(parsed, ParsedName::Movie { .. }));
    }

    #[test]
    fn classify_shows_root_derives_show_from_folder_on_miss() {
        let path = PathBuf::from("/media/tv_shows/Adventure Time/random clip.mkv");
        let parsed = classify(RootKind::Shows, &path, "random clip.mkv");
        match parsed {
            ParsedName::Episode { show, .. } => {
                assert_eq!(normalize_show_name(&show), "adventure time");
            }
            other => panic!("expected Episode from Shows root, got {other:?}"),
        }
    }

    #[test]
    fn classify_shows_root_never_returns_movie() {
        let path = PathBuf::from("/media/tv_shows/Foo/Foo S01E02.mkv");
        let parsed = classify(RootKind::Shows, &path, "Foo S01E02.mkv");
        assert!(matches!(parsed, ParsedName::Episode { .. }));
    }

    #[test]
    fn classify_movies_root_never_returns_episode() {
        // Even with a spurious SxxExx, a Movies root yields a Movie.
        let path = PathBuf::from("/media/Movies/Weird S01E01 2019.mkv");
        let parsed = classify(RootKind::Movies, &path, "Weird S01E01 2019.mkv");
        assert!(matches!(parsed, ParsedName::Movie { .. }), "got {parsed:?}");
    }

    /// `classify_with` under a Shows root with the show folder holding the
    /// given season folders: `(show, season, episode)`.
    fn shows_slot(path: &str, seasons: &[i64]) -> (String, i64, i64) {
        let path = PathBuf::from(path);
        let name = path.file_name().unwrap().to_str().unwrap().to_string();
        let seasons = seasons.to_vec();
        let list = move |_: &Path| Some(seasons.clone());
        match classify_with(RootKind::Shows, &path, &name, &list) {
            ParsedName::Episode {
                show,
                season,
                episode,
            } => (show, season, episode),
            other => panic!("{name}: {other:?}"),
        }
    }

    // The household library's unattached files (2026-11-28). Each of these
    // names parsed as S0E0, so one file per show took that slot and the rest
    // of its folder stayed unbound (Steins;Gate 23, Fullmetal Alchemist 49).
    #[test]
    fn names_without_a_show_marker_take_their_folders_numbering() {
        let wiggles = [1, 2, 3, 6];
        for (path, seasons, want) in [
            (
                "/tv/Yellowstone (2018)/Season 2/s02e03.mkv",
                &[1, 2][..],
                ("Yellowstone (2018)", 2, 3),
            ),
            (
                "/tv/The Mandalorian/Season 03/S03E01.mkv",
                &[1, 2, 3],
                ("The Mandalorian", 3, 1),
            ),
            (
                "/tv/Steins;Gate/Season 1/S01E02 - Time Travel Paranoia.mkv",
                &[1],
                ("Steins;Gate", 1, 2),
            ),
            (
                "/tv/It's Always Sunny in Philadelphia/Season 3/S03E11 - DVDRip XviD-ORPHEUS.avi",
                &[1, 2, 3],
                ("It's Always Sunny in Philadelphia", 3, 11),
            ),
            (
                "/tv/Dexter's Laboratory/Season 1/Dexters Laboratory (1996) - S1 EP10 - 480p - [TamilRockers.ws].mkv",
                &[1],
                ("Dexter's Laboratory", 1, 10),
            ),
            (
                "/tv/Yellowstone (2018)/Season 1/Yellowstone.S01.EP08.2018.1080p.BluRay.DD5.1.x264-HDS.mkv",
                &[1, 2],
                ("Yellowstone (2018)", 1, 8),
            ),
            (
                "/tv/The Wiggles/Season 2/WIGGLES TV - S2 - 01 - FOOD.mp4",
                &wiggles,
                ("The Wiggles", 2, 1),
            ),
            (
                "/tv/The Wiggles/Season 6/Episode 01 - Move And Groove.mp4",
                &wiggles,
                ("The Wiggles", 6, 1),
            ),
            (
                "/tv/Fullmetal Alchemist/Season 1/Fullmetal.Alchemist.E02.1080p.BluRay.x264-ANiHLS-Obfuscated.mkv",
                &[1],
                ("Fullmetal Alchemist", 1, 2),
            ),
            (
                "/tv/Fullmetal Alchemist/Season 1/Fullmetal.Alchemist.E06.RERiP.1080p.BluRay.x264-ANiHLS-Obfuscated.mkv",
                &[1],
                ("Fullmetal Alchemist", 1, 6),
            ),
            // An absolute number in a show of one season is its episode.
            (
                "/tv/Land of the Lustrous/Season 1/[Group] Land of the Lustrous - 05v2 - Antarcticite (BD 1080p).mkv",
                &[1],
                ("Land of the Lustrous", 1, 5),
            ),
            (
                "/tv/Some Anime/Some Anime - 12 [1080p].mkv",
                &[],
                ("Some Anime", 1, 12),
            ),
        ] {
            let (show, season, episode) = shows_slot(path, seasons);
            assert_eq!((show.as_str(), season, episode), want, "{path}");
        }
    }

    // An absolute number in a show with several season folders could be any
    // season's: "One Piece/Season 15/One Piece - 517" is S15E01 or so on
    // TVDB, and media-core has no absolute-to-season map. Left unnumbered
    // rather than filed as S15E517 or S01E517.
    #[test]
    fn an_absolute_number_is_read_only_from_a_name_without_a_season_marker() {
        for (name, want) in [
            ("One Piece - 517 [1080p] [x265] [pseudo].mkv", Some(517)),
            (
                "[ZetaRebel] My Hero Academia - 01v2 - Origin (BD x264 1080p TrueHD).mkv",
                Some(1),
            ),
            ("Dragonball.Z.-.038.-.1080p.BluRay.x264.DHD.mkv", Some(38)),
            ("One Piece - S14E01 - The Power that Burns Fire.mkv", None),
            ("Fullmetal.Alchemist.E02.1080p.BluRay.x264.mkv", None),
            ("Show - 2019 - Special.mkv", None),
        ] {
            assert_eq!(absolute_number(name), want, "{name}");
        }
    }

    #[test]
    fn absolute_numbers_in_long_running_shows_stay_unnumbered() {
        let one_piece: Vec<i64> = (1..=23).collect();
        let dbz: Vec<i64> = (1..=9).collect();
        let mha: Vec<i64> = (1..=8).collect();
        for (path, seasons) in [
            (
                "/tv/One Piece/Season 15/One Piece - 517 [1080p] [x265] [pseudo].mkv",
                one_piece.as_slice(),
            ),
            (
                "/tv/Dragon Ball Z/Season 1/Dragonball.Z.-.038.-.1080p.BluRay.x264.DHD.mkv",
                &dbz,
            ),
            (
                "/tv/My Hero Academia/Season 1/[ZetaRebel] My Hero Academia - 01v2 - Izuku Midoriya; Origin (BD x264 1080p TrueHD).mkv",
                &mha,
            ),
            // An episode-only number loose in a show folder that has seasons.
            (
                "/tv/Fullmetal Alchemist/Fullmetal.Alchemist.E02.mkv",
                &[1, 2],
            ),
            // A year after a dash is a date.
            ("/tv/Show/Season 1/Show - 2019 - Retrospective.mkv", &[1]),
            // A season-pack name with 5.1 audio is not S01E05.
            ("/tv/Show/Season 1/Show.S01.DD.5.1.mkv", &[1]),
        ] {
            let (_, season, episode) = shows_slot(path, seasons);
            assert_eq!((season, episode), (0, 0), "{path}");
        }
    }

    // "Dora.13.Surprise.TVRip.640x480" became the show "Dora 13 Surprise
    // TVRip 6", season 40, episode 480: the NxNN marker found "40x480" in
    // the resolution.
    #[test]
    fn a_resolution_is_never_an_episode_marker() {
        for name in [
            "Dora.13.Surprise.TVRip.640x480.HebDub-Hebits.avi",
            "Some Show 1280x720 Special.mkv",
            "Show.Name.1920x1080.mkv",
        ] {
            assert!(
                !matches!(parse_filename(name), ParsedName::Episode { .. }),
                "{name}"
            );
            assert!(!is_corrupt_reversed(name), "{name}");
        }
        assert_eq!(
            shows_slot(
                "/tv/Dora the Explorer/Season 1/Dora.13.Surprise.TVRip.640x480.HebDub-Hebits.avi",
                &[1]
            ),
            ("Dora the Explorer".to_string(), 0, 0)
        );
        // A real NxNN marker still parses.
        assert_eq!(
            parse_filename("Los Simpson 33x05 En el clavo de Lisa [WEB-DL DSNP 1080p].mkv"),
            ParsedName::Episode {
                show: "Los Simpson".to_string(),
                season: 33,
                episode: 5,
            }
        );
    }

    #[test]
    fn after_marker_is_the_name_past_the_season_marker() {
        for (name, want) in [
            (
                "Dora.the.Explorer.S02E01.The.Big.Storm.576p.mkv",
                Some(".The.Big.Storm.576p.mkv"),
            ),
            ("The Seven Deadly Sins S01E09 1080p.mkv", Some(" 1080p.mkv")),
            (
                "Los Simpson 33x05 En el clavo.mkv",
                Some(" En el clavo.mkv"),
            ),
            ("Dora.13.Surprise.TVRip.640x480.avi", None),
            ("Some Show - 517.mkv", None),
        ] {
            assert_eq!(after_marker(name), want, "{name}");
        }
    }

    // "Season 2006/MythBusters - S2006E25 - Firearms Folklore" (live
    // 2026-11-29) parsed to S0E0: the marker reads two season digits.
    #[test]
    fn a_year_season_marker_reads_as_year_and_episode() {
        for (name, want) in [
            (
                "MythBusters - S2006E25 - Firearms Folklore WEBDL-720p.mkv",
                Some((2006, 25)),
            ),
            ("Show.s1999e3.mkv", Some((1999, 3))),
            ("Mythbusters.S04E25.Firearms.Folklore.mkv", None),
            ("Show.S2006.1080p.mkv", None),
            ("Show.S2006E00.mkv", None),
            ("Show.S2006E251080p.mkv", None),
            ("ShowS2006E25.mkv", None),
        ] {
            assert_eq!(year_season_marker(name), want, "{name}");
        }
        assert_eq!(
            shows_slot(
                "/tv/MythBusters/Season 2006/MythBusters - S2006E25 - Firearms Folklore WEBDL-720p.mkv",
                &[2006]
            ),
            ("MythBusters".to_string(), 0, 0),
            "the parser alone still leaves it unnumbered"
        );
    }

    // "Doctor.Who.2005.S09.1080p.BluRay.x264-OFT/Doctor.Who.2005.S09...mkv"
    // has no episode, and its show came from the release folder whole:
    // "Doctor Who 2005 S09", a show no search finds.
    #[test]
    fn a_season_pack_folder_names_the_show_and_season() {
        let (show, season, episode) = shows_slot(
            "/tv/Doctor Who (2005)/Doctor.Who.2005.S09.1080p.BluRay.x264-OFT/Doctor.Who.2005.S09.1080p.BluRay.x264-OFT.mkv",
            &[],
        );
        assert_eq!((show.as_str(), season, episode), ("Doctor Who 2005", 9, 0));
        assert_eq!(normalize_show_name(&show), "doctor who");
        assert!(is_season_pack_folder(
            "Brooklyn.Nine-Nine.S06.Bluray.AAC.5.1.1080p.x265-SiQ"
        ));
        assert!(is_season_pack_folder(
            "Curious.George.S04.WEBRip.1080p.x264-PoF.1"
        ));
        for name in ["ONE PIECE (2023)", "Season 6", "Brooklyn Nine-Nine", "S06"] {
            assert!(!is_season_pack_folder(name), "{name}");
        }
        // A numbered file inside a pack keeps its own marker.
        assert_eq!(
            shows_slot(
                "/tv/Brooklyn Nine-Nine/Brooklyn.Nine-Nine.S06.Bluray.AAC.5.1.1080p.x265-SiQ/Brooklyn.Nine-Nine.S06E01.Honeymoon.AAC.5.1.1080p.Bluray.x265-SiQ.mkv",
                &[]
            ),
            ("Brooklyn Nine Nine".to_string(), 6, 1)
        );
    }

    #[test]
    fn classify_movies_root_extracts_year() {
        let path = PathBuf::from("/media/Movies/Heat 1995.mkv");
        assert_eq!(
            classify(RootKind::Movies, &path, "Heat 1995.mkv"),
            ParsedName::Movie {
                title: "Heat".to_string(),
                year: Some(1995),
            }
        );
    }

    fn movie(name: &str) -> ParsedName {
        let path = Path::new("/media/Movies/Folder").join(name);
        classify(RootKind::Movies, &path, name)
    }

    fn titled(title: &str, year: Option<i64>) -> ParsedName {
        ParsedName::Movie {
            title: title.into(),
            year,
        }
    }

    #[test]
    fn a_title_opening_with_a_flag_word_keeps_it() {
        assert_eq!(
            movie("Uncut.Gems.2019.BluRay.1080p.DTS-HD.MA.5.1.x264-HDH.mkv"),
            titled("Uncut Gems", Some(2019))
        );
        assert_eq!(
            movie("Internal.Affairs.1990.1080p.BluRay.x264.mkv"),
            titled("Internal Affairs", Some(1990))
        );
        assert_eq!(
            movie("Extended.Stay.2023.WEB-DL.1080p.mkv"),
            titled("Extended Stay", Some(2023))
        );
        assert_eq!(
            movie("ReMastered.Devil.at.the.Crossroads.2019.1080p.NF.WEB-DL.mkv"),
            titled("ReMastered Devil at the Crossroads", Some(2019))
        );
        assert_eq!(movie("Uncut Gems.mkv"), titled("Uncut Gems", None));
    }

    #[test]
    fn a_flag_word_inside_a_title_before_its_year_stays() {
        assert_eq!(
            movie("A.Proper.Job.2010.720p.mkv"),
            titled("A Proper Job", Some(2010))
        );
        assert_eq!(
            movie("The Imax Experience (2004).mkv"),
            titled("The Imax Experience", Some(2004))
        );
    }

    #[test]
    fn tags_after_the_year_are_still_stripped() {
        assert_eq!(
            movie("Avatar.2009.EXTENDED.1080p.BluRay.x264.mkv"),
            titled("Avatar", Some(2009))
        );
        assert_eq!(
            movie("Heat.1995.REMASTERED.PROPER.2160p.UHD.mkv"),
            titled("Heat", Some(1995))
        );
        assert_eq!(
            movie("Uncut.Gems.2019.UNCUT.1080p.mkv"),
            titled("Uncut Gems", Some(2019))
        );
        assert_eq!(
            movie("Movie.1080p.BluRay.2019.mkv"),
            titled("Movie", Some(2019))
        );
        assert_eq!(movie("Avatar.EXTENDED.1080p.mkv"), titled("Avatar", None));
        // Live library name: an edition before the year is still a tag.
        assert_eq!(
            movie(
                "Avatar-Extended.Collectors.Cut.2009.2160p.H265.10.bit.DV.HDR10ita.eng.AC3.5.1.sub.ita.eng.Licdom.mkv"
            ),
            titled("Avatar", Some(2009))
        );
    }

    #[test]
    fn bare_numbers_are_the_numbers_standing_alone() {
        assert_eq!(bare_numbers("A. 1 Anthony's Friend.mp4"), vec![1]);
        assert_eq!(
            bare_numbers("family.ties.121.dvdrip-dimension.avi"),
            vec![121]
        );
        assert_eq!(
            bare_numbers("Dragonball.Z.-.104.-.1080p.BluRay.x264.DHD.mkv"),
            vec![104]
        );
        assert_eq!(
            bare_numbers("Show Season 7 - Recording 2025-11-01 15-04-51.mp4"),
            vec![7, 11, 1, 15, 4, 51]
        );
        assert_eq!(season_digits_episode(&[121], 1), Some(21));
        assert_eq!(season_digits_episode(&[121], 2), None);
        assert_eq!(season_digits_episode(&[100], 1), None);
        assert_eq!(season_digits_episode(&[38], 0), None);
        assert_eq!(season_digits_episode(&[121, 122], 1), None);
    }
}

#[cfg(test)]
mod second_reading {
    use super::*;

    fn dirs(seasons: &'static [i64]) -> impl Fn(&Path) -> Option<Vec<i64>> {
        move |_| Some(seasons.to_vec())
    }

    fn both(path: &str, seasons: &'static [i64]) -> (ParsedName, ParsedName) {
        let path = Path::new(path);
        let name = path.file_name().unwrap().to_str().unwrap();
        let list = dirs(seasons);
        (
            classify_without_fallback_with(RootKind::Shows, path, name, &list),
            classify_with(RootKind::Shows, path, name, &list),
        )
    }

    fn episode(show: &str, season: i64, episode: i64) -> ParsedName {
        ParsedName::Episode {
            show: show.into(),
            season,
            episode,
        }
    }

    #[test]
    fn a_name_no_reading_numbered_takes_the_path_parsers_episode() {
        // Loose in a show folder with no season folders: season 1, as an
        // episode-only number is read.
        let (old, new) = both("/tv/Glass Harbor/Glass Harbor 07 [720p].mkv", &[]);
        assert_eq!(old, episode("Glass Harbor", 0, 0));
        assert_eq!(new, episode("Glass Harbor", 1, 7));
        // Its own season in the name.
        let (old, new) = both(
            "/tv/Glass Harbor/Glass Harbor Season 2 Episode 7.mkv",
            &[1, 2],
        );
        assert_eq!(old, episode("Glass Harbor", 0, 0));
        assert_eq!(new, episode("Glass Harbor", 2, 7));
        // The folder's season, when the path parser read the same one.
        let (old, new) = both("/tv/Glass Harbor/Season 2/Glass Harbor 07.mkv", &[1, 2]);
        assert_eq!(old, episode("Glass Harbor", 0, 0));
        assert_eq!(new, episode("Glass Harbor", 2, 7));
        // The pack folder's season, which also backs a split number.
        let pack = "/tv/Glass.Harbor.S02.1080p.WEB-GRP";
        let (old, new) = both(&format!("{pack}/Glass Harbor 07.mkv"), &[]);
        assert_eq!(old, episode("Glass Harbor", 2, 0));
        assert_eq!(new, episode("Glass Harbor", 2, 7));
        let (_, new) = both(&format!("{pack}/glass.harbor.207.hdtv.mkv"), &[]);
        assert_eq!(new, episode("Glass Harbor", 2, 7));
    }

    #[test]
    fn the_show_stays_the_folders() {
        let (_, new) = both("/tv/Glass Harbor/[Grp] Tide Pools 07 [720p].mkv", &[]);
        assert_eq!(new, episode("Glass Harbor", 1, 7));
    }

    #[test]
    fn a_file_the_placement_passes_read_is_left_to_them() {
        for (path, seasons) in [
            // Loose beside season folders: no season to take.
            ("/tv/Glass Harbor/Glass Harbor 07 [720p].mkv", &[1, 2][..]),
            // A large number in a season folder: series-wide, or `NEE`.
            ("/tv/Glass Harbor/Season 15/Glass Harbor 517.mkv", &[15]),
            (
                "/tv/Glass Harbor/Season 1/glass.harbor.121.dvdrip.mkv",
                &[1],
            ),
            // Two bare numbers: TMDB's episode titles pick between them.
            ("/tv/Glass Harbor/Season 3/Glass Harbor 3 07.mkv", &[3]),
            // A split number nothing backs.
            ("/tv/Glass Harbor/glass.harbor.517.hdtv.x264-grp.mkv", &[]),
            // Specials have no season to take.
            ("/tv/Glass Harbor/Specials/Glass Harbor 03.mkv", &[]),
            ("/tv/Glass Harbor/Season 0/Glass Harbor 03.mkv", &[]),
            // Nothing the path parser reads as an episode either.
            ("/tv/Glass Harbor/Season 2/random clip.mkv", &[2]),
        ] {
            let (old, new) = both(path, seasons);
            assert_eq!(new, old, "{path}");
            assert!(
                matches!(old, ParsedName::Episode { episode: 0, .. }),
                "{path}: {old:?}"
            );
        }
    }

    #[test]
    fn a_number_the_older_readings_gave_is_never_replaced() {
        for (path, seasons, want) in [
            (
                "/tv/Glass Harbor/Glass.Harbor.S03E04.720p.mkv",
                &[][..],
                (3, 4),
            ),
            ("/tv/Glass Harbor/Season 3/S03E04 - Tide.mkv", &[3], (3, 4)),
            (
                "/tv/Glass Harbor/Season 3/Glass.Harbor.E05.mkv",
                &[3],
                (3, 5),
            ),
            ("/tv/Glass Harbor/Glass Harbor - 05.mkv", &[], (1, 5)),
            ("/tv/Glass Harbor/Glass Harbor S1 EP10.mkv", &[], (1, 10)),
            // One Piece numbering, misread on purpose by neither.
            ("/tv/Glass Harbor/Glass Harbor S01E1056.mkv", &[], (1, 105)),
        ] {
            let (old, new) = both(path, seasons);
            assert_eq!(old, episode("Glass Harbor", want.0, want.1), "{path}");
            assert_eq!(new, old, "{path}");
        }
        // A number read but not placed stays unplaced: the absolute-number
        // pass counts it through TMDB's season orders, the year-season one
        // takes its folder's season.
        for (path, seasons) in [
            (
                "/tv/Glass Harbor/Season 15/Glass Harbor - 517.mkv",
                &[14, 15][..],
            ),
            ("/tv/Glass Harbor/Glass.Harbor.E05.mkv", &[1, 2]),
            (
                "/tv/Glass Harbor/Season 2006/Glass Harbor - S2006E25 - Lanterns.mkv",
                &[2006],
            ),
        ] {
            let (old, new) = both(path, seasons);
            assert_eq!(old, episode("Glass Harbor", 0, 0), "{path}");
            assert_eq!(new, old, "{path}");
        }
    }

    #[test]
    fn films_and_rootless_names_read_as_before() {
        let none = dirs(&[]);
        for path in [
            "/films/Tallow Street (2011)/Tallow.Street.TRUEFRENCH.DVDRip.XviD-GRP.avi",
            "/films/Glass Harbor/Glass Harbor 07 [720p].mkv",
            "/films/Glass.Harbor.S03E04.720p.mkv",
        ] {
            let path = Path::new(path);
            let name = path.file_name().unwrap().to_str().unwrap();
            for kind in [RootKind::Movies, RootKind::Auto] {
                assert_eq!(
                    classify_with(kind, path, name, &none),
                    classify_without_fallback_with(kind, path, name, &none),
                    "{kind:?} {path:?}"
                );
            }
            assert!(matches!(
                classify_with(RootKind::Movies, path, name, &none),
                ParsedName::Movie { .. }
            ));
        }
    }

    #[test]
    fn a_reversed_name_is_still_refused() {
        let path = Path::new("/tv/Glass Harbor/vkm.p027.70E20S.robraH.ssalG.mkv");
        let name = path.file_name().unwrap().to_str().unwrap();
        let old = classify_without_fallback_with(RootKind::Shows, path, name, &dirs(&[]));
        assert_eq!(classify_with(RootKind::Shows, path, name, &dirs(&[])), old);
    }
}

#[cfg(test)]
mod title_props {
    use super::*;
    use proptest::prelude::*;

    /// Ordinary title words, including lowercase joiners and a non-ASCII one.
    const WORDS: &[&str] = &[
        "Gems",
        "Affairs",
        "Stay",
        "Job",
        "Night",
        "river",
        "Blue",
        "Heat",
        "Devil",
        "at",
        "the",
        "A",
        "Crossroads",
        "Amélie",
        "Train",
        "Lucky",
        "Stone",
        "Max",
        "II",
    ];
    /// Release-flag words that are also ordinary title words.
    const FLAGS: &[&str] = &[
        "Proper",
        "REPACK",
        "Internal",
        "Extended",
        "uncut",
        "ReMastered",
        "IMAX",
    ];
    /// Tags a release name carries after the year.
    const TAGS: &[&str] = &[
        "1080p",
        "2160p",
        "720p",
        "BluRay",
        "WEB-DL",
        "WEBRip",
        "x264",
        "x265",
        "HEVC",
        "DTS-HD",
        "AAC",
        "DDP5.1",
        "HDR",
        "DV",
        "PROPER",
        "REPACK",
        "EXTENDED",
        "UNCUT",
        "IMAX",
        "REMASTERED",
    ];

    fn word() -> impl Strategy<Value = &'static str> {
        prop_oneof![3 => prop::sample::select(WORDS), 2 => prop::sample::select(FLAGS)]
    }

    proptest! {
        /// Fix 784d716: "Uncut.Gems.2019..." lost its first word as a release
        /// tag and never got a movie row. A title before its year keeps every
        /// word, flag words included, whatever separator and release tags follow
        /// the year.
        #[test]
        fn a_title_before_its_year_keeps_every_word(
            title in prop::collection::vec(word(), 1..5),
            year in 1950i64..2030,
            tags in prop::collection::vec(prop::sample::select(TAGS), 0..5),
            sep in prop::sample::select(vec![".", " ", "_"]),
            paren in any::<bool>(),
            ext in prop::sample::select(vec!["mkv", "mp4", "avi"]),
        ) {
            let mut stem = title.join(sep);
            stem = if paren { format!("{stem} ({year})") } else { format!("{stem}{sep}{year}") };
            for t in &tags {
                stem = format!("{stem}{sep}{t}");
            }
            let name = format!("{stem}.{ext}");
            let path = Path::new("/media/Movies/Folder").join(&name);
            prop_assert_eq!(
                classify(RootKind::Movies, &path, &name),
                ParsedName::Movie { title: title.join(" "), year: Some(year) },
                "{}", name
            );
        }
    }
}
