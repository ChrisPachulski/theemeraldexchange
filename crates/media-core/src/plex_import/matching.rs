//! Which Emerald title a Plex title is.
//!
//! Evidence, strongest first: an outside id both servers hold (TMDB, TheTVDB,
//! IMDb), then the same file, then the same title and year. Anything that is
//! not one clear answer is an answer too: a [`Miss`] with its reason, which
//! the report shows. Nothing is ever matched on a likeness.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use sqlx::SqliteConnection;

use super::source::{
    EPISODE, Id, Item, MOVIE, PlexFile, PlexLibrary, SEASON, SHOW, View, parse_guid, path_parts,
    year_of,
};
use crate::filename::fold_join_key;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Movie,
    Episode,
    /// Never in a history, so a handover that names one is refused.
    #[serde(skip)]
    Show,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Movie => "movie",
            Kind::Episode => "episode",
            Kind::Show => "show",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Evidence {
    Id,
    File,
    /// An episode whose file is not here, by its number in a show that was
    /// recognised by its other files.
    Number,
    Title,
}

/// Why a Plex title was not matched.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Miss {
    NotHere,
    EpisodeNotHere,
    /// Same title, but the years differ or one side has none.
    YearUnsure,
    /// Same title and year, but the two servers hold different outside ids.
    OtherId,
    /// More than one Emerald title fits equally well.
    Several,
    /// The id names one Emerald title, the file belongs to another.
    Disagree,
    /// Known from other episodes: this show's numbers differ between the two.
    Numbering,
    NoNumber,
    /// Plex remembers a play but nothing that says what was played.
    Forgotten,
    /// A season or an episode in a collection.
    NotCollectable,
}

impl Miss {
    pub fn explain(&self) -> &'static str {
        match self {
            Miss::NotHere => "not in this Emerald library (or not scanned yet)",
            Miss::EpisodeNotHere => "the show is here, that episode is not (or not scanned yet)",
            Miss::YearUnsure => {
                "a title of that name is here, but its year differs or is unknown, so it may be another one"
            }
            Miss::OtherId => "same title and year here, but identified as a different one",
            Miss::Several => "more than one title here fits equally well",
            Miss::Disagree => {
                "its id says one title here, its file another; fix the match in Emerald"
            }
            Miss::Numbering => {
                "this show's episodes are numbered differently in Plex and here, and the file is not the same"
            }
            Miss::NoNumber => "Plex has no season and episode number for it",
            Miss::Forgotten => "removed from Plex, which no longer says what it was",
            Miss::NotCollectable => {
                "a season or episode; Emerald's collections hold movies and shows"
            }
        }
    }
}

pub type Found = Result<(i64, Evidence), Miss>;
/// The same for a play, which can cover both halves of a double episode.
pub type Targets = Result<(Kind, Vec<i64>, Evidence), Miss>;

struct Title {
    ids: HashSet<Id>,
    year: Option<i64>,
}

struct FileRow {
    parts: Vec<String>,
    size: i64,
    movies: Vec<i64>,
    /// (episode id, show id, season, episode)
    episodes: Vec<(i64, i64, i64, i64)>,
}

/// Emerald's movies or shows.
#[derive(Default)]
struct Titles {
    rows: HashMap<i64, Title>,
    by_id: HashMap<Id, Vec<i64>>,
    by_name: HashMap<String, Vec<i64>>,
}

impl Titles {
    fn add(&mut self, row: i64, ids: Vec<Id>, title: &str, year: Option<i64>) {
        for id in &ids {
            self.by_id.entry(id.clone()).or_default().push(row);
        }
        let name = fold_join_key(title);
        if !name.is_empty() {
            self.by_name.entry(name).or_default().push(row);
        }
        self.rows.insert(
            row,
            Title {
                ids: ids.into_iter().collect(),
                year,
            },
        );
    }

    fn with_ids(&self, ids: &HashSet<Id>) -> HashSet<i64> {
        ids.iter()
            .filter_map(|id| self.by_id.get(id))
            .flatten()
            .copied()
            .collect()
    }

