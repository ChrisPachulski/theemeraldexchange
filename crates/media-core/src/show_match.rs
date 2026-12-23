//! Choosing between same-name TMDB series with evidence from the show folder.
//!
//! A TV title search often returns several entries that score the same against
//! the folder's name: "Teenage Mutant Ninja Turtles" is TMDB 160 (1987), 2284
//! (2003) and 51817 (2012); "Avatar: The Last Airbender" is 246 (2005) and
//! 82452 (2024); "One Piece" is the anime 37854 and the live action 111110.
//! The tie used to fall to TMDB's popularity order, which moves: a remake's
//! release week flipped the library to the remake, and every later scan kept
//! whatever it had stored. Episode titles, air dates and stills then came from
//! the wrong series.
//!
//! The files on disk say which series they are. Sonarr names them the way
//! TheTVDB numbers the show, so a candidate that has no season 10 cannot be
//! the TMNT folder with a "Season 10", and one whose season 1 has 8 episodes
//! cannot be the Avatar folder holding S01E20. [`rank`] narrows the tied
//! candidates with that evidence, strongest first:
//!
//! 1. a TVDB id in the folder name (`{tvdb-74582}`, `[tvdbid-74582]`), which
//!    only a person or Sonarr's naming template puts there;
//! 2. size: the candidate has at least 3/4 as many regular episodes as the
//!    folder holds distinct ones. Numbering-agnostic, so an anime TMDB keeps
//!    as one long season (Dragon Ball Super, 1 x 131) survives a folder in
//!    TVDB seasons 1-5, while a 4-episode entry cannot be 121 Thomas files;
//! 3. the exact title: when the search ties a show with its spin-offs by
//!    word subset ("Friends" / "Among Friends", "The Great British Bake Off"
//!    / "...: An Extra Slice"), the entries named exactly like the query;
//! 4. season coverage: a season at least as high as the highest local one;
//! 5. episode coverage: every local SxxEyy within the season episode counts;
//! 6. the TVDB id in the folder's `tvshow.nfo`. Jellyfin writes those from its
//!    own match, and 5 of 136 on the household library disagree with Sonarr
//!    (Cowboy Bebop's points at the live action, Bake Off's at An Extra
//!    Slice), so it ranks below what the files themselves show;
//! 7. the folder's `(YYYY)` year against the candidate's first air year (+-1);
//! 8. running time: the median probed duration of the folder's regular
//!    episodes against the episode runtime TMDB lists for the candidate
//!    ([`crate::runtime_evidence::episode_fits`]). A folder holding S01E01-08
//!    fits both Avatars by count; 24-minute files are the cartoon, hour-long
//!    ones the live action. Last, because TMDB's runtimes are the loosest
//!    fact here (a broadcast slot as often as a running time), and a
//!    candidate with none listed is never ruled out by it.
//!
//! Each step narrows only when it splits the candidates (some pass, some
//! fail); when all pass or all fail it carries no information and the next
//! step decides. What is left keeps TMDB's order. A split TMDB show such as
//! The Great British Bake Off (17 local series, neither entry has 17) is
//! therefore never re-decided by coverage; [`crate::tmdb_split`] chains it.
//!
//! Everything here is pure except [`ShowEvidence::gather`], which reads the
//! show folder (season folders, file names, `tvshow.nfo`) once per scan. The
//! median duration is not on disk: the scanner fills it from the durations it
//! probed ([`ShowEvidence::median_runtime_secs`]).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::Value;

use crate::filename::{self, ParsedName};

/// Season numbers at or above this are years ("Season 2024" of a daily show),
/// which say nothing about a series' season count.
const YEAR_SEASON: i64 = 1900;

/// A `tvshow.nfo` larger than this is not read (a real one is a few KB).
const MAX_NFO_BYTES: u64 = 1 << 20;

/// What the show folder says about which series it holds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ShowEvidence {
    /// TVDB id from a `{tvdb-N}` / `[tvdbid-N]` tag in the folder name.
    pub folder_tvdb: Option<i64>,
    /// TVDB id from the folder's `tvshow.nfo`.
    pub nfo_tvdb: Option<i64>,
    /// `(YYYY)` in the folder name.
    pub folder_year: Option<i64>,
    /// Local regular season (1..1900) to the episode numbers on disk in it;
    /// empty when the season folder exists but no file in it parsed.
    pub seasons: BTreeMap<i64, BTreeSet<i64>>,
    /// Median probed duration (seconds) of the folder's regular episode
    /// files ([`crate::runtime_evidence::median_secs`]); `None` until the
    /// scanner has probed enough of them. Never set by [`Self::gather`].
    pub median_runtime_secs: Option<i64>,
}

