//! A Jellyfin user's watch state and favourites, matched to this library.
//!
//! The gateway reads Jellyfin's HTTP API; this module types the answers and
//! hands them to the Plex import's [`Matcher`] and, through [`History`], to
//! its writer, so both imports keep the same promises (the later play wins, a
//! second run changes nothing, one member is one transaction).
//!
//! Stricter than the Plex import in one way: a movie or a show is matched by a
//! TMDB, TheTVDB or IMDb id and by nothing else. A file path only ever vetoes
//! such a match, or picks the episode inside a show the ids have settled.

use std::collections::{HashMap, HashSet};

use chrono::DateTime;
use serde::{Deserialize, Serialize};
use sqlx::SqliteConnection;

use super::matching::{Evidence, Kind, Library, Matcher, Miss};
use super::source::{EPISODE, Id, Item as Known, MOVIE, PlexFile, PlexLibrary, SEASON, SHOW};
use super::{History, Play, merge};

/// Jellyfin counts time in 100 ns ticks.
const TICKS_PER_SEC: i64 = 10_000_000;
/// The most episodes one file is believed to hold.
const MAX_SPAN: i64 = 10;

/// `UserDto`, the parts used.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct User {
    pub id: String,
    #[serde(default)]
    pub name: String,
}

/// `BaseItemDtoQueryResult`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Page {
    pub items: Vec<Item>,
    #[serde(default)]
    pub total_record_count: usize,
}

/// `BaseItemDto`, the parts used. Jellyfin leaves out or nulls what it does
/// not know.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct Item {
    pub id: String,
    pub name: Option<String>,
    #[serde(rename = "Type")]
    pub kind: String,
    pub production_year: Option<i64>,
    /// An episode's season.
    pub parent_index_number: Option<i64>,
    pub index_number: Option<i64>,
    /// The last episode of a file that holds several.
    pub index_number_end: Option<i64>,
    pub series_id: Option<String>,
    pub series_name: Option<String>,
    pub provider_ids: Option<HashMap<String, Option<String>>>,
    pub date_created: Option<String>,
    pub path: Option<String>,
    pub user_data: Option<UserData>,
}

/// `UserItemDataDto`, the parts used.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct UserData {
    pub playback_position_ticks: Option<i64>,
    pub play_count: Option<i64>,
    pub is_favorite: Option<bool>,
    pub last_played_date: Option<String>,
    pub played: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum What {
    Watch,
    Favorite,
}

/// A title that stays behind, and why.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct Unmatched {
    /// What would have come over: its watch state or its favourite mark.
    pub what: What,
    /// Jellyfin's own word: `Movie`, `Series`, `Season` or `Episode`.
    pub kind: String,
    /// The show's title for an episode.
    pub title: String,
    pub year: Option<i64>,
    pub season: Option<i64>,
    pub episode: Option<i64>,
    pub reason: &'static str,
    pub detail: &'static str,
}

/// A favourite as a watchlist row: a movie's TMDB id, a show's TheTVDB id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Favorite {
    pub show: bool,
    pub id: i64,
    pub title: String,
    pub poster_path: Option<String>,
}

#[derive(Debug, Default)]
pub struct Matched {
    pub history: History,
    pub favorites: Vec<Favorite>,
    pub unmatched: Vec<Unmatched>,
}

type Reason = (&'static str, &'static str);

const NO_IDS: Reason = (
    "no_provider_id",
    "Jellyfin has no TMDB, TheTVDB or IMDb id for it",
);

fn reason(miss: &Miss) -> Reason {
    match miss {
        Miss::EpisodeNotHere => (
            "episode_not_here",
            "the show is here, that episode is not (or not scanned yet)",
        ),
        Miss::Several => ("several", "more than one title here fits its ids"),
        Miss::Disagree => (
            "disagree",
            "its id says one title here, its file another; fix the match first",
        ),
        Miss::Numbering => (
            "numbering",
            "this show's episodes are numbered differently in Jellyfin and here",
        ),
        Miss::NoNumber => (
            "no_number",
            "Jellyfin has no season and episode number for it",
        ),
        _ => (
            "not_here",
            "no title here has its TMDB, TheTVDB or IMDb id (or it is not scanned yet)",
        ),
    }
}

/// Unix seconds; None for no date and for .NET's year 1.
fn when(raw: Option<&str>) -> Option<i64> {
    DateTime::parse_from_rfc3339(raw?)
        .ok()
        .map(|t| t.timestamp())
        .filter(|t| *t > 0)
}