    fn by_title_and_year(
        &self,
        names: &[&str],
        year: Option<i64>,
        ids: &HashSet<Id>,
    ) -> Result<i64, Miss> {
        let same_name: HashSet<i64> = names
            .iter()
            .map(|n| fold_join_key(n))
            .filter(|n| !n.is_empty())
            .filter_map(|n| self.by_name.get(&n))
            .flatten()
            .copied()
            .collect();
        if same_name.is_empty() {
            return Err(Miss::NotHere);
        }
        let same_year: Vec<i64> = same_name
            .into_iter()
            .filter(|row| year.is_some() && self.rows[row].year == year)
            .collect();
        if same_year.is_empty() {
            return Err(Miss::YearUnsure);
        }
        let fits: Vec<i64> = same_year
            .into_iter()
            .filter(|row| !contradicts(&self.rows[row].ids, ids))
            .collect();
        match fits[..] {
            [] => Err(Miss::OtherId),
            [one] => Ok(one),
            _ => Err(Miss::Several),
        }
    }
}

/// Both hold an id of the same service, and no such id is shared.
fn contradicts(a: &HashSet<Id>, b: &HashSet<Id>) -> bool {
    a.is_disjoint(b)
        && a.iter().any(|x| {
            b.iter()
                .any(|y| std::mem::discriminant(x) == std::mem::discriminant(y))
        })
}

/// The Emerald side, loaded once.
pub struct Library {
    movies: Titles,
    shows: Titles,
    files: Vec<FileRow>,
    /// File name (last path part) to indexes into `files`.
    by_name: HashMap<String, Vec<usize>>,
    /// (show, season, episode) to episode id.
    numbers: HashMap<(i64, i64, i64), i64>,
    /// Length of each title's file, in seconds.
    pub durations: HashMap<(Kind, i64), i64>,
}

impl Library {
    pub async fn load(conn: &mut SqliteConnection) -> Result<Self, sqlx::Error> {
        let mut lib = Library {
            movies: Titles::default(),
            shows: Titles::default(),
            files: Vec::new(),
            by_name: HashMap::new(),
            numbers: HashMap::new(),
            durations: HashMap::new(),
        };
        let mut file_at: HashMap<i64, usize> = HashMap::new();
        let rows: Vec<(i64, String, i64, Option<i64>)> = sqlx::query_as(
            "SELECT id, path, size_bytes, duration_secs FROM media_files WHERE id IN \
             (SELECT file_id FROM movies UNION SELECT file_id FROM episodes)",
        )
        .fetch_all(&mut *conn)
        .await?;
        let mut lengths: HashMap<i64, i64> = HashMap::new();
        for (id, path, size, duration) in rows {
            let parts = path_parts(&path);
            let Some(name) = parts.last().cloned() else {
                continue;
            };
            lengths.extend(duration.map(|d| (id, d)));
            file_at.insert(id, lib.files.len());
            lib.by_name.entry(name).or_default().push(lib.files.len());
            lib.files.push(FileRow {
                parts,
                size,
                movies: Vec::new(),
                episodes: Vec::new(),
            });
        }
        type MovieRow = (i64, Option<i64>, Option<String>, String, Option<i64>, i64);
        let rows: Vec<MovieRow> =
            sqlx::query_as("SELECT id, tmdb_id, imdb_id, title, year, file_id FROM movies")
                .fetch_all(&mut *conn)
                .await?;
        for (id, tmdb, imdb, title, year, file) in rows {
            let ids = tmdb.map(Id::Tmdb).into_iter().chain(imdb.map(Id::Imdb));
            lib.movies.add(id, ids.collect(), &title, year);
            if let Some(at) = file_at.get(&file) {
                lib.files[*at].movies.push(id);
            }
            if let Some(d) = lengths.get(&file) {
                lib.durations.insert((Kind::Movie, id), *d);
            }
        }
        type ShowRow = (
            i64,
            Option<i64>,
            Option<i64>,
            Option<String>,
            String,
            Option<i64>,
        );
        let rows: Vec<ShowRow> =
            sqlx::query_as("SELECT id, tmdb_id, tvdb_id, imdb_id, title, year FROM shows")
                .fetch_all(&mut *conn)
                .await?;
        for (id, tmdb, tvdb, imdb, title, year) in rows {
            let ids = tmdb
                .map(Id::Tmdb)
                .into_iter()
                .chain(tvdb.map(Id::Tvdb))
                .chain(imdb.map(Id::Imdb));
            lib.shows.add(id, ids.collect(), &title, year);
        }
        let rows: Vec<(i64, i64, i64, i64, i64)> =
            sqlx::query_as("SELECT id, show_id, season, episode, file_id FROM episodes")
                .fetch_all(&mut *conn)
                .await?;
        for (id, show, season, episode, file) in rows {
            lib.numbers.insert((show, season, episode), id);
            if let Some(at) = file_at.get(&file) {
                lib.files[*at].episodes.push((id, show, season, episode));
            }
            if let Some(d) = lengths.get(&file) {
                lib.durations.insert((Kind::Episode, id), *d);
            }
        }
        Ok(lib)
    }

