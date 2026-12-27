//! Show match reconciliation, rebinding, stale row folding, and episode moves.

use super::*;

/// Version of the show-match rule ([`crate::show_match`]) a show's TMDB match
/// was last checked under (`shows.tmdb_match_rule`, migration 0019). Bump it
/// when the rule changes and the next scan re-checks every matched show once.
///
/// 1: folder evidence ranks the title-tied candidates.
/// 2: a "(2018)" name suffix is a search year, an entry the search did not
///    tie must fit the folder on its own (Lost in Space stayed the 1965
///    series under 1: its "Lost in Space (2018" search found nothing), and
///    the folder may overrule a title year TMDB dates differently.
/// 3: a kept match also takes the series' TMDB name as its title. A row first
///    stored unmatched kept its filename title once matched ("Lost in Space
///    (2018", "ONE PIECE 2023"); bumping re-checks every show once, which
///    renames those rows.
pub const SHOW_MATCH_RULE: i64 = 3;

/// What one [`reconcile_show_matches`] pass did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct MatchReconcileReport {
    /// Matched shows checked against their folder this pass.
    pub checked: usize,
    /// Shows whose folder ruled out the stored series and that were moved to
    /// another one (merged rows included).
    pub rematched: usize,
    /// Of those, rows folded into the row already holding the right series.
    pub merged: usize,
    /// Episode rows whose title and air date were re-fetched.
    pub episodes: usize,
    /// Shows left for the next pass by a transient TMDB failure.
    pub transient: usize,
    /// Stale unmatched rows folded into the row their files moved to
    /// ([`fold_stale_show_rows`]).
    pub folded: usize,
    /// Episodes moved from a row filed outside its folder to the folder's row
    /// ([`fold_stray_folder_episodes`]).
    pub strays_moved: usize,
    /// Stray episodes pointed back at their own folder's file for the slot.
    pub strays_repointed: usize,
    /// Files with no episode row bound to their folder's show.
    pub orphans_attached: usize,
    /// S0E0 rows moved to the slot their file now parses to.
    pub reslotted: usize,
    /// Matched shows whose stored title was replaced by the TMDB name.
    pub retitled: usize,
    /// Shows whose lookup key (`norm_title`) was re-keyed to the one their
    /// files' names give now.
    pub rekeyed: usize,
    /// Unnumbered files placed in their season by a series-wide number, a
    /// season-digits number or a titled number ([`place_absolute_episodes`]).
    pub absolute_placed: usize,
    /// Held slots handed to the unbound file named by their title
    /// ([`repoint_mistitled_slots`]).
    pub title_repointed: usize,
    /// Show rows left without episodes, deleted.
    pub emptied: usize,
}

/// The episode file a show is searched by in the re-match pass: the first
/// regular episode (specials last) of the folder holding most of the show's
/// files. A row can hold files from two folders (a same-name revival like
/// "Scrubs (2026)" beside "Scrubs", a stray special elsewhere); the majority
/// folder is the show the row stands for.
pub(super) fn representative_file(paths: &[String]) -> Option<&str> {
    let mut counts: Vec<(Option<std::path::PathBuf>, usize, &str)> = Vec::new();
    for path in paths {
        let folder = crate::show_match::show_folder(Path::new(path));
        match counts.iter_mut().find(|(f, _, _)| *f == folder) {
            Some((_, n, _)) => *n += 1,
            None => counts.push((folder, 1, path)),
        }
    }
    // Strictly more files wins, so a tie keeps the folder seen first.
    let mut best: Option<(usize, &str)> = None;
    for (_, n, first) in counts {
        if best.is_none_or(|(b, _)| n > b) {
            best = Some((n, first));
        }
    }
    best.map(|(_, p)| p)
}