impl ShowEvidence {
    /// No evidence at all: ranking cannot tell candidates apart.
    pub fn is_empty(&self) -> bool {
        self.folder_tvdb.is_none()
            && self.nfo_tvdb.is_none()
            && self.folder_year.is_none()
            && self.seasons.is_empty()
            && self.median_runtime_secs.is_none()
    }

    /// The TVDB id the folder carries, the name tag before the NFO.
    pub fn local_tvdb(&self) -> Option<i64> {
        self.folder_tvdb.or(self.nfo_tvdb)
    }

    /// Highest local regular season.
    pub fn max_season(&self) -> Option<i64> {
        self.seasons.keys().next_back().copied()
    }

    /// Distinct local regular episodes.
    pub fn episode_count(&self) -> i64 {
        self.seasons.values().map(|eps| eps.len() as i64).sum()
    }

    /// Record one local episode. Specials, year-numbered seasons and
    /// episode 0 record nothing beyond the season itself.
    pub fn note_episode(&mut self, season: i64, episode: i64) {
        if !(1..YEAR_SEASON).contains(&season) {
            return;
        }
        let eps = self.seasons.entry(season).or_default();
        if episode >= 1 {
            eps.insert(episode);
        }
    }

    /// Read the evidence from a show folder: its name, `tvshow.nfo`, the
    /// "Season N" folders and the SxxEyy of the video files in them and at
    /// the top level. Blocking file I/O; unreadable parts are skipped.
    pub fn gather(folder: &Path) -> Self {
        let mut ev = ShowEvidence::default();
        if let Some(name) = folder.file_name().and_then(|n| n.to_str()) {
            ev.folder_tvdb = folder_tvdb_tag(name);
            ev.folder_year = folder_year(name);
        }
        ev.nfo_tvdb = read_nfo(&folder.join("tvshow.nfo"))
            .as_deref()
            .and_then(nfo_tvdb);
        let Ok(entries) = std::fs::read_dir(folder) else {
            return ev;
        };
        for entry in entries.flatten() {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                if let Some(season) = season_dir_number(&name) {
                    ev.note_episode(season, 0);
                    note_files(&mut ev, &entry.path());
                }
            } else {
                note_file(&mut ev, &entry.path(), &name);
            }
        }
        ev
    }
}

fn note_files(ev: &mut ShowEvidence, dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if let Ok(name) = entry.file_name().into_string() {
            note_file(ev, &entry.path(), &name);
        }
    }
}

/// Note one file's season and episode, numbered the way the scanner numbers
/// it ([`filename::classify`] under a Shows root), so a bare "S01E02 -
/// Title.mkv" counts as the S01E02 it is filed as. The path parser's second
/// reading is left out ([`filename::classify_without_fallback`]): this
/// evidence can rule a show's stored match out, and a number only that
/// reading gives must not move a match that stands.
fn note_file(ev: &mut ShowEvidence, path: &Path, name: &str) {
    if !crate::scanner::is_video_file(name) {
        return;
    }
    if let ParsedName::Episode {
        season, episode, ..
    } = filename::classify_without_fallback(filename::RootKind::Shows, path, name)
    {
        ev.note_episode(season, episode);
    }
}

fn read_nfo(path: &Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_NFO_BYTES {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// The folder a show's files belong to: the file's parent, or the
/// grandparent when the parent is a "Season N" / "Specials" folder.
pub fn show_folder(file: &Path) -> Option<PathBuf> {
    let parent = file.parent()?;
    let name = parent.file_name()?.to_str()?;
    if season_dir_number(name).is_some() || name.trim().eq_ignore_ascii_case("specials") {
        parent.parent().map(Path::to_path_buf)
    } else {
        Some(parent.to_path_buf())
    }
}

/// The season number of a "Season 03" / "Series 3" / "season_3" folder name.
pub fn season_dir_number(name: &str) -> Option<i64> {
    let lower = name.trim().to_ascii_lowercase();
    let rest = lower
        .strip_prefix("season")
        .or_else(|| lower.strip_prefix("series"))?;
    let digits = rest.trim_start_matches([' ', '_', '.', '-']);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// TVDB id from a `{tvdb-123}`, `[tvdbid-123]` or `[tvdb=123]` folder tag.
pub fn folder_tvdb_tag(name: &str) -> Option<i64> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"(?i)[\[{]\s*tvdb(?:id)?\s*[-=]\s*(\d+)\s*[\]}]").expect("tvdb tag regex")
    });
    re.captures(name)?
        .get(1)?
        .as_str()
        .parse()
        .ok()
        .filter(|id| *id > 0)
}