    /// The Emerald files that are `file`: the same path below the library
    /// folder (the two servers may mount that folder anywhere), or the same
    /// name and byte size. Only the best-supported ones are returned.
    fn same_file(&self, file: &PlexFile) -> Vec<&FileRow> {
        let parts = path_parts(&file.path);
        let Some(name) = parts.last() else {
            return Vec::new();
        };
        // "Season 1/S01E01.mkv" alone could be any show's.
        let season_folder = parts.len() > 1 && is_season_folder(&parts[parts.len() - 2]);
        let mut best: (u8, usize) = (0, 0);
        let mut out = Vec::new();
        for at in self.by_name.get(name).into_iter().flatten() {
            let row = &self.files[*at];
            let common = parts
                .iter()
                .rev()
                .zip(row.parts.iter().rev())
                .take_while(|(a, b)| a == b)
                .count();
            let same_size = file.size == Some(row.size);
            let same_path = common >= if season_folder { 3 } else { 2 }
                && common >= file.below_root.unwrap_or(0);
            let score = match (same_path, same_size) {
                (true, true) => 3,
                (true, false) => 2,
                (false, true) => 1,
                (false, false) => continue,
            };
            let score = (score, common);
            if score > best {
                best = score;
                out.clear();
            }
            if score == best {
                out.push(row);
            }
        }
        out
    }
}

fn is_season_folder(name: &str) -> bool {
    crate::show_match::season_dir_number(name).is_some() || name.trim() == "specials"
}

/// What a Plex episode is known by.
struct EpisodeQuery<'a> {
    number: Option<(i64, i64)>,
    files: &'a [PlexFile],
}

/// Matches Plex titles against an Emerald library, remembering each show.
pub struct Matcher<'a> {
    plex: &'a PlexLibrary,
    library: &'a Library,
    shows: HashMap<i64, Found>,
    /// Plex shows whose episode numbers are known not to be Emerald's.
    renumbered: HashSet<i64>,
    /// How many Plex episodes play one file.
    sharing: HashMap<&'a str, usize>,
}

impl<'a> Matcher<'a> {
    pub fn new(plex: &'a PlexLibrary, library: &'a Library) -> Self {
        let mut m = Matcher {
            plex,
            library,
            shows: HashMap::new(),
            renumbered: HashSet::new(),
            sharing: HashMap::new(),
        };
        let mut episodes: HashMap<i64, Vec<&Item>> = HashMap::new();
        for item in plex.items.values().filter(|i| i.kind == EPISODE) {
            for path in item
                .files
                .iter()
                .map(|f| f.path.as_str())
                .collect::<HashSet<_>>()
            {
                *m.sharing.entry(path).or_default() += 1;
            }
            if let Some((show, _)) = m.place(item) {
                episodes.entry(show).or_default().push(item);
            }
        }
        for (id, item) in plex.items.iter().filter(|(_, i)| i.kind == SHOW) {
            let episodes = episodes.get(id).map(Vec::as_slice).unwrap_or_default();
            let found = m.find_show(item, episodes);
            if let Ok((show, _)) = found
                && m.numbers_differ(item, episodes, show)
            {
                m.renumbered.insert(*id);
            }
            m.shows.insert(*id, found);
        }
        m
    }