/// The median probed duration (seconds) of the regular episode files in the
/// show folder holding `file` ([`crate::show_match::show_folder`]): the
/// files directly in it and in its "Season N" folders (N >= 1), so specials
/// and extras do not count. `None` until at least
/// [`crate::runtime_evidence::MIN_SHOW_FILES`] of them are indexed with a
/// duration: the first file of a new folder decides nothing by its length,
/// and the post-scan re-match ([`reconcile_show_matches`]) weighs the whole
/// folder. One indexed range read, no file I/O.
pub(super) async fn folder_median_runtime(db: &Db, file: &Path) -> Result<Option<i64>, AppError> {
    use crate::show_match::{season_dir_number, show_folder};
    let Some(folder) = show_folder(file) else {
        return Ok(None);
    };
    let Some(prefix) = folder.to_str() else {
        return Ok(None);
    };
    let rows: Vec<(String, i64)> = sqlx::query_as(
        "SELECT path, duration_secs FROM media_files \
         WHERE path >= ? AND path < ? AND duration_secs IS NOT NULL",
    )
    .bind(format!("{prefix}/"))
    .bind(format!("{prefix}0"))
    .fetch_all(&db.pool)
    .await?;
    let durations: Vec<i64> = rows
        .into_iter()
        .filter(|(path, _)| {
            let Some(parent) = Path::new(path).parent() else {
                return false;
            };
            parent == folder
                || (parent.parent() == Some(folder.as_path())
                    && parent
                        .file_name()
                        .and_then(|n| n.to_str())
                        .and_then(season_dir_number)
                        .is_some_and(|n| n >= 1))
        })
        .map(|(_, secs)| secs)
        .collect();
    Ok(crate::runtime_evidence::median_secs(&durations))
}

