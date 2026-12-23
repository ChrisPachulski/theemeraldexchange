//! Best-effort TMDB metadata resolution. NEVER blocks a scan: any error or
//! a missing API key yields `None` and the file is kept with filename-derived
//! title only. Failures are logged via `tracing::warn!` (not silently
//! swallowed) so a misconfigured key or rate-limit is visible, then converted
//! to `None` at the public `match_*` boundary.
//!
//! Uses `https://api.themoviedb.org/3/search/{movie,tv}` for the title hit,
//! then `/{movie,tv}/{id}/external_ids` to fill `imdb_id`/`tvdb_id` (the
//! search endpoints never return them), and `/tv/{id}/season/{s}/episode/{e}`
//! for per-episode title/air_date. One shared pooled client, 5s timeout per
//! request. A v4 Read Access Token (JWT) is sent as `Authorization: Bearer`;
//! a classic v3 key rides the `api_key` query param, and all logged reqwest
//! errors are URL-stripped so the key never leaks into logs either way.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Serialize;

use crate::config::SecondReading;
use crate::runtime_evidence;
use crate::show_match::{self, Candidate, ShowEvidence};
use crate::{filename, release_name};

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct TmdbMatch {
    pub tmdb_id: i64,
    pub title: String,
    pub year: Option<i64>,
    pub imdb_id: Option<String>,
    pub tvdb_id: Option<i64>,
    pub overview: Option<String>,
    pub poster_path: Option<String>,
    /// US certification / content rating (movie "PG-13", tv "TV-MA"), filled
    /// by a second request after the search hit (the search endpoints never
    /// return it). `None` when TMDB carried no US entry or the call failed —
    /// enrichment is best-effort and never fails a scan.
    pub content_rating: Option<String>,
}

/// External ids pulled from a TMDB `/external_ids` response. Both fields are
/// optional: a title may carry one, both, or neither.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExternalIds {
    pub imdb_id: Option<String>,
    pub tvdb_id: Option<i64>,
}

/// Per-episode metadata from `/tv/{id}/season/{s}/episode/{e}`. Both fields are
/// optional so a partial response still enriches what it can.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct TmdbEpisode {
    pub title: Option<String>,
    pub air_date: Option<String>,
}

#[derive(Clone)]
pub struct TmdbClient {
    pub api_key: Option<String>,
    /// API base (`https://api.themoviedb.org/3` in production). Injectable so a
    /// counting/failing local stub can drive the negative-cache and steady-state
    /// request-avoidance tests without a hardcoded const to a live host.
    base: String,
    /// One pooled HTTP client for the whole process (it is an Arc
    /// internally, cheap to clone). Building a fresh client per call defeated
    /// connection reuse and re-initialized TLS state on every TMDB hit.
    client: emerald_fetch::InternalFetcher,
    /// Per-scan memo of show picks (see [`ScanCache`]); shared by clones,
    /// cleared by [`TmdbClient::begin_scan`].
    scan_cache: Arc<Mutex<ScanCache>>,
    /// Every TMDB request this client has sent, and how many were searches
    /// (`/search/...`); shared by clones. [`TmdbClient::request_counts`].
    requests: Arc<(AtomicUsize, AtomicUsize)>,
    /// Whether a film or show the first search misses is searched once more
    /// under the path parser's title, and whether that answer is used
    /// ([`Self::with_second_reading`]). `Off` unless set.
    second_reading: SecondReading,
}

/// A film search and, when the first found nothing, the one under the path
/// parser's title ([`TmdbClient::search_movie_at`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilmSearch {
    /// The search under the scanner's own title and year.
    pub first: TmdbFetch<TmdbMatch>,
    /// The title and year searched second, and the outcome. `None` when no
    /// second search ran.
    pub second: Option<(String, Option<i64>, TmdbFetch<TmdbMatch>)>,
}

/// A show pick and, when the first found nothing, the one under the path
/// parser's name ([`TmdbClient::search_show_with`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShowSearch {
    /// The match to store: the first pick's, or under
    /// [`SecondReading::On`] the second's.
    pub picked: Option<TmdbMatch>,
    /// Under [`SecondReading::DryRun`], the name picked second and the
    /// series it found (unenriched), which is not stored.
    pub proposed: Option<(String, TmdbMatch)>,
}

/// A film search picked both ways ([`TmdbClient::match_movie_both`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilmPick {
    /// The match without the file's length: the first title-tied candidate,
    /// enriched.
    pub plain: TmdbFetch<TmdbMatch>,
    /// The candidate the file's length picks instead ([`TmdbClient::pick_film`]),
    /// when it is another one. Unenriched.
    pub by_runtime: Option<TmdbMatch>,
}

/// What one library scan has already asked TMDB and read from show folders,
/// so a show is decided once per scan however many of its files are new:
/// the GET responses a show pick issues (search, details, find; transient
/// failures are not kept), each show folder's [`ShowEvidence`], and each
/// finished pick. Cleared at the start of every scan so TMDB changes and new
/// files are seen by the next one.
#[derive(Default)]
struct ScanCache {
    json: HashMap<String, TmdbFetch<serde_json::Value>>,
    evidence: HashMap<PathBuf, ShowEvidence>,
    shows: HashMap<String, Option<TmdbMatch>>,
    /// The series this scan gave a show that had no match
    /// ([`TmdbClient::note_new_show`]).
    new_shows: std::collections::HashSet<i64>,
    /// Beside `shows`, by the same key: what a dry run's second pick found.
    proposed_shows: HashMap<String, (String, TmdbMatch)>,
    /// Season listings by `(series, season)`, kept parsed: a
    /// `/tv/{id}/season/{n}` document is mostly its episodes' crew and guest
    /// stars (84 % of 105 MB over the live library), and a whole library's
    /// documents held as JSON values grew media-core past its 768 MiB memory
    /// limit (OOM-killed 2026-11-29). Not in `json`.
    seasons: HashMap<(i64, i64), TmdbFetch<Vec<crate::episode_group::GroupEpisode>>>,
}

/// At most this many title-tied search results are weighed for one show
/// (each costs a details request); TMDB's order decides which.
const MAX_SHOW_POOL: usize = 8;

/// At most this many same-name film candidates have their runtime read for
/// one file (each costs a details request); TMDB's order decides which.
const MAX_FILM_POOL: usize = 4;

const API_BASE: &str = "https://api.themoviedb.org/3";

/// Tri-state outcome of a best-effort TMDB enrichment fetch (content rating or
/// per-episode metadata). The negative caches MUST distinguish a DEFINITIVE
/// miss — HTTP 404, or a 200 whose body carried no matching entry (the title or
/// episode genuinely has no such data) — from a TRANSIENT failure (send error,
/// timeout, 5xx, 429-after-retry, JSON-decode error, or a missing API key).
/// Only a [`TmdbFetch::DefinitiveMiss`] may be stamped into a negcache; a
/// [`TmdbFetch::Transient`] leaves the retry budget untouched so the next scan
/// retries instead of suppressing matchable metadata for 30 days (or
/// permanently after the 6-attempt cap) because an outage happened to coincide
/// with the scan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TmdbFetch<T> {
    Found(T),
    DefinitiveMiss,
    Transient,
}

/// The title and year the path parser ([`release_name::parse_path`]) reads
/// for the film file at `path`, when it reads a film whose title is not
/// `searched` (compared as [`filename::normalize_show_name`] keys): the
/// second search of [`TmdbClient::search_movie_at`]. `None` for the same
/// title, an empty one, a path it reads as an episode, or a title the path
/// does not bear out ([`film_title_fits_path`]).
fn reparsed_film(path: &str, searched: &str) -> Option<(String, Option<i64>)> {
    let read = release_name::parse_path(path);
    let title = read.title.trim();
    let key = filename::normalize_show_name(title);
    (read.kind == release_name::ReleaseKind::Movie
        && !key.is_empty()
        && key != filename::normalize_show_name(searched)
        && film_title_fits_path(path, title))
    .then(|| (title.to_string(), read.year))
}