    /// The Plex show an episode belongs to, and its season number.
    fn place(&self, episode: &Item) -> Option<(i64, Option<i64>)> {
        let parent = episode.parent?;
        let season = self.plex.items.get(&parent)?;
        if season.kind != SEASON {
            return (season.kind == SHOW).then_some((parent, None));
        }
        Some((season.parent?, season.index))
    }

    fn find_show(&self, item: &Item, episodes: &[&Item]) -> Found {
        // An old agent writes the show's id into every episode's guid too.
        let mut ids = item.ids.clone();
        if ids.is_empty() {
            ids.extend(
                episodes
                    .iter()
                    .filter_map(|e| parse_guid(&e.guid))
                    .map(|g| g.id),
            );
        }
        let by_id = self.library.shows.with_ids(&ids);
        // Votes: which show each episode's file belongs to.
        let mut votes: HashMap<i64, usize> = HashMap::new();
        for episode in episodes {
            let shows: HashSet<i64> = episode
                .files
                .iter()
                .flat_map(|f| self.library.same_file(f))
                .flat_map(|row| row.episodes.iter().map(|e| e.1))
                .collect();
            if let [show] = shows.iter().copied().collect::<Vec<_>>()[..] {
                *votes.entry(show).or_default() += 1;
            }
        }
        let total: usize = votes.values().sum();
        let by_file = votes.iter().find(|(_, n)| **n * 2 > total).map(|(s, _)| *s);
        match (by_id.len(), by_file) {
            (1, _) => {
                let show = by_id.into_iter().next().unwrap_or_default();
                if total > 0 && !votes.contains_key(&show) {
                    return Err(Miss::Disagree);
                }
                Ok((show, Evidence::Id))
            }
            // Two Emerald shows with the item's ids: only a file can tell.
            (_, Some(show)) if by_id.is_empty() || by_id.contains(&show) => {
                Ok((show, Evidence::File))
            }
            (0, None) if total > 0 => Err(Miss::Several),
            (0, None) => self
                .library
                .shows
                .by_title_and_year(&names(item), item.year, &ids)
                .map(|show| (show, Evidence::Title)),
            _ => Err(Miss::Several),
        }
    }

    /// Whether any episode's file sits under another number in Emerald (or the
    /// agent follows the DVD order): then a number alone proves nothing.
    fn numbers_differ(&self, item: &Item, episodes: &[&Item], show: i64) -> bool {
        let dvd = |guid: &str| parse_guid(guid).is_some_and(|g| g.dvd_order);
        dvd(&item.guid)
            || episodes.iter().any(|e| {
                if dvd(&e.guid) {
                    return true;
                }
                let Some(number) = self.number(e) else {
                    return false;
                };
                let here = self.episodes_on(&e.files, show);
                !here.is_empty() && !here.iter().any(|(_, n)| *n == number)
            })
    }

    fn number(&self, episode: &Item) -> Option<(i64, i64)> {
        let (_, season) = self.place(episode)?;
        Some((season?, episode.index.filter(|n| *n >= 0)?))
    }

    /// The episodes of `show` that play one of `files`: (id, number).
    fn episodes_on(&self, files: &[PlexFile], show: i64) -> Vec<(i64, (i64, i64))> {
        let mut out: Vec<(i64, (i64, i64))> = files
            .iter()
            .flat_map(|f| self.library.same_file(f))
            .flat_map(|row| &row.episodes)
            .filter(|e| e.1 == show)
            .map(|e| (e.0, (e.2, e.3)))
            .collect();
        out.sort_by_key(|e| e.1);
        out.dedup();
        out
    }

    pub fn movie(&self, item: &Item) -> Found {
        self.movie_by(&item.ids, &item.files, &names(item), item.year)
    }

