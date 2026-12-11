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

/// The id of the series' aired-on-TV order in an `/tv/{id}/episode_groups`
/// listing: its only type-7 ("TV") group. None, or two, is "no TV order".
/// MythBusters' scene files are numbered by its "TV" group (seasons 1-20),
/// TMDB's own seasons by year (1-16).
pub fn tv_order_id(listing: &Value) -> Option<String> {
    let mut ids = listing
        .get("results")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|g| g.get("type").and_then(Value::as_i64) == Some(7))
        .filter_map(|g| g.get("id").and_then(Value::as_str));
    match (ids.next(), ids.next()) {
        (Some(id), None) => Some(id.to_string()),
        _ => None,
    }
}

/// The one episode of `episodes` whose TMDB title stands whole in a file
/// `name` ("Mythbusters.S08E12.Hair.of.the.Dog.1080p": "Hair of the Dog").
/// A title of one word under 8 letters, or an "Episode 3" placeholder,
/// names nothing, and a title inside a longer one that also matches gives
/// way to it. With the file's "Season YYYY" folder `year`, the episode must
/// have aired that year or the year before (Sonarr files a season by TVDB's
/// year, which can be a year late: 2015's "Accidental Ammo" sits in "Season
/// 2016"); that drops a name listing several myths, one of which another
/// episode is titled after ("S01E11.Escape.From.Alcatraz...Mind.Control" is
/// not 2006's "Mind Control"). Without a year folder the episode must be in
/// the file's own `season`. None when no episode, or several, match.
pub fn titled_episode<'a>(
    episodes: &'a [GroupEpisode],
    name: &str,
    year: Option<i64>,
    season: i64,
) -> Option<&'a GroupEpisode> {
    use crate::tmdb_split::normalized_name;
    let words = format!(" {} ", normalized_name(name));
    let joined: String = words.split_whitespace().collect();
    let titled = |e: &GroupEpisode, whole: bool| {
        let title = normalized_name(e.title.as_deref()?);
        let placeholder = title
            .strip_prefix("episode ")
            .is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit()));
        let named = title.contains(' ') || title.chars().count() >= 8;
        let found = if whole {
            words.contains(&format!(" {title} "))
        } else {
            joined.contains(&title.split_whitespace().collect::<String>())
        };
        (named && !placeholder && found).then_some(title)
    };
    let aired = |e: &GroupEpisode| match year {
        Some(year) => e
            .air_date
            .as_deref()
            .and_then(|d| d.get(..4)?.parse::<i64>().ok())
            .is_some_and(|aired| year == aired || year == aired + 1),
        None => e.tmdb_season == season,
    };
    // Whole words first; else run together, for a name that spells the
    // title another way ("Table.Cloth.Chaos" for "Tablecloth Chaos",
    // "Presidents.Challenge" for "President's Challenge").
    let mut hits: Vec<(&GroupEpisode, String)> = Vec::new();
    for whole in [true, false] {
        for e in episodes {
            if let Some(title) = titled(e, whole)
                && !hits.iter().any(|(h, _)| {
                    (h.tmdb_season, h.tmdb_episode) == (e.tmdb_season, e.tmdb_episode)
                })
            {
                hits.push((e, title));
            }
        }
        if !hits.is_empty() {
            break;
        }
    }
    let longest: Vec<&(&GroupEpisode, String)> = hits
        .iter()
        .filter(|(_, title)| {
            !hits.iter().any(|(_, other)| {
                other.len() > title.len() && format!(" {other} ").contains(&format!(" {title} "))
            })
        })
        .collect();
    match longest.as_slice() {
        [(only, _)] if aired(only) => Some(only),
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
    episodes_of(doc, false)
}

/// [`group_episodes`] of an aired-on-TV order ([`tv_order_id`]), its
/// specials group (order 0) kept, for a name to be matched against. Each
/// group runs in air-date order: that is what the order is, and its own
/// `order` fields swap neighbours (MythBusters' season 20 lists 15x6
/// before 15x5, which aired a week earlier and is the file "S20E05").
pub fn every_group_episode(doc: &Value) -> Vec<GroupEpisode> {
    episodes_of(doc, true)
}

/// The episodes of a `/tv/{id}/season/{n}` document, numbered TMDB's own
/// way (`season` and `episode` are `tmdb_season` and `tmdb_episode`),
/// for a file name to be matched against ([`titled_episode`]).
pub fn season_listing(doc: &Value) -> Vec<GroupEpisode> {
    let text = |v: &Value, key: &str| {
        v.get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    doc.get("episodes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|e| {
            let season = e.get("season_number").and_then(Value::as_i64)?;
            let episode = e.get("episode_number").and_then(Value::as_i64)?;
            Some(GroupEpisode {
                season,
                episode,
                tmdb_season: season,
                tmdb_episode: episode,
                title: text(e, "name"),
                air_date: text(e, "air_date"),
                still_path: text(e, "still_path").filter(|p| p.starts_with('/')),
            })
        })
        .collect()
}

