//! Episode text gate: reads what is said in an episode file against what
//! TMDB says happens in each episode of its show ([`crate::episode_text`]).
//!
//! Two outcomes, both only on a clear match (one episode wins on four
//! distinct words, two of them names, at twice the runner-up's score):
//!
//! * a file the parser left unnumbered (a row at episode 0) is PLACED on the
//!   episode its text names, when that slot is free, agrees with the file's
//!   season folder if it has one, and no admin bound the show or the file
//!   (`shows.match_locked`, `match_overrides`). The same move
//!   [`super::place_absolute_episodes`] makes by number, and like it the
//!   row is titled at once (one episode request);
//! * a numbered file whose text names another episode than its slot is
//!   FLAGGED in `episode_text_flags`, beside the duplicate gate's flags
//!   (`GET /api/media/duplicates`). Nothing is moved, deleted or unlinked:
//!   only a person can tell whether the file or the numbering is wrong.
//!
//! Where the text comes from, cheapest first, and nothing else:
//!
//! 1. a sidecar `.srt`/`.vtt` beside the file (`Name.srt`, `Name.en.srt`),
//!    English or untagged;
//! 2. the subtitle store (`MEDIA_SUBTITLES_DIR`, `episode_{id}_{lang}_{source}
//!    .vtt`): an OpenSubtitles download or a Whisper transcript someone asked
//!    for.
//!
//! The gate never runs Whisper, never downloads a subtitle and never demuxes
//! an embedded text track; a file with neither source is not a candidate.
//! Embedded tracks are the larger source and the missing one: extracting them
//! needs an ffmpeg read of the whole file, which belongs in a paced pass like
//! the duplicate gate's, not here.
//!
//! What a flag can and cannot mean. A store subtitle downloaded for the slot
//! describes the slot, not the file, so it can only ever agree: it produces
//! no flag, true or false. A flag on a show whose files are numbered another
//! way than TMDB's own seasons (DVD order, with no TVDB episode group chosen)
//! is true of every file of it and says the numbering is off, not the file.
//! Shows on an episode group or a split chain are skipped (their slots are
//! not TMDB's), as are specials (TVDB and TMDB number them independently)
//! and files backing several episode rows.
//!
//! Cost: a directory listing per season folder per pass, and for a show with
//! a subtitle not yet judged, one `/tv/{id}` plus one request per season,
//! once. `episode_text_checks` remembers each judged file, so a later pass
//! asks TMDB nothing until a file, its subtitle, its slot or its match
//! changes. Off unless `MEDIA_TEXT_GATE=on`: the thresholds have not been
//! measured against a real library yet.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::db::Db;
use crate::episode_text::{self, EpisodeText};
use crate::error::AppError;
use crate::tmdb::{TmdbClient, TmdbFetch};

/// Version of the judging recipe (the scorer's weights and thresholds, the
/// sources read). Bumping it re-judges every file once and drops flags found
/// under the old recipe.
pub const TEXT_RULE: i64 = 1;

/// Delay before the first pass after boot.
pub const BOOT_DELAY: Duration = Duration::from_secs(10 * 60);
/// Pause between judged files.
pub const PACE: Duration = Duration::from_millis(250);
/// How often a running scan is polled for.
pub const SCAN_POLL: Duration = Duration::from_secs(5);
/// Pause between passes: subtitles arrive rarely.
pub const IDLE: Duration = Duration::from_secs(6 * 60 * 60);

/// A series with more seasons than this is not fetched (one request each).
const MAX_SEASONS: usize = 60;

#[derive(Debug, Clone, Copy)]
pub struct Pacing {
    pub pace: Duration,
    pub scan_poll: Duration,
}

impl Default for Pacing {
    fn default() -> Self {
        Pacing {
            pace: PACE,
            scan_poll: SCAN_POLL,
        }
    }
}

/// What one pass did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PassReport {
    /// Episode files with a subtitle text not yet judged as they are now.
    pub due: u64,
    /// Files judged (a check row written).
    pub judged: u64,
    /// Unnumbered files placed on the episode their text names.
    pub placed: u64,
    /// Files flagged: their text names another episode than their slot.
    pub flagged: u64,
    /// Due files left for the next pass: TMDB failed, or the text could not
    /// be read.
    pub deferred: u64,
}