/// Post-scan pass for wrong-series matches. Every matched show not yet
/// checked under [`SHOW_MATCH_RULE`] is re-picked with its folder's evidence
/// ([`TmdbClient::pick_show`], stored match weighed): when the folder rules
/// the stored series out, the row moves to the picked one ([`rebind_show`]),
/// its episodes are re-fetched, and the split chain is left for the split
/// pass to re-decide. A show the evidence cannot decide keeps its match. A
/// transient failure stamps nothing, so the next pass retries; after that a
/// show costs zero requests until the rule version changes.
///
/// This is what repairs an existing library on deploy without a rescan:
/// the 0019 column starts NULL for every show.
pub async fn reconcile_show_matches(
    db: &Db,
    tmdb: &TmdbClient,
) -> Result<MatchReconcileReport, AppError> {
    let mut report = MatchReconcileReport {
        folded: fold_stale_show_rows(db).await?,
        rekeyed: rekey_stale_shows(db).await?,
        ..MatchReconcileReport::default()
    };
    // Keyless: nothing can be decided, and nothing is stamped.
    'rematch: {
        if tmdb.api_key.is_none() {
            break 'rematch;
        }
        let rows: Vec<(i64, i64)> = sqlx::query_as(
            "SELECT id, tmdb_id FROM shows WHERE tmdb_id IS NOT NULL AND match_locked = 0 \
         AND (tmdb_match_rule IS NULL OR tmdb_match_rule < ?) ORDER BY id",
        )
        .bind(SHOW_MATCH_RULE)
        .fetch_all(&db.pool)
        .await?;
        for (show_id, stored) in rows {
            let paths: Vec<String> = sqlx::query_scalar(
                "SELECT m.path FROM episodes e JOIN media_files m ON m.id = e.file_id \
             WHERE e.show_id = ? ORDER BY e.season = 0, e.season, e.episode",
            )
            .bind(show_id)
            .fetch_all(&db.pool)
            .await?;
            // The title the scanner searches for this show is the one its files
            // parse to, not the stored (TMDB or first-seen) display title.
            let title = representative_file(&paths).and_then(|p| {
                let path = Path::new(p);
                let name = path.file_name()?.to_str()?;
                match filename::classify_without_fallback(filename::RootKind::Shows, path, name) {
                    ParsedName::Episode { show, .. } => Some((show, path)),
                    _ => None,
                }
            });
            let Some((title, file)) = title else {
                stamp_match_rule(db, show_id).await?;
                continue;
            };
            report.checked += 1;
            let mut ev = tmdb.evidence_for_file(file).await;
            // The folder's median runtime is weighed for a show this scan
            // first matched (its first file could not: one file is no
            // median). A show that held its match before the scan keeps
            // the pick made without it unless the second reading is `on`;
            // a dry run lists what the runtime would pick instead.
            let runtime = folder_median_runtime(db, file).await?;
            let held = tmdb.second_reading() != SecondReading::On && !tmdb.is_new_show(stored);
            ev.median_runtime_secs = runtime.filter(|_| !held);
            let mut extra = vec![stored];
            if let Some(folder) = crate::show_match::show_folder(file) {
                extra.extend(folder_show_ids(db, &folder, Some(show_id)).await?);
            }
            let outcome = tmdb.pick_show(&title, &ev, Some(stored), &extra).await;
            if let (true, SecondReading::DryRun, Some(secs)) =
                (held, tmdb.second_reading(), runtime)
            {
                let plain = match &outcome {
                    TmdbFetch::Found(m) => Some(m.tmdb_id),
                    TmdbFetch::DefinitiveMiss => Some(stored),
                    TmdbFetch::Transient => None,
                };
                // From the candidate documents the pick above fetched, or
                // `on` would have.
                let mut weighed = ev.clone();
                weighed.median_runtime_secs = Some(secs);
                if let (Some(plain), TmdbFetch::Found(m)) = (
                    plain,
                    tmdb.pick_show(&title, &weighed, Some(stored), &extra).await,
                ) {
                    second_reading::list_show_runtime(db, file, stored, plain, &m).await?;
                }
            }
            let picked = match outcome {
                TmdbFetch::Found(m) if m.tmdb_id != stored => m,
                kept @ (TmdbFetch::Found(_) | TmdbFetch::DefinitiveMiss) => {
                    let name = match kept {
                        TmdbFetch::Found(m) => TmdbFetch::Found(m.title),
                        _ => tmdb.show_name(stored).await,
                    };
                    match name {
                        TmdbFetch::Found(name) => {
                            report.retitled += retitle_show(db, show_id, &name).await? as usize;
                        }
                        TmdbFetch::DefinitiveMiss => {}
                        TmdbFetch::Transient => {
                            report.transient += 1;
                            continue;
                        }
                    }
                    stamp_match_rule(db, show_id).await?;
                    continue;
                }
                TmdbFetch::Transient => {
                    report.transient += 1;
                    continue;
                }
            };
            let picked = tmdb.enrich("tv", picked).await;
            let (episodes, merged_into) = rebind_show(db, tmdb, show_id, stored, &picked).await?;
            tracing::info!(
                target: "media_core::scanner",
                show_id,
                title = %title,
                from = stored,
                to = picked.tmdb_id,
                merged_into = ?merged_into,
                max_local_season = ?ev.max_season(),
                nfo_tvdb = ?ev.nfo_tvdb,
                episodes,
                "show re-matched: its folder rules out the stored TMDB series"
            );
            report.rematched += 1;
            report.episodes += episodes;
            match merged_into {
                Some(_) => report.merged += 1,
                None => stamp_match_rule(db, show_id).await?,
            }
        }
    }
    // With every row on its series, files filed under the wrong one go home.
    let mut strays = fold_stray_folder_episodes_under(db, tmdb.second_reading()).await?;
    report.strays_moved = strays.moved;
    report.strays_repointed = strays.repointed;
    report.orphans_attached = strays.attached;
    report.reslotted = strays.reslotted;
    if tmdb.api_key.is_some() {
        let (placed, refetch) = place_absolute_episodes(db, tmdb).await?;
        report.absolute_placed = placed;
        strays.refetch.extend(refetch);
        report.episodes += refetch_episodes(db, tmdb, &strays.refetch).await?;
    }
    report.title_repointed = repoint_mistitled_slots(db).await?;
    // Rows the folds and moves emptied (and any a match left without an
    // episode) are not shows; the file prune sweeps the same way.
    report.emptied =
        sqlx::query("DELETE FROM shows WHERE id NOT IN (SELECT DISTINCT show_id FROM episodes)")
            .execute(&db.pool)
            .await?
            .rows_affected() as usize;
    Ok(report)
}