/// The last `(YYYY)` in a folder name, 1900-2099.
pub fn folder_year(name: &str) -> Option<i64> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"\((\d{4})\)").expect("folder year regex"));
    re.captures_iter(name)
        .filter_map(|c| c.get(1)?.as_str().parse::<i64>().ok())
        .filter(|y| (1900..=2099).contains(y))
        .last()
}

/// TVDB id from a Kodi/Jellyfin `tvshow.nfo`: `<tvdbid>N</tvdbid>` or
/// `<uniqueid type="tvdb">N</uniqueid>`.
pub fn nfo_tvdb(text: &str) -> Option<i64> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(
            r#"(?i)<tvdbid>\s*(\d+)\s*</tvdbid>|<uniqueid[^>]*type\s*=\s*"tvdb"[^>]*>\s*(\d+)\s*</uniqueid>"#,
        )
        .expect("nfo tvdb regex")
    });
    let caps = re.captures(text)?;
    caps.get(1)
        .or_else(|| caps.get(2))?
        .as_str()
        .parse()
        .ok()
        .filter(|id| *id > 0)
}

/// One TMDB TV entry, as read from `/tv/{id}?append_to_response=external_ids`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub tmdb_id: i64,
    /// `name` and `original_name`.
    pub names: Vec<String>,
    pub first_air_year: Option<i64>,
    pub tvdb_id: Option<i64>,
    /// Regular season number to its episode count (specials excluded).
    pub seasons: BTreeMap<i64, i64>,
    /// Episode runtimes TMDB lists, in minutes: `episode_run_time`, or when
    /// that is empty the runtime of `last_episode_to_air`. Empty when TMDB
    /// lists neither.
    pub episode_minutes: Vec<i64>,
}

impl Candidate {
    /// Parse a TMDB TV details document; `None` without an id.
    pub fn from_details(doc: &Value) -> Option<Self> {
        let tmdb_id = doc.get("id")?.as_i64()?;
        let names = ["name", "original_name"]
            .iter()
            .filter_map(|k| doc.get(*k).and_then(Value::as_str))
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        let first_air_year = doc
            .get("first_air_date")
            .and_then(Value::as_str)
            .and_then(|d| d.get(..4))
            .and_then(|y| y.parse().ok());
        let tvdb_id = doc
            .pointer("/external_ids/tvdb_id")
            .and_then(Value::as_i64)
            .filter(|id| *id > 0);
        let seasons = doc
            .get("seasons")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|s| {
                let n = s.get("season_number")?.as_i64()?;
                let count = s.get("episode_count").and_then(Value::as_i64).unwrap_or(0);
                (n >= 1).then_some((n, count))
            })
            .collect();
        let mut episode_minutes: Vec<i64> = doc
            .get("episode_run_time")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(crate::runtime_evidence::listed_minutes)
            .collect();
        if episode_minutes.is_empty() {
            episode_minutes.extend(
                doc.pointer("/last_episode_to_air/runtime")
                    .and_then(crate::runtime_evidence::listed_minutes),
            );
        }
        Some(Candidate {
            tmdb_id,
            names,
            first_air_year,
            tvdb_id,
            seasons,
            episode_minutes,
        })
    }

    fn max_season(&self) -> Option<i64> {
        self.seasons.keys().next_back().copied()
    }

    /// Regular episodes across all seasons.
    fn episode_total(&self) -> i64 {
        self.seasons.values().sum()
    }

    /// Every local season exists here with at least as many episodes as the
    /// highest local episode number in it.
    fn covers_episodes(&self, local: &BTreeMap<i64, BTreeSet<i64>>) -> bool {
        local.iter().all(|(season, eps)| {
            let max = eps.last().copied().unwrap_or(0);
            self.seasons.get(season).is_some_and(|n| *n >= max)
        })
    }

    /// Named exactly like `query` (same title words; `&` and stopwords
    /// aside), by its name or original name.
    fn named(&self, query: &BTreeSet<String>) -> bool {
        self.names.iter().any(|n| &word_set(n) == query)
    }
}