/// A subtitle text found for an episode file.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TextSource {
    path: PathBuf,
    /// `sidecar` or `store`.
    kind: &'static str,
    bytes: i64,
}

/// Whether a subtitle language tag is English or says nothing (`und`, or no
/// tag): TMDB's overviews are read in English.
fn english_rank(tag: Option<&str>) -> Option<u8> {
    match tag.map(str::to_ascii_lowercase).as_deref() {
        Some("en" | "eng" | "english") => Some(0),
        Some(t) if t.starts_with("en-") => Some(0),
        None | Some("und") => Some(1),
        Some(_) => None,
    }
}

/// The sidecar subtitle of `video` among its folder's file `names`:
/// `<stem>.srt`, `<stem>.<tags>.srt` or `.vtt`, English before untagged,
/// then by name. Forced tracks (signs and foreign lines only) and other
/// languages are not read.
fn pick_sidecar<'a>(video: &str, names: &'a [String]) -> Option<&'a str> {
    let stem = Path::new(video).file_stem()?.to_str()?;
    let mut best: Option<(u8, &str)> = None;
    for name in names {
        let Some(rest) = name.strip_prefix(stem).and_then(|r| r.strip_prefix('.')) else {
            continue;
        };
        let mut tags: Vec<String> = rest.split('.').map(str::to_ascii_lowercase).collect();
        if !matches!(tags.pop().as_deref(), Some("srt" | "vtt")) {
            continue;
        }
        if tags.iter().any(|t| t == "forced") {
            continue;
        }
        tags.retain(|t| !matches!(t.as_str(), "sdh" | "hi" | "cc" | "default"));
        let rank = match tags.as_slice() {
            [] => english_rank(None),
            [lang] => english_rank(Some(lang)),
            // More dots than a language tag: another file's name.
            _ => None,
        };
        if let Some(rank) = rank
            && best.is_none_or(|(r, n)| (rank, name.as_str()) < (r, n))
        {
            best = Some((rank, name));
        }
    }
    best.map(|(_, name)| name)
}

/// The subtitle store's episode files by episode id: `(rank, file name)`
/// for `episode_{id}_{lang}_{source}.vtt`, English or untagged only.
fn store_index(names: &[String]) -> HashMap<i64, (u8, String)> {
    let mut index: HashMap<i64, (u8, String)> = HashMap::new();
    for name in names {
        let Some((id, lang)) = name
            .strip_prefix("episode_")
            .and_then(|r| r.strip_suffix(".vtt"))
            .and_then(|r| {
                let mut parts = r.splitn(3, '_');
                let id: i64 = parts.next()?.parse().ok()?;
                let lang = parts.next()?;
                // `{lang}_{source}`: a name without a source is not the
                // store's.
                parts.next().map(|_| (id, lang))
            })
        else {
            continue;
        };
        let Some(rank) = english_rank(Some(lang)) else {
            continue;
        };
        let entry = (rank, name.clone());
        if index.get(&id).is_none_or(|have| entry < *have) {
            index.insert(id, entry);
        }
    }
    index
}

/// The file names in `dir` (empty when it cannot be read). Blocking.
fn list_dir(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .filter_map(|e| e.file_name().into_string().ok())
                .collect()
        })
        .unwrap_or_default()
}

/// A regular file's size when it is a readable subtitle of sane size.
fn subtitle_size(path: &Path) -> Option<i64> {
    let meta = std::fs::metadata(path).ok()?;
    (meta.is_file() && meta.len() > 0 && meta.len() <= crate::subtitles::MAX_SUBTITLE_BYTES as u64)
        .then_some(meta.len() as i64)
}

/// `(episode row, show, series, season, episode, tmdb_episode, locked,
/// file, path, size, mtime)`.
type Row = (
    i64,
    i64,
    i64,
    i64,
    i64,
    Option<i64>,
    bool,
    i64,
    String,
    i64,
    String,
);

/// What a file was judged as: `(rule, size, mtime, source, text bytes,
/// season, episode, series)`.
type Check = (i64, i64, String, String, i64, i64, i64, i64);