/// Re-key every show whose `norm_title` none of its files' names give any
/// more. The key is the normalized parsed name a file is looked up by
/// ([`stored_show_match`]); a row keyed under an older normalization
/// ("steins;gate", "bob's burgers", "american dad!") is found by none of its
/// files, so its unbound second copies were searched on every scan and a new
/// episode's file missed it. The row takes the key most of its files give
/// (a tie, or a key another row holds, leaves it as it is). Local only;
/// returns rows re-keyed.
async fn rekey_stale_shows(db: &Db) -> Result<usize, AppError> {
    let rows: Vec<(i64, String, String)> = sqlx::query_as(
        "SELECT e.show_id, s.norm_title, m.path FROM episodes e \
         JOIN shows s ON s.id = e.show_id JOIN media_files m ON m.id = e.file_id",
    )
    .fetch_all(&db.pool)
    .await?;
    let mut keys: BTreeMap<i64, (String, HashMap<String, usize>)> = BTreeMap::new();
    for (show, norm, path) in rows {
        let path = Path::new(&path);
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let ParsedName::Episode { show: parsed, .. } =
            filename::classify_without_fallback(filename::RootKind::Shows, path, name)
        else {
            continue;
        };
        let key = filename::normalize_show_name(&parsed);
        if key.is_empty() {
            continue;
        }
        let entry = keys.entry(show).or_insert_with(|| (norm, HashMap::new()));
        *entry.1.entry(key).or_default() += 1;
    }
    let mut rekeyed = 0usize;
    for (show, (norm, counts)) in keys {
        if counts.contains_key(&norm) {
            continue;
        }
        let best = counts.values().copied().max().unwrap_or(0);
        let mut top = counts.iter().filter(|(_, n)| **n == best);
        let (Some((key, _)), None) = (top.next(), top.next()) else {
            continue;
        };
        let taken: Option<i64> = sqlx::query_scalar("SELECT id FROM shows WHERE norm_title = ?")
            .bind(key)
            .fetch_optional(&db.pool)
            .await?;
        if taken.is_some() {
            continue;
        }
        sqlx::query("UPDATE shows SET norm_title = ? WHERE id = ? AND norm_title = ?")
            .bind(key)
            .bind(show)
            .bind(&norm)
            .execute(&db.pool)
            .await?;
        tracing::info!(
            target: "media_core::scanner",
            show_id = show,
            from = %norm,
            to = %key,
            "show re-keyed to its files' names"
        );
        rekeyed += 1;
    }
    Ok(rekeyed)
}

/// Fold every stale unmatched show row into the row its files now belong to.
/// When an unmatched row's file is matched later, the episode is bound to the
/// matched row (found by its TMDB id) and the unmatched row keeps its own
/// episode for the same file: the library lists the show twice ("Lost in
/// Space (2018" next to "Lost in Space", same 20 files). A row qualifies when
/// it has no TMDB id and every one of its episodes shares its file with an
/// episode of another row. It folds into the partner sharing the most files,
/// matched partners first, then the oldest; repeated until nothing qualifies,
/// so a third copy of the same files folds too. Pure SQL, no TMDB requests;
/// returns rows folded.
pub(super) async fn fold_stale_show_rows(db: &Db) -> Result<usize, AppError> {
    let mut folded = 0usize;
    loop {
        let next: Option<(i64, i64, i64)> = sqlx::query_as(
            "WITH stale AS ( \
               SELECT s.id FROM shows s WHERE s.tmdb_id IS NULL \
               AND EXISTS (SELECT 1 FROM episodes e WHERE e.show_id = s.id) \
               AND NOT EXISTS (SELECT 1 FROM episodes e WHERE e.show_id = s.id \
                 AND NOT EXISTS (SELECT 1 FROM episodes o \
                   WHERE o.file_id = e.file_id AND o.show_id != s.id))) \
             SELECT st.id, o.show_id, COUNT(DISTINCT e.file_id) AS shared \
             FROM stale st JOIN episodes e ON e.show_id = st.id \
             JOIN episodes o ON o.file_id = e.file_id AND o.show_id != st.id \
             JOIN shows p ON p.id = o.show_id \
             GROUP BY st.id, o.show_id \
             ORDER BY st.id DESC, (p.tmdb_id IS NULL), shared DESC, o.show_id \
             LIMIT 1",
        )
        .fetch_optional(&db.pool)
        .await?;
        let Some((show_id, into, shared)) = next else {
            return Ok(folded);
        };
        merge_show_into(db, show_id, into).await?;
        tracing::info!(
            target: "media_core::scanner",
            show_id,
            into,
            shared,
            "stale unmatched show row folded into the row holding its files"
        );
        folded += 1;
    }
}

/// The TMDB series of the matched show rows holding files under `folder`,
/// most files first, `except` aside.
pub(super) async fn folder_show_ids(
    db: &Db,
    folder: &Path,
    except: Option<i64>,
) -> Result<Vec<i64>, AppError> {
    let Some(folder) = folder.to_str() else {
        return Ok(Vec::new());
    };
    // Every path under `folder/` sorts in `[folder/, folder0)` ('0' follows
    // '/'), a range the UNIQUE path index answers without a scan.
    let lo = format!("{folder}/");
    let hi = format!("{folder}0");
    let ids: Vec<i64> = sqlx::query_scalar(
        "SELECT s.tmdb_id FROM shows s JOIN episodes e ON e.show_id = s.id \
         JOIN media_files m ON m.id = e.file_id \
         WHERE m.path >= ? AND m.path < ? AND s.tmdb_id IS NOT NULL AND s.id IS NOT ? \
         GROUP BY s.id ORDER BY COUNT(*) DESC, s.id",
    )
    .bind(&lo)
    .bind(&hi)
    .bind(except)
    .fetch_all(&db.pool)
    .await?;
    Ok(ids)
}