/// The lowercase words of `text` (runs of letters and digits).
fn plain_words(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// Whether `title`, read for the film file at `path`, is worth a search of
/// its own: it must share a word with the file's or its folder's name once
/// any site name is taken out of them. So not a word of a site name
/// ("www.site.org - Film.2011.mkv" read as "org": any film called "Org"
/// would take the file), and not a title that is none of this file's words
/// at all, whatever it was read from.
fn film_title_fits_path(path: &str, title: &str) -> bool {
    static SITE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let site = SITE.get_or_init(|| {
        regex::Regex::new(concat!(
            r"(?i)\b(?:www\.[a-z0-9-]+(?:\.[a-z]{2,6})+",
            r"|[a-z0-9-]+\.(?:com|org|net|info|biz|io|tv|cc|me|to|ws|eu|ru|fr|de|uk|club|site|xyz))",
            r"(?:[^a-z0-9.]|$)",
        ))
        .expect("site name regex")
    });
    let mut parts = path.rsplit(['/', '\\']);
    let own: Vec<String> = [parts.next(), parts.next()]
        .into_iter()
        .flatten()
        .flat_map(|name| plain_words(&site.replace_all(name, " ")))
        .collect();
    plain_words(title).iter().any(|w| own.contains(w))
}

/// The show name the path parser reads for the episode file at `file`, when
/// it reads an episode of a show not named `searched` (compared as
/// [`filename::normalize_show_name`] keys): the second pick of
/// [`TmdbClient::match_show_with`]. Its year rides in Sonarr's folder style
/// ("Name (2018)"), which the show search reads as the year hint.
fn reparsed_show(file: &Path, searched: &str) -> Option<String> {
    let read = release_name::parse_path(file.to_str()?);
    let title = read.title.trim();
    let key = filename::normalize_show_name(title);
    if read.kind != release_name::ReleaseKind::Episode
        || key.is_empty()
        || key == filename::normalize_show_name(searched)
    {
        return None;
    }
    Some(match read.year {
        Some(year) => format!("{title} ({year})"),
        None => title.to_string(),
    })
}

/// Split a non-success HTTP status into the definitive/transient buckets the
/// enrichment negative caches key on. Only 404 Not Found is definitive (the id
/// genuinely has no such resource); every other non-2xx — 5xx gateway blips
/// (the NAS's documented cloudflared netns outages), 429, 403, 5xx — is
/// transient and must NOT burn the retry budget.
fn status_is_definitive_miss(status: emerald_fetch::StatusCode) -> bool {
    status == emerald_fetch::StatusCode::NOT_FOUND
}

/// Hard cap on how long a single 429 back-off will sleep, so a hostile or
/// misconfigured `Retry-After` can never wedge a scan for minutes.
const MAX_RETRY_AFTER_SECS: u64 = 10;

/// Parse a TMDB `Retry-After` header (delta-seconds form) into a capped
/// `Duration`. TMDB sends an integer number of seconds; anything unparseable
/// falls back to one second so a rate-limited request still backs off.
fn retry_after_duration(headers: &emerald_fetch::header::HeaderMap) -> Duration {
    let secs = headers
        .get(emerald_fetch::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(1)
        .clamp(1, MAX_RETRY_AFTER_SECS);
    Duration::from_secs(secs)
}

/// Read the year (first four digits) from a TMDB date string like `2014-11-07`.
fn year_from_date(date: &str) -> Option<i64> {
    let prefix: String = date.chars().take(4).collect();
    if prefix.len() == 4 {
        prefix.parse().ok()
    } else {
        None
    }
}

/// Stopwords dropped before title comparison so a shared "the"/"of" alone never
/// counts as agreement between two otherwise-unrelated titles.
const TITLE_STOPWORDS: &[&str] = &["the", "a", "an", "of", "and", "or", "to", "in"];

/// Normalize a title into lowercased alphanumeric tokens with stopwords removed.
/// Used only for match-confidence scoring, never for what gets stored.
pub(crate) fn title_tokens(s: &str) -> Vec<String> {
    s.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .filter(|w| !TITLE_STOPWORDS.contains(&w.as_str()))
        .collect()
}

/// Confidence that a candidate title is the same work as the query, in
/// `[0.0, 1.0]`. A subset relation either way (query "Batman" vs candidate
/// "Batman Begins") scores 1.0; otherwise it is the Jaccard overlap of the token
/// sets. 0.0 means no shared non-stopword token — a near-certain wrong match.
fn title_match_score(query: &[String], candidate: &[String]) -> f64 {
    use std::collections::BTreeSet;
    let q: BTreeSet<&String> = query.iter().collect();
    let c: BTreeSet<&String> = candidate.iter().collect();
    if q.is_empty() || c.is_empty() {
        return 0.0;
    }
    if q.is_subset(&c) || c.is_subset(&q) {
        return 1.0;
    }
    let inter = q.intersection(&c).count();
    let union = q.union(&c).count();
    inter as f64 / union as f64
}

/// Build a [`TmdbMatch`] from a single TMDB search result object, or `None` if
/// it lacks an id or a non-empty title.
fn parse_one(result: &serde_json::Value, is_movie: bool) -> Option<TmdbMatch> {
    let tmdb_id = result.get("id")?.as_i64()?;

    let title_key = if is_movie { "title" } else { "name" };
    let title = result.get(title_key)?.as_str()?;
    if title.is_empty() {
        return None;
    }

    let date_key = if is_movie {
        "release_date"
    } else {
        "first_air_date"
    };
    let year = result
        .get(date_key)
        .and_then(serde_json::Value::as_str)
        .and_then(year_from_date);

    let overview = result
        .get("overview")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let poster_path = result
        .get("poster_path")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    Some(TmdbMatch {
        tmdb_id,
        title: title.to_string(),
        year,
        imdb_id: None,
        tvdb_id: None,
        overview,
        poster_path,
        // The search endpoints never carry a certification; `match_with` fills
        // it from a follow-up `/release_dates` or `/content_ratings` request.
        content_rating: None,
    })
}

/// `true` when a candidate's release year is compatible with the year the
/// filename asked for. Tolerates ±1 (festival vs wide release, regional
/// labels); a candidate with no known year passes (conservative — title
/// scoring still applies). Without this guard a remake's filename year is
/// powerless against title-score ties: "Aladdin (2019)" scored 1.0 against
/// BOTH Aladdin films and the popularity tiebreak handed it to 1992, and
/// "Spirited (2022)" — a token subset of "Spirited Away" — stole tmdb 129.
fn year_compatible(want: Option<i64>, got: Option<i64>) -> bool {
    match (want, got) {
        (Some(w), Some(g)) => (w - g).abs() <= 1,
        _ => true,
    }
}

/// Detect and strip a trailing country marker from a show name, returning the
/// remaining name plus an ISO 3166-1 alpha-2 hint. Same-name series that differ
/// only by country ("The Office" UK vs US, "Ghosts" UK vs US, "Shameless" UK vs
/// US) title-score 1.0 against BOTH TMDB rows, so the tie fell to TMDB's opaque
/// relevance ordering — the UK rip could bind to the US show. Handles `(UK)`,
/// `(US)`, a dangling `(UK` (the filename cleaner drops the trailing paren), and
/// a bare trailing `UK`/`US` token. `UK` maps to TMDB's `GB`. Returns `None`
/// (no strip) when the remainder would be empty, so the query is never emptied.
fn strip_trailing_country(name: &str) -> Option<(String, String)> {
    let trimmed = name.trim_end();
    let last = trimmed.rsplit(' ').next()?;
    let bare = last.trim_matches(|c| matches!(c, '(' | ')'));
    let iso = match bare.to_ascii_uppercase().as_str() {
        "UK" => "GB",
        "US" => "US",
        _ => return None,
    };
    let cut = trimmed.len() - last.len();
    let rest = trimmed[..cut].trim_end();
    if rest.is_empty() {
        return None;
    }
    Some((rest.to_string(), iso.to_string()))
}

/// The `(query_title, year, country_hint)` actually sent to the TV search for a
/// parsed show name. Two independent suffixes are peeled off:
///
/// * a trailing **country marker** ("The Office (UK)") → an ISO 3166-1 alpha-2
///   hint (`GB`/`US`) that [`parse_search_response_scored`] uses to break the
///   same-name popularity tie toward the matching `origin_country`; and
/// * a trailing **release year**, bare ("The American Experiment 2026") or in
///   Sonarr's folder style ("Lost in Space (2018)"), which TMDB's year-less TV
///   name never matches verbatim ("Lost in Space (2018" returns no results)
///   — strip it for the query and surface it as the year hint
///   (`year_compatible` ±1 still rejects a wrong-era remake).
///
/// A title that is *only* a year ("1923") or *only* a country token is left
/// intact so the query is never emptied; an explicit `year` always wins over
/// the stripped hint.
fn show_search_terms(title: &str, year: Option<i64>) -> (String, Option<i64>, Option<String>) {
    let (trimmed, country) = match strip_trailing_country(title.trim_end()) {
        Some((rest, iso)) => (rest, Some(iso)),
        None => (title.trim_end().to_string(), None),
    };
    let trimmed = trimmed.trim_end();
    // "2026" or a Sonarr folder-style "(2018)" (also a dangling "(2018").
    let last = trimmed.rsplit(' ').next().unwrap_or("");
    let bare = last.trim_matches(|c| matches!(c, '(' | ')'));
    if bare.len() == 4
        && bare.chars().all(|c| c.is_ascii_digit())
        && let Ok(y) = bare.parse::<i64>()
        && (1900..=2099).contains(&y)
    {
        let stripped = trimmed[..trimmed.len() - last.len()].trim_end();
        if !stripped.is_empty() {
            return (stripped.to_string(), year.or(Some(y)), country);
        }
    }
    (trimmed.to_string(), year, country)
}

/// `true` when a TMDB search result's `origin_country` array carries `hint`
/// (case-insensitive). Absent/movie results (no `origin_country`) never match.
fn origin_country_matches(result: &serde_json::Value, hint: &str) -> bool {
    result
        .get("origin_country")
        .and_then(serde_json::Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(serde_json::Value::as_str)
                .any(|c| c.eq_ignore_ascii_case(hint))
        })
        .unwrap_or(false)
}

/// Pure parser over a TMDB search response. Instead of blindly trusting
/// `results[0]`, it scores every candidate's title against `query_title` and
/// returns the best-scoring one, breaking ties toward TMDB's own ordering
/// (popularity). A candidate that shares no non-stopword token with the query
/// (score 0.0) is rejected so a confident-but-wrong top hit can never pollute
/// the library — the caller then keeps the filename-derived title. When `year`
/// is known, candidates from a different era are rejected outright (see
/// [`year_compatible`]).
///
/// Deliberately conservative: any token overlap or a subset relation is enough
/// to accept, so legitimate fuzzy matches ("LOTR Fellowship" →
/// "The Lord of the Rings: The Fellowship of the Ring") are preserved. When the
/// query has no usable tokens, it falls back to the first valid result.
/// Country-agnostic wrapper over [`parse_search_response_scored`]. Only the
/// unit tests exercise the hint-free path directly; production always routes
/// through `search`, which supplies the (possibly `None`) country hint.
#[cfg(test)]
fn parse_search_response(
    doc: &serde_json::Value,
    is_movie: bool,
    query_title: &str,
    year: Option<i64>,
) -> Option<TmdbMatch> {
    parse_search_response_scored(doc, is_movie, query_title, year, None)
}

/// [`parse_search_response`] with an optional `country_hint` (ISO 3166-1
/// alpha-2, e.g. `GB`). When two candidates title-score equally — the exact
/// same-name trap "The Office" UK vs US — a candidate whose `origin_country`
/// matches the hint beats a non-matching one, instead of the tie silently
/// falling to TMDB's popularity ordering (which bound UK rips to the US show).
/// With no hint, or when neither ties-candidate matches, the earliest (most
/// popular) result still wins, exactly as before. The first of
/// [`search_pool`], which production reads whole; only the unit tests pick
/// through this.
#[cfg(test)]
fn parse_search_response_scored(
    doc: &serde_json::Value,
    is_movie: bool,
    query_title: &str,
    year: Option<i64>,
    country_hint: Option<&str>,
) -> Option<TmdbMatch> {
    search_pool(doc, is_movie, query_title, year, country_hint)
        .into_iter()
        .next()
}

/// Every candidate of a search response tied at the best title score, in
/// TMDB's order, after the wrong-era guard; narrowed to the ones whose
/// `origin_country` carries `country_hint` when any of them do. Its first
/// entry is [`parse_search_response_scored`]'s pick; a TV show pick weighs
/// the rest against the show folder ([`crate::show_match`]). Empty when no
/// candidate shares a non-stopword token with the query.
fn search_pool(
    doc: &serde_json::Value,
    is_movie: bool,
    query_title: &str,
    year: Option<i64>,
    country_hint: Option<&str>,
) -> Vec<TmdbMatch> {
    let Some(results) = doc.get("results").and_then(serde_json::Value::as_array) else {
        return Vec::new();
    };
    let query = title_tokens(query_title);

    // No usable query tokens: nothing to score against, so defer to TMDB's
    // ranking (old behavior) rather than rejecting everything — but still
    // refuse a wrong-era candidate.
    if query.is_empty() {
        return results
            .iter()
            .filter_map(|r| parse_one(r, is_movie))
            .find(|c| year_compatible(year, c.year))
            .into_iter()
            .collect();
    }

    let mut best = 0.0_f64;
    let mut tied: Vec<(bool, TmdbMatch)> = Vec::new();
    for result in results {
        let Some(candidate) = parse_one(result, is_movie) else {
            continue;
        };
        if !year_compatible(year, candidate.year) {
            continue;
        }
        let score = title_match_score(&query, &title_tokens(&candidate.title));
        if score <= 0.0 {
            continue;
        }
        // A strictly higher title score restarts the tie; a lower one is out.
        // Only `<`/`>` comparisons, so an exact float equality never decides.
        if score > best {
            best = score;
            tied.clear();
        } else if score < best {
            continue;
        }
        let country_match = country_hint
            .map(|h| origin_country_matches(result, h))
            .unwrap_or(false);
        tied.push((country_match, candidate));
    }
    // On a tie a country-hint match beats a non-match ("The Office" UK vs US).
    if tied.iter().any(|(country, _)| *country) {
        tied.retain(|(country, _)| *country);
    }
    tied.into_iter().map(|(_, m)| m).collect()
}

/// Pure parser over an `/external_ids` response: pulls a non-empty `imdb_id`
/// and (for tv) a `tvdb_id`. TMDB serializes `tvdb_id` as an integer.
fn parse_external_ids(doc: &serde_json::Value) -> ExternalIds {
    let imdb_id = doc
        .get("imdb_id")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let tvdb_id = doc.get("tvdb_id").and_then(serde_json::Value::as_i64);
    ExternalIds { imdb_id, tvdb_id }
}

/// The US entry of a TMDB `.results[]` array keyed by `iso_3166_1`. Both the
/// movie `/release_dates` and tv `/content_ratings` responses nest their
/// per-country rating under this same shape, so the country pick is shared.
fn us_result(doc: &serde_json::Value) -> Option<&serde_json::Value> {
    doc.get("results")?
        .as_array()?
        .iter()
        .find(|r| r.get("iso_3166_1").and_then(serde_json::Value::as_str) == Some("US"))
}

/// Pure parser over a `/movie/{id}/release_dates` response: the US theatrical/
/// digital certification (e.g. "PG-13", "R"). The US block lists one entry per
/// release type (theatrical, digital, physical…) and only some carry a
/// `certification`; return the first non-empty one. `None` when there is no US
/// block or every entry's certification is blank.
fn parse_movie_certification(doc: &serde_json::Value) -> Option<String> {
    us_result(doc)?
        .get("release_dates")?
        .as_array()?
        .iter()
        .filter_map(|rd| rd.get("certification").and_then(serde_json::Value::as_str))
        .find(|c| !c.is_empty())
        .map(str::to_string)
}

/// Pure parser over a `/tv/{id}/content_ratings` response: the US `rating`
/// (e.g. "TV-MA", "TV-14"). `None` when there is no US entry or its rating is
/// blank.
fn parse_tv_content_rating(doc: &serde_json::Value) -> Option<String> {
    us_result(doc)?
        .get("rating")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// `true` when `(season, episode)` can exist on TMDB at all. TMDB episode
/// numbering starts at 1 (season 0 — "Specials" — is real, episode 0 is
/// not). Filename parses that land S0E0 (unnumbered specials/extras) can
/// never resolve, and because their rows stay untitled, the backfill pass
/// re-issued the identical doomed lookup for EVERY such file on EVERY scan —
/// dozens of serial 404s per boot for one anime dir. Gate before the network.
fn episode_lookupable(season: i64, episode: i64) -> bool {
    season >= 0 && episode >= 1
}

/// Pure parser over a `/tv/{id}/season/{s}/episode/{e}` response: pulls the
/// episode `name` and `air_date`. Returns `None` only when both are absent so
/// callers do not bother binding an all-empty row.
fn parse_episode_response(doc: &serde_json::Value) -> Option<TmdbEpisode> {
    let title = doc
        .get("name")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let air_date = doc
        .get("air_date")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if title.is_none() && air_date.is_none() {
        return None;
    }
    Some(TmdbEpisode { title, air_date })
}

/// `true` when the configured credential is a TMDB v4 Read Access Token (a
/// JWT, always `eyJ…`) rather than a classic v3 key. v4 tokens ride the
/// `Authorization: Bearer` header — never the URL — so they cannot leak via
/// logged request errors. v3 keys are NOT accepted as Bearer by TMDB, so they
/// must stay on the `api_key` query param; for those, every logged reqwest
/// error is stripped of its URL (`without_url`) instead.
fn is_v4_token(key: &str) -> bool {
    key.starts_with("eyJ")
}

impl TmdbClient {
    pub fn new(api_key: Option<String>) -> Self {
        Self::at(api_key, API_BASE.to_string())
    }

    fn at(api_key: Option<String>, base: String) -> Self {
        let client = emerald_fetch::InternalFetcher::builder()
            .origin(&base)
            .timeout(Duration::from_secs(5))
            // Never take the key to wherever a redirect points: a v3 key would
            // travel in the Referer.
            .no_redirects()
            .build()
            .expect("HTTP client (TLS init)");
        Self {
            api_key,
            base,
            client,
            scan_cache: Arc::default(),
            requests: Arc::default(),
            second_reading: SecondReading::Off,
        }
    }

    /// This client with the second reading set to `mode`
    /// (`MEDIA_SECOND_READING`; the server sets it once at startup). A
    /// client it was never set on makes no second search.
    pub fn with_second_reading(mut self, mode: SecondReading) -> Self {
        self.second_reading = mode;
        self
    }

    /// The mode set by [`Self::with_second_reading`]; the scanner reads its
    /// own part of the second reading from it too.
    pub fn second_reading(&self) -> SecondReading {
        self.second_reading
    }

    /// `(requests, searches)` this client (and its clones) has sent so far;
    /// a caller diffs two readings to count one stretch, like a scan.
    pub fn request_counts(&self) -> (usize, usize) {
        (
            self.requests.0.load(Ordering::Relaxed),
            self.requests.1.load(Ordering::Relaxed),
        )
    }

    /// Test-only constructor pointing the client at an arbitrary API base (a
    /// local counting/failing stub) so the negcache and request-avoidance tests
    /// run hermetically. Never compiled into release.
    #[cfg(test)]
    pub(crate) fn with_base(api_key: Option<String>, base: String) -> Self {
        Self::at(api_key, base)
    }

    fn search_movie_url(&self) -> String {
        format!("{}/search/movie", self.base)
    }

    fn search_tv_url(&self) -> String {
        format!("{}/search/tv", self.base)
    }

    /// A GET on `url` carrying the TMDB credential: Bearer header for a v4
    /// token, `api_key` query param for a v3 key (see [`is_v4_token`]).
    fn authed_get(&self, url: &str, key: &str) -> emerald_fetch::RequestBuilder {
        // Every TMDB request is built here once per send (a retry builds
        // again), so this counts what goes out.
        self.requests.0.fetch_add(1, Ordering::Relaxed);
        if url.contains("/search/") {
            self.requests.1.fetch_add(1, Ordering::Relaxed);
        }
        let rb = self.client.get(url);
        if is_v4_token(key) {
            rb.bearer_auth(key)
        } else {
            rb.query(&[("api_key", key)])
        }
    }

    /// Run a search request, returning a typed error so callers can log the
    /// specific failure mode. `Ok(None)` means "no match"; `Err` means a real
    /// transport/parse failure. Error strings are URL-free (`without_url`) so
    /// a v3 `api_key` query param can never leak into logs.
    ///
    /// `query_year` constrains the TMDB request itself; `want_year` is what
    /// the filename claims and drives [`year_compatible`] candidate rejection.
    /// They are split so a no-results retry can drop the request constraint
    /// without losing the wrong-era guard.
    async fn search(
        &self,
        url: &str,
        title: &str,
        query_year: Option<i64>,
        want_year: Option<i64>,
        is_movie: bool,
        country_hint: Option<&str>,
    ) -> Result<Vec<TmdbMatch>, String> {
        let api_key = match self.api_key.as_deref() {
            Some(k) => k,
            None => return Ok(Vec::new()),
        };

        let mut query: Vec<(&str, String)> = vec![("query", title.to_string())];
        if let Some(y) = query_year {
            // `year` matches ANY release-dates entry (re-releases included), so
            // a remake's year still surfaced the more-popular original —
            // `primary_release_year` is the strict filter. TV has no such trap;
            // `first_air_date_year` stays.
            let key = if is_movie {
                "primary_release_year"
            } else {
                "first_air_date_year"
            };
            query.push((key, y.to_string()));
        }

        let resp = self
            .authed_get(url, api_key)
            .query(&query)
            .send()
            .await
            .map_err(|e| format!("send: {}", e.without_url()))?;
        // Honour a single Retry-After back-off on 429 before surfacing failure.
        let resp = if resp.status() == emerald_fetch::StatusCode::TOO_MANY_REQUESTS {
            let wait = retry_after_duration(resp.headers());
            tracing::warn!(
                target: "media_core::tmdb",
                "search rate-limited (429), retrying in {:?}", wait
            );
            tokio::time::sleep(wait).await;
            self.authed_get(url, api_key)
                .query(&query)
                .send()
                .await
                .map_err(|e| format!("retry send: {}", e.without_url()))?
        } else {
            resp
        };
        if !resp.status().is_success() {
            return Err(format!("non-2xx status: {}", resp.status()));
        }
        let doc = resp
            .json::<serde_json::Value>()
            .await
            .map_err(|e| format!("json: {}", e.without_url()))?;
        Ok(search_pool(&doc, is_movie, title, want_year, country_hint))
    }

    /// The film a file of `duration_secs` is, out of a search's title-tied
    /// candidates (`pool`, TMDB's order, never empty): the first, unless
    /// several are named exactly alike (a film and its remakes) and their
    /// TMDB runtimes tell them apart ([`runtime_evidence::better_film`]).
    ///
    /// Request budget: nothing without a duration or a same-name tie. With
    /// one, `/movie/{id}` for the first pick; only when its runtime rules it
    /// out, one more for each other same-name candidate, at most
    /// [`MAX_FILM_POOL`] in all. A details request that fails leaves that
    /// candidate's runtime unknown, which never moves the pick.
    async fn pick_film(&self, pool: Vec<TmdbMatch>, duration_secs: Option<i64>) -> TmdbMatch {
        let mut pool = pool.into_iter();
        let first = pool.next().expect("pick_film needs a candidate");
        let Some(secs) = duration_secs.filter(|d| *d > 0) else {
            return first;
        };
        let name: BTreeSet<String> = title_tokens(&first.title).into_iter().collect();
        let rivals: Vec<TmdbMatch> = pool
            .filter(|m| {
                !name.is_empty()
                    && title_tokens(&m.title).into_iter().collect::<BTreeSet<_>>() == name
            })
            .take(MAX_FILM_POOL - 1)
            .collect();
        if rivals.is_empty() {
            return first;
        }
        let mut tied = vec![(first.tmdb_id, self.movie_runtime(first.tmdb_id).await)];
        // The first pick stands unless its own runtime rules it out.
        if tied[0]
            .1
            .is_none_or(|r| runtime_evidence::film_fits(secs, r))
        {
            return first;
        }
        for m in &rivals {
            tied.push((m.tmdb_id, self.movie_runtime(m.tmdb_id).await));
        }
        match runtime_evidence::better_film(&tied, secs) {
            Some(id) => {
                tracing::info!(
                    target: "media_core::tmdb",
                    title = %first.title,
                    from = first.tmdb_id,
                    to = id,
                    file_secs = secs,
                    "film picked by runtime among same-name candidates"
                );
                rivals
                    .into_iter()
                    .find(|m| m.tmdb_id == id)
                    .unwrap_or(first)
            }
            None => first,
        }
    }

    /// TMDB's `runtime` (minutes) of a film; `None` when it lists none or the
    /// request failed. Not cached: a film file is matched once per scan.
    async fn movie_runtime(&self, id: i64) -> Option<i64> {
        match self.get_json(&format!("/movie/{id}"), &[]).await {
            TmdbFetch::Found(doc) => doc
                .get("runtime")
                .and_then(runtime_evidence::listed_minutes),
            TmdbFetch::DefinitiveMiss | TmdbFetch::Transient => None,
        }
    }

    /// Fetch external ids (`imdb_id`, `tvdb_id`) for a TMDB title via
    /// `/{movie|tv}/{id}/external_ids`. Logs and returns an empty
    /// [`ExternalIds`] on any failure so enrichment is best-effort.
    async fn external_ids(&self, kind: &str, id: i64) -> ExternalIds {
        let api_key = match self.api_key.as_deref() {
            Some(k) => k,
            None => return ExternalIds::default(),
        };
        let url = format!("{}/{kind}/{id}/external_ids", self.base);
        let resp = match self.authed_get(&url, api_key).send().await {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(
                    target: "media_core::tmdb",
                    "external_ids send failed: {}",
                    e.without_url()
                );
                return ExternalIds::default();
            }
        };
        if !resp.status().is_success() {
            tracing::warn!(
                target: "media_core::tmdb",
                "external_ids non-2xx: {}",
                resp.status()
            );
            return ExternalIds::default();
        }
        match resp.json::<serde_json::Value>().await {
            Ok(doc) => parse_external_ids(&doc),
            Err(e) => {
                tracing::warn!(
                    target: "media_core::tmdb",
                    "external_ids json failed: {}",
                    e.without_url()
                );
                ExternalIds::default()
            }
        }
    }

    /// Fetch the US certification / content rating for a title. Movies use
    /// `/movie/{id}/release_dates` (nested per-release `certification`), tv uses
    /// `/tv/{id}/content_ratings` (flat per-country `rating`). Returns a
    /// [`TmdbFetch`] so the caller can tell a genuine "no US certification" (a
    /// definitive miss, safe to negcache) apart from a transient outage (must
    /// not burn the retry budget). Enrichment stays best-effort — a missing
    /// rating never fails a scan, it just leaves the column NULL. `kind` is
    /// "movie" or "tv" to mirror [`Self::external_ids`]. Rating-only fetch for
    /// an already-matched movie (the backfill path re-enriches pre-0010 rows
    /// without a full re-match round trip).
    pub(crate) async fn movie_content_rating(&self, id: i64) -> TmdbFetch<String> {
        self.content_rating("movie", id).await
    }

    async fn content_rating(&self, kind: &str, id: i64) -> TmdbFetch<String> {
        // No credential is NOT a definitive miss — a keyless deploy window must
        // not stamp the negcache and permanently suppress a real rating.
        let api_key = match self.api_key.as_deref() {
            Some(k) => k,
            None => return TmdbFetch::Transient,
        };
        let endpoint = if kind == "movie" {
            "release_dates"
        } else {
            "content_ratings"
        };
        let url = format!("{}/{kind}/{id}/{endpoint}", self.base);
        let resp = match self.authed_get(&url, api_key).send().await {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(
                    target: "media_core::tmdb",
                    "content_rating send failed: {}",
                    e.without_url()
                );
                return TmdbFetch::Transient;
            }
        };
        if !resp.status().is_success() {
            tracing::warn!(
                target: "media_core::tmdb",
                "content_rating non-2xx for {kind} {id}: {}",
                resp.status()
            );
            return if status_is_definitive_miss(resp.status()) {
                TmdbFetch::DefinitiveMiss
            } else {
                TmdbFetch::Transient
            };
        }
        let doc = match resp.json::<serde_json::Value>().await {
            Ok(doc) => doc,
            Err(e) => {
                tracing::warn!(
                    target: "media_core::tmdb",
                    "content_rating json failed: {}",
                    e.without_url()
                );
                return TmdbFetch::Transient;
            }
        };
        let parsed = if kind == "movie" {
            parse_movie_certification(&doc)
        } else {
            parse_tv_content_rating(&doc)
        };
        match parsed {
            Some(r) => TmdbFetch::Found(r),
            // A 200 with no US entry: the title genuinely carries no US
            // certification (foreign/indie) — a definitive miss, negcached on
            // the cooldown schedule rather than re-probed every scan.
            None => TmdbFetch::DefinitiveMiss,
        }
    }

    /// Fetch per-episode metadata (title, air_date) via
    /// `/tv/{show_tmdb_id}/season/{season}/episode/{episode}`. Returns a
    /// [`TmdbFetch`] so the caller stamps the episode negcache ONLY on a
    /// definitive miss (404, or a resolved-but-empty body — the mis-numbered
    /// episode genuinely doesn't exist) and never on a transient outage/rate
    /// limit. Never fails the scan.
    pub async fn episode(
        &self,
        show_tmdb_id: i64,
        season: i64,
        episode: i64,
    ) -> TmdbFetch<TmdbEpisode> {
        // S0E0 / negative numbering can never exist on TMDB — a definitive miss
        // so the negcache stamps it and stops re-probing every scan.
        if !episode_lookupable(season, episode) {
            return TmdbFetch::DefinitiveMiss;
        }
        let api_key = match self.api_key.as_deref() {
            Some(k) => k,
            None => return TmdbFetch::Transient,
        };
        let url = format!(
            "{}/tv/{show_tmdb_id}/season/{season}/episode/{episode}",
            self.base
        );
        let send = || async { self.authed_get(&url, api_key).send().await };
        let resp = match send().await {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(
                    target: "media_core::tmdb",
                    "episode send failed: {}",
                    e.without_url()
                );
                return TmdbFetch::Transient;
            }
        };
        // On 429, honour Retry-After once before giving up so a fresh full scan
        // does not lose every episode to a transient rate-limit burst.
        let resp = if resp.status() == emerald_fetch::StatusCode::TOO_MANY_REQUESTS {
            let wait = retry_after_duration(resp.headers());
            tracing::warn!(
                target: "media_core::tmdb",
                "episode rate-limited (429), retrying in {:?}", wait
            );
            tokio::time::sleep(wait).await;
            match send().await {
                Ok(r) => r,
                Err(e) => {
                    tracing::warn!(
                        target: "media_core::tmdb",
                        "episode retry send failed: {}",
                        e.without_url()
                    );
                    return TmdbFetch::Transient;
                }
            }
        } else {
            resp
        };
        if !resp.status().is_success() {
            tracing::warn!(
                target: "media_core::tmdb",
                "episode non-2xx for tv {show_tmdb_id} S{season}E{episode}: {}",
                resp.status()
            );
            return if status_is_definitive_miss(resp.status()) {
                TmdbFetch::DefinitiveMiss
            } else {
                TmdbFetch::Transient
            };
        }
        match resp.json::<serde_json::Value>().await {
            // A resolved 200 with no name/air_date is a definitive empty row.
            Ok(doc) => match parse_episode_response(&doc) {
                Some(ep) => TmdbFetch::Found(ep),
                None => TmdbFetch::DefinitiveMiss,
            },
            Err(e) => {
                tracing::warn!(
                    target: "media_core::tmdb",
                    "episode json failed: {}",
                    e.without_url()
                );
                TmdbFetch::Transient
            }
        }
    }

    /// GET a TMDB API path (`/tv/{id}`, `/search/tv`) as JSON: `Found` for a
    /// parsed 2xx body, `DefinitiveMiss` for a 404, `Transient` for anything
    /// else (no key, send/timeout, 429 after one Retry-After wait, 5xx, bad
    /// JSON). The fetch [`crate::tmdb_split::resolve`] runs on.
    async fn get_json(
        &self,
        path: &str,
        query: &[(&'static str, String)],
    ) -> TmdbFetch<serde_json::Value> {
        let Some(api_key) = self.api_key.as_deref() else {
            return TmdbFetch::Transient;
        };
        let url = format!("{}{path}", self.base);
        let send = || async { self.authed_get(&url, api_key).query(query).send().await };
        let resp = match send().await {
            Ok(r) if r.status() == emerald_fetch::StatusCode::TOO_MANY_REQUESTS => {
                let wait = retry_after_duration(r.headers());
                tracing::warn!(
                    target: "media_core::tmdb",
                    "get {path} rate-limited (429), retrying in {:?}", wait
                );
                tokio::time::sleep(wait).await;
                send().await
            }
            other => other,
        };
        let resp = match resp {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(
                    target: "media_core::tmdb",
                    "get {path} send failed: {}",
                    e.without_url()
                );
                return TmdbFetch::Transient;
            }
        };
        if !resp.status().is_success() {
            if status_is_definitive_miss(resp.status()) {
                return TmdbFetch::DefinitiveMiss;
            }
            tracing::warn!(
                target: "media_core::tmdb",
                "get {path} non-2xx: {}",
                resp.status()
            );
            return TmdbFetch::Transient;
        }
        match resp.json::<serde_json::Value>().await {
            Ok(doc) => TmdbFetch::Found(doc),
            Err(e) => {
                tracing::warn!(
                    target: "media_core::tmdb",
                    "get {path} json failed: {}",
                    e.without_url()
                );
                TmdbFetch::Transient
            }
        }
    }

    /// The split-show chain for a show matched to TV entry `tmdb_id` whose
    /// local seasons run up to `local_max_season` (see [`crate::tmdb_split`]).
    pub async fn split_chain(
        &self,
        tmdb_id: i64,
        local_tvdb: Option<i64>,
        local_max_season: i64,
    ) -> TmdbFetch<Option<crate::tmdb_split::SplitChain>> {
        crate::tmdb_split::resolve(
            |path, query| async move { self.get_json(&path, &query).await },
            tmdb_id,
            local_tvdb,
            local_max_season,
        )
        .await
    }

    /// Forget everything the previous scan cached ([`ScanCache`]). The scanner
    /// calls it at the start of every library pass.
    pub fn begin_scan(&self) {
        if let Ok(mut cache) = self.scan_cache.lock() {
            *cache = ScanCache::default();
        }
    }

    /// Note that this scan matched a show that had no match to series
    /// `tmdb_id`. Until the next [`Self::begin_scan`] the show is still
    /// being matched for the first time ([`Self::is_new_show`]): its later
    /// files and the post-scan re-match weigh the whole folder, which the
    /// first file could not.
    pub(crate) fn note_new_show(&self, tmdb_id: i64) {
        if let Ok(mut cache) = self.scan_cache.lock() {
            cache.new_shows.insert(tmdb_id);
        }
    }

    /// `true` when this scan first matched a show to series `tmdb_id`
    /// ([`Self::note_new_show`]).
    pub(crate) fn is_new_show(&self, tmdb_id: i64) -> bool {
        self.scan_cache
            .lock()
            .is_ok_and(|cache| cache.new_shows.contains(&tmdb_id))
    }

    /// A copy for one title's refresh: the same HTTP pool, credential and
    /// request counters, but an empty [`ScanCache`] of its own, so every
    /// TMDB answer it uses is fetched now while the running process's
    /// cache (and any other title's entries in it) is left as it is.
    pub(crate) fn uncached(&self) -> Self {
        Self {
            scan_cache: Arc::default(),
            ..self.clone()
        }
    }

    /// `/{kind}/{id}` (`movie` or `tv`) as a [`TmdbMatch`], enriched like a
    /// search hit ([`Self::enrich`]). Not cached. `DefinitiveMiss` for a
    /// 404 or a document with no title; `Transient` for no key, an outage
    /// or a non-404 error.
    pub(crate) async fn title_by_id(&self, kind: &str, id: i64) -> TmdbFetch<TmdbMatch> {
        match self.get_json(&format!("/{kind}/{id}"), &[]).await {
            TmdbFetch::Found(doc) => match parse_one(&doc, kind == "movie") {
                Some(found) => TmdbFetch::Found(self.enrich(kind, found).await),
                None => TmdbFetch::DefinitiveMiss,
            },
            TmdbFetch::DefinitiveMiss => TmdbFetch::DefinitiveMiss,
            TmdbFetch::Transient => TmdbFetch::Transient,
        }
    }

    /// TMDB's `/search/movie` or `/search/tv` (`kind` `movie` or `tv`) for
    /// `query`, narrowed to `year` when given (the first release or air
    /// year), as up to `limit` titles in TMDB's order: the candidates an admin
    /// picks a title's match from (Fix Match). Not cached, not scored, not
    /// enriched. `Transient` for no key, an outage or a non-2xx answer.
    pub(crate) async fn search_titles(
        &self,
        kind: &str,
        query: &str,
        year: Option<i64>,
        limit: usize,
    ) -> TmdbFetch<Vec<TmdbMatch>> {
        let is_movie = kind == "movie";
        let mut params: Vec<(&'static str, String)> = vec![("query", query.to_string())];
        if let Some(y) = year {
            let key = if is_movie {
                "primary_release_year"
            } else {
                "first_air_date_year"
            };
            params.push((key, y.to_string()));
        }
        match self.get_json(&format!("/search/{kind}"), &params).await {
            TmdbFetch::Found(doc) => TmdbFetch::Found(
                doc.get("results")
                    .and_then(serde_json::Value::as_array)
                    .map(|results| {
                        results
                            .iter()
                            .filter_map(|r| parse_one(r, is_movie))
                            .take(limit)
                            .collect()
                    })
                    .unwrap_or_default(),
            ),
            // A search never 404s for want of results: an error all the same.
            TmdbFetch::DefinitiveMiss | TmdbFetch::Transient => TmdbFetch::Transient,
        }
    }

    /// [`Self::get_json`] through the per-scan cache. A transient failure is
    /// not cached, so a later file of the same show retries it.
    async fn get_json_cached(
        &self,
        path: &str,
        query: &[(&'static str, String)],
    ) -> TmdbFetch<serde_json::Value> {
        let mut key = path.to_string();
        for (k, v) in query {
            key.push_str(&format!("&{k}={v}"));
        }
        let hit = self
            .scan_cache
            .lock()
            .ok()
            .and_then(|c| c.json.get(&key).cloned());
        if let Some(hit) = hit {
            return hit;
        }
        let got = self.get_json(path, query).await;
        if !matches!(got, TmdbFetch::Transient)
            && let Ok(mut cache) = self.scan_cache.lock()
        {
            cache.json.insert(key, got.clone());
        }
        got
    }

    /// The title-tied TV candidates for a query ([`search_pool`]), retrying
    /// without `first_air_date_year` when the strict filter returns nothing
    /// (the ±1 wrong-era guard still applies), like [`Self::match_with_outcome`].
    ///
    /// `widen` also adds the year-less search's candidates when the strict one
    /// found some, for the folder evidence to choose between: a Sonarr folder
    /// year is TVDB's, which can be a year before TMDB's ("Battlestar Galactica
    /// (2003)" is TMDB's 2004 series; the strict 2003 search returns only the
    /// two-episode miniseries).
    async fn search_tv_pool(
        &self,
        query: &str,
        year: Option<i64>,
        country: Option<&str>,
        widen: bool,
    ) -> TmdbFetch<Vec<TmdbMatch>> {
        let mut params = vec![("query", query.to_string())];
        if let Some(y) = year {
            params.push(("first_air_date_year", y.to_string()));
        }
        let mut pool: Vec<TmdbMatch> = Vec::new();
        loop {
            let doc = match self.get_json_cached("/search/tv", &params).await {
                TmdbFetch::Found(doc) => doc,
                TmdbFetch::DefinitiveMiss => serde_json::Value::Null,
                TmdbFetch::Transient => return TmdbFetch::Transient,
            };
            for m in search_pool(&doc, false, query, year, country) {
                if !pool.iter().any(|p| p.tmdb_id == m.tmdb_id) {
                    pool.push(m);
                }
            }
            if params.len() == 1 || (!pool.is_empty() && !widen) {
                return TmdbFetch::Found(pool);
            }
            params.truncate(1);
        }
    }

    /// Pick the TMDB series a show folder holds. The title-tied search
    /// candidates ([`search_pool`], at most [`MAX_SHOW_POOL`]) plus, when the
    /// folder carries a TVDB id, the entry TMDB files under it (if its name
    /// shares a word with the query and its era fits) are weighed against
    /// `ev` by [`show_match::rank`]. Details (one request per candidate,
    /// cached per scan) are fetched only when there is a choice the folder
    /// can inform, or an entry the search did not return needs its title.
    ///
    /// `stored` is the show's current match. It wins whenever the evidence
    /// cannot rule it out, so a TMDB popularity swing never moves a show.
    /// `extra` are entries to weigh even when the search does not tie them:
    /// the stored match in the re-match pass (which asks "does the folder rule
    /// it out?") and the series other rows already hold for files in the same
    /// folder (a folder is one show: 19 "Digimon Adventure S01Exx" files in the
    /// 1999 "Digimon - Digital Monsters" folder are not the 2020 reboot).
    ///
    /// Unenriched: no imdb/tvdb ids or rating yet ([`Self::enrich`]).
    pub(crate) async fn pick_show(
        &self,
        title: &str,
        ev: &ShowEvidence,
        stored: Option<i64>,
        extra: &[i64],
    ) -> TmdbFetch<TmdbMatch> {
        if self.api_key.is_none() {
            return TmdbFetch::Transient;
        }
        let (query, year, country) = show_search_terms(title, None);
        let mut pool = match self
            .search_tv_pool(&query, year, country.as_deref(), !ev.is_empty())
            .await
        {
            TmdbFetch::Found(pool) => pool,
            TmdbFetch::DefinitiveMiss => Vec::new(),
            TmdbFetch::Transient => return TmdbFetch::Transient,
        };
        pool.truncate(MAX_SHOW_POOL);
        let mut ids: Vec<i64> = pool.iter().map(|m| m.tmdb_id).collect();
        let searched = ids.len();
        for id in extra {
            if !ids.contains(id) {
                ids.push(*id);
            }
        }
        if let Some(tvdb) = ev.local_tvdb() {
            match self.find_tv_by_tvdb(tvdb).await {
                TmdbFetch::Found(Some((id, name))) => {
                    let overlap = title_match_score(&title_tokens(&query), &title_tokens(&name));
                    if overlap > 0.0 && !ids.contains(&id) {
                        ids.push(id);
                    }
                }
                TmdbFetch::Found(None) | TmdbFetch::DefinitiveMiss => {}
                TmdbFetch::Transient => return TmdbFetch::Transient,
            }
        }
        let prefer = |survivors: &[i64]| match stored {
            Some(s) if survivors.contains(&s) => s,
            _ => survivors[0],
        };
        if ids.is_empty() {
            return TmdbFetch::DefinitiveMiss;
        }
        // Only search results, and nothing to weigh them with: TMDB's order
        // (or the stored match among them), no details requests.
        // A lone result is weighed when the folder could send the pick past a
        // title year (below).
        if ids.len() == searched && (ev.is_empty() || (ids.len() == 1 && year.is_none())) {
            let chosen = prefer(&ids);
            return pool
                .into_iter()
                .find(|m| m.tmdb_id == chosen)
                .map_or(TmdbFetch::DefinitiveMiss, TmdbFetch::Found);
        }
        let mut docs: HashMap<i64, serde_json::Value> = HashMap::new();
        let mut candidates: Vec<Candidate> = Vec::new();
        // Entries that fit the folder but not the title's year.
        let mut off_year: Vec<(i64, serde_json::Value, Candidate)> = Vec::new();
        let mut search_fits = false;
        for (i, id) in ids.iter().enumerate() {
            let doc = match self.tv_details(*id).await {
                TmdbFetch::Found(doc) => doc,
                TmdbFetch::DefinitiveMiss => continue,
                TmdbFetch::Transient => return TmdbFetch::Transient,
            };
            let Some(candidate) = Candidate::from_details(&doc) else {
                continue;
            };
            let fits = show_match::fits(&candidate, ev);
            // An entry the search did not tie (stored, a folder sibling, the
            // NFO's) is not weighed against the others when the folder rules
            // it out on its own: wrong era, or too small to hold the files. A
            // lone extra used to win by default ("Lost in Space (2018" found
            // nothing, and the folder's other row was the 1965 series).
            if i >= searched {
                if !fits {
                    continue;
                }
                if !year_compatible(year, candidate.first_air_year) {
                    off_year.push((*id, doc, candidate));
                    continue;
                }
            } else {
                search_fits |= fits;
            }
            docs.insert(*id, doc);
            candidates.push(candidate);
        }
        // Nothing the search tied can hold the folder: the title's year (a
        // scene or TVDB year) can be more than one off TMDB's. Files named
        // "Adventure.Time.2008" in the 278-episode folder searched 2008 and
        // found only the ten-episode, undated "Bubblegum & Marceline"; TMDB
        // dates the series 2010. Let the folder choose among the year-less
        // search's entries and the extras the year alone ruled out.
        if year.is_some() && !ev.is_empty() && !search_fits {
            for (id, doc, candidate) in off_year {
                docs.insert(id, doc);
                candidates.push(candidate);
            }
            let params = [("query", query.clone())];
            let doc = match self.get_json_cached("/search/tv", &params).await {
                TmdbFetch::Found(doc) => doc,
                TmdbFetch::DefinitiveMiss => serde_json::Value::Null,
                TmdbFetch::Transient => return TmdbFetch::Transient,
            };
            let wide = search_pool(&doc, false, &query, None, country.as_deref());
            for m in wide.into_iter().take(MAX_SHOW_POOL) {
                if docs.contains_key(&m.tmdb_id) {
                    continue;
                }
                let doc = match self.tv_details(m.tmdb_id).await {
                    TmdbFetch::Found(doc) => doc,
                    TmdbFetch::DefinitiveMiss => continue,
                    TmdbFetch::Transient => return TmdbFetch::Transient,
                };
                let Some(candidate) = Candidate::from_details(&doc) else {
                    continue;
                };
                if show_match::fits(&candidate, ev) {
                    docs.insert(m.tmdb_id, doc);
                    candidates.push(candidate);
                }
            }
            // The fitting entries decide; the ones that cannot hold the
            // folder only stay when nothing fits.
            if candidates.iter().any(|c| show_match::fits(c, ev)) {
                candidates.retain(|c| show_match::fits(c, ev));
            }
        }
        if candidates.is_empty() {
            return TmdbFetch::DefinitiveMiss;
        }
        let survivors = show_match::rank(&candidates, ev, &query);
        let chosen = prefer(&survivors);
        pool.into_iter()
            .find(|m| m.tmdb_id == chosen)
            .or_else(|| docs.get(&chosen).and_then(|d| parse_one(d, false)))
            .map_or(TmdbFetch::DefinitiveMiss, TmdbFetch::Found)
    }

    /// A title's TMDB `original_language` (ISO 639-1, e.g. `en`), for `kind`
    /// `tv` or `movie`; `Found(None)` when TMDB carries none. Not cached: the
    /// language gate stores the answer on the show or movie row.
    pub async fn original_language(&self, kind: &str, id: i64) -> TmdbFetch<Option<String>> {
        match self.get_json(&format!("/{kind}/{id}"), &[]).await {
            TmdbFetch::Found(doc) => TmdbFetch::Found(
                doc.get("original_language")
                    .and_then(serde_json::Value::as_str)
                    .map(|s| s.trim().to_ascii_lowercase())
                    .filter(|s| !s.is_empty()),
            ),
            TmdbFetch::DefinitiveMiss => TmdbFetch::DefinitiveMiss,
            TmdbFetch::Transient => TmdbFetch::Transient,
        }
    }

    /// Every episode of series `id` with its name and overview, specials
    /// included, for a subtitle text to be matched against
    /// ([`crate::episode_text`]): `/tv/{id}` for the season numbers, then one
    /// `/tv/{id}/season/{n}` each, at most `max_seasons` (a series with more
    /// is `DefinitiveMiss`: not worth the requests). Not cached and not kept:
    /// the overviews of a whole library do not belong in the scan cache.
    /// `Transient` when any request fails, so a partial listing is never
    /// judged against.
    pub(crate) async fn episode_texts(
        &self,
        id: i64,
        max_seasons: usize,
    ) -> TmdbFetch<Vec<crate::episode_text::EpisodeText>> {
        let doc = match self.get_json(&format!("/tv/{id}"), &[]).await {
            TmdbFetch::Found(doc) => doc,
            TmdbFetch::DefinitiveMiss => return TmdbFetch::DefinitiveMiss,
            TmdbFetch::Transient => return TmdbFetch::Transient,
        };
        let seasons: Vec<i64> = doc
            .get("seasons")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|s| s.get("season_number")?.as_i64())
            .collect();
        if seasons.len() > max_seasons {
            return TmdbFetch::DefinitiveMiss;
        }
        let mut episodes = Vec::new();
        for season in seasons {
            match self
                .get_json(&format!("/tv/{id}/season/{season}"), &[])
                .await
            {
                TmdbFetch::Found(doc) => episodes.extend(crate::episode_text::season_texts(&doc)),
                TmdbFetch::DefinitiveMiss => {}
                TmdbFetch::Transient => return TmdbFetch::Transient,
            }
        }
        TmdbFetch::Found(episodes)
    }

    /// `/tv/{id}?append_to_response=external_ids`, cached per scan.
    async fn tv_details(&self, id: i64) -> TmdbFetch<serde_json::Value> {
        self.get_json_cached(
            &format!("/tv/{id}"),
            &[("append_to_response", "external_ids".to_string())],
        )
        .await
    }

    /// A series' TMDB name (`/tv/{id}`, cached per scan).
    pub(crate) async fn show_name(&self, id: i64) -> TmdbFetch<String> {
        if self.api_key.is_none() {
            return TmdbFetch::Transient;
        }
        match self.tv_details(id).await {
            TmdbFetch::Found(doc) => doc
                .get("name")
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map_or(TmdbFetch::DefinitiveMiss, |s| {
                    TmdbFetch::Found(s.to_string())
                }),
            TmdbFetch::DefinitiveMiss => TmdbFetch::DefinitiveMiss,
            TmdbFetch::Transient => TmdbFetch::Transient,
        }
    }

    /// How a series' episodes divide into seasons, under each ordering TMDB
    /// has for it: its own seasons first, then every original-air-date
    /// episode group ("TVDB Order", "Wikipedia Seasons"). Each ordering is
    /// `(season, episode count)` for its regular seasons in season order
    /// (specials left out). Cached per scan.
    pub(crate) async fn season_orders(&self, id: i64) -> TmdbFetch<Vec<Vec<(i64, i64)>>> {
        let own = match self.own_seasons(id).await {
            TmdbFetch::Found(own) => own,
            TmdbFetch::DefinitiveMiss => return TmdbFetch::DefinitiveMiss,
            TmdbFetch::Transient => return TmdbFetch::Transient,
        };
        let number =
            |v: &serde_json::Value, key: &str| v.get(key).and_then(serde_json::Value::as_i64);
        let mut orders = vec![own];
        let groups = match self
            .get_json_cached(&format!("/tv/{id}/episode_groups"), &[])
            .await
        {
            TmdbFetch::Found(doc) => doc,
            TmdbFetch::DefinitiveMiss => return TmdbFetch::Found(orders),
            TmdbFetch::Transient => return TmdbFetch::Transient,
        };
        let air_date_groups = groups
            .get("results")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .filter(|g| number(g, "type") == Some(1))
            .filter_map(|g| {
                g.get("id")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string)
            });
        for group in air_date_groups.collect::<Vec<_>>() {
            let doc = match self
                .get_json_cached(&format!("/tv/episode_group/{group}"), &[])
                .await
            {
                TmdbFetch::Found(doc) => doc,
                TmdbFetch::DefinitiveMiss => continue,
                TmdbFetch::Transient => return TmdbFetch::Transient,
            };
            let mut order: Vec<(i64, i64)> = doc
                .get("groups")
                .and_then(serde_json::Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|g| {
                    let episodes = g.get("episodes")?.as_array()?.len() as i64;
                    Some((number(g, "order")?, episodes))
                })
                .filter(|(season, _)| *season > 0)
                .collect();
            order.sort_unstable();
            orders.push(order);
        }
        TmdbFetch::Found(orders)
    }

    /// TMDB's own regular seasons of a series as `(season, episode count)`
    /// in season order, from its (per-scan cached) details.
    pub(crate) async fn own_seasons(&self, id: i64) -> TmdbFetch<Vec<(i64, i64)>> {
        if self.api_key.is_none() {
            return TmdbFetch::Transient;
        }
        let doc = match self.tv_details(id).await {
            TmdbFetch::Found(doc) => doc,
            TmdbFetch::DefinitiveMiss => return TmdbFetch::DefinitiveMiss,
            TmdbFetch::Transient => return TmdbFetch::Transient,
        };
        let number =
            |v: &serde_json::Value, key: &str| v.get(key).and_then(serde_json::Value::as_i64);
        let mut own: Vec<(i64, i64)> = doc
            .get("seasons")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|s| Some((number(s, "season_number")?, number(s, "episode_count")?)))
            .filter(|(season, _)| *season > 0)
            .collect();
        own.sort_unstable();
        TmdbFetch::Found(own)
    }

    /// The series' TVDB order ([`crate::episode_group`]): its group id and
    /// regular-season episodes, `None` when it has no single TVDB order.
    /// Cached per scan.
    pub(crate) async fn tvdb_order(
        &self,
        id: i64,
    ) -> TmdbFetch<Option<(String, Vec<crate::episode_group::GroupEpisode>)>> {
        let listing = match self
            .get_json_cached(&format!("/tv/{id}/episode_groups"), &[])
            .await
        {
            TmdbFetch::Found(doc) => doc,
            TmdbFetch::DefinitiveMiss => return TmdbFetch::Found(None),
            TmdbFetch::Transient => return TmdbFetch::Transient,
        };
        let Some(group) = crate::episode_group::tvdb_order_id(&listing) else {
            return TmdbFetch::Found(None);
        };
        match self.episode_group(&group).await {
            TmdbFetch::Found(episodes) => TmdbFetch::Found(Some((group, episodes))),
            TmdbFetch::DefinitiveMiss => TmdbFetch::Found(None),
            TmdbFetch::Transient => TmdbFetch::Transient,
        }
    }

    /// The series' other air-date groups ([`crate::episode_group::other_order_ids`])
    /// with their regular-season episodes. Cached per scan.
    pub(crate) async fn other_orders(
        &self,
        id: i64,
    ) -> TmdbFetch<Vec<(String, Vec<crate::episode_group::GroupEpisode>)>> {
        let listing = match self
            .get_json_cached(&format!("/tv/{id}/episode_groups"), &[])
            .await
        {
            TmdbFetch::Found(doc) => doc,
            TmdbFetch::DefinitiveMiss => return TmdbFetch::Found(Vec::new()),
            TmdbFetch::Transient => return TmdbFetch::Transient,
        };
        let mut orders = Vec::new();
        for group in crate::episode_group::other_order_ids(&listing) {
            match self.episode_group(&group).await {
                TmdbFetch::Found(episodes) => orders.push((group, episodes)),
                TmdbFetch::DefinitiveMiss => {}
                TmdbFetch::Transient => return TmdbFetch::Transient,
            }
        }
        TmdbFetch::Found(orders)
    }

    /// The series' aired-on-TV order ([`crate::episode_group::tv_order_id`]):
    /// its group id and every episode it files ([`Self::tv_order_episodes`]),
    /// `None` when it has no single TV order. Cached per scan.
    pub(crate) async fn tv_order(
        &self,
        id: i64,
    ) -> TmdbFetch<Option<(String, Vec<crate::episode_group::GroupEpisode>)>> {
        if self.api_key.is_none() {
            return TmdbFetch::Transient;
        }
        let listing = match self
            .get_json_cached(&format!("/tv/{id}/episode_groups"), &[])
            .await
        {
            TmdbFetch::Found(doc) => doc,
            TmdbFetch::DefinitiveMiss => return TmdbFetch::Found(None),
            TmdbFetch::Transient => return TmdbFetch::Transient,
        };
        let Some(group) = crate::episode_group::tv_order_id(&listing) else {
            return TmdbFetch::Found(None);
        };
        match self.tv_order_episodes(&group).await {
            TmdbFetch::Found(episodes) => TmdbFetch::Found(Some((group, episodes))),
            TmdbFetch::DefinitiveMiss => TmdbFetch::Found(None),
            TmdbFetch::Transient => TmdbFetch::Transient,
        }
    }

    /// Every episode of episode group `group`, its specials group included
    /// ([`crate::episode_group::every_group_episode`]). Cached per scan.
    pub(crate) async fn tv_order_episodes(
        &self,
        group: &str,
    ) -> TmdbFetch<Vec<crate::episode_group::GroupEpisode>> {
        if self.api_key.is_none() {
            return TmdbFetch::Transient;
        }
        match self
            .get_json_cached(&format!("/tv/episode_group/{group}"), &[])
            .await
        {
            TmdbFetch::Found(doc) => {
                TmdbFetch::Found(crate::episode_group::every_group_episode(&doc))
            }
            TmdbFetch::DefinitiveMiss => TmdbFetch::DefinitiveMiss,
            TmdbFetch::Transient => TmdbFetch::Transient,
        }
    }

    /// TMDB's own episodes of season `season` of series `id`
    /// ([`crate::episode_group::season_listing`]). Cached per scan as the
    /// parsed listing, never the document; a transient failure is not kept.
    pub(crate) async fn season_episodes(
        &self,
        id: i64,
        season: i64,
    ) -> TmdbFetch<Vec<crate::episode_group::GroupEpisode>> {
        if self.api_key.is_none() {
            return TmdbFetch::Transient;
        }
        let hit = self
            .scan_cache
            .lock()
            .ok()
            .and_then(|c| c.seasons.get(&(id, season)).cloned());
        if let Some(hit) = hit {
            return hit;
        }
        let got = match self
            .get_json(&format!("/tv/{id}/season/{season}"), &[])
            .await
        {
            TmdbFetch::Found(doc) => TmdbFetch::Found(crate::episode_group::season_listing(&doc)),
            TmdbFetch::DefinitiveMiss => TmdbFetch::DefinitiveMiss,
            TmdbFetch::Transient => return TmdbFetch::Transient,
        };
        if let Ok(mut cache) = self.scan_cache.lock() {
            cache.seasons.insert((id, season), got.clone());
        }
        got
    }

    /// Forget the season listings this scan has read for series `id`. The
    /// episode-order pass calls it when it is done with a show, so a pass
    /// over the whole library holds one show's listings at a time.
    pub(crate) fn forget_seasons(&self, id: i64) {
        if let Ok(mut cache) = self.scan_cache.lock() {
            cache.seasons.retain(|(series, _), _| *series != id);
        }
    }

    /// How many season listings the scan cache holds.
    #[cfg(test)]
    pub(crate) fn cached_seasons(&self) -> usize {
        self.scan_cache.lock().map(|c| c.seasons.len()).unwrap_or(0)
    }

    /// The regular-season episodes of episode group `group`
    /// ([`crate::episode_group::group_episodes`]). Cached per scan.
    pub(crate) async fn episode_group(
        &self,
        group: &str,
    ) -> TmdbFetch<Vec<crate::episode_group::GroupEpisode>> {
        if self.api_key.is_none() {
            return TmdbFetch::Transient;
        }
        match self
            .get_json_cached(&format!("/tv/episode_group/{group}"), &[])
            .await
        {
            TmdbFetch::Found(doc) => TmdbFetch::Found(crate::episode_group::group_episodes(&doc)),
            TmdbFetch::DefinitiveMiss => TmdbFetch::DefinitiveMiss,
            TmdbFetch::Transient => TmdbFetch::Transient,
        }
    }

    /// The TMDB TV entry filed under a TVDB id: `(tmdb_id, name)` of the first
    /// `tv_results` entry of `/find/{tvdb}?external_source=tvdb_id`.
    async fn find_tv_by_tvdb(&self, tvdb: i64) -> TmdbFetch<Option<(i64, String)>> {
        let doc = match self
            .get_json_cached(
                &format!("/find/{tvdb}"),
                &[("external_source", "tvdb_id".to_string())],
            )
            .await
        {
            TmdbFetch::Found(doc) => doc,
            TmdbFetch::DefinitiveMiss => return TmdbFetch::DefinitiveMiss,
            TmdbFetch::Transient => return TmdbFetch::Transient,
        };
        let hit = doc
            .get("tv_results")
            .and_then(serde_json::Value::as_array)
            .and_then(|r| r.first())
            .and_then(|r| {
                let id = r.get("id")?.as_i64()?;
                let name = r.get("name")?.as_str()?.to_string();
                Some((id, name))
            });
        TmdbFetch::Found(hit)
    }

    /// The [`ShowEvidence`] of a show folder, read once per scan off the
    /// async runtime.
    async fn folder_evidence(&self, folder: &Path) -> ShowEvidence {
        let hit = self
            .scan_cache
            .lock()
            .ok()
            .and_then(|c| c.evidence.get(folder).cloned());
        if let Some(hit) = hit {
            return hit;
        }
        let owned = folder.to_path_buf();
        let ev = tokio::task::spawn_blocking(move || ShowEvidence::gather(&owned))
            .await
            .unwrap_or_default();
        if let Ok(mut cache) = self.scan_cache.lock() {
            cache.evidence.insert(folder.to_path_buf(), ev.clone());
        }
        ev
    }

    /// The evidence for the show folder holding `file` (empty when the path
    /// has no folder).
    pub(crate) async fn evidence_for_file(&self, file: &Path) -> ShowEvidence {
        match show_match::show_folder(file) {
            Some(folder) => self.folder_evidence(&folder).await,
            None => ShowEvidence::default(),
        }
    }

    /// Match the show of the episode file at `file`: [`Self::pick_show`] with
    /// its folder's evidence, enriched like [`Self::match_show`]. `stored` is
    /// the show row's current match, kept unless the folder rules it out;
    /// `siblings` the series other rows hold for files in the same folder.
    /// Decided once per scan per (title, folder, stored, siblings); `None` on no key,
    /// no match or a transient failure (logged), never failing the scan.
    pub async fn match_show_at(
        &self,
        title: &str,
        file: &Path,
        stored: Option<i64>,
        siblings: &[i64],
    ) -> Option<TmdbMatch> {
        self.match_show_with(title, file, stored, siblings, None)
            .await
    }

    /// [`Self::match_show_at`] with the median probed duration of the
    /// folder's regular episodes, when the scanner has one
    /// ([`ShowEvidence::median_runtime_secs`]): the last tie-break between
    /// same-name series.
    pub async fn match_show_with(
        &self,
        title: &str,
        file: &Path,
        stored: Option<i64>,
        siblings: &[i64],
        median_runtime_secs: Option<i64>,
    ) -> Option<TmdbMatch> {
        self.search_show_with(title, file, stored, siblings, median_runtime_secs)
            .await
            .picked
    }

    /// The series the folder's median episode runtime picks for a show
    /// that holds match `stored`: [`Self::pick_show`] with the runtime in
    /// the evidence, for a dry run to set beside the pick made without it.
    /// Unenriched; `None` on no match or a failure. Decided once per scan
    /// per (title, folder, stored, siblings), apart from
    /// [`Self::search_show_with`]'s own picks, and from the candidate
    /// documents the scan has already fetched where it has.
    pub(crate) async fn pick_show_by_runtime(
        &self,
        title: &str,
        file: &Path,
        stored: Option<i64>,
        siblings: &[i64],
        median_runtime_secs: i64,
    ) -> Option<TmdbMatch> {
        let folder = show_match::show_folder(file);
        let key = format!("{title}\u{0}{folder:?}\u{0}{stored:?}\u{0}{siblings:?}\u{0}runtime");
        let hit = self
            .scan_cache
            .lock()
            .ok()
            .and_then(|c| c.shows.get(&key).cloned());
        if let Some(hit) = hit {
            return hit;
        }
        let mut ev = self.evidence_for_file(file).await;
        ev.median_runtime_secs = Some(median_runtime_secs);
        let picked = match self.pick_show(title, &ev, stored, siblings).await {
            TmdbFetch::Found(m) => Some(m),
            TmdbFetch::DefinitiveMiss => None,
            TmdbFetch::Transient => return None,
        };
        if let Ok(mut cache) = self.scan_cache.lock() {
            cache.shows.insert(key, picked.clone());
        }
        picked
    }

    /// [`Self::match_show_with`], and what a dry run's second pick found.
    ///
    /// The second pick: nothing under the name the scanner chose, for a
    /// show with no match to keep, in a folder no other row has matched
    /// (there the folder's own candidates were just weighed and ruled out),
    /// is picked once more under the path parser's name, when it has
    /// another. Never under [`SecondReading::Off`]. Under `On` its answer
    /// is the match; under `DryRun` the first pick's miss stands and the
    /// answer is only reported. Either way it is kept under this pick's own
    /// key, so it is one more pick per unmatched show folder per scan: the
    /// whole cost of a dry run for shows.
    pub async fn search_show_with(
        &self,
        title: &str,
        file: &Path,
        stored: Option<i64>,
        siblings: &[i64],
        median_runtime_secs: Option<i64>,
    ) -> ShowSearch {
        let folder = show_match::show_folder(file);
        let key = format!("{title}\u{0}{folder:?}\u{0}{stored:?}\u{0}{siblings:?}");
        let hit = self.scan_cache.lock().ok().and_then(|c| {
            let picked = c.shows.get(&key).cloned()?;
            Some(ShowSearch {
                picked,
                proposed: c.proposed_shows.get(&key).cloned(),
            })
        });
        if let Some(hit) = hit {
            return hit;
        }
        let mut ev = self.evidence_for_file(file).await;
        ev.median_runtime_secs = median_runtime_secs;
        let mut outcome = self.pick_show(title, &ev, stored, siblings).await;
        let mut proposed = None;
        if self.second_reading != SecondReading::Off
            && outcome == TmdbFetch::DefinitiveMiss
            && stored.is_none()
            && siblings.is_empty()
            && let Some(other) = reparsed_show(file, title)
        {
            let second = self.pick_show(&other, &ev, None, siblings).await;
            if let TmdbFetch::Found(m) = &second {
                tracing::info!(
                    target: "media_core::tmdb",
                    searched = %title,
                    reparsed = %other,
                    tmdb_id = m.tmdb_id,
                    applied = self.second_reading == SecondReading::On,
                    "show matched under the path parser's name"
                );
            }
            match (self.second_reading, second) {
                (SecondReading::On, second) => outcome = second,
                (_, TmdbFetch::Found(m)) => proposed = Some((other, m)),
                // A second pick that failed says nothing: asked again next scan.
                (_, TmdbFetch::Transient) => outcome = TmdbFetch::Transient,
                (_, TmdbFetch::DefinitiveMiss) => {}
            }
        }
        let picked = match outcome {
            TmdbFetch::Found(m) => Some(self.enrich("tv", m).await),
            TmdbFetch::DefinitiveMiss => None,
            TmdbFetch::Transient => {
                tracing::warn!(
                    target: "media_core::tmdb",
                    "show pick for {title:?} failed transiently"
                );
                return ShowSearch {
                    picked: None,
                    proposed: None,
                };
            }
        };
        if let Ok(mut cache) = self.scan_cache.lock() {
            cache.shows.insert(key.clone(), picked.clone());
            if let Some(proposed) = &proposed {
                cache.proposed_shows.insert(key, proposed.clone());
            }
        }
        ShowSearch { picked, proposed }
    }

    /// Search TMDB for a movie. Returns `None` if no key, no match, or any
    /// error (logged). On a hit, also fetches `imdb_id`.
    ///
    /// `duration_secs` is the file's probed duration, when known: it chooses
    /// between same-name films whose runtimes differ ([`Self::pick_film`]).
    pub async fn match_movie(
        &self,
        title: &str,
        year: Option<i64>,
        duration_secs: Option<i64>,
    ) -> Option<TmdbMatch> {
        match self.match_movie_outcome(title, year, duration_secs).await {
            TmdbFetch::Found(m) => Some(m),
            TmdbFetch::DefinitiveMiss | TmdbFetch::Transient => None,
        }
    }

    /// [`Self::match_movie_outcome`] for the film file at `path`, which the
    /// scanner read as `title` and `year`. When that search completes and
    /// finds nothing (a definitive miss, never a transient failure), the
    /// film is searched once more under the title and year the path parser
    /// reads ([`reparsed_film`]), if it reads another title. A film the
    /// first search matches costs nothing more, and under
    /// [`SecondReading::Off`] nothing is searched twice.
    ///
    /// Both outcomes are returned; which one is stored is the caller's
    /// ([`Self::match_movie_at`] for `On`). The caller's negative cache
    /// covers both: it runs this only when a search is due. Never call it
    /// for a film an admin bound.
    pub async fn search_movie_at(
        &self,
        path: &str,
        title: &str,
        year: Option<i64>,
        duration_secs: Option<i64>,
    ) -> FilmSearch {
        let first = self.match_movie_outcome(title, year, duration_secs).await;
        let second = match first {
            TmdbFetch::DefinitiveMiss => self.search_movie_second(path, title, duration_secs).await,
            _ => None,
        };
        FilmSearch { first, second }
    }

    /// The second half of [`Self::search_movie_at`], for a film whose first
    /// search (under `title`) was a definitive miss: the title and year the
    /// path parser reads, and the search under them. `None` under
    /// [`SecondReading::Off`] or when it reads no other title.
    pub(crate) async fn search_movie_second(
        &self,
        path: &str,
        title: &str,
        duration_secs: Option<i64>,
    ) -> Option<(String, Option<i64>, TmdbFetch<TmdbMatch>)> {
        if self.second_reading == SecondReading::Off {
            return None;
        }
        let (other, other_year) = reparsed_film(path, title)?;
        let second = self
            .match_movie_outcome(&other, other_year, duration_secs)
            .await;
        if let TmdbFetch::Found(m) = &second {
            tracing::info!(
                target: "media_core::tmdb",
                searched = %title,
                reparsed = %other,
                tmdb_id = m.tmdb_id,
                applied = self.second_reading == SecondReading::On,
                "film matched under the path parser's title"
            );
        }
        Some((other, other_year, second))
    }

    /// A film search picked with and without the file's length, for a film
    /// that already has a match: the scan keeps or lists the runtime's pick
    /// by the second reading's mode. One search, the details requests
    /// [`Self::pick_film`] makes, and one enrichment (of the plain pick):
    /// what [`Self::match_movie_outcome`] spends.
    pub(crate) async fn match_movie_both(
        &self,
        title: &str,
        year: Option<i64>,
        duration_secs: Option<i64>,
    ) -> FilmPick {
        let pool = match self
            .title_tied(&self.search_movie_url(), title, year, true, None)
            .await
        {
            TmdbFetch::Found(pool) => pool,
            TmdbFetch::DefinitiveMiss => {
                return FilmPick {
                    plain: TmdbFetch::DefinitiveMiss,
                    by_runtime: None,
                };
            }
            TmdbFetch::Transient => {
                return FilmPick {
                    plain: TmdbFetch::Transient,
                    by_runtime: None,
                };
            }
        };
        let first = pool[0].clone();
        let weighed = self.pick_film(pool, duration_secs).await;
        FilmPick {
            by_runtime: (weighed.tmdb_id != first.tmdb_id).then_some(weighed),
            plain: TmdbFetch::Found(self.enrich("movie", first).await),
        }
    }

    /// The match [`Self::search_movie_at`] gives the film: the second
    /// search's outcome when one ran and the second reading is
    /// [`SecondReading::On`], else the first's.
    pub async fn match_movie_at(
        &self,
        path: &str,
        title: &str,
        year: Option<i64>,
        duration_secs: Option<i64>,
    ) -> TmdbFetch<TmdbMatch> {
        let search = self.search_movie_at(path, title, year, duration_secs).await;
        match search.second {
            Some((_, _, second)) if self.second_reading == SecondReading::On => second,
            _ => search.first,
        }
    }

    /// Search TMDB for a TV show. Returns `None` if no key, no match, or any
    /// error (logged). On a hit, also fetches `imdb_id`. A trailing country
    /// marker ("The Office (UK)") is peeled off and passed as an origin-country
    /// hint so a same-name UK/US tie resolves to the right series.
    pub async fn match_show(&self, title: &str, year: Option<i64>) -> Option<TmdbMatch> {
        let (title, year, country) = show_search_terms(title, year);
        self.match_with(
            &self.search_tv_url(),
            "tv",
            &title,
            year,
            country.as_deref(),
        )
        .await
    }

    /// Search TMDB for a movie, surfacing the tri-state so the caller can
    /// negcache a DEFINITIVE no-results search (a title TMDB genuinely doesn't
    /// carry — home video, obscure rip) on the cooldown schedule without
    /// stamping on a transient outage. On a Found hit, `imdb_id`/`tvdb_id`/
    /// rating are enriched exactly as [`Self::match_movie`].
    pub async fn match_movie_outcome(
        &self,
        title: &str,
        year: Option<i64>,
        duration_secs: Option<i64>,
    ) -> TmdbFetch<TmdbMatch> {
        self.match_with_outcome(
            &self.search_movie_url(),
            "movie",
            title,
            year,
            None,
            duration_secs,
        )
        .await
    }

    async fn match_with(
        &self,
        url: &str,
        kind: &str,
        title: &str,
        year: Option<i64>,
        country_hint: Option<&str>,
    ) -> Option<TmdbMatch> {
        match self
            .match_with_outcome(url, kind, title, year, country_hint, None)
            .await
        {
            TmdbFetch::Found(m) => Some(m),
            TmdbFetch::DefinitiveMiss | TmdbFetch::Transient => None,
        }
    }

    async fn match_with_outcome(
        &self,
        url: &str,
        kind: &str,
        title: &str,
        year: Option<i64>,
        country_hint: Option<&str>,
        duration_secs: Option<i64>,
    ) -> TmdbFetch<TmdbMatch> {
        let is_movie = kind == "movie";
        let found = match self
            .title_tied(url, title, year, is_movie, country_hint)
            .await
        {
            TmdbFetch::Found(found) => found,
            TmdbFetch::DefinitiveMiss => return TmdbFetch::DefinitiveMiss,
            TmdbFetch::Transient => return TmdbFetch::Transient,
        };
        // Same-name films are told apart by the file's length; anything else
        // takes the first of the title-tied candidates, as before.
        let found = if is_movie {
            self.pick_film(found, duration_secs).await
        } else {
            found.into_iter().next().expect("non-empty pool")
        };
        TmdbFetch::Found(self.enrich(kind, found).await)
    }

    /// The title-tied candidates of a search, never empty when `Found`:
    /// the search with `year`, then without it when that finds nothing.
    async fn title_tied(
        &self,
        url: &str,
        title: &str,
        year: Option<i64>,
        is_movie: bool,
        country_hint: Option<&str>,
    ) -> TmdbFetch<Vec<TmdbMatch>> {
        // No credential is a TRANSIENT state, not a definitive no-results: a
        // keyless deploy window must never stamp a match negcache and suppress a
        // title once the key returns. (search() collapses keyless to Ok(None),
        // so guard here before that becomes an indistinguishable "no results".)
        if self.api_key.is_none() {
            return TmdbFetch::Transient;
        }
        let first = match self
            .search(url, title, year, year, is_movie, country_hint)
            .await
        {
            Ok(m) => m,
            Err(e) => {
                tracing::warn!(
                    target: "media_core::tmdb",
                    "search failed for {title:?}: {e}"
                );
                return TmdbFetch::Transient;
            }
        };
        // A strict primary_release_year filter can return nothing when the
        // folder year is off by one (festival vs wide release). Retry without
        // the request constraint; year_compatible (±1) still rejects a
        // wrong-era candidate, so a remake can never fall back to the original.
        let found = match first {
            pool if !pool.is_empty() => pool,
            _ if year.is_some() => match self
                .search(url, title, None, year, is_movie, country_hint)
                .await
            {
                Ok(m) => m,
                Err(e) => {
                    tracing::warn!(
                        target: "media_core::tmdb",
                        "year-relaxed retry failed for {title:?}: {e}"
                    );
                    return TmdbFetch::Transient;
                }
            },
            _ => Vec::new(),
        };
        // Both searches completed but returned no acceptable candidate: a
        // definitive no-results, safe for the caller to negcache.
        if found.is_empty() {
            return TmdbFetch::DefinitiveMiss;
        }
        TmdbFetch::Found(found)
    }

    /// Fill a search hit's `imdb_id`/`tvdb_id` (`/external_ids`) and US
    /// rating; each miss just leaves its field `None`.
    pub(crate) async fn enrich(&self, kind: &str, mut found: TmdbMatch) -> TmdbMatch {
        let ext = self.external_ids(kind, found.tmdb_id).await;
        found.imdb_id = ext.imdb_id;
        found.tvdb_id = ext.tvdb_id;
        found.content_rating = match self.content_rating(kind, found.tmdb_id).await {
            TmdbFetch::Found(r) => Some(r),
            // A miss (definitive or transient) at match time just leaves the
            // column NULL; the backfill path re-attempts with negcache gating.
            TmdbFetch::DefinitiveMiss | TmdbFetch::Transient => None,
        };
        found
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // OOM 2026-11-29: a season document is kept as its parsed listing (the
    // crew and guest stars dropped), once per scan, until its show is done.
    #[tokio::test]
    async fn a_season_listing_is_kept_parsed_until_its_show_is_done() {
        let stub = stub::StubServer::start(|path| {
            if path.starts_with("/3/tv/7/season/1") {
                let doc = json!({"episodes": [{
                    "season_number": 1, "episode_number": 1, "name": "Pilot",
                    "air_date": "2001-01-01", "crew": [{"name": "A"}],
                    "guest_stars": [{"name": "B"}],
                }]});
                (200, doc.to_string())
            } else {
                (500, "{}".to_string())
            }
        });
        let c = TmdbClient::with_base(Some("k".into()), stub.base.clone());
        c.begin_scan();
        let first = c.season_episodes(7, 1).await;
        let TmdbFetch::Found(episodes) = &first else {
            panic!("{first:?}");
        };
        assert_eq!(episodes[0].title.as_deref(), Some("Pilot"));
        assert_eq!(c.season_episodes(7, 1).await, first);
        assert_eq!(stub.hit_count_containing("/season/"), 1);
        assert_eq!(c.season_episodes(7, 2).await, TmdbFetch::Transient);
        assert_eq!(c.cached_seasons(), 1, "a transient failure is not kept");
        c.forget_seasons(8);
        assert_eq!(c.cached_seasons(), 1);
        c.forget_seasons(7);
        assert_eq!(c.cached_seasons(), 0);
        assert_eq!(c.season_episodes(7, 1).await, first);
        assert_eq!(stub.hit_count_containing("/season/1"), 2);
    }

    #[tokio::test]
    async fn no_api_key_yields_none() {
        let client = TmdbClient::new(None);
        assert_eq!(
            client.match_movie("Interstellar", Some(2014), None).await,
            None
        );
        assert_eq!(client.match_show("Severance", None).await, None);
    }

    /// A TMDB stub answering `/search/movie` and `/movie/{id}` from
    /// `tests/fixtures/tmdb-film-runtime.json`; 404 for anything else
    /// (external ids, release dates).
    fn film_stub() -> stub::StubServer {
        let fx: serde_json::Value =
            serde_json::from_str(include_str!("../tests/fixtures/tmdb-film-runtime.json"))
                .expect("film runtime fixture parses");
        stub::StubServer::start(move |raw| {
            let (path, query) = raw.split_once('?').unwrap_or((raw, ""));
            let hit = if path == "/3/search/movie" {
                let q = query
                    .split('&')
                    .find_map(|kv| kv.strip_prefix("query="))
                    .unwrap_or("")
                    .replace(['+'], " ")
                    .replace("%20", " ");
                fx["search"].get(&q).cloned()
            } else if let Some(id) = path.strip_prefix("/3/movie/") {
                fx["movie"].get(id).cloned()
            } else {
                None
            };
            match hit {
                Some(doc) => (200, doc.to_string()),
                None => (404, "{}".to_string()),
            }
        })
    }

    /// Requests for a film's details document itself (`/movie/{id}`, not its
    /// `/external_ids` or `/release_dates`).
    fn detail_hits(stub: &stub::StubServer) -> Vec<String> {
        stub.hits()
            .into_iter()
            .filter_map(|p| {
                let path = p.split('?').next()?.strip_prefix("/3/movie/")?.to_string();
                (!path.contains('/')).then_some(path)
            })
            .collect()
    }

    /// [`film_stub`], except that a search for a title the fixture lacks
    /// completes with no results (TMDB's answer for a title it does not
    /// carry) and `/search/tv` knows one series, "Glass Harbor".
    fn reparse_stub() -> stub::StubServer {
        let fx: serde_json::Value =
            serde_json::from_str(include_str!("../tests/fixtures/tmdb-film-runtime.json"))
                .expect("film runtime fixture parses");
        stub::StubServer::start(move |raw| {
            let (path, query) = raw.split_once('?').unwrap_or((raw, ""));
            let q = query
                .split('&')
                .find_map(|kv| kv.strip_prefix("query="))
                .unwrap_or("")
                .replace(['+'], " ")
                .replace("%20", " ");
            let none = || r#"{"results":[]}"#.to_string();
            match path {
                "/3/search/movie" => (200, fx["search"].get(&q).map_or_else(none, |d| d.to_string())),
                "/3/search/tv" if q == "Glass Harbor" => (
                    200,
                    r#"{"results":[{"id":4242,"name":"Glass Harbor","first_air_date":"2019-03-01"}]}"#
                        .to_string(),
                ),
                "/3/search/tv" => (200, none()),
                _ => (404, "{}".to_string()),
            }
        })
    }

    const NOISY_FILM: &str =
        "/films/Interstellar (2014)/Interstellar.TRUEFRENCH.DVDRip.XviD-GRP.avi";

    #[tokio::test]
    async fn a_film_the_first_search_matches_is_not_searched_again() {
        let stub = reparse_stub();
        let c = TmdbClient::with_base(Some("k".into()), stub.base.clone())
            .with_second_reading(SecondReading::On);
        // The path parser reads another title here ("Interstellar"); a
        // search that matched never asks it.
        let got = c.match_movie_at(NOISY_FILM, "Aladdin", None, None).await;
        assert!(matches!(got, TmdbFetch::Found(m) if m.tmdb_id == 812));
        assert_eq!(stub.hit_count_containing("/search/movie"), 1);
    }

    #[tokio::test]
    async fn a_film_the_search_misses_is_searched_once_under_the_reparsed_title() {
        let stub = reparse_stub();
        let c = TmdbClient::with_base(Some("k".into()), stub.base.clone())
            .with_second_reading(SecondReading::On);
        // The name's "TRUEFRENCH" stays in the old title; the path parser
        // reads "Interstellar" and the folder's 2014.
        let got = c
            .match_movie_at(NOISY_FILM, "Interstellar TRUEFRENCH", None, None)
            .await;
        assert!(matches!(got, TmdbFetch::Found(m) if m.tmdb_id == 157336));
        assert_eq!(stub.hit_count_containing("/search/movie"), 2);
    }

    #[tokio::test]
    async fn a_film_with_no_other_reading_or_no_match_is_one_definitive_miss() {
        let stub = reparse_stub();
        let c = TmdbClient::with_base(Some("k".into()), stub.base.clone())
            .with_second_reading(SecondReading::On);
        // The path parser reads the title that was searched: nothing more.
        let same = "/films/Tallow Street (2011)/Tallow Street (2011).mkv";
        let got = c.match_movie_at(same, "Tallow Street", None, None).await;
        assert_eq!(got, TmdbFetch::DefinitiveMiss);
        assert_eq!(stub.hit_count_containing("/search/movie"), 1);
        // Another title that matches nothing either: the second search (with
        // the folder's year, then without) and still a definitive miss.
        let other = "/films/Tallow Street (2011)/Tallow.Street.TRUEFRENCH.DVDRip.XviD-GRP.avi";
        let got = c
            .match_movie_at(other, "Tallow Street TRUEFRENCH", None, None)
            .await;
        assert_eq!(got, TmdbFetch::DefinitiveMiss);
        assert_eq!(stub.hit_count_containing("/search/movie"), 1 + 3);
    }

    #[tokio::test]
    async fn a_failed_film_search_is_not_followed_by_a_second() {
        let stub = stub::StubServer::start(|_| (502, "{}".to_string()));
        let c = TmdbClient::with_base(Some("k".into()), stub.base.clone())
            .with_second_reading(SecondReading::On);
        let got = c
            .match_movie_at(NOISY_FILM, "Interstellar TRUEFRENCH", None, None)
            .await;
        assert_eq!(got, TmdbFetch::Transient);
        assert_eq!(stub.hit_count_containing("/search/movie"), 1);
        // Keyless: no request at all.
        let keyless =
            TmdbClient::with_base(None, stub.base.clone()).with_second_reading(SecondReading::On);
        let got = keyless
            .match_movie_at(NOISY_FILM, "Interstellar TRUEFRENCH", None, None)
            .await;
        assert_eq!(got, TmdbFetch::Transient);
        assert_eq!(stub.hit_count_containing("/search/movie"), 1);
    }

    #[tokio::test]
    async fn an_unmatched_show_is_picked_once_under_the_reparsed_name() {
        let stub = reparse_stub();
        let c = TmdbClient::with_base(Some("k".into()), stub.base.clone())
            .with_second_reading(SecondReading::On);
        let file = Path::new("/nowhere/tv/GH/Season 1/Glass.Harbor.S01E02.1080p.WEB.x264-GRP.mkv");
        // "GH" finds nothing; the file's own name reads "Glass Harbor".
        let got = c.match_show_at("GH", file, None, &[]).await;
        assert_eq!(got.map(|m| m.tmdb_id), Some(4242));
        assert_eq!(stub.hit_count_containing("/search/tv"), 2);
        // Decided once per scan: the folder's next file asks nothing.
        let got = c.match_show_at("GH", file, None, &[]).await;
        assert_eq!(got.map(|m| m.tmdb_id), Some(4242));
        assert_eq!(stub.hit_count_containing("/search/tv"), 2);
    }

    #[tokio::test]
    async fn a_show_with_a_match_or_matched_neighbours_is_not_picked_again() {
        let stub = reparse_stub();
        let c = TmdbClient::with_base(Some("k".into()), stub.base.clone())
            .with_second_reading(SecondReading::On);
        let file = Path::new("/nowhere/tv/GH/Season 1/Glass.Harbor.S01E02.1080p.WEB.x264-GRP.mkv");
        // A name the first search matches: one search.
        let got = c.match_show_at("Glass Harbor", file, None, &[]).await;
        assert_eq!(got.map(|m| m.tmdb_id), Some(4242));
        assert_eq!(stub.hit_count_containing("/search/tv"), 1);
        // A row that holds a match, or a folder other rows matched: the miss
        // stands, with no search under another name.
        for (stored, siblings) in [(Some(9), &[][..]), (None, &[9][..])] {
            let got = c.match_show_at("GH", file, stored, siblings).await;
            assert_ne!(got.map(|m| m.tmdb_id), Some(4242));
            assert_eq!(stub.hit_count_containing("Glass"), 1);
        }
    }

    #[tokio::test]
    async fn off_searches_nothing_twice() {
        let stub = reparse_stub();
        // A client the mode was never set on is `off`.
        let c = TmdbClient::with_base(Some("k".into()), stub.base.clone());
        assert_eq!(c.second_reading(), SecondReading::Off);
        let search = c
            .search_movie_at(NOISY_FILM, "Interstellar TRUEFRENCH", None, None)
            .await;
        assert_eq!(search.first, TmdbFetch::DefinitiveMiss);
        assert_eq!(search.second, None);
        assert_eq!(stub.hit_count_containing("/search/movie"), 1);
        let file = Path::new("/nowhere/tv/GH/Season 1/Glass.Harbor.S01E02.1080p.WEB.x264-GRP.mkv");
        let search = c.search_show_with("GH", file, None, &[], None).await;
        assert_eq!((search.picked, search.proposed), (None, None));
        assert_eq!(stub.hit_count_containing("/search/tv"), 1);
        assert_eq!(stub.hit_count_containing("Glass"), 0);
    }

    #[tokio::test]
    async fn a_dry_run_reports_the_second_search_and_keeps_the_first_outcome() {
        let stub = reparse_stub();
        let c = TmdbClient::with_base(Some("k".into()), stub.base.clone())
            .with_second_reading(SecondReading::DryRun);
        let search = c
            .search_movie_at(NOISY_FILM, "Interstellar TRUEFRENCH", None, None)
            .await;
        assert_eq!(search.first, TmdbFetch::DefinitiveMiss);
        let (title, year, second) = search.second.expect("a second search ran");
        assert_eq!((title.as_str(), year), ("Interstellar", Some(2014)));
        assert!(matches!(second, TmdbFetch::Found(m) if m.tmdb_id == 157336));
        // What the scan stores is the first search's miss.
        let got = c
            .match_movie_at(NOISY_FILM, "Interstellar TRUEFRENCH", None, None)
            .await;
        assert_eq!(got, TmdbFetch::DefinitiveMiss);

        let file = Path::new("/nowhere/tv/GH/Season 1/Glass.Harbor.S01E02.1080p.WEB.x264-GRP.mkv");
        for _ in 0..2 {
            let search = c.search_show_with("GH", file, None, &[], None).await;
            assert_eq!(search.picked, None);
            let (name, m) = search.proposed.expect("a second pick ran");
            assert_eq!((name.as_str(), m.tmdb_id), ("Glass Harbor", 4242));
        }
        // Once per show folder per scan, like the first pick.
        assert_eq!(stub.hit_count_containing("/search/tv"), 2);
        assert_eq!(c.match_show_at("GH", file, None, &[]).await, None);
    }

    #[test]
    fn a_reparsed_film_title_the_path_does_not_bear_out_is_not_searched() {
        let site = "/films/www.site.org - Tallow.Street.2011.MULTi.1080p.BluRay.x264-GRP.mkv";
        // One word out of a site name.
        for word in ["org", "site", "www", "Org"] {
            assert!(!film_title_fits_path(site, word), "{word}");
        }
        let foldered = "/films/[lantern-films.net] Tallow Street (2011)/ts.mkv";
        assert!(!film_title_fits_path(foldered, "lantern-films"));
        assert!(!film_title_fits_path(foldered, "net"));
        // The film's own words, beside a site name or not.
        assert!(film_title_fits_path(site, "Tallow Street"));
        assert!(film_title_fits_path(foldered, "Tallow Street"));
        assert!(film_title_fits_path(
            "/films/Org (2011)/Org.2011.mkv",
            "Org"
        ));
        assert!(film_title_fits_path(NOISY_FILM, "Interstellar"));
        // No word of the file's or the folder's name.
        assert!(!film_title_fits_path(site, "Marrow Lane"));
        assert!(!film_title_fits_path(
            "/films/Tallow Street (2011)/ts.mkv",
            "Films"
        ));
        // Whatever the path parser makes of the site-named file, the second
        // search is never for a word of the site.
        if let Some((title, _)) = reparsed_film(site, "www site org Tallow Street") {
            assert!(
                plain_words(&title)
                    .iter()
                    .any(|w| w == "tallow" || w == "street")
            );
        }
    }

    // "Aladdin.mkv" with no year ties the 1992 and 2019 films; TMDB's order
    // gave it to 1992 whatever the file was.
    #[tokio::test]
    async fn a_same_name_film_is_picked_by_the_files_runtime() {
        let stub = film_stub();
        let c = TmdbClient::with_base(Some("k".into()), stub.base.clone());
        // A 2 h 8 min file is the 2019 film: 1992's 90 minutes rule it out.
        let got = c.match_movie("Aladdin", None, Some(128 * 60 + 12)).await;
        assert_eq!(got.map(|m| m.tmdb_id), Some(420817));
        // Only the two same-name films were read, not the sequel the search
        // also tied by word subset.
        assert_eq!(detail_hits(&stub), ["812", "420817"]);
        // The Lion King, 1 h 58 min: the 2019 film again.
        let got = c.match_movie("The Lion King", None, Some(118 * 60)).await;
        assert_eq!(got.map(|m| m.tmdb_id), Some(420818));
    }

    #[tokio::test]
    async fn a_film_whose_first_pick_fits_costs_one_details_request() {
        let stub = film_stub();
        let c = TmdbClient::with_base(Some("k".into()), stub.base.clone());
        // 1 h 30 min: the first pick (1992) fits, the remake is never read.
        let got = c.match_movie("Aladdin", None, Some(90 * 60 + 20)).await;
        assert_eq!(got.map(|m| m.tmdb_id), Some(812));
        assert_eq!(detail_hits(&stub), ["812"]);
    }

    #[tokio::test]
    async fn runtime_that_decides_nothing_keeps_the_first_pick_and_its_budget() {
        let stub = film_stub();
        let c = TmdbClient::with_base(Some("k".into()), stub.base.clone());
        // No probed duration: exactly as before, no details request.
        let got = c.match_movie("Aladdin", None, None).await;
        assert_eq!(got.map(|m| m.tmdb_id), Some(812));
        // No same-name rival ("Interstellar: Nolan's Odyssey" is another
        // name): no details request, even for a file of the wrong length.
        let got = c.match_movie("Interstellar", None, Some(74 * 60)).await;
        assert_eq!(got.map(|m| m.tmdb_id), Some(157336));
        assert_eq!(detail_hits(&stub), [] as [&str; 0]);
        // A 45-minute file fits neither Aladdin: the first pick stands.
        let got = c.match_movie("Aladdin", None, Some(45 * 60)).await;
        assert_eq!(got.map(|m| m.tmdb_id), Some(812));
        // TMDB lists no runtime for the first pick: it cannot be ruled out.
        let got = c.match_movie("Stub", None, Some(128 * 60)).await;
        assert_eq!(got.map(|m| m.tmdb_id), Some(9001));
        assert_eq!(detail_hits(&stub), ["812", "420817", "9001"]);
    }

    // Regression: a scene episode release ("The American Experiment 2026") was
    // parsed as a year-suffixed show name and searched on TMDB verbatim, which
    // returns ZERO results (TMDB's name is "The American Experiment"), so the
    // show was stored with NULL tmdb_id/tvdb_id and the apps lost its Play
    // button. The search must drop the trailing release year and feed it as the
    // year hint instead. Fails if `show_search_terms` stops stripping.
    #[test]
    fn show_search_strips_scene_release_year() {
        assert_eq!(
            show_search_terms("The American Experiment 2026", None),
            ("The American Experiment".to_string(), Some(2026), None)
        );
        // An explicit year wins over the stripped suffix.
        assert_eq!(
            show_search_terms("Doctor Who 2005", Some(1963)),
            ("Doctor Who".to_string(), Some(1963), None)
        );
        // A show literally named for a year is NOT emptied.
        assert_eq!(
            show_search_terms("1923", None),
            ("1923".to_string(), None, None)
        );
        // A year-less name is untouched.
        assert_eq!(
            show_search_terms("Severance", None),
            ("Severance".to_string(), None, None)
        );
    }

    #[test]
    fn show_search_reads_a_folder_style_year() {
        for name in ["Lost in Space (2018)", "Lost in Space (2018"] {
            assert_eq!(
                show_search_terms(name, None),
                ("Lost in Space".to_string(), Some(2018), None),
                "{name}"
            );
        }
        assert_eq!(
            show_search_terms("(1923)", None),
            ("(1923)".to_string(), None, None)
        );
    }

    #[test]
    fn show_search_strips_trailing_country_marker() {
        // A trailing country marker is peeled off and surfaced as an ISO hint
        // (UK → GB); the query is the bare name so it matches both same-name
        // TMDB rows and the hint breaks the tie downstream.
        assert_eq!(
            show_search_terms("The Office (UK)", None),
            ("The Office".to_string(), None, Some("GB".to_string()))
        );
        // The filename cleaner drops the trailing paren → a dangling "(UK".
        assert_eq!(
            show_search_terms("The Office (UK", None),
            ("The Office".to_string(), None, Some("GB".to_string()))
        );
        // Bare trailing token, and US maps to itself.
        assert_eq!(
            show_search_terms("Shameless US", None),
            ("Shameless".to_string(), None, Some("US".to_string()))
        );
        // A name that is ONLY a country token is not emptied.
        assert_eq!(
            show_search_terms("UK", None),
            ("UK".to_string(), None, None)
        );
        // A non-country trailing token is left alone.
        assert_eq!(
            show_search_terms("Severance", None),
            ("Severance".to_string(), None, None)
        );
    }

    #[test]
    fn country_hint_breaks_same_name_tie_to_matching_origin() {
        // Both TMDB rows are titled "The Office" and title-score 1.0 against the
        // query, so without a country hint the tie falls to results[0] (the US
        // show). The GB hint must pull the UK row (origin_country ["GB"]).
        let doc = json!({
            "results": [
                { "id": 2316, "name": "The Office", "first_air_date": "2005-03-24",
                  "origin_country": ["US"] },
                { "id": 2996, "name": "The Office", "first_air_date": "2001-07-09",
                  "origin_country": ["GB"] }
            ]
        });
        // No hint → the first (US) row, as before.
        let us = parse_search_response(&doc, false, "The Office", None).expect("a match");
        assert_eq!(us.tmdb_id, 2316);
        // GB hint → the UK row, breaking the popularity tie.
        let gb = parse_search_response_scored(&doc, false, "The Office UK", None, Some("GB"))
            .expect("a match");
        assert_eq!(gb.tmdb_id, 2996);
        // US hint still selects the US row.
        let us2 = parse_search_response_scored(&doc, false, "The Office US", None, Some("US"))
            .expect("a match");
        assert_eq!(us2.tmdb_id, 2316);
    }

    #[test]
    fn movie_result_parses_to_some() {
        let doc = json!({
            "results": [
                { "id": 157336, "title": "Interstellar", "release_date": "2014-11-07",
                  "overview": "A team travels through a wormhole.", "poster_path": "/p.jpg" },
                { "id": 1, "title": "Other", "release_date": "2000-01-01" }
            ]
        });
        let m = parse_search_response(&doc, true, "Interstellar", None).expect("expected a match");
        assert_eq!(m.tmdb_id, 157336);
        assert_eq!(m.title, "Interstellar");
        assert_eq!(m.year, Some(2014));
        assert_eq!(
            m.overview.as_deref(),
            Some("A team travels through a wormhole.")
        );
        assert_eq!(m.poster_path.as_deref(), Some("/p.jpg"));
        assert_eq!(m.imdb_id, None);
    }

    #[test]
    fn tv_result_parses_name_and_year() {
        let doc = json!({
            "results": [
                { "id": 95396, "name": "Severance", "first_air_date": "2022-02-18" }
            ]
        });
        let m = parse_search_response(&doc, false, "Severance", None).expect("expected a match");
        assert_eq!(m.tmdb_id, 95396);
        assert_eq!(m.title, "Severance");
        assert_eq!(m.year, Some(2022));
    }

    #[test]
    fn external_ids_parses_imdb_and_tvdb() {
        let doc = json!({ "imdb_id": "tt0816692", "tvdb_id": 123 });
        let ext = parse_external_ids(&doc);
        assert_eq!(ext.imdb_id.as_deref(), Some("tt0816692"));
        assert_eq!(ext.tvdb_id, Some(123));
    }

    #[test]
    fn external_ids_empty_imdb_yields_none_but_keeps_tvdb() {
        let doc = json!({ "imdb_id": "", "tvdb_id": 77 });
        let ext = parse_external_ids(&doc);
        assert_eq!(ext.imdb_id, None);
        assert_eq!(ext.tvdb_id, Some(77));
    }

    #[test]
    fn external_ids_missing_both_yields_default() {
        let doc = json!({ "page": 1 });
        assert_eq!(parse_external_ids(&doc), ExternalIds::default());
    }

    #[test]
    fn movie_certification_picks_us_nonempty() {
        // The US block lists several release types; only the theatrical one
        // carries a certification. The first non-empty one must win, and a
        // non-US block (GB) must be ignored.
        let doc = json!({
            "id": 550,
            "results": [
                { "iso_3166_1": "GB", "release_dates": [ { "certification": "18", "type": 3 } ] },
                { "iso_3166_1": "US", "release_dates": [
                    { "certification": "", "type": 1 },
                    { "certification": "R", "type": 3 }
                ] }
            ]
        });
        assert_eq!(parse_movie_certification(&doc).as_deref(), Some("R"));
    }

    #[test]
    fn movie_certification_absent_us_yields_none() {
        // No US block at all, and an all-blank US block, both yield None so the
        // column stays NULL rather than storing an empty string.
        let no_us = json!({ "id": 1, "results": [
            { "iso_3166_1": "FR", "release_dates": [ { "certification": "12" } ] }
        ] });
        assert_eq!(parse_movie_certification(&no_us), None);

        let blank_us = json!({ "id": 1, "results": [
            { "iso_3166_1": "US", "release_dates": [ { "certification": "" } ] }
        ] });
        assert_eq!(parse_movie_certification(&blank_us), None);

        assert_eq!(parse_movie_certification(&json!({ "id": 1 })), None);
    }

    #[test]
    fn tv_content_rating_picks_us() {
        let doc = json!({
            "id": 1396,
            "results": [
                { "iso_3166_1": "AU", "rating": "MA15+" },
                { "iso_3166_1": "US", "rating": "TV-MA" }
            ]
        });
        assert_eq!(parse_tv_content_rating(&doc).as_deref(), Some("TV-MA"));
    }

    #[test]
    fn tv_content_rating_absent_or_blank_us_yields_none() {
        let blank = json!({ "results": [ { "iso_3166_1": "US", "rating": "" } ] });
        assert_eq!(parse_tv_content_rating(&blank), None);

        let no_us = json!({ "results": [ { "iso_3166_1": "JP", "rating": "G" } ] });
        assert_eq!(parse_tv_content_rating(&no_us), None);

        assert_eq!(parse_tv_content_rating(&json!({ "id": 1 })), None);
    }

    #[test]
    fn search_response_leaves_content_rating_unfilled() {
        // The search endpoints never carry a certification; parse_one must
        // default it to None so match_with's follow-up request is the only
        // source of a rating (never a stale/blank guess from the search hit).
        let doc = json!({
            "results": [ { "id": 550, "title": "Fight Club", "release_date": "1999-10-15" } ]
        });
        let m = parse_search_response(&doc, true, "Fight Club", None).expect("a match");
        assert_eq!(m.content_rating, None);
    }

    #[test]
    fn episode_response_parses_name_and_air_date() {
        let doc = json!({ "name": "Pilot", "air_date": "2008-01-20" });
        let ep = parse_episode_response(&doc).expect("expected an episode");
        assert_eq!(ep.title.as_deref(), Some("Pilot"));
        assert_eq!(ep.air_date.as_deref(), Some("2008-01-20"));
    }

    #[test]
    fn episode_response_partial_still_some() {
        let doc = json!({ "name": "Only Title", "air_date": "" });
        let ep = parse_episode_response(&doc).expect("expected an episode");
        assert_eq!(ep.title.as_deref(), Some("Only Title"));
        assert_eq!(ep.air_date, None);
    }

    #[test]
    fn episode_response_empty_yields_none() {
        let doc = json!({ "name": "", "air_date": "" });
        assert_eq!(parse_episode_response(&doc), None);
        assert_eq!(parse_episode_response(&json!({ "id": 1 })), None);
    }

    #[test]
    fn episode_zero_is_never_lookupable() {
        // E0 does not exist on TMDB; S0 ("Specials") does. The guard is what
        // stops the backfill pass from re-firing an identical doomed lookup
        // for every unnumbered-special file on every scan.
        assert!(!episode_lookupable(0, 0));
        assert!(!episode_lookupable(3, 0));
        assert!(!episode_lookupable(-1, 5));
        assert!(episode_lookupable(0, 1)); // real special
        assert!(episode_lookupable(5, 10));
    }

    #[test]
    fn empty_results_yields_none() {
        let doc = json!({ "results": [] });
        assert_eq!(parse_search_response(&doc, true, "Anything", None), None);
    }

    #[test]
    fn missing_results_key_yields_none() {
        let doc = json!({ "page": 1 });
        assert_eq!(parse_search_response(&doc, true, "Anything", None), None);
    }

    #[test]
    fn missing_id_yields_none() {
        let doc = json!({ "results": [ { "title": "No Id" } ] });
        assert_eq!(parse_search_response(&doc, true, "No Id", None), None);
    }

    #[test]
    fn missing_title_yields_none() {
        let doc = json!({ "results": [ { "id": 5, "release_date": "1999-01-01" } ] });
        assert_eq!(parse_search_response(&doc, true, "Anything", None), None);
    }

    #[test]
    fn missing_date_yields_match_with_no_year() {
        let doc = json!({ "results": [ { "id": 7, "title": "Dateless" } ] });
        let m = parse_search_response(&doc, true, "Dateless", None).expect("expected a match");
        assert_eq!(m.tmdb_id, 7);
        assert_eq!(m.year, None);
    }

    #[test]
    fn malformed_date_yields_no_year() {
        let doc = json!({ "results": [ { "id": 8, "title": "Short", "release_date": "20" } ] });
        let m = parse_search_response(&doc, true, "Short", None).expect("expected a match");
        assert_eq!(m.year, None);
    }

    #[test]
    fn rejects_zero_overlap_top_result() {
        // TMDB returned a confident top hit that shares no word with the query.
        // The old `results[0]` path would have stored it; the gate rejects it so
        // the scanner keeps the filename-derived title instead.
        let doc = json!({
            "results": [ { "id": 99, "title": "Completely Unrelated Film",
                           "release_date": "2010-01-01" } ]
        });
        assert_eq!(
            parse_search_response(&doc, true, "Interstellar", None),
            None
        );
    }

    #[test]
    fn picks_best_title_match_not_just_first() {
        // results[0] only partially overlaps; results[1] is an exact subset of
        // the query and must win over TMDB's ordering.
        let doc = json!({
            "results": [
                { "id": 1, "title": "Batman & Robin", "release_date": "1997-06-20" },
                { "id": 2, "title": "Batman Begins", "release_date": "2005-06-15" }
            ]
        });
        let m = parse_search_response(&doc, true, "Batman Begins", None).expect("expected a match");
        assert_eq!(m.tmdb_id, 2);
    }

    #[test]
    fn keeps_fuzzy_subset_match() {
        // A short filename title that is a subset of the canonical title must
        // still match — the gate protects recall, it does not tighten it.
        let doc = json!({
            "results": [ { "id": 268, "title": "Batman Begins", "release_date": "2005-06-15" } ]
        });
        let m = parse_search_response(&doc, true, "Batman", None).expect("expected a match");
        assert_eq!(m.tmdb_id, 268);
    }

    #[test]
    fn empty_query_falls_back_to_first_valid() {
        // A token-less query (nothing to score) defers to TMDB's ranking rather
        // than rejecting everything.
        let doc = json!({
            "results": [ { "id": 5, "title": "Something", "release_date": "2001-01-01" } ]
        });
        let m = parse_search_response(&doc, true, "   ", None).expect("expected a match");
        assert_eq!(m.tmdb_id, 5);
    }

    #[test]
    fn remake_year_beats_popularity_tie() {
        // The live "Aladdin (2019)" failure: both films title-score 1.0, TMDB
        // ranks the 1992 original first, and the popularity tiebreak swallowed
        // the remake into the original's row. The year guard must pick 2019.
        let doc = json!({
            "results": [
                { "id": 812, "title": "Aladdin", "release_date": "1992-11-25" },
                { "id": 420817, "title": "Aladdin", "release_date": "2019-05-22" }
            ]
        });
        let m = parse_search_response(&doc, true, "Aladdin", Some(2019)).expect("expected 2019");
        assert_eq!(m.tmdb_id, 420817);
    }

    #[test]
    fn subset_title_cannot_steal_across_eras() {
        // The live "Spirited (2022)" failure: "spirited" is a token subset of
        // "Spirited Away" (score 1.0 both ways), so the more popular 2001 film
        // stole the match. With the year known, the wrong era is rejected.
        let doc = json!({
            "results": [
                { "id": 129, "title": "Spirited Away", "release_date": "2001-07-20" },
                { "id": 632856, "title": "Spirited", "release_date": "2022-11-10" }
            ]
        });
        let m = parse_search_response(&doc, true, "Spirited", Some(2022)).expect("expected 2022");
        assert_eq!(m.tmdb_id, 632856);
    }

    #[test]
    fn year_off_by_one_is_tolerated() {
        // Festival vs wide release: a folder labeled one year off must still
        // enrich (the strict primary_release_year request is retried without
        // the constraint; the parse-side guard allows ±1).
        let doc = json!({
            "results": [ { "id": 7, "title": "Some Film", "release_date": "2018-12-30" } ]
        });
        let m = parse_search_response(&doc, true, "Some Film", Some(2019)).expect("±1 must pass");
        assert_eq!(m.tmdb_id, 7);
    }

    #[test]
    fn wrong_era_with_no_alternative_yields_none() {
        // Better no enrichment (filename-derived row) than the wrong film.
        let doc = json!({
            "results": [ { "id": 8587, "title": "The Lion King", "release_date": "1994-06-15" } ]
        });
        assert_eq!(
            parse_search_response(&doc, true, "The Lion King", Some(2019)),
            None
        );
    }

    #[test]
    fn dateless_candidate_passes_year_guard() {
        // A candidate with no release_date cannot be year-checked; keep it
        // (conservative) rather than dropping enrichment entirely.
        let doc = json!({
            "results": [ { "id": 11, "title": "Obscure Film" } ]
        });
        let m = parse_search_response(&doc, true, "Obscure Film", Some(2019))
            .expect("dateless candidate must survive");
        assert_eq!(m.tmdb_id, 11);
    }

    #[test]
    fn v4_token_rides_authorization_header_not_url() {
        // A v4 Read Access Token (JWT) must NEVER appear in the URL — reqwest
        // errors Display the URL (incl. query) and get logged verbatim.
        let token = "eyJhbGciOiJIUzI1NiJ9.fake.token";
        let c = TmdbClient::new(Some(token.into()));
        let req = c
            .authed_get(&c.search_movie_url(), token)
            .query(&[("query", "Heat")])
            .build()
            .unwrap();
        assert!(
            !req.url().as_str().contains("eyJ"),
            "token leaked into URL: {}",
            req.url()
        );
        let auth = req
            .headers()
            .get("authorization")
            .expect("Bearer header must be set")
            .to_str()
            .unwrap();
        assert_eq!(auth, format!("Bearer {token}"));
    }

    #[test]
    fn v3_key_rides_query_param_without_bearer() {
        // TMDB does not accept v3 keys as Bearer, so a classic key keeps the
        // api_key query param (log redaction handles the leak vector instead).
        let key = "0123456789abcdef0123456789abcdef";
        let c = TmdbClient::new(Some(key.into()));
        let req = c.authed_get(&c.search_movie_url(), key).build().unwrap();
        assert!(req.url().query().unwrap().contains("api_key="));
        assert!(req.headers().get("authorization").is_none());
    }

    #[test]
    fn retry_after_parses_seconds_and_caps() {
        use emerald_fetch::header::{HeaderMap, HeaderValue, RETRY_AFTER};

        let mut h = HeaderMap::new();
        h.insert(RETRY_AFTER, HeaderValue::from_static("3"));
        assert_eq!(retry_after_duration(&h), Duration::from_secs(3));

        // Hostile/huge value is clamped to the hard cap.
        let mut h = HeaderMap::new();
        h.insert(RETRY_AFTER, HeaderValue::from_static("9999"));
        assert_eq!(
            retry_after_duration(&h),
            Duration::from_secs(MAX_RETRY_AFTER_SECS)
        );
    }

    #[test]
    fn retry_after_missing_or_unparseable_falls_back_to_one_second() {
        use emerald_fetch::header::{HeaderMap, HeaderValue, RETRY_AFTER};

        // Absent header → 1s default back-off.
        let h = HeaderMap::new();
        assert_eq!(retry_after_duration(&h), Duration::from_secs(1));

        // HTTP-date form (not delta-seconds) is unparseable here → 1s default.
        let mut h = HeaderMap::new();
        h.insert(
            RETRY_AFTER,
            HeaderValue::from_static("Wed, 21 Oct 2015 07:28:00 GMT"),
        );
        assert_eq!(retry_after_duration(&h), Duration::from_secs(1));
    }

    /// Crit-3 measurement: corpus-driven matcher-accuracy eval. Drives the pure
    /// `parse_search_response` selection logic over a labeled fixture set of
    /// real-world failure modes (remake collapse, token-subset traps, year
    /// off-by-one, fuzzy-legit, zero-overlap rejection, TV) and asserts a
    /// measured accuracy floor. Hermetic — no network, no TMDB key. Raise the
    /// floor when the matcher improves; never lower it to paper over a
    /// regression.
    #[test]
    fn tmdb_match_accuracy_eval() {
        #[derive(serde::Deserialize)]
        struct Case {
            name: String,
            is_movie: bool,
            query_title: String,
            query_year: Option<i64>,
            expected_tmdb_id: Option<i64>,
            results: serde_json::Value,
            /// A case the matcher is KNOWN not to resolve today — it documents a
            /// real limitation (e.g. a filename in a film's original/romaji title
            /// vs TMDB's English `title`, or a stylized numeral like "Se7en"),
            /// i.e. the "language filter absent" gap. Allowed to miss so the
            /// corpus stays representative instead of cherry-picked to 100%; a
            /// gap case that starts PASSING (matcher improved) simply lifts the
            /// score. Clean (non-gap) cases must always match.
            #[serde(default)]
            known_gap: bool,
        }
        let raw = include_str!("../tests/fixtures/tmdb-match-accuracy.json");
        let cases: Vec<Case> = serde_json::from_str(raw).expect("accuracy fixture parses");
        assert!(
            cases.len() >= 45,
            "corpus too small ({}) for a representative ≥95% eval",
            cases.len()
        );

        let mut correct = 0usize;
        let mut clean_misses: Vec<String> = Vec::new();
        let mut gap_misses: Vec<String> = Vec::new();
        for c in &cases {
            let doc = json!({ "results": c.results });
            let got = parse_search_response(&doc, c.is_movie, &c.query_title, c.query_year)
                .map(|m| m.tmdb_id);
            if got == c.expected_tmdb_id {
                correct += 1;
            } else {
                let line = format!(
                    "{}: expected {:?}, got {:?}",
                    c.name, c.expected_tmdb_id, got
                );
                if c.known_gap {
                    gap_misses.push(line);
                } else {
                    clean_misses.push(line);
                }
            }
        }
        let total = cases.len();
        let accuracy = correct as f64 / total as f64;
        eprintln!(
            "TMDB match accuracy: {correct}/{total} = {:.1}% ({} known-gap miss(es))",
            accuracy * 100.0,
            gap_misses.len()
        );
        for m in gap_misses.iter().chain(clean_misses.iter()) {
            eprintln!("  MISS {m}");
        }

        // Two gates. (1) Every CLEAN case must resolve — a regression on a case
        // the matcher is supposed to handle fails immediately, regardless of the
        // distributional score. (2) The whole corpus must clear the crit-3 bar
        // of ≥95% accuracy. Known-gap cases are permitted to miss under (2) but
        // are still reported, so the documented limitation stays visible.
        assert!(
            clean_misses.is_empty(),
            "matcher regressed on case(s) it must handle:\n{}",
            clean_misses.join("\n")
        );
        const ACCURACY_FLOOR: f64 = 0.95; // M3 crit-3 success criterion
        assert!(
            accuracy >= ACCURACY_FLOOR,
            "TMDB match accuracy {:.1}% fell below the {:.0}% crit-3 floor:\n{}",
            accuracy * 100.0,
            ACCURACY_FLOOR * 100.0,
            gap_misses.join("\n")
        );
    }

    #[test]
    fn only_404_is_a_definitive_miss() {
        // 404 = the id genuinely has no such resource → safe to negcache.
        assert!(status_is_definitive_miss(
            emerald_fetch::StatusCode::NOT_FOUND
        ));
        // Every transient/gateway/rate-limit status must NOT burn the budget.
        for s in [
            emerald_fetch::StatusCode::BAD_GATEWAY,
            emerald_fetch::StatusCode::SERVICE_UNAVAILABLE,
            emerald_fetch::StatusCode::GATEWAY_TIMEOUT,
            emerald_fetch::StatusCode::INTERNAL_SERVER_ERROR,
            emerald_fetch::StatusCode::TOO_MANY_REQUESTS,
            emerald_fetch::StatusCode::FORBIDDEN,
        ] {
            assert!(
                !status_is_definitive_miss(s),
                "status {s} must be transient"
            );
        }
    }

    #[tokio::test]
    async fn content_rating_502_is_transient_404_is_definitive_200_empty_is_definitive() {
        // A 5xx gateway blip must be Transient (retryable); a 404 and a 200 with
        // no US block must both be a DefinitiveMiss (safe to negcache).
        let stub = stub::StubServer::start(|path| {
            if path.contains("/movie/1/") {
                (502, "{}".to_string())
            } else if path.contains("/movie/2/") {
                (404, "{}".to_string())
            } else {
                // 200 with an empty results array → no US certification.
                (200, r#"{"results":[]}"#.to_string())
            }
        });
        let c = TmdbClient::with_base(Some("k".into()), stub.base.clone());
        assert_eq!(c.movie_content_rating(1).await, TmdbFetch::Transient);
        assert_eq!(c.movie_content_rating(2).await, TmdbFetch::DefinitiveMiss);
        assert_eq!(c.movie_content_rating(3).await, TmdbFetch::DefinitiveMiss);
    }

    #[tokio::test]
    async fn neither_kind_of_key_goes_to_a_redirect() {
        // A v3 key would travel in the Referer (the URL before the redirect).
        for key in ["v3-key", "eyJ.v4.token"] {
            let (base, caught) = crate::routes::testsupport::redirect_trap().await;
            let c = TmdbClient::with_base(Some(key.into()), base);
            assert_eq!(c.movie_content_rating(1).await, TmdbFetch::Transient);
            assert_eq!(*caught.lock().unwrap(), Vec::<String>::new());
        }
    }

    #[tokio::test]
    async fn keyless_content_rating_is_transient_not_definitive() {
        // A keyless deploy window must NOT stamp the negcache (Transient), so a
        // real rating is not permanently suppressed once the key returns.
        let c = TmdbClient::new(None);
        assert_eq!(c.movie_content_rating(550).await, TmdbFetch::Transient);
    }

    #[tokio::test]
    async fn episode_502_is_transient_404_is_definitive() {
        let stub = stub::StubServer::start(|path| {
            if path.contains("/episode/1") {
                (502, "{}".to_string())
            } else {
                (404, "{}".to_string())
            }
        });
        let c = TmdbClient::with_base(Some("k".into()), stub.base.clone());
        assert_eq!(c.episode(100, 1, 1).await, TmdbFetch::Transient);
        assert_eq!(c.episode(100, 1, 2).await, TmdbFetch::DefinitiveMiss);
        // S0E0 short-circuits to a definitive miss with no request at all.
        assert_eq!(c.episode(100, 0, 0).await, TmdbFetch::DefinitiveMiss);
    }
}

/// Test-only in-process HTTP stub for the TMDB API base, shared by the tmdb and
/// scanner test modules. Records every request path so a test can assert an
/// exact call count (the steady-state "zero requests on the second pass" gate)
/// and returns a caller-chosen `(status, body)` per path (the transient-vs-
/// definitive negcache gates). Never compiled into release.
#[cfg(test)]
pub(crate) mod stub {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    pub(crate) struct StubServer {
        /// `http://127.0.0.1:PORT/3` — hand straight to [`super::TmdbClient::with_base`].
        pub base: String,
        hits: Arc<Mutex<Vec<String>>>,
    }

    impl StubServer {
        /// Spawn a blocking HTTP/1.1 stub on an ephemeral loopback port. `handler`
        /// maps a request path (with query) to `(status, json_body)`. Each
        /// response carries `Connection: close` so reqwest opens a fresh
        /// connection per request, keeping the recorded path list an accurate
        /// call count. The accept thread is detached; tests are short-lived so it
        /// dies with the process.
        pub fn start<F>(handler: F) -> Self
        where
            F: Fn(&str) -> (u16, String) + Send + 'static,
        {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback stub");
            let addr = listener.local_addr().expect("stub local_addr");
            let hits: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
            let hits_thread = Arc::clone(&hits);
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { continue };
                    let mut buf = [0u8; 8192];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("/")
                        .to_string();
                    let (status, body) = handler(&path);
                    hits_thread.lock().unwrap().push(path);
                    let resp = format!(
                        "HTTP/1.1 {status} STATUS\r\nContent-Type: application/json\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.flush();
                }
            });
            StubServer {
                base: format!("http://{addr}/3"),
                hits,
            }
        }

        /// Every request path recorded so far.
        pub fn hits(&self) -> Vec<String> {
            self.hits.lock().unwrap().clone()
        }

        /// How many recorded request paths contain `needle`.
        pub fn hit_count_containing(&self, needle: &str) -> usize {
            self.hits().iter().filter(|p| p.contains(needle)).count()
        }

        /// Total recorded requests.
        pub fn total_hits(&self) -> usize {
            self.hits().len()
        }
    }
}