fn episodes_of(doc: &Value, aired: bool) -> Vec<GroupEpisode> {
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
            .filter(|s| *s > 0 || (aired && *s == 0))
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
        if aired {
            // Stable, so a same-day pair keeps its order; undated goes last.
            let date = |e: &Value| {
                e.get("air_date")
                    .and_then(Value::as_str)
                    .filter(|d| !d.is_empty())
                    .unwrap_or("9999")
                    .to_string()
            };
            episodes.sort_by_key(|e| date(e));
        }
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
    // MythBusters (live 2026-11-29): a DVD rip, an AMZN rip and a WEB-DL
    // carry the episode's title, which a scene number in the same folder
    // does not. Names checked against the subtitles' opening narration.
    #[test]
    fn a_file_is_the_episode_its_name_titles_in_its_years() {
        let ep = |season: i64, number: i64, name: &str, aired: &str| GroupEpisode {
            season: 0,
            episode: 0,
            tmdb_season: season,
            tmdb_episode: number,
            title: Some(name.to_string()),
            air_date: Some(aired.to_string()),
            still_path: None,
        };
        let episodes = [
            ep(1, 11, "Alcatraz Escape", "2003-12-12"),
            ep(4, 9, "Mind Control", "2006-04-19"),
            ep(8, 12, "Hair of the Dog", "2010-08-25"),
            ep(9, 1, "Duct Tape", "2011-01-01"),
            ep(9, 2, "Duct Tape Island", "2011-01-05"),
            ep(13, 9, "Accidental Ammo", "2015-08-01"),
            ep(12, 1, "Episode 1", "2014-01-01"),
            ep(3, 1, "Fire", "2005-01-01"),
            ep(8, 15, "Tablecloth Chaos", "2010-09-01"),
        ];
        let at = |name: &str, year: Option<i64>, season: i64| {
            titled_episode(&episodes, name, year, season).map(|e| (e.tmdb_season, e.tmdb_episode))
        };
        assert_eq!(
            at(
                "Mythbusters.S08E12.Hair.of.the.Dog.1080p.AMZN.mkv",
                Some(2010),
                8
            ),
            Some((8, 12))
        );
        assert_eq!(
            at("Mythbusters.S08E12.Hair.of.the.Dog.mkv", Some(2012), 8),
            None,
            "aired two years before its folder"
        );
        assert_eq!(
            at(
                "MythBusters.S16E03.Accidental.Ammo.720p.mkv",
                Some(2016),
                16
            ),
            Some((13, 9)),
            "a year late"
        );
        assert_eq!(
            at(
                "mythbusters.S01E11.Escape.From.Alcatraz.Mind.Control.avi",
                Some(2003),
                1
            ),
            None
        );
        assert_eq!(
            at("Mythbusters.Duct.Tape.Island.mkv", None, 9),
            Some((9, 2)),
            "the longer title wins"
        );
        assert_eq!(
            at("Mythbusters.Duct.Tape.Island.mkv", None, 10),
            None,
            "no year folder: own season only"
        );
        assert_eq!(
            at("Mythbusters.S12E01.Episode.1.mkv", Some(2014), 12),
            None,
            "a placeholder names nothing"
        );
        assert_eq!(
            at("Mythbusters.S03E01.Fire.mkv", Some(2005), 3),
            None,
            "one short word names nothing"
        );
        assert_eq!(
            at("Mythbusters.S08E15.Table.Cloth.Chaos.mkv", Some(2010), 8),
            Some((8, 15)),
            "spelled apart"
        );
        let listing = json!({ "results": [
            {"id": "dvd", "type": 3, "name": "DVD"},
            {"id": "tv", "type": 7, "name": "TV"},
        ]});
        assert_eq!(tv_order_id(&listing).as_deref(), Some("tv"));
        let two = json!({ "results": [{"id": "a", "type": 7}, {"id": "b", "type": 7}] });
        assert_eq!(tv_order_id(&two), None);
        let doc = json!({ "groups": [
            {"order": 20, "episodes": [
                {"order": 0, "season_number": 15, "episode_number": 6, "air_date": "2017-12-20"},
                {"order": 1, "season_number": 15, "episode_number": 5, "air_date": "2017-12-13"},
            ]},
            {"order": 0, "episodes": [{"order": 0, "season_number": 1, "episode_number": 1}]},
        ]});
        let slots = |episodes: Vec<GroupEpisode>| -> Vec<(i64, i64, i64)> {
            episodes
                .iter()
                .map(|e| (e.season, e.episode, e.tmdb_episode))
                .collect()
        };
        assert_eq!(slots(group_episodes(&doc)), vec![(20, 1, 6), (20, 2, 5)]);
        assert_eq!(
            slots(every_group_episode(&doc)),
            vec![(20, 1, 5), (20, 2, 6), (0, 1, 1)],
            "the TV order runs by air date, specials kept"
        );
    }
}