/// [`folder_show_ids`] for a file whose show has no row yet (`stored` is
/// `None`): the series the rest of its folder is matched to. A show already
/// on a row needs none (its stored match decides ties).
pub(super) async fn new_show_siblings(
    db: &Db,
    path: &str,
    stored: Option<i64>,
) -> Result<Vec<i64>, AppError> {
    if stored.is_some() {
        return Ok(Vec::new());
    }
    match crate::show_match::show_folder(Path::new(path)) {
        Some(folder) => folder_show_ids(db, &folder, None).await,
        None => Ok(Vec::new()),
    }
}

/// Set a matched show's display title to its series' TMDB name; `true` when
/// it changed. `norm_title` stays: it is the key the files' parsed names
/// look the row up by, not a display value.
async fn retitle_show(db: &Db, show_id: i64, name: &str) -> Result<bool, AppError> {
    let name = name.trim();
    if name.is_empty() {
        return Ok(false);
    }
    let changed = sqlx::query("UPDATE shows SET title = ? WHERE id = ? AND title != ?")
        .bind(name)
        .bind(show_id)
        .bind(name)
        .execute(&db.pool)
        .await?
        .rows_affected();
    if changed > 0 {
        tracing::info!(
            target: "media_core::scanner",
            show_id,
            title = %name,
            "show title set to its TMDB name"
        );
    }
    Ok(changed > 0)
}

async fn stamp_match_rule(db: &Db, show_id: i64) -> Result<(), AppError> {
    sqlx::query("UPDATE shows SET tmdb_match_rule = ? WHERE id = ?")
        .bind(SHOW_MATCH_RULE)
        .bind(show_id)
        .execute(&db.pool)
        .await?;
    Ok(())
}