async fn stamp(db: &Db, row: &Row, slot: (i64, i64), text: &TextSource) -> Result<(), AppError> {
    sqlx::query(
        "INSERT INTO episode_text_checks (file_id, rule, size_bytes, mtime, source, text_bytes, \
         slot_season, slot_episode, tmdb_id, checked_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
         ON CONFLICT(file_id) DO UPDATE SET rule = excluded.rule, \
         size_bytes = excluded.size_bytes, mtime = excluded.mtime, source = excluded.source, \
         text_bytes = excluded.text_bytes, slot_season = excluded.slot_season, \
         slot_episode = excluded.slot_episode, tmdb_id = excluded.tmdb_id, \
         checked_at = excluded.checked_at",
    )
    .bind(row.7)
    .bind(TEXT_RULE)
    .bind(row.9)
    .bind(&row.10)
    .bind(text.kind)
    .bind(text.bytes)
    .bind(slot.0)
    .bind(slot.1)
    .bind(row.2)
    .bind(super::now_rfc3339())
    .execute(&db.pool)
    .await?;
    Ok(())
}

/// Judge one file's text against its show's episodes: place it, flag it, or
/// clear its flag; then remember it was judged.
async fn judge(
    db: &Db,
    tmdb: &TmdbClient,
    row: &Row,
    text: &TextSource,
    plain: &str,
    episodes: &[EpisodeText],
    report: &mut PassReport,
) -> Result<(), AppError> {
    let (ep_id, show_id, _, season, episode, tmdb_episode, locked, file_id, path, ..) = row;
    let found = episode_text::clear_match(plain, episodes);
    let mut slot = (*season, *episode);
    // Any earlier flag was for the file, subtitle or slot as they were.
    sqlx::query("DELETE FROM episode_text_flags WHERE file_id = ?")
        .bind(file_id)
        .execute(&db.pool)
        .await?;
    match found {
        // Unnumbered: place it, when nothing speaks against the slot.
        Some(found) if *episode == 0 => {
            let free = sqlx::query_scalar::<_, i64>(
                "SELECT id FROM episodes WHERE show_id = ? AND season = ? AND episode = ?",
            )
            .bind(show_id)
            .bind(found.season)
            .bind(found.episode)
            .fetch_optional(&db.pool)
            .await?
            .is_none();
            let bound = *locked
                || super::fix_match::override_for(db, "show", path)
                    .await?
                    .is_some();
            if found.season >= 1 && (*season == 0 || *season == found.season) && free && !bound {
                super::move_episode(
                    db,
                    (*ep_id, found.season, found.episode, *file_id),
                    *show_id,
                )
                .await?;
                slot = (found.season, found.episode);
                // The moved row is untitled, and the scan looks its file up
                // by the slot its name parses to: title it here.
                super::refetch_episodes(db, tmdb, &[(*show_id, slot.0, slot.1)]).await?;
                report.placed += 1;
                tracing::info!(
                    target: "media_core::text_gate",
                    file_id,
                    path = %path,
                    season = found.season,
                    episode = found.episode,
                    score = found.score,
                    runner_up = found.runner_up,
                    terms = ?found.terms,
                    source = text.kind,
                    "unnumbered episode file placed by its subtitle text"
                );
            }
        }
        // Numbered, regular season: flag a contradiction, move nothing.
        Some(found) if *season >= 1 => {
            let tmdb_slot = (*season, tmdb_episode.unwrap_or(*episode));
            if episode_text::contradicts(&found, tmdb_slot, episodes) {
                sqlx::query(
                    "INSERT INTO episode_text_flags (file_id, show_id, rule, slot_season, \
                     slot_episode, text_season, text_episode, score, runner_up, terms, source, \
                     detected_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                )
                .bind(file_id)
                .bind(show_id)
                .bind(TEXT_RULE)
                .bind(season)
                .bind(episode)
                .bind(found.season)
                .bind(found.episode)
                .bind(found.score)
                .bind(found.runner_up)
                .bind(serde_json::to_string(&found.terms).unwrap_or_else(|_| "[]".into()))
                .bind(text.kind)
                .bind(super::now_rfc3339())
                .execute(&db.pool)
                .await?;
                report.flagged += 1;
                tracing::warn!(
                    target: "media_core::text_gate",
                    file_id,
                    path = %path,
                    slot_season = season,
                    slot_episode = episode,
                    text_season = found.season,
                    text_episode = found.episode,
                    score = found.score,
                    runner_up = found.runner_up,
                    terms = ?found.terms,
                    source = text.kind,
                    "episode file's subtitle text matches another episode than its slot"
                );
            }
        }
        _ => {}
    }
    stamp(db, row, slot, text).await?;
    report.judged += 1;
    Ok(())
}

/// One pass over every episode file of a matched show that has a subtitle
/// text. Never errors: failures are logged and the file is left for the
/// next pass. Never deletes a file or a row.
pub async fn run_pass(
    db: &Db,
    tmdb: &TmdbClient,
    subtitles_dir: &Path,
    scanning: &AtomicBool,
    pacing: Pacing,
) -> PassReport {
    let mut report = PassReport::default();
    if tmdb.api_key.is_none() {
        return report;
    }
    if let Err(e) = pass(db, tmdb, subtitles_dir, scanning, pacing, &mut report).await {
        tracing::warn!(target: "media_core::text_gate", error = %e, "text gate pass failed");
    }
    if report.due > 0 {
        tracing::info!(
            target: "media_core::text_gate",
            due = report.due,
            judged = report.judged,
            placed = report.placed,
            flagged = report.flagged,
            deferred = report.deferred,
            "text gate pass complete"
        );
    }
    report
}

async fn pass(
    db: &Db,
    tmdb: &TmdbClient,
    subtitles_dir: &Path,
    scanning: &AtomicBool,
    pacing: Pacing,
    report: &mut PassReport,
) -> Result<(), AppError> {
    // Flags found under an older recipe are not evidence under this one.
    sqlx::query("DELETE FROM episode_text_flags WHERE rule <> ?")
        .bind(TEXT_RULE)
        .execute(&db.pool)
        .await?;
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT e.id, e.show_id, s.tmdb_id, e.season, e.episode, e.tmdb_episode, \
         s.match_locked, m.id, m.path, m.size_bytes, m.mtime \
         FROM episodes e JOIN shows s ON s.id = e.show_id \
         JOIN media_files m ON m.id = e.file_id \
         WHERE s.tmdb_id IS NOT NULL AND s.tmdb_episode_group IS NULL \
         AND s.tmdb_split_chain IS NULL \
         AND (e.season >= 1 OR e.episode = 0) \
         AND (SELECT COUNT(*) FROM episodes x WHERE x.file_id = e.file_id) = 1 \
         ORDER BY e.show_id, e.season, e.episode",
    )
    .fetch_all(&db.pool)
    .await?;
    let checks: HashMap<i64, Check> =
        sqlx::query_as::<_, (i64, i64, i64, String, String, i64, i64, i64, i64)>(
            "SELECT file_id, rule, size_bytes, mtime, source, text_bytes, slot_season, \
         slot_episode, tmdb_id FROM episode_text_checks",
        )
        .fetch_all(&db.pool)
        .await?
        .into_iter()
        .map(|(file, rule, size, mtime, source, bytes, s, e, tmdb_id)| {
            (file, (rule, size, mtime, source, bytes, s, e, tmdb_id))
        })
        .collect();

    // Find each file's subtitle off the runtime: one listing of the store,
    // one per folder holding episode files.
    let store_dir = subtitles_dir.to_path_buf();
    let wanted: Vec<(i64, String)> = rows.iter().map(|r| (r.0, r.8.clone())).collect();
    let sources: Vec<Option<TextSource>> = tokio::task::spawn_blocking(move || {
        let store = store_index(&list_dir(&store_dir));
        let mut folders: HashMap<PathBuf, Vec<String>> = HashMap::new();
        wanted
            .into_iter()
            .map(|(ep_id, path)| {
                let file = Path::new(&path);
                let sidecar = file.parent().and_then(|dir| {
                    let names = folders
                        .entry(dir.to_path_buf())
                        .or_insert_with(|| list_dir(dir));
                    let name = pick_sidecar(file.file_name()?.to_str()?, names)?;
                    Some((dir.join(name), "sidecar"))
                });
                let (path, kind) =
                    sidecar.or_else(|| Some((store_dir.join(&store.get(&ep_id)?.1), "store")))?;
                let bytes = subtitle_size(&path)?;
                Some(TextSource { path, kind, bytes })
            })
            .collect()
    })
    .await
    .map_err(|e| AppError::Internal(format!("text gate listing: {e}")))?;

    // Per series this pass: its episodes, or `None` when TMDB could not
    // give them (the show's files are deferred or have nothing to judge by).
    let mut listings: HashMap<i64, Option<Vec<EpisodeText>>> = HashMap::new();
    for (row, text) in rows.iter().zip(sources) {
        let Some(text) = text else {
            continue;
        };
        let judged_as = (
            TEXT_RULE,
            row.9,
            row.10.clone(),
            text.kind.to_string(),
            text.bytes,
            row.3,
            row.4,
            row.2,
        );
        if checks.get(&row.7) == Some(&judged_as) {
            continue;
        }
        report.due += 1;
        while scanning.load(Ordering::SeqCst) {
            tokio::time::sleep(pacing.scan_poll).await;
        }
        if report.due > 1 && !pacing.pace.is_zero() {
            tokio::time::sleep(pacing.pace).await;
        }
        if let std::collections::hash_map::Entry::Vacant(vacant) = listings.entry(row.2) {
            vacant.insert(match tmdb.episode_texts(row.2, MAX_SEASONS).await {
                TmdbFetch::Found(episodes) => Some(episodes),
                // Nothing to judge by: remembered, so it is not asked again.
                TmdbFetch::DefinitiveMiss => Some(Vec::new()),
                TmdbFetch::Transient => None,
            });
        }
        let Some(Some(episodes)) = listings.get(&row.2) else {
            report.deferred += 1;
            continue;
        };
        let path = text.path.clone();
        let plain = tokio::task::spawn_blocking(move || {
            std::fs::read(&path)
                .ok()
                .map(|bytes| episode_text::plain_text(&String::from_utf8_lossy(&bytes)))
        })
        .await
        .ok()
        .flatten();
        let Some(plain) = plain else {
            report.deferred += 1;
            continue;
        };
        if let Err(e) = judge(db, tmdb, row, &text, &plain, episodes, report).await {
            tracing::warn!(
                target: "media_core::text_gate",
                file_id = row.7,
                error = %e,
                "text gate: judging failed"
            );
            report.deferred += 1;
        }
    }
    Ok(())
}