/// Keep the candidates passing `pred` when that splits them; otherwise keep
/// all (the step carries no information).
fn narrow(keep: &mut Vec<&Candidate>, pred: impl Fn(&Candidate) -> bool) {
    let hits: Vec<&Candidate> = keep.iter().copied().filter(|c| pred(c)).collect();
    if !hits.is_empty() && hits.len() < keep.len() {
        *keep = hits;
    }
}

fn word_set(s: &str) -> BTreeSet<String> {
    crate::tmdb::title_tokens(s).into_iter().collect()
}

/// Whether the folder rules `c` out on its own, whatever the other
/// candidates: a first air year more than one off the folder's `(YYYY)`, or
/// fewer than 3/4 of the folder's distinct episodes. Applied to entries the
/// search did not tie, which [`rank`] would otherwise keep by default when
/// they are the only candidate.
pub fn fits(c: &Candidate, ev: &ShowEvidence) -> bool {
    let era = match (ev.folder_year, c.first_air_year) {
        (Some(want), Some(got)) => (want - got).abs() <= 1,
        _ => true,
    };
    let local = ev.episode_count();
    era && (local == 0 || c.episode_total() * 4 >= local * 3)
}

/// The candidates the local evidence cannot rule out, in `pool` order
/// (TMDB's ranking), for a search for `query`. Never empty for a non-empty
/// pool. The steps and their order are in the module docs.
pub fn rank(pool: &[Candidate], ev: &ShowEvidence, query: &str) -> Vec<i64> {
    let mut keep: Vec<&Candidate> = pool.iter().collect();
    if let Some(tag) = ev.folder_tvdb {
        narrow(&mut keep, |c| c.tvdb_id == Some(tag));
    }
    let local = ev.episode_count();
    if local > 0 {
        narrow(&mut keep, |c| c.episode_total() * 4 >= local * 3);
    }
    let words = word_set(query);
    if !words.is_empty() {
        narrow(&mut keep, |c| c.named(&words));
    }
    if let Some(max) = ev.max_season() {
        narrow(&mut keep, |c| c.max_season().is_some_and(|m| m >= max));
    }
    if !ev.seasons.is_empty() {
        narrow(&mut keep, |c| c.covers_episodes(&ev.seasons));
    }
    if let Some(nfo) = ev.nfo_tvdb {
        narrow(&mut keep, |c| c.tvdb_id == Some(nfo));
    }
    if let Some(year) = ev.folder_year {
        narrow(&mut keep, |c| {
            c.first_air_year.is_some_and(|y| (y - year).abs() <= 1)
        });
    }
    if let Some(secs) = ev.median_runtime_secs {
        narrow_by_runtime(&mut keep, secs);
    }
    keep.iter().map(|c| c.tmdb_id).collect()
}