/// Move show row `show_id` from TMDB series `old` to `m`. Every metadata
/// column is overwritten (the old values describe the wrong series), the
/// split chain is cleared for the split pass to re-decide, and the episodes
/// are re-fetched from `m`; a transient failure leaves the rest untitled and
/// due, so the regular backfill finishes them. When another row already holds
/// `m` (the One Piece files split across the anime and the live action rows),
/// this row is folded into that one instead ([`merge_show_into`]).
/// Returns the episodes re-fetched and the row merged into, if any.
pub(super) async fn rebind_show(
    db: &Db,
    tmdb: &TmdbClient,
    show_id: i64,
    old: i64,
    m: &TmdbMatch,
) -> Result<(usize, Option<i64>), AppError> {
    // A row an admin bound keeps its series (its callers skip it too).
    if show_locked(db, show_id).await? {
        return Ok((0, None));
    }
    let holder: Option<i64> =
        sqlx::query_scalar("SELECT id FROM shows WHERE tmdb_id = ? AND id != ?")
            .bind(m.tmdb_id)
            .bind(show_id)
            .fetch_optional(&db.pool)
            .await?;
    if let Some(target) = holder {
        let moved = merge_show_into(db, show_id, target).await?;
        // A moved row's title, air date and still pin came from the old
        // series (Seven Deadly Sins showed Four Knights' titles): cleared
        // first, so a miss or an outage leaves it untitled for the backfill
        // and the file-name pass, never the old series'.
        for &(season, episode) in &moved {
            sqlx::query(
                "UPDATE episodes SET title = NULL, air_date = NULL, tmdb_episode = NULL, \
                 tmdb_lookup_attempts = 0, tmdb_lookup_failed_at = NULL \
                 WHERE show_id = ? AND season = ? AND episode = ?",
            )
            .bind(target)
            .bind(season)
            .bind(episode)
            .execute(&db.pool)
            .await?;
        }
        let mut done = 0usize;
        for (season, episode) in moved {
            match lookup_episode(db, tmdb, (target, m.tmdb_id), season, episode, None).await? {
                TmdbFetch::Found(ep) => {
                    upsert_episode_metadata(db, target, season, episode, &ep).await?;
                }
                TmdbFetch::DefinitiveMiss => {
                    record_episode_lookup_failure(db, target, season, episode).await?;
                }
                TmdbFetch::Transient => break,
            }
            done += 1;
        }
        return Ok((done, Some(target)));
    }

    // A same-name row's key carries its series ("one piece tmdb111110").
    let key: Option<String> = sqlx::query_scalar("SELECT norm_title FROM shows WHERE id = ?")
        .bind(show_id)
        .fetch_one(&db.pool)
        .await?;
    let key = key.and_then(|k| {
        let base = k.strip_suffix(&format!(" tmdb{old}"))?;
        Some(format!("{base} tmdb{}", m.tmdb_id))
    });
    let key_free = match &key {
        Some(k) => sqlx::query_scalar::<_, i64>("SELECT id FROM shows WHERE norm_title = ?")
            .bind(k)
            .fetch_optional(&db.pool)
            .await?
            .is_none(),
        None => false,
    };
    sqlx::query(
        "UPDATE shows SET tmdb_id = ?, tvdb_id = ?, imdb_id = ?, title = ?, year = ?, \
         overview = ?, poster_path = ?, content_rating = ?, tmdb_split_key = NULL, \
         tmdb_split_chain = NULL, tmdb_episode_group_key = NULL, tmdb_episode_group = NULL, \
         norm_title = CASE WHEN ? THEN ? ELSE norm_title END \
         WHERE id = ?",
    )
    .bind(m.tmdb_id)
    .bind(m.tvdb_id)
    .bind(&m.imdb_id)
    .bind(&m.title)
    .bind(m.year)
    .bind(&m.overview)
    .bind(&m.poster_path)
    .bind(&m.content_rating)
    .bind(key_free)
    .bind(&key)
    .bind(show_id)
    .execute(&db.pool)
    .await?;
    sqlx::query(
        "UPDATE episodes SET title = NULL, air_date = NULL, tmdb_lookup_attempts = 0, \
         tmdb_lookup_failed_at = NULL WHERE show_id = ?",
    )
    .bind(show_id)
    .execute(&db.pool)
    .await?;
    let done = reenrich_show_episodes(db, tmdb, show_id, m.tmdb_id, None)
        .await?
        .unwrap_or(0);
    Ok((done, None))
}

/// Overwrite one episode's title and air date and clear its negcache.
pub(super) async fn upsert_episode_metadata(
    db: &Db,
    show_id: i64,
    season: i64,
    episode: i64,
    ep: &TmdbEpisode,
) -> Result<(), AppError> {
    sqlx::query(
        "UPDATE episodes SET title = ?, air_date = ?, tmdb_lookup_attempts = 0, \
         tmdb_lookup_failed_at = NULL WHERE show_id = ? AND season = ? AND episode = ?",
    )
    .bind(&ep.title)
    .bind(&ep.air_date)
    .bind(show_id)
    .bind(season)
    .bind(episode)
    .execute(&db.pool)
    .await?;
    Ok(())
}

/// Fold show row `from` into `to` and delete it, episode by episode
/// ([`move_episode`]; the moved slots are returned, for re-fetching).
/// Collection entries move too.
pub(super) async fn merge_show_into(
    db: &Db,
    from: i64,
    to: i64,
) -> Result<Vec<(i64, i64)>, AppError> {
    let rows: Vec<(i64, i64, i64, i64)> =
        sqlx::query_as("SELECT id, season, episode, file_id FROM episodes WHERE show_id = ?")
            .bind(from)
            .fetch_all(&db.pool)
            .await?;
    let mut moved = Vec::new();
    for row in rows {
        moved.extend(move_episode(db, row, to).await?);
    }
    sqlx::query(
        "UPDATE OR IGNORE collection_items SET media_id = ? \
         WHERE media_kind = 'show' AND media_id = ?",
    )
    .bind(to)
    .bind(from)
    .execute(&db.pool)
    .await?;
    sqlx::query("DELETE FROM collection_items WHERE media_kind = 'show' AND media_id = ?")
        .bind(from)
        .execute(&db.pool)
        .await?;
    sqlx::query("DELETE FROM shows WHERE id = ?")
        .bind(from)
        .execute(&db.pool)
        .await?;
    Ok(moved)
}

