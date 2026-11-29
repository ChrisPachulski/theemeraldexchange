//! TMDB episode groups: other season orders for one TMDB series.
//!
//! Sonarr (and so the files on disk) numbers a show the way TheTVDB does.
//! For most shows TMDB's own seasons are the same, but not for all: One
//! Piece is 61, 16, 14, ... episodes per season on TMDB and 8, 22, 17, ... on
//! TVDB, so "season 3, episode 1" on TMDB is a different episode, and TMDB's
//! own season 15 is not TVDB's. TMDB carries the TVDB numbering as an
//! episode group named "TVDB Order" (type 1, original air date). Each group
//! is one season; each of its episodes is a TMDB episode with its own
//! `season_number`/`episode_number` plus name, air date and still, so the
//! group maps a TVDB `(season, episode)` onto TMDB with no further request.
//!
//! The rule, shared by media-core's episode enrichment and the gateway's
//! stills route: the series' one type-1 group whose name says "TVDB" is the
//! TVDB order. None, or two, is "no TVDB order". The parsing here is pure;
//! callers fetch `/tv/{id}/episode_groups` and `/tv/episode_group/{id}`
//! with their own HTTP clients and credentials.

use serde_json::Value;

/// One episode of a group, numbered the group's way: `season` is the
/// group's `order`, `episode` its 1-based position in that group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupEpisode {
    pub season: i64,
    pub episode: i64,
    pub tmdb_season: i64,
    pub tmdb_episode: i64,
    pub title: Option<String>,
    pub air_date: Option<String>,
    pub still_path: Option<String>,
}

/// The series' original-air-date (type 1) groups in an
/// `/tv/{id}/episode_groups` listing: `(id, is a TVDB order)`, the latter
/// when the name contains "TVDB" (any case).
pub fn air_date_groups(listing: &Value) -> Vec<(String, bool)> {
    listing
        .get("results")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|g| g.get("type").and_then(Value::as_i64) == Some(1))
        .filter_map(|g| {
            let id = g.get("id").and_then(Value::as_str)?;
            let tvdb = g
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(|n| n.to_ascii_lowercase().contains("tvdb"));
            Some((id.to_string(), tvdb))
        })
        .collect()
}

/// The id of the series' TVDB order in an `/tv/{id}/episode_groups`
/// listing: its only type-1 group whose name contains "TVDB" (any case).
pub fn tvdb_order_id(listing: &Value) -> Option<String> {
    let mut ids = air_date_groups(listing)
        .into_iter()
        .filter(|(_, tvdb)| *tvdb)
        .map(|(id, _)| id);
    match (ids.next(), ids.next()) {
        (Some(id), None) => Some(id),
        _ => None,
    }
}

/// The series' other air-date groups ([`air_date_groups`] not named TVDB).
pub fn other_order_ids(listing: &Value) -> Vec<String> {
    air_date_groups(listing)
        .into_iter()
        .filter(|(_, tvdb)| !*tvdb)
        .map(|(id, _)| id)
        .collect()
}

/// `true` when the group only extends TMDB's own numbering: every group
/// season TMDB has itself (`own_seasons`) is that TMDB season, episode for
/// episode ([`season_is_own`]). Such a group can only number episodes
/// TMDB's own seasons have no slot for (Dragon Ball: one TMDB season of
/// 153 episodes, six TVDB seasons). A group that re-cuts a season TMDB
/// has (Downton Abbey's "Chronological" puts documentaries inside series 4
/// and 5) is not trusted for that show.
pub fn keeps_own_seasons(episodes: &[GroupEpisode], own_seasons: &[i64]) -> bool {
    own_seasons.iter().all(|s| season_is_own(episodes, *s))
}

/// Every regular-season episode of an `/tv/episode_group/{id}` document,
/// in group order. Specials (order 0) are left out: TVDB's and TMDB's
/// specials are numbered independently.
pub fn group_episodes(doc: &Value) -> Vec<GroupEpisode> {
    let text = |v: &Value, key: &str| {
        v.get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let mut out = Vec::new();
    for group in doc
        .get("groups")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(season) = group
            .get("order")
            .and_then(Value::as_i64)
            .filter(|s| *s > 0)
        else {
            continue;
        };
        let mut episodes: Vec<&Value> = group
            .get("episodes")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .collect();
        episodes.sort_by_key(|e| e.get("order").and_then(Value::as_i64).unwrap_or(i64::MAX));
        for (position, e) in episodes.into_iter().enumerate() {
            let (Some(tmdb_season), Some(tmdb_episode)) = (
                e.get("season_number").and_then(Value::as_i64),
                e.get("episode_number").and_then(Value::as_i64),
            ) else {
                continue;
            };
            out.push(GroupEpisode {
                season,
                episode: position as i64 + 1,
                tmdb_season,
                tmdb_episode,
                title: text(e, "name"),
                air_date: text(e, "air_date"),
                still_path: text(e, "still_path").filter(|p| p.starts_with('/')),
            });
        }
    }
    out
}