    fn movie_by(
        &self,
        ids: &HashSet<Id>,
        files: &[PlexFile],
        names: &[&str],
        year: Option<i64>,
    ) -> Found {
        let by_id = self.library.movies.with_ids(ids);
        let by_file: HashSet<i64> = files
            .iter()
            .flat_map(|f| self.library.same_file(f))
            .flat_map(|row| row.movies.iter().copied())
            .collect();
        let both: Vec<i64> = by_id.intersection(&by_file).copied().collect();
        match (by_id.len(), by_file.len()) {
            (1, 0) => Ok((by_id.into_iter().next().unwrap_or_default(), Evidence::Id)),
            (1.., _) => match both[..] {
                [one] => Ok((one, Evidence::Id)),
                [] if by_id.len() == 1 => Err(Miss::Disagree),
                _ => Err(Miss::Several),
            },
            (0, 1) => Ok((
                by_file.into_iter().next().unwrap_or_default(),
                Evidence::File,
            )),
            (0, 0) => self
                .library
                .movies
                .by_title_and_year(names, year, ids)
                .map(|id| (id, Evidence::Title)),
            _ => Err(Miss::Several),
        }
    }

    pub fn show(&self, id: i64) -> Found {
        self.shows.get(&id).cloned().unwrap_or(Err(Miss::NotHere))
    }

    /// The Emerald episodes a Plex episode is: the one of its number first. More
    /// than one only when Plex has a double episode as a single title.
    pub fn episode(&self, item: &Item) -> Result<(Vec<i64>, Evidence), Miss> {
        let Some((show_id, _)) = self.place(item) else {
            return Err(Miss::NotHere);
        };
        let query = EpisodeQuery {
            number: self.number(item),
            files: &item.files,
        };
        let alone = item
            .files
            .iter()
            .all(|f| self.sharing.get(f.path.as_str()).is_none_or(|n| *n == 1));
        self.episode_of(self.show(show_id), &query, alone, Some(show_id))
    }

    fn episode_of(
        &self,
        show: Found,
        q: &EpisodeQuery,
        alone: bool,
        plex_show: Option<i64>,
    ) -> Result<(Vec<i64>, Evidence), Miss> {
        let any: HashSet<i64> = q
            .files
            .iter()
            .flat_map(|f| self.library.same_file(f))
            .flat_map(|row| row.episodes.iter().map(|e| e.1))
            .collect();
        let (show, mut evidence) = match show {
            Ok(found) => found,
            // Its own file still says which show it is.
            Err(miss) => match any.iter().copied().collect::<Vec<_>>()[..] {
                [show] if miss != Miss::Disagree => (show, Evidence::File),
                _ => return Err(miss),
            },
        };
        let here = self.episodes_on(q.files, show);
        if !here.is_empty() {
            if evidence == Evidence::Title {
                evidence = Evidence::File;
            }
            let numbered = q
                .number
                .and_then(|n| here.iter().find(|(_, at)| *at == n))
                .map(|(id, _)| *id);
            if !alone {
                // Two Plex episodes share the file: each is only its own number.
                return numbered
                    .map(|id| (vec![id], evidence))
                    .ok_or(Miss::Numbering);
            }
            let mut ids: Vec<i64> = here.iter().map(|(id, _)| *id).collect();
            if let Some(first) = numbered {
                ids.retain(|id| *id != first);
                ids.insert(0, first);
            } else {
                // The number was no help; the file decided.
                evidence = Evidence::File;
            }
            return Ok((ids, evidence));
        }
        if !any.is_empty() {
            return Err(Miss::Disagree);
        }
        let Some((season, episode)) = q.number else {
            return Err(Miss::NoNumber);
        };
        let Some(id) = self.library.numbers.get(&(show, season, episode)) else {
            return Err(Miss::EpisodeNotHere);
        };
        if plex_show.is_some_and(|s| self.renumbered.contains(&s)) {
            return Err(Miss::Numbering);
        }
        if evidence == Evidence::File {
            evidence = Evidence::Number;
        }
        Ok((vec![*id], evidence))
    }