/// `MEDIA_TEXT_GATE=on` (or 1/true/yes) enables the background pass; it is
/// off by default.
pub fn enabled_from_env() -> bool {
    matches!(
        std::env::var("MEDIA_TEXT_GATE")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "on" | "1" | "true" | "yes"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tmdb::stub::StubServer;
    use serde_json::{Value, json};
    use tempfile::tempdir;

    const SERIES: i64 = 77;

    fn fixture() -> Value {
        serde_json::from_str(include_str!("../../tests/fixtures/tmdb-episode-text.json"))
            .expect("episode text fixture parses")
    }

    /// TMDB answering `/tv/77` and `/tv/77/season/1` from the fixture.
    fn tmdb_stub() -> StubServer {
        let season = fixture()["season"].clone();
        StubServer::start(move |raw| {
            let path = raw.split('?').next().unwrap_or(raw);
            if path == "/3/tv/77" {
                let doc = json!({"id": SERIES, "seasons": [{"season_number": 1}]});
                (200, doc.to_string())
            } else if path == "/3/tv/77/season/1" {
                (200, season.to_string())
            } else if path == "/3/tv/77/season/1/episode/4" {
                (200, season["episodes"][3].to_string())
            } else {
                (404, "{}".to_string())
            }
        })
    }

    struct Lib {
        db: Db,
        root: tempfile::TempDir,
        show: i64,
    }

    impl Lib {
        async fn new() -> Self {
            let db = Db::connect_memory().await.unwrap();
            let show = sqlx::query(
                "INSERT INTO shows (title, added_at, tmdb_id) VALUES ('Harbour', 't', ?)",
            )
            .bind(SERIES)
            .execute(&db.pool)
            .await
            .unwrap()
            .last_insert_rowid();
            let root = tempdir().unwrap();
            std::fs::create_dir_all(root.path().join("Harbour/Season 1")).unwrap();
            std::fs::create_dir_all(root.path().join("store")).unwrap();
            Lib { db, root, show }
        }

        fn store(&self) -> PathBuf {
            self.root.path().join("store")
        }

        /// An episode file at `rel` under the show folder, filed at
        /// `(season, episode)`, with fixture subtitle `sub` beside it as
        /// `<stem>.en.srt` when given. Returns `(episode id, file id)`.
        async fn episode(&self, rel: &str, slot: (i64, i64), sub: Option<&str>) -> (i64, i64) {
            let path = self.root.path().join("Harbour").join(rel);
            std::fs::write(&path, b"video").unwrap();
            if let Some(sub) = sub {
                self.sidecar(rel, sub);
            }
            let file = sqlx::query(
                "INSERT INTO media_files (path, size_bytes, mtime, audio_tracks_json, \
                 subtitle_tracks_json, scanned_at) VALUES (?, 5, 't', '[]', '[]', 't')",
            )
            .bind(path.to_str().unwrap())
            .execute(&self.db.pool)
            .await
            .unwrap()
            .last_insert_rowid();
            let ep = sqlx::query(
                "INSERT INTO episodes (show_id, season, episode, file_id) VALUES (?, ?, ?, ?)",
            )
            .bind(self.show)
            .bind(slot.0)
            .bind(slot.1)
            .bind(file)
            .execute(&self.db.pool)
            .await
            .unwrap()
            .last_insert_rowid();
            (ep, file)
        }

        fn sidecar(&self, rel: &str, sub: &str) {
            let srt = self
                .root
                .path()
                .join("Harbour")
                .join(rel)
                .with_extension("en.srt");
            std::fs::write(srt, fixture()["subtitles"][sub].as_str().unwrap()).unwrap();
        }

        async fn pass(&self, stub: &StubServer) -> PassReport {
            let tmdb = TmdbClient::with_base(Some("k".into()), stub.base.clone());
            let pacing = Pacing {
                pace: Duration::ZERO,
                scan_poll: Duration::ZERO,
            };
            run_pass(
                &self.db,
                &tmdb,
                &self.store(),
                &AtomicBool::new(false),
                pacing,
            )
            .await
        }

        async fn slot_of(&self, file: i64) -> Vec<(i64, i64)> {
            sqlx::query_as("SELECT season, episode FROM episodes WHERE file_id = ?")
                .bind(file)
                .fetch_all(&self.db.pool)
                .await
                .unwrap()
        }

        async fn flags(&self) -> Vec<(i64, i64, i64, i64, i64, String)> {
            sqlx::query_as(
                "SELECT file_id, slot_season, slot_episode, text_season, text_episode, source \
                 FROM episode_text_flags ORDER BY file_id",
            )
            .fetch_all(&self.db.pool)
            .await
            .unwrap()
        }
    }

    #[test]
    fn sidecars_are_the_videos_own_english_or_untagged_subtitle() {
        let names: Vec<String> = [
            "Show - S01E01.mkv",
            "Show - S01E01.fr.srt",
            "Show - S01E01.en.forced.srt",
            "Show - S01E01.srt",
            "Show - S01E01.eng.sdh.srt",
            "Show - S01E010.en.srt",
            "Show - S01E01.nfo",
            "Show - S01E02.de.vtt",
            "Show - S01E03.vtt",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert_eq!(
            pick_sidecar("Show - S01E01.mkv", &names),
            Some("Show - S01E01.eng.sdh.srt")
        );
        assert_eq!(pick_sidecar("Show - S01E02.mkv", &names), None);
        assert_eq!(
            pick_sidecar("Show - S01E03.mkv", &names),
            Some("Show - S01E03.vtt")
        );
        assert_eq!(pick_sidecar("Show - S01E04.mkv", &names), None);
    }

    #[test]
    fn the_store_index_reads_english_episode_subtitles_by_id() {
        let names: Vec<String> = [
            "episode_12_en_whisper.vtt",
            "episode_12_und_opensubtitles.vtt",
            "episode_13_fr_opensubtitles.vtt",
            "movie_12_en_whisper.vtt",
            "episode_x_en_whisper.vtt",
            "episode_14_en.vtt",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let index = store_index(&names);
        assert_eq!(index.len(), 1);
        assert_eq!(index[&12], (0, "episode_12_en_whisper.vtt".to_string()));
    }

    #[tokio::test]
    async fn a_file_whose_text_names_another_episode_is_flagged_and_not_moved() {
        let lib = Lib::new().await;
        // The Oduya episode (S01E02) filed as S01E01; S01E04 filed rightly.
        let (_, wrong) = lib
            .episode("Season 1/Harbour - S01E01.mkv", (1, 1), Some("s01e02"))
            .await;
        let (_, right) = lib
            .episode("Season 1/Harbour - S01E04.mkv", (1, 4), Some("s01e04"))
            .await;
        // No subtitle: not a candidate.
        lib.episode("Season 1/Harbour - S01E03.mkv", (1, 3), None)
            .await;
        let stub = tmdb_stub();
        let report = lib.pass(&stub).await;
        assert_eq!(
            (report.due, report.judged, report.flagged, report.placed),
            (2, 2, 1, 0)
        );
        assert_eq!(
            lib.flags().await,
            vec![(wrong, 1, 1, 1, 2, "sidecar".to_string())]
        );
        assert_eq!(lib.slot_of(wrong).await, vec![(1, 1)]);
        assert_eq!(lib.slot_of(right).await, vec![(1, 4)]);
        let terms: String = sqlx::query_scalar("SELECT terms FROM episode_text_flags")
            .fetch_one(&lib.db.pool)
            .await
            .unwrap();
        assert!(terms.contains("oduya"), "{terms}");
        // One details request and one per season, once for the show.
        assert_eq!(stub.total_hits(), 2);

        // Judged files cost nothing on the next pass.
        let again = lib.pass(&stub).await;
        assert_eq!(again, PassReport::default());
        assert_eq!(stub.total_hits(), 2);
        assert_eq!(lib.flags().await.len(), 1);

        // The subtitle is replaced by one naming no episode: the file is
        // judged anew and its flag dropped.
        lib.sidecar("Season 1/Harbour - S01E01.mkv", "generic");
        let third = lib.pass(&stub).await;
        assert_eq!((third.due, third.judged, third.flagged), (1, 1, 0));
        assert!(lib.flags().await.is_empty());
    }

    #[tokio::test]
    async fn an_unnumbered_file_is_placed_only_on_a_free_agreeing_unbound_slot() {
        let lib = Lib::new().await;
        // Parked at S0E0, its text is the regatta episode (S01E04).
        let (_, loose) = lib
            .episode("Harbour - Regatta.mkv", (0, 0), Some("s01e04"))
            .await;
        // A two-parter's text decides nothing (a show has one S0E0 row, so
        // this one waits unnumbered in its season).
        let (_, vague) = lib
            .episode("Season 1/Harbour - Wreck.mkv", (1, 0), Some("two_parter"))
            .await;
        let stub = tmdb_stub();
        let report = lib.pass(&stub).await;
        assert_eq!(
            (report.due, report.judged, report.placed, report.flagged),
            (2, 2, 1, 0)
        );
        assert_eq!(lib.slot_of(loose).await, vec![(1, 4)]);
        let title: Option<String> =
            sqlx::query_scalar("SELECT title FROM episodes WHERE file_id = ?")
                .bind(loose)
                .fetch_one(&lib.db.pool)
                .await
                .unwrap();
        assert_eq!(title.as_deref(), Some("Regatta"));
        assert_eq!(lib.slot_of(vague).await, vec![(1, 0)]);
        assert!(lib.flags().await.is_empty());
        // The placed file, now a numbered row, is settled: no new request.
        let before = stub.total_hits();
        assert_eq!(lib.pass(&stub).await, PassReport::default());
        assert_eq!(stub.total_hits(), before);
    }

    #[tokio::test]
    async fn a_taken_slot_a_locked_show_or_a_bound_file_is_never_placed() {
        // The slot is taken by another file.
        let lib = Lib::new().await;
        lib.episode("Season 1/Harbour - S01E04.mkv", (1, 4), None)
            .await;
        let (_, loose) = lib
            .episode("Harbour - Regatta.mkv", (0, 0), Some("s01e04"))
            .await;
        let report = lib.pass(&tmdb_stub()).await;
        assert_eq!((report.judged, report.placed), (1, 0));
        assert_eq!(lib.slot_of(loose).await, vec![(0, 0)]);

        // An admin bound the show.
        let lib = Lib::new().await;
        sqlx::query("UPDATE shows SET match_locked = 1")
            .execute(&lib.db.pool)
            .await
            .unwrap();
        let (_, loose) = lib
            .episode("Harbour - Regatta.mkv", (0, 0), Some("s01e04"))
            .await;
        assert_eq!(lib.pass(&tmdb_stub()).await.placed, 0);
        assert_eq!(lib.slot_of(loose).await, vec![(0, 0)]);

        // An admin bound the file by its path.
        let lib = Lib::new().await;
        let (_, loose) = lib
            .episode("Harbour - Regatta.mkv", (0, 0), Some("s01e04"))
            .await;
        sqlx::query(
            "INSERT INTO match_overrides (path, kind, tmdb_id, set_at) \
             SELECT path, 'show', 77, 't' FROM media_files",
        )
        .execute(&lib.db.pool)
        .await
        .unwrap();
        assert_eq!(lib.pass(&tmdb_stub()).await.placed, 0);
        assert_eq!(lib.slot_of(loose).await, vec![(0, 0)]);

        // The file sits in another season's folder than its text names.
        let lib = Lib::new().await;
        std::fs::create_dir_all(lib.root.path().join("Harbour/Season 2")).unwrap();
        let (_, loose) = lib
            .episode("Season 2/Harbour - Regatta.mkv", (2, 0), Some("s01e04"))
            .await;
        assert_eq!(lib.pass(&tmdb_stub()).await.placed, 0);
        assert_eq!(lib.slot_of(loose).await, vec![(2, 0)]);
    }

    #[tokio::test]
    async fn store_subtitles_are_read_and_skipped_shows_are_not() {
        let lib = Lib::new().await;
        let (ep, file) = lib
            .episode("Season 1/Harbour - S01E01.mkv", (1, 1), None)
            .await;
        std::fs::write(
            lib.store().join(format!("episode_{ep}_en_whisper.vtt")),
            format!(
                "WEBVTT\n\n{}",
                fixture()["subtitles"]["s01e02"].as_str().unwrap()
            ),
        )
        .unwrap();
        let stub = tmdb_stub();
        // A show on an episode group is not TMDB's own numbering: skipped.
        sqlx::query("UPDATE shows SET tmdb_episode_group = 'g'")
            .execute(&lib.db.pool)
            .await
            .unwrap();
        assert_eq!(lib.pass(&stub).await, PassReport::default());
        assert_eq!(stub.total_hits(), 0);
        sqlx::query("UPDATE shows SET tmdb_episode_group = NULL")
            .execute(&lib.db.pool)
            .await
            .unwrap();
        let report = lib.pass(&stub).await;
        assert_eq!((report.judged, report.flagged), (1, 1));
        assert_eq!(
            lib.flags().await,
            vec![(file, 1, 1, 1, 2, "store".to_string())]
        );
    }

    #[tokio::test]
    async fn a_tmdb_outage_defers_the_file_and_stamps_nothing() {
        let lib = Lib::new().await;
        lib.episode("Season 1/Harbour - S01E01.mkv", (1, 1), Some("s01e02"))
            .await;
        let down = StubServer::start(|_| (502, "{}".to_string()));
        let report = lib.pass(&down).await;
        assert_eq!((report.due, report.judged, report.deferred), (1, 0, 1));
        // The next pass, with TMDB back, judges it.
        let report = lib.pass(&tmdb_stub()).await;
        assert_eq!((report.judged, report.flagged), (1, 1));
        // Keyless: nothing at all.
        let keyless = TmdbClient::with_base(None, "http://127.0.0.1:9".into());
        let none = run_pass(
            &lib.db,
            &keyless,
            &lib.store(),
            &AtomicBool::new(false),
            Pacing::default(),
        )
        .await;
        assert_eq!(none, PassReport::default());
    }
}