/// The runtime step: drop the candidates whose every listed episode runtime
/// the folder's median rules out, but only when some other candidate's
/// listed runtime fits it. A candidate with no listed runtime stays: nothing
/// rules it out. Unlike [`narrow`], "all the rest are unknown" is not a
/// split: with no candidate positively fitting, a slot-length runtime that
/// happens to miss would otherwise hand the show to an entry nothing speaks
/// for.
fn narrow_by_runtime(keep: &mut Vec<&Candidate>, median_secs: i64) {
    let fits = |c: &Candidate| {
        c.episode_minutes
            .iter()
            .any(|m| crate::runtime_evidence::episode_fits(median_secs, *m))
    };
    let ruled_out = |c: &Candidate| !c.episode_minutes.is_empty() && !fits(c);
    if keep.iter().any(|c| fits(c)) && keep.iter().any(|c| ruled_out(c)) {
        keep.retain(|c| !ruled_out(c));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn season_folder_names() {
        for (name, want) in [
            ("Season 1", Some(1)),
            ("Season 03", Some(3)),
            ("season_10", Some(10)),
            ("Series 2", Some(2)),
            ("Season 2024", Some(2024)),
            ("Specials", None),
            ("Season", None),
            ("Seasons", None),
            ("Season 1 (2005)", None),
            ("Featurettes", None),
        ] {
            assert_eq!(season_dir_number(name), want, "{name}");
        }
    }

    #[test]
    fn show_folder_skips_season_and_specials_folders() {
        for (file, want) in [
            ("/lib/Show/Season 1/x.mkv", "/lib/Show"),
            ("/lib/Show/Specials/x.mkv", "/lib/Show"),
            ("/lib/Show/x.mkv", "/lib/Show"),
        ] {
            assert_eq!(
                show_folder(Path::new(file)),
                Some(PathBuf::from(want)),
                "{file}"
            );
        }
    }

    #[test]
    fn folder_name_tags_and_years() {
        assert_eq!(folder_tvdb_tag("Avatar (2005) {tvdb-74852}"), Some(74852));
        assert_eq!(folder_tvdb_tag("Avatar [tvdbid-74852]"), Some(74852));
        assert_eq!(folder_tvdb_tag("Avatar [TVDB=74852]"), Some(74852));
        assert_eq!(folder_tvdb_tag("Avatar {tmdb-246}"), None);
        assert_eq!(folder_tvdb_tag("Avatar - The Last Airbender"), None);
        assert_eq!(folder_year("Lost in Space (2018)"), Some(2018));
        assert_eq!(folder_year("ONE PIECE (2023) {tvdb-392276}"), Some(2023));
        assert_eq!(folder_year("Show (1850)"), None);
        assert_eq!(folder_year("1923"), None);
    }

    #[test]
    fn nfo_tvdb_ids() {
        assert_eq!(
            nfo_tvdb("<tvshow>\n  <tvdbid>74852</tvdbid>\n</tvshow>"),
            Some(74852)
        );
        assert_eq!(
            nfo_tvdb(r#"<uniqueid type="tvdb" default="false">74852</uniqueid>"#),
            Some(74852)
        );
        // Jellyfin's Thomas NFO: only its own (wrong) TMDB id, never read.
        assert_eq!(nfo_tvdb("<tvshow><tmdbid>242531</tmdbid></tvshow>"), None);
        assert_eq!(nfo_tvdb("<tvdbid>0</tvdbid>"), None);
    }

    #[test]
    fn gather_reads_name_nfo_season_folders_and_episode_files() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("Show (2005) {tvdb-11}");
        for sub in [
            "Season 1",
            "Season 2",
            "Specials",
            "Featurettes",
            "Season 2024",
        ] {
            std::fs::create_dir_all(dir.join(sub)).unwrap();
        }
        for file in [
            "Season 1/Show - S01E03 - Three.mkv",
            "Season 1/Show - S01E01 - One.mp4",
            "Season 1/Show - S01E01 - One.en.srt",
            "Specials/Show - S00E01 - Pilot.mkv",
            "Featurettes/Show - S05E09 - Making Of.mkv",
            "Season 2024/Show - S2024E01.mkv",
            "Show - S03E02 - Loose.mkv",
            "tvshow.nfo",
        ] {
            std::fs::write(dir.join(file), b"").unwrap();
        }
        std::fs::write(dir.join("tvshow.nfo"), "<tvdbid>22</tvdbid>").unwrap();
        let ev = ShowEvidence::gather(&dir);
        assert_eq!(ev.folder_tvdb, Some(11));
        assert_eq!(ev.nfo_tvdb, Some(22));
        assert_eq!(ev.local_tvdb(), Some(11));
        assert_eq!(ev.folder_year, Some(2005));
        let seasons: Vec<(i64, Vec<i64>)> = ev
            .seasons
            .iter()
            .map(|(s, eps)| (*s, eps.iter().copied().collect()))
            .collect();
        assert_eq!(seasons, vec![(1, vec![1, 3]), (2, vec![]), (3, vec![2])]);
        assert_eq!((ev.max_season(), ev.episode_count()), (Some(3), 3));
        assert!(ShowEvidence::gather(&root.path().join("missing")).is_empty());
    }

    fn candidate(id: i64, name: &str, year: i64, tvdb: Option<i64>, seasons: &[i64]) -> Candidate {
        let seasons: Vec<serde_json::Value> = seasons
            .iter()
            .zip(1..)
            .map(|(n, s)| json!({ "season_number": s, "episode_count": n }))
            .collect();
        Candidate::from_details(&json!({
            "id": id,
            "name": name,
            "first_air_date": format!("{year}-01-01"),
            "seasons": seasons,
            "external_ids": { "tvdb_id": tvdb },
        }))
        .unwrap()
    }

    fn evidence(seasons: &[i64]) -> ShowEvidence {
        let mut ev = ShowEvidence::default();
        for (n, s) in seasons.iter().zip(1..) {
            for e in 1..=*n {
                ev.note_episode(s, e);
            }
        }
        ev
    }

    #[test]
    fn details_parse_skips_specials() {
        let c = Candidate::from_details(&json!({
            "id": 246,
            "name": "Avatar: The Last Airbender",
            "original_name": "Avatar: The Last Airbender",
            "first_air_date": "2005-02-21",
            "seasons": [
                { "season_number": 0, "episode_count": 24 },
                { "season_number": 1, "episode_count": 20 },
            ],
            "external_ids": { "tvdb_id": 74852 },
        }))
        .unwrap();
        assert_eq!((c.first_air_year, c.tvdb_id), (Some(2005), Some(74852)));
        assert_eq!(c.seasons, BTreeMap::from([(1, 20)]));
        assert!(Candidate::from_details(&json!({ "name": "no id" })).is_none());
    }

    #[test]
    fn a_step_that_does_not_split_the_candidates_decides_nothing() {
        let a = candidate(1, "Show", 2001, None, &[10]);
        let b = candidate(2, "Show", 2001, None, &[10]);
        // Both cover, both share the name and year: TMDB's order stays.
        assert_eq!(
            rank(&[a.clone(), b.clone()], &evidence(&[10]), "Show"),
            vec![1, 2]
        );
        // Neither covers 17 seasons: still no information.
        assert_eq!(rank(&[a, b], &evidence(&[1; 17]), "Show"), vec![1, 2]);
        assert_eq!(rank(&[], &evidence(&[1]), "Show"), Vec::<i64>::new());
    }

    #[test]
    fn coverage_outranks_a_wrong_nfo_and_the_folder_tag_outranks_coverage() {
        // Cowboy Bebop: Jellyfin's NFO points at the 10-episode live action;
        // the folder holds the 26-episode anime.
        let live = candidate(1, "Cowboy Bebop", 2021, Some(367234), &[10]);
        let anime = candidate(2, "Cowboy Bebop", 1998, Some(76885), &[26]);
        let mut ev = evidence(&[26]);
        ev.nfo_tvdb = Some(367234);
        assert_eq!(
            rank(&[live.clone(), anime.clone()], &ev, "Cowboy Bebop"),
            vec![2]
        );
        // With one season of 8 local files both fit, and the NFO decides.
        let mut few = evidence(&[8]);
        few.nfo_tvdb = Some(367234);
        assert_eq!(
            rank(&[anime.clone(), live.clone()], &few, "Cowboy Bebop"),
            vec![1]
        );
        // A folder-name tag is the owner's word, above the files.
        ev.folder_tvdb = Some(367234);
        assert_eq!(rank(&[live, anime], &ev, "Cowboy Bebop"), vec![1]);
    }

    #[test]
    fn size_runs_before_seasons_and_exact_name_before_seasons() {
        // Dragon Ball Super: one TMDB season of 131 against TVDB seasons 1-5.
        let dbs = candidate(62715, "Dragon Ball Super", 2015, None, &[131]);
        let heroes = candidate(
            80020,
            "Super Dragon Ball Heroes",
            2018,
            None,
            &[10, 10, 10, 10, 10, 10],
        );
        let ev = evidence(&[14, 13, 19, 30, 55]);
        assert_eq!(rank(&[heroes, dbs], &ev, "Dragon Ball Super"), vec![62715]);
        // Thomas: the exact name has 4 episodes, the folder 17 seasons.
        let exact = candidate(
            242531,
            "Thomas the Tank Engine and Friends",
            2022,
            None,
            &[4],
        );
        let real = candidate(2304, "Thomas & Friends", 1984, Some(78949), &[26; 24]);
        let ev = evidence(&[7; 17]);
        assert_eq!(
            rank(&[exact, real], &ev, "Thomas the Tank Engine & Friends"),
            vec![2304]
        );
    }

    fn runtime_fixture(id: i64) -> Candidate {
        let fx: Value =
            serde_json::from_str(include_str!("../tests/fixtures/tmdb-show-runtime.json"))
                .expect("show runtime fixture parses");
        Candidate::from_details(&fx["tv"][id.to_string()]).expect("fixture candidate")
    }

    #[test]
    fn details_parse_episode_runtimes() {
        assert_eq!(runtime_fixture(246).episode_minutes, vec![24]);
        // No episode_run_time: the last aired episode's.
        assert_eq!(runtime_fixture(82452).episode_minutes, vec![62]);
        assert!(runtime_fixture(900001).episode_minutes.is_empty());
        let zero = Candidate::from_details(&json!({ "id": 1, "episode_run_time": [0] })).unwrap();
        assert!(zero.episode_minutes.is_empty());
    }

    #[test]
    fn runtime_tells_the_cartoon_from_the_live_action_when_counts_cannot() {
        // Eight files of season 1: both Avatars hold them, TMDB's order
        // (the 2024 series first, in its release month) decided.
        let pool = [runtime_fixture(82452), runtime_fixture(246)];
        let name = "Avatar The Last Airbender";
        let mut ev = evidence(&[8]);
        assert_eq!(rank(&pool, &ev, name), vec![82452, 246]);
        // 23-minute files are the cartoon.
        ev.median_runtime_secs = Some(23 * 60 + 10);
        assert_eq!(rank(&pool, &ev, name), vec![246]);
        // Hour-long files are the live action.
        ev.median_runtime_secs = Some(58 * 60);
        assert_eq!(rank(&pool, &ev, name), vec![82452]);
        // 40-minute files fit neither listing: nothing is decided.
        ev.median_runtime_secs = Some(40 * 60);
        assert_eq!(rank(&pool, &ev, name), vec![82452, 246]);
    }

    #[test]
    fn runtime_ranks_below_every_other_step() {
        // Twenty files of season 1 cannot be the 8-episode series, whatever
        // their length says.
        let pool = [runtime_fixture(82452), runtime_fixture(246)];
        let mut ev = evidence(&[20]);
        ev.median_runtime_secs = Some(58 * 60);
        assert_eq!(rank(&pool, &ev, "Avatar The Last Airbender"), vec![246]);
        // The folder's year outranks it too.
        let mut ev = evidence(&[8]);
        ev.folder_year = Some(2024);
        ev.median_runtime_secs = Some(23 * 60);
        assert_eq!(rank(&pool, &ev, "Avatar The Last Airbender"), vec![82452]);
    }

    #[test]
    fn a_candidate_without_a_listed_runtime_is_never_ruled_out_by_it() {
        let name = "Avatar The Last Airbender";
        let mut ev = evidence(&[8]);
        ev.median_runtime_secs = Some(23 * 60);
        // The cartoon fits, the live action is ruled out, the unlisted
        // entry stays, in TMDB's order.
        let pool = [
            runtime_fixture(900001),
            runtime_fixture(82452),
            runtime_fixture(246),
        ];
        assert_eq!(rank(&pool, &ev, name), vec![900001, 246]);
        // Nothing positively fits: a miss alone moves nothing.
        let pool = [runtime_fixture(82452), runtime_fixture(900001)];
        assert_eq!(rank(&pool, &ev, name), vec![82452, 900001]);
        // Runtime is evidence, so a folder with only that is not empty.
        let only = ShowEvidence {
            median_runtime_secs: Some(60),
            ..ShowEvidence::default()
        };
        assert!(!only.is_empty());
    }

    #[test]
    fn the_folder_year_breaks_the_last_tie() {
        let old = candidate(3051, "Lost in Space", 1965, Some(72923), &[29, 30, 24]);
        let new = candidate(75758, "Lost in Space", 2018, Some(343253), &[10, 10, 8]);
        let mut ev = evidence(&[1, 1, 1]);
        assert_eq!(
            rank(&[old.clone(), new.clone()], &ev, "Lost in Space"),
            vec![3051, 75758]
        );
        ev.folder_year = Some(2018);
        assert_eq!(rank(&[old, new], &ev, "Lost in Space"), vec![75758]);
    }
}