impl Item {
    fn ids(&self) -> HashSet<Id> {
        let number = |v: &str| v.parse::<i64>().ok().filter(|n| *n > 0);
        self.provider_ids
            .iter()
            .flatten()
            .filter_map(|(service, id)| {
                let id = id.as_deref()?.trim();
                match service.to_ascii_lowercase().as_str() {
                    "tmdb" => number(id).map(Id::Tmdb),
                    "tvdb" => number(id).map(Id::Tvdb),
                    "imdb" => {
                        let digits = id.strip_prefix("tt")?;
                        number(digits).map(|_| Id::Imdb(id.to_string()))
                    }
                    _ => None,
                }
            })
            .collect()
    }

    fn files(&self) -> Vec<PlexFile> {
        self.path
            .iter()
            .filter(|p| !p.is_empty())
            .map(|p| PlexFile {
                path: p.clone(),
                size: None,
                below_root: None,
            })
            .collect()
    }

    fn known(&self, kind: i64) -> Known {
        Known {
            kind,
            // Distinct per item, and not a guid the matcher can read ids from.
            guid: format!("jellyfin:{}", self.id),
            title: self.name.clone().unwrap_or_default(),
            year: self.production_year,
            files: self.files(),
            ..Known::default()
        }
    }

    fn is_favorite(&self) -> bool {
        self.user_data
            .as_ref()
            .is_some_and(|d| d.is_favorite == Some(true))
    }

    fn left_behind(&self, what: What, (reason, detail): Reason) -> Unmatched {
        let episode = self.kind == "Episode";
        let own = self.name.clone().unwrap_or_default();
        let title = match &self.series_name {
            Some(series) if episode || self.kind == "Season" => series.clone(),
            _ => own,
        };
        Unmatched {
            what,
            kind: self.kind.clone(),
            title,
            year: self.production_year,
            season: match self.kind.as_str() {
                "Episode" => self.parent_index_number,
                "Season" => self.index_number,
                _ => None,
            },
            episode: self.index_number.filter(|_| episode),
            reason,
            detail,
        }
    }
}

/// The Jellyfin side in the matcher's terms, under made-up row numbers.
#[derive(Default)]
struct Side {
    library: PlexLibrary,
    series: HashMap<String, i64>,
    seasons: HashMap<(i64, Option<i64>), i64>,
}

impl Side {
    fn add(&mut self, item: Known) -> i64 {
        let row = self.library.items.len() as i64 + 1;
        self.library.items.insert(row, item);
        row
    }

    fn season(&mut self, show: i64, number: Option<i64>) -> i64 {
        if let Some(row) = self.seasons.get(&(show, number)) {
            return *row;
        }
        let row = self.add(Known {
            kind: SEASON,
            parent: Some(show),
            index: number,
            ..Known::default()
        });
        self.seasons.insert((show, number), row);
        row
    }
}

