//! Split TMDB shows: one TVDB series that TMDB carries as several entries.
//!
//! Sonarr (and so the files on disk) numbers a show the way TheTVDB does. For
//! a few long-running shows TMDB splits that one series into consecutive
//! entries with the same name: The Great British Bake Off is TVDB 184871 with
//! UK series 1-17, while TMDB has 34549 (BBC, 2010-2016, 7 seasons) and 87012
//! (Channel 4, 2017-, 10 seasons, season 1 = UK series 8). Matching the local
//! show to either entry and asking it for "season N" labels every season from
//! the wrong series, and the seasons past the entry's end get nothing.
//!
//! The rule, shared by media-core's episode enrichment and the gateway's
//! stills route: when the local season numbers extend past the matched TMDB
//! entry, gather the TMDB entries with the same normalized name and an origin
//! country in common, keep those that belong to the same TVDB series (no TVDB
//! id, or the anchor's), order them by first air date and chain them: seasons
//! 1..n1 from the earliest, n1+1.. from the next, offset by the earlier
//! entries' regular-season counts (specials excluded). The chain is used only
//! when it is unambiguous: the earliest entry carries the anchor TVDB id, the
//! entries' air dates do not overlap, every entry numbers its regular seasons
//! 1..n, and the chained total covers the local max season. Anything else is
//! "no chain" and callers keep the matched entry's own numbering.
//!
//! The decision itself ([`resolve_chain`]) is pure; [`resolve`] issues the
//! TMDB requests through a caller-supplied fetch so both crates use their own
//! HTTP clients and credentials.

use std::future::Future;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::tmdb::TmdbFetch;

/// At most this many same-name entries besides the matched one are fetched.
/// More than that is not a split show but a crowded name; no chain.
pub const MAX_SPLIT_CANDIDATES: usize = 4;

/// One TMDB TV entry, as read from `/tv/{id}?append_to_response=external_ids`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SplitEntry {
    pub tmdb_id: i64,
    pub name: String,
    pub original_name: Option<String>,
    pub origin_country: Vec<String>,
    pub first_air_date: Option<String>,
    pub last_air_date: Option<String>,
    /// `n` when the entry's regular seasons are numbered exactly 1..n;
    /// `None` when they are missing or have gaps (an entry like that cannot
    /// be offset safely).
    pub regular_seasons: Option<i64>,
    pub tvdb_id: Option<i64>,
}

impl SplitEntry {
    /// Parse a TMDB TV details document; `None` without an id or a name.
    pub fn from_details(doc: &Value) -> Option<Self> {
        let tmdb_id = doc.get("id")?.as_i64()?;
        let name = non_empty(doc.get("name"))?;
        let mut numbers: Vec<i64> = doc
            .get("seasons")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|s| s.get("season_number").and_then(Value::as_i64))
            .filter(|n| *n >= 1)
            .collect();
        numbers.sort_unstable();
        numbers.dedup();
        let contiguous = numbers.iter().zip(1..).all(|(n, want)| *n == want);
        let regular_seasons = (contiguous && !numbers.is_empty()).then_some(numbers.len() as i64);
        let tvdb_id = doc
            .pointer("/external_ids/tvdb_id")
            .and_then(Value::as_i64)
            .filter(|id| *id > 0);
        Some(SplitEntry {
            tmdb_id,
            name,
            original_name: non_empty(doc.get("original_name")),
            origin_country: countries(doc),
            first_air_date: non_empty(doc.get("first_air_date")),
            last_air_date: non_empty(doc.get("last_air_date")),
            regular_seasons,
            tvdb_id,
        })
    }
}

/// One entry of a chain: local seasons from `first_season` on live in
/// `tmdb_id`, starting at its season 1. The last link is open-ended, so a
/// new season of the latest entry needs no new chain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChainLink {
    pub tmdb_id: i64,
    pub first_season: i64,
}

/// The local-to-TMDB season mapping of a split show, earliest entry first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SplitChain {
    pub links: Vec<ChainLink>,
}

impl SplitChain {
    /// Local `(season, episode)` to `(tmdb_id, season, episode)`. `None` for
    /// specials (season 0) and anything below, which stay with the matched
    /// entry's own numbering.
    pub fn map(&self, season: i64, episode: i64) -> Option<(i64, i64, i64)> {
        if season < 1 {
            return None;
        }
        let link = self.links.iter().rev().find(|l| l.first_season <= season)?;
        Some((link.tmdb_id, season - link.first_season + 1, episode))
    }