    /// A play whose title Plex no longer lists: its guid (old agents) or its
    /// line in the viewing history may still say what it was. The name to
    /// report it under comes with the answer; None is not a movie or episode.
    pub fn gone(&self, guid: &str, view: Option<&View>) -> Option<(Label, Targets)> {
        let parsed = parse_guid(guid);
        let kind = match (view, &parsed) {
            (Some(v), _) => v.kind,
            // Without a history line only an episode number tells a series
            // from a film.
            (None, Some(g)) if g.episode.is_some() => EPISODE,
            (None, Some(g)) if matches!(g.id, Id::Imdb(_)) => MOVIE,
            _ => 0,
        };
        let title = |t: Option<&String>| t.cloned().unwrap_or_else(|| guid.to_string());
        match kind {
            MOVIE => {
                let name = title(view.and_then(|v| v.title.as_ref()));
                let year = view.and_then(|v| year_of(v.released));
                let ids = parsed.map(|g| g.id).into_iter().collect();
                let names: Vec<&str> = view.iter().filter_map(|v| v.title.as_deref()).collect();
                let found = self.movie_by(&ids, &[], &names, year);
                Some((
                    Label {
                        title: name,
                        year,
                        number: None,
                    },
                    found.map(|(id, e)| (Kind::Movie, vec![id], e)),
                ))
            }
            EPISODE => {
                let number = view
                    .and_then(|v| v.season.zip(v.episode))
                    .or(parsed.as_ref().and_then(|g| g.episode));
                // The show itself may still be in Plex.
                let show_guid = view.and_then(|v| v.show_guid.as_deref());
                let plex_show = show_guid.and_then(|g| {
                    self.plex
                        .items
                        .iter()
                        .find(|(_, i)| i.kind == SHOW && i.guid == g)
                        .map(|(id, _)| *id)
                });
                let of_guid = parsed
                    .clone()
                    .or_else(|| parse_guid(show_guid?))
                    .filter(|g| !g.dvd_order)
                    .map(|g| g.id);
                let show = match (plex_show, of_guid) {
                    (Some(id), _) => self.show(id),
                    (None, Some(id)) => {
                        let shows = self.library.shows.with_ids(&HashSet::from([id]));
                        match shows.into_iter().collect::<Vec<_>>()[..] {
                            [] => Err(Miss::NotHere),
                            [one] => Ok((one, Evidence::Id)),
                            _ => Err(Miss::Several),
                        }
                    }
                    // A bare title with no year is not enough.
                    (None, None) => match view.and_then(|v| v.show_title.as_deref()) {
                        Some(name) => self
                            .library
                            .shows
                            .by_title_and_year(&[name], None, &HashSet::new())
                            .map(|s| (s, Evidence::Title)),
                        None => Err(Miss::Forgotten),
                    },
                };
                let query = EpisodeQuery { number, files: &[] };
                Some((
                    Label {
                        title: title(view.and_then(|v| v.show_title.as_ref())),
                        year: None,
                        number,
                    },
                    self.episode_of(show, &query, true, plex_show)
                        .map(|(ids, e)| (Kind::Episode, ids, e)),
                ))
            }
            // A show, a season, a song or a photo.
            0 => Some((
                Label {
                    title: guid.to_string(),
                    year: None,
                    number: None,
                },
                Err(Miss::Forgotten),
            )),
            _ => None,
        }
    }

    /// The title, year and number to show for an item.
    pub fn describe(&self, item: &Item) -> Label {
        if item.kind != EPISODE {
            return Label {
                title: item.title.clone(),
                year: item.year,
                number: None,
            };
        }
        let show = self
            .place(item)
            .and_then(|(show, _)| self.plex.items.get(&show));
        Label {
            title: show.map_or_else(|| item.title.clone(), |s| s.title.clone()),
            year: show.and_then(|s| s.year),
            number: self.number(item),
        }
    }
}

/// What a report calls a Plex title.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Label {
    pub title: String,
    pub year: Option<i64>,
    pub number: Option<(i64, i64)>,
}

fn names(item: &Item) -> Vec<&str> {
    std::iter::once(item.title.as_str())
        .chain(item.original_title.as_deref())
        .collect()
}