/// Match one Jellyfin user's items: every series the user can see, and the
/// movies and episodes they played, started or marked as favourites. An item
/// may be listed more than once.
pub async fn match_items(
    conn: &mut SqliteConnection,
    library: &Library,
    items: &[Item],
) -> Result<Matched, sqlx::Error> {
    let mut listed = HashSet::new();
    let items: Vec<&Item> = items.iter().filter(|i| listed.insert(&i.id)).collect();

    let mut side = Side::default();
    for item in items.iter().filter(|i| i.kind == "Series") {
        // A show's folder says nothing its episodes' files do not.
        let row = side.add(Known {
            ids: item.ids(),
            files: Vec::new(),
            ..item.known(SHOW)
        });
        side.series.insert(item.id.clone(), row);
    }
    // Rows of each movie and episode; a double episode's second half follows
    // its first.
    let mut rows: HashMap<&str, Vec<i64>> = HashMap::new();
    for item in &items {
        let made = match item.kind.as_str() {
            "Movie" => vec![side.add(Known {
                ids: item.ids(),
                ..item.known(MOVIE)
            })],
            "Episode" => {
                let show = item.series_id.as_ref().and_then(|id| side.series.get(id));
                let Some(show) = show.copied() else { continue };
                let season = side.season(show, item.parent_index_number);
                let first = item.index_number;
                let mut made = vec![side.add(Known {
                    parent: Some(season),
                    index: first,
                    ..item.known(EPISODE)
                })];
                if let (Some(first), Some(last)) = (first, item.index_number_end) {
                    for number in first + 1..=last.min(first + MAX_SPAN) {
                        made.push(side.add(Known {
                            kind: EPISODE,
                            parent: Some(season),
                            index: Some(number),
                            ..Known::default()
                        }));
                    }
                }
                made
            }
            _ => continue,
        };
        rows.insert(&item.id, made);
    }
    let Side {
        library: theirs,
        series,
        ..
    } = side;
    let matcher = Matcher::new(&theirs, library);
    let show_of = |id: &str| -> Result<i64, Reason> {
        let row = series.get(id).ok_or(NO_IDS)?;
        if theirs.items[row].ids.is_empty() {
            return Err(NO_IDS);
        }
        match matcher.show(*row) {
            Ok((show, Evidence::Id)) => Ok(show),
            Ok(_) => Err(reason(&Miss::NotHere)),
            Err(miss) => Err(reason(&miss)),
        }
    };
    let movie_of = |id: &str| -> Result<i64, Reason> {
        let movie = &theirs.items[&rows[id][0]];
        if movie.ids.is_empty() {
            return Err(NO_IDS);
        }
        match matcher.movie(movie) {
            Ok((movie, Evidence::Id)) => Ok(movie),
            Ok(_) => Err(reason(&Miss::NotHere)),
            Err(miss) => Err(reason(&miss)),
        }
    };

    let mut out = Matched::default();
    for item in &items {
        let Some(data) = &item.user_data else {
            continue;
        };
        let done = data.played == Some(true);
        let position_secs = data.playback_position_ticks.unwrap_or(0).max(0) / TICKS_PER_SEC;
        if !matches!(item.kind.as_str(), "Movie" | "Episode") || (!done && position_secs == 0) {
            continue;
        }
        let h = &mut out.history;
        h.titles += 1;
        let found = if item.kind == "Movie" {
            movie_of(&item.id).map(|id| (Kind::Movie, vec![id]))
        } else {
            show_of(item.series_id.as_deref().unwrap_or_default()).and_then(|_| {
                let rows = &rows[item.id.as_str()];
                let (mut ids, _) = matcher
                    .episode(&theirs.items[&rows[0]])
                    .map_err(|miss| reason(&miss))?;
                // A double episode is resumed at its first half's entry.
                if !done {
                    ids.truncate(1);
                } else if ids.len() == 1 {
                    for row in &rows[1..] {
                        if let Ok((more, _)) = matcher.episode(&theirs.items[row]) {
                            ids.extend(more);
                        }
                    }
                }
                Ok((Kind::Episode, ids))
            })
        };
        let (kind, ids) = match found {
            Ok(found) => found,
            Err(why) => {
                out.unmatched.push(item.left_behind(What::Watch, why));
                continue;
            }
        };
        h.by_id += 1;
        let at = when(data.last_played_date.as_deref());
        h.rewatching += usize::from(done && position_secs > 0);
        h.repeated += usize::from(data.play_count > Some(1));
        h.undated += usize::from(at.is_none());
        let play = Play {
            at,
            added: when(item.date_created.as_deref()),
            done,
            position_secs: if done { 0 } else { position_secs },
        };
        for id in ids {
            h.plays
                .entry((kind, id))
                .and_modify(|have| merge(have, &play))
                .or_insert_with(|| play.clone());
        }
    }

    let mut taken = HashSet::new();
    for item in items.iter().filter(|i| i.is_favorite()) {
        let found = match item.kind.as_str() {
            "Movie" => movie_of(&item.id).map(|id| (false, id)),
            "Series" => show_of(&item.id).map(|id| (true, id)),
            _ => Err((
                "not_a_watchlist_kind",
                "the watchlist holds movies and shows, not seasons or episodes",
            )),
        };
        let row = match found {
            Ok((show, id)) => favorite(conn, show, id).await?.ok_or((
                "no_watchlist_id",
                "it is here, but without the id the watchlist needs (TMDB for a movie, TheTVDB for a show)",
            )),
            Err(why) => Err(why),
        };
        match row {
            Ok(row) => {
                if taken.insert((row.show, row.id)) {
                    out.favorites.push(row);
                }
            }
            Err(why) => out.unmatched.push(item.left_behind(What::Favorite, why)),
        }
    }
    out.unmatched.sort();
    Ok(out)
}

/// The watchlist row of a movie or show here; None when it lacks the id the
/// watchlist keys on.
async fn favorite(
    conn: &mut SqliteConnection,
    show: bool,
    id: i64,
) -> Result<Option<Favorite>, sqlx::Error> {
    let sql = if show {
        "SELECT tvdb_id, title, poster_path FROM shows WHERE id = ?"
    } else {
        "SELECT tmdb_id, title, poster_path FROM movies WHERE id = ?"
    };
    let row: Option<(Option<i64>, String, Option<String>)> =
        sqlx::query_as(sql).bind(id).fetch_optional(conn).await?;
    Ok(row.and_then(|(id, title, poster_path)| {
        Some(Favorite {
            show,
            id: id.filter(|id| *id > 0)?,
            title,
            poster_path,
        })
    }))
}

#[cfg(test)]
#[path = "jellyfin_tests.rs"]
mod tests;