    /// Whether `tmdb_id` is one of the chained entries.
    pub fn contains(&self, tmdb_id: i64) -> bool {
        self.links.iter().any(|l| l.tmdb_id == tmdb_id)
    }
}

/// Lowercased alphanumeric words joined by one space: "The Great British
/// Bake Off" and "the great british bake-off" compare equal.
pub fn normalized_name(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect::<String>()
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn non_empty(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn countries(doc: &Value) -> Vec<String> {
    doc.get("origin_country")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_ascii_uppercase)
        .collect()
}

/// Same normalized name (or original name) and at least one origin country
/// in common. No country on either side is never a match.
fn same_show(name: &str, original: Option<&str>, countries: &[String], other: &SplitEntry) -> bool {
    let named = normalized_name(name) == normalized_name(&other.name)
        || matches!(
            (original, other.original_name.as_deref()),
            (Some(a), Some(b)) if normalized_name(a) == normalized_name(b)
        );
    named && countries.iter().any(|c| other.origin_country.contains(c))
}

/// The ids in a `/search/tv` response that could be other parts of
/// `matched`: same normalized name, a shared origin country, not `matched`.
pub fn search_candidates(search: &Value, matched: &SplitEntry) -> Vec<i64> {
    let mut ids = Vec::new();
    for r in search
        .get("results")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(id) = r.get("id").and_then(Value::as_i64) else {
            continue;
        };
        let Some(name) = non_empty(r.get("name")) else {
            continue;
        };
        let original = non_empty(r.get("original_name"));
        if id != matched.tmdb_id
            && !ids.contains(&id)
            && same_show(&name, original.as_deref(), &countries(r), matched)
        {
            ids.push(id);
        }
    }
    ids
}

/// The chain for a local show matched to `matched` whose seasons run up to
/// `local_max_season`, given the other same-name entries `others`, or
/// `None` when the show is not split or the split is ambiguous.
///
/// `local_tvdb` is the TVDB id the local show is known by, when known; else
/// the anchor is the matched entry's TVDB id, else the only TVDB id among the
/// candidates. An entry carrying a different TVDB id is a different TVDB
/// series (Doctor Who 1963/2005/2023) and never joins the chain.
pub fn resolve_chain(
    matched: &SplitEntry,
    others: &[SplitEntry],
    local_tvdb: Option<i64>,
    local_max_season: i64,
) -> Option<SplitChain> {
    let own = matched.regular_seasons?;
    if local_max_season <= own {
        return None;
    }
    if let (Some(local), Some(m)) = (local_tvdb, matched.tvdb_id)
        && local != m
    {
        return None;
    }
    let same: Vec<&SplitEntry> = others
        .iter()
        .filter(|o| o.tmdb_id != matched.tmdb_id)
        .filter(|o| {
            same_show(
                &matched.name,
                matched.original_name.as_deref(),
                &matched.origin_country,
                o,
            )
        })
        .collect();
    let anchor = match local_tvdb.or(matched.tvdb_id) {
        Some(id) => id,
        None => {
            let mut ids: Vec<i64> = same.iter().filter_map(|o| o.tvdb_id).collect();
            ids.sort_unstable();
            ids.dedup();
            match ids.as_slice() {
                [only] => *only,
                _ => return None,
            }
        }
    };
    let mut chain: Vec<&SplitEntry> = std::iter::once(matched)
        .chain(
            same.into_iter()
                .filter(|o| o.tvdb_id.is_none_or(|t| t == anchor)),
        )
        .collect();
    // Every entry must be placeable: a first air date and 1..n seasons.
    if chain
        .iter()
        .any(|e| e.first_air_date.is_none() || e.regular_seasons.is_none())
    {
        return None;
    }
    chain.sort_by(|a, b| a.first_air_date.cmp(&b.first_air_date));
    // The TVDB series starts where the entry TVDB knows it by starts.
    if chain[0].tvdb_id != Some(anchor) {
        return None;
    }
    for pair in chain.windows(2) {
        // Same-day starts or overlapping runs are not one series in sequence.
        match (&pair[0].last_air_date, &pair[1].first_air_date) {
            (Some(end), Some(start)) if end < start => {}
            _ => return None,
        }
    }
    let total: i64 = chain.iter().filter_map(|e| e.regular_seasons).sum();
    if chain.len() < 2 || total < local_max_season {
        return None;
    }
    let mut links = Vec::with_capacity(chain.len());
    let mut first_season = 1;
    for e in &chain {
        links.push(ChainLink {
            tmdb_id: e.tmdb_id,
            first_season,
        });
        first_season += e.regular_seasons.unwrap_or(0);
    }
    Some(SplitChain { links })
}