/// Move episode row `ep_id` (backed by `file_id`) to slot `(season,
/// episode)` of show `to`: its own slot for a move between shows, a new one
/// when its file is re-numbered (a file parked at S0E0 that now parses).
/// When `to` lacks the slot the row moves over untitled and the slot is
/// returned, for re-fetching. When `to` has it (another row on the same
/// file, or the same season and episode) `to`'s row is kept, pointed at the
/// higher-resolution file ([`upsert_episode`]), the moved row's watch state,
/// markers and playlist entries move to it where it has none and are dropped
/// where it has its own, and the moved row is deleted.
pub(super) async fn move_episode(
    db: &Db,
    (ep_id, season, episode, file_id): (i64, i64, i64, i64),
    to: i64,
) -> Result<Option<(i64, i64)>, AppError> {
    let same_file: Option<(i64, i64, i64)> = sqlx::query_as(
        "SELECT id, season, episode FROM episodes WHERE show_id = ? AND file_id = ? \
         AND id != ? ORDER BY id LIMIT 1",
    )
    .bind(to)
    .bind(file_id)
    .bind(ep_id)
    .fetch_optional(&db.pool)
    .await?;
    let keep: Option<(i64, i64, i64)> = match same_file {
        Some(row) => Some(row),
        None => {
            sqlx::query_as(
                "SELECT id, season, episode FROM episodes \
                 WHERE show_id = ? AND season = ? AND episode = ? AND id != ?",
            )
            .bind(to)
            .bind(season)
            .bind(episode)
            .bind(ep_id)
            .fetch_optional(&db.pool)
            .await?
        }
    };
    let Some((keep, keep_season, keep_episode)) = keep else {
        sqlx::query(
            "UPDATE episodes SET show_id = ?, season = ?, episode = ?, title = NULL, \
             air_date = NULL, tmdb_lookup_attempts = 0, tmdb_lookup_failed_at = NULL \
             WHERE id = ?",
        )
        .bind(to)
        .bind(season)
        .bind(episode)
        .bind(ep_id)
        .execute(&db.pool)
        .await?;
        return Ok(Some((season, episode)));
    };
    upsert_episode(db, to, keep_season, keep_episode, file_id, None).await?;
    for (moved, dropped) in [
        (
            "UPDATE OR IGNORE media_watch_state SET media_id = ? \
             WHERE media_kind = 'episode' AND media_id = ?",
            "DELETE FROM media_watch_state WHERE media_kind = 'episode' AND media_id = ?",
        ),
        (
            "UPDATE OR IGNORE media_markers SET media_id = ? \
             WHERE media_kind = 'episode' AND media_id = ?",
            "DELETE FROM media_markers WHERE media_kind = 'episode' AND media_id = ?",
        ),
        (
            "UPDATE OR IGNORE playlist_items SET media_id = ? \
             WHERE media_kind = 'episode' AND media_id = ?",
            "DELETE FROM playlist_items WHERE media_kind = 'episode' AND media_id = ?",
        ),
    ] {
        sqlx::query(moved)
            .bind(keep)
            .bind(ep_id)
            .execute(&db.pool)
            .await?;
        sqlx::query(dropped).bind(ep_id).execute(&db.pool).await?;
    }
    move_content_marks(db, "episode", ep_id, keep).await?;
    sqlx::query("DELETE FROM episodes WHERE id = ?")
        .bind(ep_id)
        .execute(&db.pool)
        .await?;
    Ok(None)
}

/// Carry a folded title's family-filter marks, analysis and reports to the row
/// that survives it: an admin's decisions are nowhere else, and without them
/// the film plays unfiltered. The survivor's own analysis wins.
pub(super) async fn move_content_marks(
    db: &Db,
    kind: &str,
    from: i64,
    into: i64,
) -> Result<(), AppError> {
    for sql in [
        "UPDATE content_marks SET media_id = ?1 WHERE media_kind = ?3 AND media_id = ?2",
        "UPDATE content_reports SET media_id = ?1 WHERE media_kind = ?3 AND media_id = ?2",
        "UPDATE OR IGNORE content_analysis SET media_id = ?1 WHERE media_kind = ?3 AND media_id = ?2",
        "DELETE FROM content_analysis WHERE media_kind = ?3 AND media_id = ?2 AND ?1 <> ?2",
    ] {
        sqlx::query(sql)
            .bind(into)
            .bind(from)
            .bind(kind)
            .execute(&db.pool)
            .await?;
    }
    Ok(())
}