/// `true` when the group numbers every one of `season`'s episodes exactly
/// as TMDB's own season does: the group adds nothing for that season.
pub fn season_is_own(episodes: &[GroupEpisode], season: i64) -> bool {
    episodes
        .iter()
        .filter(|e| e.season == season)
        .all(|e| (e.tmdb_season, e.tmdb_episode) == (e.season, e.episode))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_tvdb_order_is_the_only_air_date_group_named_tvdb() {
        let listing = |groups: Value| json!({ "results": groups });
        let one = listing(json!([
            {"id": "wiki", "type": 1, "name": "Wikipedia Seasons"},
            {"id": "tvdb", "type": 1, "name": "TVDB Order"},
            {"id": "arcs", "type": 5, "name": "TVDB story arcs"},
        ]));
        assert_eq!(tvdb_order_id(&one).as_deref(), Some("tvdb"));
        let two = listing(json!([
            {"id": "a", "type": 1, "name": "TVDB Order"},
            {"id": "b", "type": 1, "name": "tvdb order (fixed)"},
        ]));
        assert_eq!(tvdb_order_id(&two), None, "two candidates: no TVDB order");
        let none = listing(json!([{"id": "wiki", "type": 1, "name": "Wikipedia Seasons"}]));
        assert_eq!(tvdb_order_id(&none), None);
        assert_eq!(tvdb_order_id(&json!({})), None);
    }

    #[test]
    fn a_group_that_recuts_a_season_tmdb_has_does_not_keep_own_seasons() {
        let listing = json!({ "results": [
            {"id": "toei", "type": 1, "name": "Toei's Official Divisions"},
            {"id": "tvdb", "type": 1, "name": "TVDB Order"},
            {"id": "arcs", "type": 5, "name": "Arcs"},
        ]});
        assert_eq!(other_order_ids(&listing), vec!["toei".to_string()]);
        let ep = |order: i64, season: i64, number: i64| json!({"order": order, "season_number": season, "episode_number": number});
        // Dragon Ball: TMDB has season 1 only; the group's season 1 is it.
        let extends = group_episodes(&json!({ "groups": [
            {"order": 1, "episodes": [ep(0, 1, 1), ep(1, 1, 2)]},
            {"order": 2, "episodes": [ep(0, 1, 3)]},
        ]}));
        assert!(keeps_own_seasons(&extends, &[1]));
        // Downton Abbey: a documentary opens the group's series 4.
        let recut = group_episodes(&json!({ "groups": [
            {"order": 1, "episodes": [ep(0, 1, 1)]},
            {"order": 2, "episodes": [ep(0, 0, 3), ep(1, 2, 1)]},
        ]}));
        assert!(!keeps_own_seasons(&recut, &[1, 2]));
        assert!(keeps_own_seasons(&recut, &[1]));
    }

    #[test]
    fn group_episodes_are_numbered_by_their_position_in_the_group() {
        let doc = json!({ "groups": [
            {"order": 0, "episodes": [{"order": 0, "season_number": 0, "episode_number": 2}]},
            {"order": 2, "episodes": [
                {"order": 1, "season_number": 13, "episode_number": 518, "name": "Fake Luffy",
                 "air_date": "2011-10-09", "still_path": "/b.jpg"},
                {"order": 0, "season_number": 13, "episode_number": 517, "name": "",
                 "still_path": null},
            ]},
        ]});
        let eps = group_episodes(&doc);
        assert_eq!(eps.len(), 2, "specials are left out");
        assert_eq!((eps[0].season, eps[0].episode), (2, 1));
        assert_eq!((eps[0].tmdb_season, eps[0].tmdb_episode), (13, 517));
        assert_eq!(eps[0].title, None, "an empty name is no title");
        assert_eq!((eps[1].season, eps[1].episode), (2, 2));
        assert_eq!(eps[1].title.as_deref(), Some("Fake Luffy"));
        assert_eq!(eps[1].still_path.as_deref(), Some("/b.jpg"));
        assert!(!season_is_own(&eps, 2));
        let own = group_episodes(&json!({ "groups": [
            {"order": 1, "episodes": [{"order": 0, "season_number": 1, "episode_number": 1}]},
        ]}));
        assert!(season_is_own(&own, 1));
    }
}