/// Fetch what [`resolve_chain`] needs and run it. `fetch(path, query)` GETs a
/// TMDB API path (`/tv/34549`, `/search/tv`) with the caller's credential:
/// `Found` for a parsed 2xx body, `DefinitiveMiss` for a 404, `Transient`
/// for anything else.
///
/// `Found(Some)` is a chain to apply, `Found(None)` a definitive "keep the
/// matched entry's numbering", `Transient` a failure to retry later. The
/// matched entry's details are the only request unless its seasons fall short
/// of `local_max_season`; then one search and at most
/// [`MAX_SPLIT_CANDIDATES`] more details.
pub async fn resolve<F, Fut>(
    fetch: F,
    matched_id: i64,
    local_tvdb: Option<i64>,
    local_max_season: i64,
) -> TmdbFetch<Option<SplitChain>>
where
    F: Fn(String, Vec<(&'static str, String)>) -> Fut,
    Fut: Future<Output = TmdbFetch<Value>>,
{
    let details = |id: i64| {
        fetch(
            format!("/tv/{id}"),
            vec![("append_to_response", "external_ids".to_string())],
        )
    };
    let matched = match details(matched_id).await {
        TmdbFetch::Found(doc) => match SplitEntry::from_details(&doc) {
            Some(e) => e,
            None => return TmdbFetch::Found(None),
        },
        TmdbFetch::DefinitiveMiss => return TmdbFetch::Found(None),
        TmdbFetch::Transient => return TmdbFetch::Transient,
    };
    if matched
        .regular_seasons
        .is_none_or(|own| local_max_season <= own)
    {
        return TmdbFetch::Found(None);
    }
    let search = match fetch(
        "/search/tv".to_string(),
        vec![("query", matched.name.clone())],
    )
    .await
    {
        TmdbFetch::Found(doc) => doc,
        TmdbFetch::DefinitiveMiss => return TmdbFetch::Found(None),
        TmdbFetch::Transient => return TmdbFetch::Transient,
    };
    let ids = search_candidates(&search, &matched);
    if ids.is_empty() || ids.len() > MAX_SPLIT_CANDIDATES {
        return TmdbFetch::Found(None);
    }
    let mut others = Vec::with_capacity(ids.len());
    for id in ids {
        match details(id).await {
            TmdbFetch::Found(doc) => others.extend(SplitEntry::from_details(&doc)),
            TmdbFetch::DefinitiveMiss => {}
            TmdbFetch::Transient => return TmdbFetch::Transient,
        }
    }
    TmdbFetch::Found(resolve_chain(
        &matched,
        &others,
        local_tvdb,
        local_max_season,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Mutex;

    /// Real TMDB responses for The Great British Bake Off (split) and Doctor
    /// Who (not split), captured 2026-11-28; see the fixture's `_source`.
    fn fixture() -> Value {
        serde_json::from_str(include_str!("../tests/fixtures/tmdb-split-shows.json"))
            .expect("split-show fixture parses")
    }

    fn entry(fx: &Value, id: i64) -> SplitEntry {
        SplitEntry::from_details(&fx["details"][id.to_string()]).expect("fixture entry parses")
    }

    const BBC: i64 = 34549;
    const C4: i64 = 87012;
    const BAKE_OFF_TVDB: i64 = 184871;

    #[test]
    fn details_parse_regular_seasons_without_specials() {
        let fx = fixture();
        let bbc = entry(&fx, BBC);
        let c4 = entry(&fx, C4);
        assert_eq!(bbc.regular_seasons, Some(7));
        assert_eq!(c4.regular_seasons, Some(10));
        assert_eq!(bbc.tvdb_id, Some(BAKE_OFF_TVDB));
        assert_eq!(c4.tvdb_id, None);
        assert_eq!(bbc.origin_country, vec!["GB".to_string()]);
        // The real split: 7 + 10 = 17, UK series 1-17 on TVDB.
        assert_eq!(
            bbc.regular_seasons.unwrap() + c4.regular_seasons.unwrap(),
            17
        );
    }

    #[test]
    fn gapped_season_numbers_are_not_offsettable() {
        let doc = serde_json::json!({
            "id": 1, "name": "Gappy",
            "seasons": [ { "season_number": 0 }, { "season_number": 1 }, { "season_number": 3 } ]
        });
        assert_eq!(
            SplitEntry::from_details(&doc).unwrap().regular_seasons,
            None
        );
    }

    #[test]
    fn search_keeps_only_same_name_same_country_entries() {
        let fx = fixture();
        let c4 = entry(&fx, C4);
        let ids = search_candidates(&fx["search"]["The Great British Bake Off"], &c4);
        // "An Extra Slice", "Junior Bake Off" and the Quebec show are out.
        assert_eq!(ids, vec![BBC]);
    }

    #[test]
    fn bake_off_matched_to_channel_4_chains_bbc_first() {
        // media-core's case: show 181 matched 87012 with no TVDB id; the local
        // seasons run to 17.
        let fx = fixture();
        let chain = resolve_chain(&entry(&fx, C4), &[entry(&fx, BBC)], None, 17)
            .expect("Bake Off is a split show");
        assert_eq!(
            chain.links,
            vec![
                ChainLink {
                    tmdb_id: BBC,
                    first_season: 1
                },
                ChainLink {
                    tmdb_id: C4,
                    first_season: 8
                },
            ]
        );
        assert_eq!(chain.map(1, 2), Some((BBC, 1, 2)));
        assert_eq!(chain.map(7, 10), Some((BBC, 7, 10)));
        assert_eq!(chain.map(8, 1), Some((C4, 1, 1)));
        assert_eq!(chain.map(11, 1), Some((C4, 4, 1)));
        assert_eq!(chain.map(17, 10), Some((C4, 10, 10)));
        // A season beyond today's total lands in the open-ended last entry.
        assert_eq!(chain.map(18, 1), Some((C4, 11, 1)));
        // Specials keep the matched entry's own numbering.
        assert_eq!(chain.map(0, 3), None);
    }

    #[test]
    fn bake_off_matched_to_bbc_by_tvdb_chains_the_same() {
        // The stills route's case: TVDB 184871 finds 34549, season 8 asked.
        let fx = fixture();
        let chain = resolve_chain(&entry(&fx, BBC), &[entry(&fx, C4)], Some(BAKE_OFF_TVDB), 8)
            .expect("season 8 is past the BBC entry");
        assert_eq!(chain.map(8, 2), Some((C4, 1, 2)));
        assert_eq!(chain.map(3, 1), Some((BBC, 3, 1)));
    }

    #[test]
    fn seasons_within_the_matched_entry_need_no_chain() {
        let fx = fixture();
        assert_eq!(
            resolve_chain(&entry(&fx, BBC), &[entry(&fx, C4)], Some(BAKE_OFF_TVDB), 7),
            None
        );
    }

    #[test]
    fn a_chain_that_cannot_reach_the_local_max_is_not_applied() {
        let fx = fixture();
        assert_eq!(
            resolve_chain(&entry(&fx, C4), &[entry(&fx, BBC)], None, 18),
            None
        );
    }

    #[test]
    fn overlapping_air_dates_are_ambiguous() {
        let fx = fixture();
        let mut bbc = entry(&fx, BBC);
        bbc.last_air_date = Some("2018-01-01".into());
        assert_eq!(resolve_chain(&entry(&fx, C4), &[bbc], None, 17), None);
    }

    #[test]
    fn a_different_local_tvdb_id_is_not_this_series() {
        let fx = fixture();
        assert_eq!(
            resolve_chain(&entry(&fx, BBC), &[entry(&fx, C4)], Some(1), 17),
            None
        );
    }

    #[test]
    fn an_earlier_entry_without_the_anchor_tvdb_id_is_ambiguous() {
        // A same-name, id-less entry airing before the anchored one: the TVDB
        // series' season 1 is no longer certain.
        let fx = fixture();
        let mut early = entry(&fx, C4);
        early.tmdb_id = 1;
        early.first_air_date = Some("1990-01-01".into());
        early.last_air_date = Some("1995-01-01".into());
        assert_eq!(
            resolve_chain(
                &entry(&fx, BBC),
                &[entry(&fx, C4), early],
                Some(BAKE_OFF_TVDB),
                17
            ),
            None
        );
    }

    #[test]
    fn doctor_who_entries_with_their_own_tvdb_ids_never_chain() {
        // Control: 121 (1963, TVDB 76107), 57243 (2005, TVDB 78804) and 239770
        // (2024, TVDB 449991) share name and country but are three TVDB series.
        let fx = fixture();
        let dw2005 = entry(&fx, 57243);
        let others = [entry(&fx, 121), entry(&fx, 239770)];
        assert_eq!(dw2005.regular_seasons, Some(13));
        // The library's real state: seasons 1-13, inside the 2005 entry.
        assert_eq!(resolve_chain(&dw2005, &others, Some(78804), 13), None);
        // Even with seasons past 13 the other entries are other TVDB series.
        assert_eq!(resolve_chain(&dw2005, &others, Some(78804), 15), None);
        assert_eq!(resolve_chain(&dw2005, &others, None, 15), None);
    }

    /// A fetch over the fixture that records each request path.
    fn fixture_fetch(
        fx: &Value,
        calls: &Mutex<Vec<String>>,
        path: String,
        query: Vec<(&'static str, String)>,
    ) -> TmdbFetch<Value> {
        calls.lock().unwrap().push(path.clone());
        let q: HashMap<&str, String> = query.into_iter().collect();
        let hit = if let Some(id) = path.strip_prefix("/tv/") {
            fx["details"].get(id).cloned()
        } else if path == "/search/tv" {
            fx["search"].get(q["query"].as_str()).cloned()
        } else {
            None
        };
        hit.map_or(TmdbFetch::DefinitiveMiss, TmdbFetch::Found)
    }

    #[tokio::test]
    async fn resolve_fetches_and_chains_bake_off() {
        let fx = fixture();
        let calls = Mutex::new(Vec::new());
        let got = resolve(
            |p, q| std::future::ready(fixture_fetch(&fx, &calls, p, q)),
            C4,
            None,
            17,
        )
        .await;
        let TmdbFetch::Found(Some(chain)) = got else {
            panic!("expected a chain, got {got:?}");
        };
        assert_eq!(chain.map(1, 2), Some((BBC, 1, 2)));
        assert_eq!(
            *calls.lock().unwrap(),
            vec!["/tv/87012", "/search/tv", "/tv/34549"]
        );
    }

    #[tokio::test]
    async fn resolve_stops_after_one_request_when_the_seasons_fit() {
        let fx = fixture();
        let calls = Mutex::new(Vec::new());
        let got = resolve(
            |p, q| std::future::ready(fixture_fetch(&fx, &calls, p, q)),
            57243,
            Some(78804),
            13,
        )
        .await;
        assert_eq!(got, TmdbFetch::Found(None));
        assert_eq!(*calls.lock().unwrap(), vec!["/tv/57243"]);
    }

    #[tokio::test]
    async fn resolve_reports_a_transient_failure_as_transient() {
        let fx = fixture();
        let calls = Mutex::new(Vec::new());
        let got = resolve(
            |p, q| {
                std::future::ready(if p == "/search/tv" {
                    TmdbFetch::Transient
                } else {
                    fixture_fetch(&fx, &calls, p, q)
                })
            },
            C4,
            None,
            17,
        )
        .await;
        assert_eq!(got, TmdbFetch::Transient);
    }

    #[test]
    fn chain_round_trips_through_json() {
        let chain = SplitChain {
            links: vec![
                ChainLink {
                    tmdb_id: BBC,
                    first_season: 1,
                },
                ChainLink {
                    tmdb_id: C4,
                    first_season: 8,
                },
            ],
        };
        let s = serde_json::to_string(&chain).unwrap();
        assert_eq!(serde_json::from_str::<SplitChain>(&s).unwrap(), chain);
    }
}
