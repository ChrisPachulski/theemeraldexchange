//! Video file indexing, unchanged-file metadata backfill, catalog upserts, and path filters.

use super::*;

/// The `video_height` recorded for a media file, if any. Used to pick the
/// higher-resolution file when two rips back the same episode.
async fn file_video_height(db: &Db, file_id: i64) -> Result<Option<i64>, AppError> {
    let row: Option<Option<i64>> =
        sqlx::query_scalar("SELECT video_height FROM media_files WHERE id = ?")
            .bind(file_id)
            .fetch_optional(&db.pool)
            .await?;
    Ok(row.flatten())
}

/// Current `(size_bytes, mtime)` stored for `path`, if any.
pub(super) async fn existing_stat(db: &Db, path: &str) -> Result<Option<(i64, String)>, AppError> {
    let row: Option<(i64, String)> =
        sqlx::query_as("SELECT size_bytes, mtime FROM media_files WHERE path = ?")
            .bind(path)
            .fetch_optional(&db.pool)
            .await?;
    Ok(row)
}

/// Upsert one media file plus its `movies`/`shows`/`episodes` rows. Returns
/// `true` when TMDB enrichment found a match for this file.
///
/// `media_files` is keyed on the UNIQUE `path`; the upsert MUST be
/// `ON CONFLICT(path) DO UPDATE` and never `INSERT OR REPLACE` — REPLACE
/// deletes the conflicting row first, which cascades through
/// `movies.file_id`/`episodes.file_id` (ON DELETE CASCADE), reissues new
/// autoincrement movie/episode ids, and silently orphans every
/// `media_watch_state` row keyed on the old ids. The stable file id then
/// drives the movie/episode upserts.
/// Upsert one `media_files` row from a probe, keyed on the UNIQUE `path`
/// (`ON CONFLICT(path) DO UPDATE`, never REPLACE — see the [`index_file`] note
/// on why REPLACE would orphan watch state). Returns the stable `(file_id,
/// scanned_at)`. Shared by the video ([`index_file`]) and audio
/// ([`index_music_file`]) paths so both persist the exact same columns.
pub(super) async fn upsert_media_file(
    db: &Db,
    path: &str,
    size_bytes: i64,
    mtime: &str,
    probe: &FileProbe,
) -> Result<(i64, String), AppError> {
    let audio_json = serde_json::to_string(&probe.audio_tracks)
        .map_err(|e| AppError::Internal(format!("serialize audio tracks: {e}")))?;
    let subtitle_json = serde_json::to_string(&probe.subtitle_tracks)
        .map_err(|e| AppError::Internal(format!("serialize subtitle tracks: {e}")))?;
    let scanned_at = now_rfc3339();

    sqlx::query(
        "INSERT INTO media_files \
         (path, size_bytes, mtime, container, duration_secs, video_codec, \
          video_height, video_profile, video_codec_tag, hdr_format, audio_tracks_json, \
          subtitle_tracks_json, scanned_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
         ON CONFLICT(path) DO UPDATE SET \
         size_bytes = excluded.size_bytes, mtime = excluded.mtime, \
         container = excluded.container, duration_secs = excluded.duration_secs, \
         video_codec = excluded.video_codec, video_height = excluded.video_height, \
         video_profile = excluded.video_profile, \
         video_codec_tag = excluded.video_codec_tag, hdr_format = excluded.hdr_format, \
         audio_tracks_json = excluded.audio_tracks_json, \
         subtitle_tracks_json = excluded.subtitle_tracks_json, \
         scanned_at = excluded.scanned_at",
    )
    .bind(path)
    .bind(size_bytes)
    .bind(mtime)
    .bind(&probe.container)
    .bind(probe.duration_secs)
    .bind(&probe.video_codec)
    .bind(probe.video_height)
    .bind(&probe.video_profile)
    .bind(&probe.video_codec_tag)
    .bind(&probe.hdr_format)
    .bind(&audio_json)
    .bind(&subtitle_json)
    .bind(&scanned_at)
    .execute(&db.pool)
    .await?;

    let file_id: i64 = sqlx::query_scalar("SELECT id FROM media_files WHERE path = ?")
        .bind(path)
        .fetch_one(&db.pool)
        .await?;
    Ok((file_id, scanned_at))
}

pub(super) async fn index_file(
    db: &Db,
    path: &str,
    size_bytes: i64,
    mtime: &str,
    probe: &FileProbe,
    parsed: &ParsedName,
    tmdb: &TmdbClient,
) -> Result<bool, AppError> {
    let (file_id, scanned_at) = upsert_media_file(db, path, size_bytes, mtime, probe).await?;

    let enriched = match parsed {
        ParsedName::Movie { title, year } => {
            // A file an admin bound by its path (Fix Match) is that film,
            // whatever row holds it now or none: never searched.
            if let Some(to) = fix_match::override_for(db, "movie", path).await? {
                let bound = fix_match::bind_movie_override(
                    db,
                    tmdb,
                    to,
                    file_id,
                    (title, *year),
                    &scanned_at,
                )
                .await?;
                return Ok(bound.is_some());
            }
            // Best-effort TMDB enrichment: errors/None leave the
            // filename-derived row intact and never fail the scan.
            // A film an admin bound is not searched: its match stands.
            let locked = locked_movie_for(db, file_id).await?.is_some();
            let m = match locked {
                true => None,
                false => match second_reading::match_film(
                    db,
                    tmdb,
                    path,
                    (title, *year),
                    probe.duration_secs,
                )
                .await?
                {
                    TmdbFetch::Found(m) => Some(m),
                    TmdbFetch::DefinitiveMiss | TmdbFetch::Transient => None,
                },
            };
            upsert_movie(db, title, *year, file_id, &scanned_at, m.as_ref()).await?;
            locked || m.is_some()
        }
        ParsedName::Episode {
            show,
            season,
            episode,
        } => {
            // A file an admin bound by its path (Fix Match), or a file of a
            // show an admin bound, is that show's, on its bound series:
            // nothing is searched. Else the show folder decides between
            // same-name series; the row's current match stays unless the
            // folder rules it out.
            let over = fix_match::override_for(db, "show", path).await?;
            let bound =
                match bound_show(db, tmdb, over, file_id, (show, *season, *episode), path).await? {
                    Some(bound) => bound,
                    // TMDB could not name the bound series: the file waits
                    // unbound for the next scan rather than being searched.
                    None => return Ok(false),
                };
            let (show_id, matched) = match bound {
                Some((show_id, tmdb_id)) => (show_id, Some(tmdb_id)),
                None => {
                    let stored = stored_show_match(db, show).await?.and_then(|(_, t, _)| t);
                    let siblings = new_show_siblings(db, path, stored).await?;
                    let runtime = folder_median_runtime(db, Path::new(path)).await?;
                    let m = second_reading::match_show(
                        db,
                        tmdb,
                        (show, Path::new(path)),
                        stored,
                        &siblings,
                        runtime,
                    )
                    .await?;
                    let show_id = upsert_show(db, show, &scanned_at, m.as_ref()).await?;
                    (show_id, m.map(|m| m.tmdb_id))
                }
            };
            // Best-effort per-episode enrichment: only when the show resolved to
            // a TMDB id AND the lookup is DUE. "Due" is the negative-cache-aware
            // short-circuit (title still NULL, not in cooldown, under the
            // attempt cap) — gating on `title IS NOT NULL` alone re-issued a live
            // TMDB call every ~hourly scan for every permanently-404 episode.
            // Errors/None leave title/air_date NULL and never fail the scan.
            let due = episode_lookup_due(db, show_id, *season, *episode, Utc::now()).await?;
            let ep = match (matched, due) {
                (Some(tmdb_id), true) => {
                    lookup_episode(db, tmdb, (show_id, tmdb_id), *season, *episode, Some(path))
                        .await?
                }
                // Show unresolved, or already-titled / cached-negative: skip the
                // per-episode round-trip, just keep the file pointer.
                _ => TmdbFetch::Transient,
            };
            let ep_meta = match &ep {
                TmdbFetch::Found(e) => Some(e),
                _ => None,
            };
            upsert_episode(db, show_id, *season, *episode, file_id, ep_meta).await?;
            // Only a DEFINITIVE miss (404 / empty body for a resolved, due
            // episode) stamps the negcache; a transient TMDB/network failure
            // leaves the retry budget so the next scan retries instead of
            // suppressing a matchable title for 30 days.
            if matches!(ep, TmdbFetch::DefinitiveMiss) {
                record_episode_lookup_failure(db, show_id, *season, *episode).await?;
            }
            matched.is_some()
        }
        ParsedName::Unknown => false,
    };

    Ok(enriched)
}

/// The reading the scan files `path` by under second reading `mode`.
/// `Off`: the older readings' ([`filename::classify_without_fallback`]),
/// and nothing else is looked at. `On`: the second reading's where it may
/// act ([`second_reading_for`]). `DryRun`: the older readings', and the
/// second reading's is listed ([`second_reading::record_episode`]).
pub(super) async fn filed_reading(
    db: &Db,
    mode: SecondReading,
    kind: filename::RootKind,
    path: &Path,
    name: &str,
) -> Result<ParsedName, AppError> {
    if mode == SecondReading::Off {
        return Ok(filename::classify_without_fallback(kind, path, name));
    }
    match (mode, second_reading_for(db, kind, path, name).await?) {
        (SecondReading::On, Ok(read)) => Ok(read),
        (_, Ok(read)) => {
            let plain = filename::classify_without_fallback(kind, path, name);
            if let Some(path) = path.to_str() {
                second_reading::record_episode(db, path, &plain, &read).await?;
            }
            Ok(plain)
        }
        (_, Err(plain)) => Ok(plain),
    }
}

/// The path parser's reading of the episode file at `path`
/// ([`filename::classify`]) where it differs from the older readings' and
/// may act; else `Err` with the older readings'
/// ([`filename::classify_without_fallback`]). The second reading only
/// fills a gap. It may not act when:
///
/// - the older readings number the file (it is never asked then);
/// - an episode row with a number (episode above 0) already holds the file:
///   a later pass placed it (by TMDB's season orders, an episode title, its
///   subtitles), and a slot that exists is never changed or doubled;
/// - an admin bound the file by its path (a `show` row in
///   `match_overrides`), or its show is one an admin bound
///   ([`locked_show_for`]): a bound show's files stay as they are.
pub(super) async fn second_reading_for(
    db: &Db,
    kind: filename::RootKind,
    path: &Path,
    name: &str,
) -> Result<Result<ParsedName, ParsedName>, AppError> {
    let plain = filename::classify_without_fallback(kind, path, name);
    let numbered = matches!(&plain, ParsedName::Episode { episode, .. } if *episode > 0);
    if kind != filename::RootKind::Shows || numbered {
        return Ok(Err(plain));
    }
    let read = filename::classify(kind, path, name);
    let (ParsedName::Episode { show, .. }, false, Some(path)) =
        (&read, read == plain, path.to_str())
    else {
        return Ok(Err(plain));
    };
    if fix_match::override_for(db, "show", path).await?.is_some() {
        return Ok(Err(plain));
    }
    let file_id: Option<i64> = sqlx::query_scalar("SELECT id FROM media_files WHERE path = ?")
        .bind(path)
        .fetch_optional(&db.pool)
        .await?;
    if let Some(file_id) = file_id {
        let placed: Option<i64> =
            sqlx::query_scalar("SELECT id FROM episodes WHERE file_id = ? AND episode > 0 LIMIT 1")
                .bind(file_id)
                .fetch_optional(&db.pool)
                .await?;
        if placed.is_some() {
            return Ok(Err(plain));
        }
    }
    // A file not indexed yet has no row; its folder can still be a bound
    // show's (no file has id 0).
    if locked_show_for(db, file_id.unwrap_or(0), show, path)
        .await?
        .is_some()
    {
        return Ok(Err(plain));
    }
    Ok(Ok(read))
}

/// The episode row holding `file_id`, if any: `(episode id, show id, show
/// tmdb id)`, the oldest first.
async fn episode_holder(
    db: &Db,
    file_id: i64,
) -> Result<Option<(i64, i64, Option<i64>)>, AppError> {
    Ok(sqlx::query_as(
        "SELECT e.id, e.show_id, s.tmdb_id FROM episodes e JOIN shows s ON s.id = e.show_id \
         WHERE e.file_id = ? ORDER BY e.id LIMIT 1",
    )
    .bind(file_id)
    .fetch_optional(&db.pool)
    .await?)
}

/// `true` when show `show_id` has an episode file in the show folder of
/// `file` ([`crate::show_match::show_folder`]).
async fn row_holds_folder(db: &Db, show_id: i64, file: &Path) -> Result<bool, AppError> {
    let Some(folder) = holding_folder(file) else {
        return Ok(true);
    };
    let Some(folder) = folder.to_str() else {
        return Ok(true);
    };
    // The same `[folder/, folder0)` range as [`folder_show_ids`].
    let held: Option<i64> = sqlx::query_scalar(
        "SELECT e.id FROM episodes e JOIN media_files m ON m.id = e.file_id \
         WHERE e.show_id = ? AND m.path >= ? AND m.path < ? LIMIT 1",
    )
    .bind(show_id)
    .bind(format!("{folder}/"))
    .bind(format!("{folder}0"))
    .fetch_optional(&db.pool)
    .await?;
    Ok(held.is_some())
}

/// The show folder a row holding `file` holds it by
/// ([`crate::show_match::show_folder`]). A season pack unpacked in the show
/// folder is that show's: a row with files beside the pack holds it
/// ("Brooklyn Nine-Nine/Brooklyn.Nine-Nine.S06.Bluray.x265-SiQ/"), so its
/// second copies cost no search per scan.
fn holding_folder(file: &Path) -> Option<PathBuf> {
    let mut folder = crate::show_match::show_folder(file)?;
    if folder
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(filename::is_season_pack_folder)
        && let Some(parent) = folder.parent()
    {
        folder = parent.to_path_buf();
    }
    Some(folder)
}

/// `true` when an admin bound show `show_id`'s match (`match_locked`,
/// migration 0027, Fix Match).
pub(super) async fn show_locked(db: &Db, show_id: i64) -> Result<bool, AppError> {
    let locked: Option<bool> =
        sqlx::query_scalar("SELECT match_locked = 1 FROM shows WHERE id = ?")
            .bind(show_id)
            .fetch_optional(&db.pool)
            .await?;
    Ok(locked.unwrap_or(false))
}

/// The show an admin bound episode file `file_id` at `path` (slot `season`,
/// `episode` of show `show` by its name) to, unsearched: the series `over`,
/// its path's override, names ([`fix_match::bind_show_override`]), else
/// [`locked_show_for`]. `Some(None)` when neither binds it; `None` when the
/// override's series could not be named (TMDB down): nothing was written.
async fn bound_show(
    db: &Db,
    tmdb: &TmdbClient,
    over: Option<i64>,
    file_id: i64,
    (show, season, episode): (&str, i64, i64),
    path: &str,
) -> Result<Option<Option<(i64, i64)>>, AppError> {
    let added_at = now_rfc3339();
    Ok(match over {
        Some(to) => {
            fix_match::bind_show_override(db, tmdb, to, file_id, (show, season, episode), &added_at)
                .await?
                .map(Some)
        }
        None => Some(locked_show_for(db, file_id, show, path).await?),
    })
}

/// The show an admin bound (Fix Match) that episode file `file_id` at
/// `path`, whose name gives show `show`, belongs to: `(show id, bound TMDB
/// id)`. A locked row holding the file; else, for a file no row holds, the
/// locked row holding the most files in its show folder ([`holding_folder`])
/// whose names give the same show (a new episode of the bound show, or one
/// of a row folded into it when it was bound). Such a file is never
/// searched: its episode is looked up on the bound series.
pub(super) async fn locked_show_for(
    db: &Db,
    file_id: i64,
    show: &str,
    path: &str,
) -> Result<Option<(i64, i64)>, AppError> {
    let holders: Vec<(i64, Option<i64>, bool)> = sqlx::query_as(
        "SELECT s.id, s.tmdb_id, s.match_locked = 1 FROM episodes e \
         JOIN shows s ON s.id = e.show_id WHERE e.file_id = ? ORDER BY e.id",
    )
    .bind(file_id)
    .fetch_all(&db.pool)
    .await?;
    if let Some((id, Some(tmdb_id), _)) = holders.iter().find(|h| h.2) {
        return Ok(Some((*id, *tmdb_id)));
    }
    if !holders.is_empty() {
        return Ok(None);
    }
    let Some(folder) = holding_folder(Path::new(path)) else {
        return Ok(None);
    };
    let Some(folder) = folder.to_str() else {
        return Ok(None);
    };
    let key = filename::normalize_show_name(show);
    if key.is_empty() {
        return Ok(None);
    }
    // The same `[folder/, folder0)` range as [`folder_show_ids`].
    let rows: Vec<(i64, i64, String)> = sqlx::query_as(
        "SELECT s.id, s.tmdb_id, m.path FROM shows s JOIN episodes e ON e.show_id = s.id \
         JOIN media_files m ON m.id = e.file_id \
         WHERE s.match_locked = 1 AND s.tmdb_id IS NOT NULL AND m.path >= ? AND m.path < ? \
         ORDER BY s.id",
    )
    .bind(format!("{folder}/"))
    .bind(format!("{folder}0"))
    .fetch_all(&db.pool)
    .await?;
    let mut counts: BTreeMap<(i64, i64), usize> = BTreeMap::new();
    for (id, tmdb_id, held) in rows {
        let held = Path::new(&held);
        let Some(name) = held.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if let ParsedName::Episode { show: s, .. } =
            filename::classify_without_fallback(filename::RootKind::Shows, held, name)
            && filename::normalize_show_name(&s) == key
        {
            *counts.entry((id, tmdb_id)).or_default() += 1;
        }
    }
    // Most files first; a tie keeps the oldest row.
    let mut best: Option<((i64, i64), usize)> = None;
    for (row, n) in counts {
        if best.is_none_or(|(_, b)| n > b) {
            best = Some((row, n));
        }
    }
    Ok(best.map(|(row, _)| row))
}

/// The normalized title and year a movie file's name gives.
pub(crate) fn movie_key(path: &Path) -> Option<(String, Option<i64>)> {
    let name = path.file_name()?.to_str()?;
    match filename::classify(filename::RootKind::Movies, path, name) {
        ParsedName::Movie { title, year } => Some((filename::normalize_show_name(&title), year)),
        _ => None,
    }
}

/// The film an admin bound (Fix Match) that movie file `file_id` is:
/// `(movie id, bound TMDB id)`. The locked row holding it; else, for a file
/// no row holds, the one locked row whose file sits in the same folder under
/// a name giving the same title and year (a second rip or an upgrade of
/// the bound file, which a search by name would match to the film the
/// admin moved it off).
pub(super) async fn locked_movie_for(
    db: &Db,
    file_id: i64,
) -> Result<Option<(i64, i64)>, AppError> {
    let held: Option<(i64, Option<i64>, bool)> = sqlx::query_as(
        "SELECT id, tmdb_id, match_locked = 1 FROM movies WHERE file_id = ? \
         ORDER BY match_locked DESC, id LIMIT 1",
    )
    .bind(file_id)
    .fetch_optional(&db.pool)
    .await?;
    match held {
        Some((id, Some(tmdb_id), true)) => return Ok(Some((id, tmdb_id))),
        Some(_) => return Ok(None),
        None => {}
    }
    let path: Option<String> = sqlx::query_scalar("SELECT path FROM media_files WHERE id = ?")
        .bind(file_id)
        .fetch_optional(&db.pool)
        .await?;
    let Some(path) = path else {
        return Ok(None);
    };
    let path = Path::new(&path);
    let (Some(key), Some(folder)) = (movie_key(path), path.parent()) else {
        return Ok(None);
    };
    let Some(dir) = folder.to_str() else {
        return Ok(None);
    };
    // Every path under `dir/` sorts in `[dir/, dir0)`; see `folder_show_ids`.
    let rows: Vec<(i64, i64, String)> = sqlx::query_as(
        "SELECT v.id, v.tmdb_id, f.path FROM movies v JOIN media_files f ON f.id = v.file_id \
         WHERE v.match_locked = 1 AND v.tmdb_id IS NOT NULL AND f.path >= ? AND f.path < ?",
    )
    .bind(format!("{dir}/"))
    .bind(format!("{dir}0"))
    .fetch_all(&db.pool)
    .await?;
    let mut same = rows.into_iter().filter(|(_, _, p)| {
        let p = Path::new(p);
        p.parent() == Some(folder) && movie_key(p).as_ref() == Some(&key)
    });
    Ok(match (same.next(), same.next()) {
        (Some((id, tmdb_id, _)), None) => Some((id, tmdb_id)),
        _ => None,
    })
}

/// Probe-free metadata backfill for an UNCHANGED file. Looks up the already
/// stored `media_files` id, and only when the corresponding movie/episode row
/// is still missing TMDB metadata does it consult TMDB and upsert. Returns
/// `true` when a row was actually backfilled (drives `ScanReport::backfilled`).
///
/// This is the path that repairs a library indexed before per-title/per-episode
/// enrichment existed: the unchanged-file skip used to `continue` outright, so
/// those rows would stay NULL forever. An already-enriched row short-circuits
/// before any network call, so a steady-state rescan does no TMDB work.
/// One movie row's backfill state: `(tmdb_id, content_rating,
/// rating_lookup_attempts, rating_lookup_failed_at, match_lookup_attempts,
/// match_lookup_failed_at)`. The rating columns (0011) gate the rating backfill
/// of a matched row; the match columns (0012) gate the re-search of an
/// UNMATCHED (NULL tmdb_id) row.
type MovieBackfillRow = (
    Option<i64>,
    Option<String>,
    i64,
    Option<String>,
    i64,
    Option<String>,
);

pub(super) async fn backfill_metadata(
    db: &Db,
    path: &str,
    parsed: &ParsedName,
    tmdb: &TmdbClient,
) -> Result<bool, AppError> {
    let file_id: Option<i64> = sqlx::query_scalar("SELECT id FROM media_files WHERE path = ?")
        .bind(path)
        .fetch_optional(&db.pool)
        .await?;
    let file_id = match file_id {
        Some(id) => id,
        // No stored row to attach to (shouldn't happen for an unchanged file);
        // nothing to backfill.
        None => return Ok(false),
    };
    let scanned_at = now_rfc3339();

    match parsed {
        ParsedName::Movie { title, year } => {
            // Four states for an unchanged file's movie row:
            //   matched + rated      → fully enriched, zero network work,
            //   matched + UNRATED    → rating-only backfill. Rows matched before
            //     migration 0010 never carried content_rating, and the old
            //     `tmdb_id IS NOT NULL` short-circuit left them NULL forever.
            //     Gated by the 0011 negcache (same cooldown/cap as the 0009
            //     episode negcache) so titles with no US certification aren't
            //     re-probed every ~hourly scan.
            //   UNMATCHED, due       → full TMDB match; a definitive no-results
            //     stamps the 0012 match negcache.
            //   UNMATCHED, cooled    → skip the doomed re-search until cooldown.
            let row: Option<MovieBackfillRow> = sqlx::query_as(
                "SELECT tmdb_id, content_rating, rating_lookup_attempts, rating_lookup_failed_at, \
                 match_lookup_attempts, match_lookup_failed_at FROM movies WHERE file_id = ?",
            )
            .bind(file_id)
            .fetch_optional(&db.pool)
            .await?;
            // A file an admin bound by its path (Fix Match) is that film,
            // whatever row holds it now or none: never searched. Its row on
            // that film is locked there.
            if let Some(to) = fix_match::override_for(db, "movie", path).await? {
                if row.as_ref().is_none_or(|r| r.0 != Some(to)) {
                    let bound = fix_match::bind_movie_override(
                        db,
                        tmdb,
                        to,
                        file_id,
                        (title, *year),
                        &scanned_at,
                    )
                    .await?;
                    return Ok(bound == Some(true));
                }
                sqlx::query(
                    "UPDATE movies SET match_locked = 1 WHERE file_id = ? AND match_locked = 0",
                )
                .bind(file_id)
                .execute(&db.pool)
                .await?;
            }
            // A copy beside a film an admin bound is that film's: never
            // searched, so it cannot come back as the old match's row.
            if row.is_none() && locked_movie_for(db, file_id).await?.is_some() {
                return Ok(false);
            }
            if let Some((Some(tmdb_id), rating, attempts, failed_at, _, _)) = &row {
                if rating.is_some() {
                    return Ok(false);
                }
                if !should_attempt_episode_lookup(
                    false,
                    *attempts,
                    failed_at.as_deref(),
                    Utc::now(),
                ) {
                    return Ok(false);
                }
                return match tmdb.movie_content_rating(*tmdb_id).await {
                    TmdbFetch::Found(r) => {
                        sqlx::query("UPDATE movies SET content_rating = ? WHERE file_id = ?")
                            .bind(&r)
                            .bind(file_id)
                            .execute(&db.pool)
                            .await?;
                        Ok(true)
                    }
                    // The movie genuinely carries no US certification: stamp so
                    // it re-probes on the cooldown schedule, not every scan.
                    TmdbFetch::DefinitiveMiss => {
                        sqlx::query(
                            "UPDATE movies SET rating_lookup_attempts = rating_lookup_attempts + 1, \
                             rating_lookup_failed_at = ? WHERE file_id = ?",
                        )
                        .bind(now_rfc3339())
                        .bind(file_id)
                        .execute(&db.pool)
                        .await?;
                        Ok(false)
                    }
                    // Transient outage / rate-limit / keyless window: leave the
                    // retry budget untouched so the next scan retries instead of
                    // caching a false "unrated" for 30 days.
                    TmdbFetch::Transient => Ok(false),
                };
            }
            // Unmatched (NULL tmdb_id) row: gate the re-search on the 0012 match
            // negcache so an unmatchable title (home video, obscure/foreign rip)
            // stops issuing a live /search/movie on every scan — the query
            // cannot start succeeding without a file change.
            let (match_attempts, match_failed_at) = row
                .map(|(_, _, _, _, ma, mf)| (ma, mf))
                .unwrap_or((0, None));
            if !should_attempt_episode_lookup(
                false,
                match_attempts,
                match_failed_at.as_deref(),
                Utc::now(),
            ) {
                return Ok(false);
            }
            let duration: Option<i64> =
                sqlx::query_scalar("SELECT duration_secs FROM media_files WHERE id = ?")
                    .bind(file_id)
                    .fetch_optional(&db.pool)
                    .await?
                    .flatten();
            match second_reading::match_film(db, tmdb, path, (title, *year), duration).await? {
                TmdbFetch::Found(m) => {
                    upsert_movie(db, title, *year, file_id, &scanned_at, Some(&m)).await?;
                    Ok(true)
                }
                // Searched OK with no acceptable candidate: stamp so the same
                // doomed query isn't re-issued every scan.
                TmdbFetch::DefinitiveMiss => {
                    sqlx::query(
                        "UPDATE movies SET match_lookup_attempts = match_lookup_attempts + 1, \
                         match_lookup_failed_at = ? WHERE file_id = ?",
                    )
                    .bind(now_rfc3339())
                    .bind(file_id)
                    .execute(&db.pool)
                    .await?;
                    Ok(false)
                }
                // Transient outage: leave the retry budget so the next scan
                // retries instead of caching a false "unmatchable".
                TmdbFetch::Transient => Ok(false),
            }
        }
        ParsedName::Episode {
            show,
            season,
            episode,
        } => {
            // Steady-state fast path: a show that is ALREADY matched AND rated
            // needs no re-search — issuing match_show (a live TMDB search +
            // external_ids + content_ratings, ~3 requests) for every unchanged
            // episode file on every hourly scan was the self-inflicted request
            // storm that fed the 429/negcache poisoning. When the per-episode
            // lookup is not due either, do ZERO network work; when it is due,
            // reuse the STORED tmdb_id instead of re-searching.
            let stored = stored_show_match(db, show).await?;
            // A file a settled matched row already holds is that row's
            // episode, whatever its name keys to: the fast path looks it up
            // there. Looked up by name, a "Bobs Burgers" file missed the
            // "bob's burgers" row and "Andor" the "star wars andor" one, and each
            // such name was searched on every scan (3,931 files, 78 searches,
            // 2026-11-28). A file an unmatched row holds takes the
            // folder-aware match, which moves it (a stale "[Yameii] Attack on
            // Titan" row beside the matched one).
            // A file no row holds uses the row its name keys to, when that
            // row has files in its folder: "ONE PIECE (2023)" keys to the
            // anime's "one piece" row, whose slots its files cannot take, so
            // they take the folder-aware match.
            // A file an admin bound by its path (Fix Match) takes the fast
            // path only on the series it was bound to.
            let over = fix_match::override_for(db, "show", path).await?;
            let agrees = |tmdb_id: i64| over.is_none_or(|to| to == tmdb_id);
            let fast = match episode_holder(db, file_id).await? {
                Some((_, holder, Some(holder_tmdb))) if agrees(holder_tmdb) => {
                    show_settled(db, holder)
                        .await?
                        .then_some((holder, holder_tmdb))
                }
                Some(_) => None,
                None => match stored {
                    Some((show_id, Some(tmdb_id), true)) if agrees(tmdb_id) => {
                        row_holds_folder(db, show_id, Path::new(path))
                            .await?
                            .then_some((show_id, tmdb_id))
                    }
                    _ => None,
                },
            };
            if let Some((show_id, tmdb_id)) = fast {
                if over.is_some() {
                    sqlx::query(
                        "UPDATE shows SET match_locked = 1 WHERE id = ? AND match_locked = 0",
                    )
                    .bind(show_id)
                    .execute(&db.pool)
                    .await?;
                }
                if !episode_lookup_due(db, show_id, *season, *episode, Utc::now()).await? {
                    return Ok(false);
                }
                let ep =
                    lookup_episode(db, tmdb, (show_id, tmdb_id), *season, *episode, Some(path))
                        .await?;
                return apply_episode_backfill(db, show_id, *season, *episode, file_id, ep).await;
            }

            // Unmatched show, or a matched-but-unrated pre-0010 row: re-match to
            // resolve the show / backfill its own metadata (the show upsert is
            // idempotent). Shows are far fewer than episode files, so this
            // residual per-file match only applies until the show is enriched.
            // A file an admin bound by its path, or a file of a show an admin
            // bound, takes that show and its bound series, unsearched.
            let bound =
                match bound_show(db, tmdb, over, file_id, (show, *season, *episode), path).await? {
                    Some(bound) => bound,
                    None => return Ok(false),
                };
            let (show_id, matched) = match bound {
                Some((show_id, tmdb_id)) => (show_id, Some(tmdb_id)),
                None => {
                    let stored = stored.and_then(|(_, t, _)| t);
                    let siblings = new_show_siblings(db, path, stored).await?;
                    let runtime = folder_median_runtime(db, Path::new(path)).await?;
                    let m = second_reading::match_show(
                        db,
                        tmdb,
                        (show, Path::new(path)),
                        stored,
                        &siblings,
                        runtime,
                    )
                    .await?;
                    let show_id = upsert_show(db, show, &scanned_at, m.as_ref()).await?;
                    (show_id, m.map(|m| m.tmdb_id))
                }
            };
            // The file's episode on an unmatched row moves to the matched one
            // now, whether or not TMDB has the episode: else the new row
            // stays empty and the unmatched one keeps the file ("[Sokudo]
            // Land of the Lustrous" beside an empty "Land of the Lustrous").
            // It lands on the slot the file parses to now, unless that has no
            // number and the old one had ("Doctor Who 2005 S09" held its file
            // at S0E0; the pack folder now says season 9).
            if matched.is_some() {
                let holder: Option<(i64, i64, i64)> = sqlx::query_as(
                    "SELECT e.id, e.season, e.episode FROM episodes e \
                     JOIN shows s ON s.id = e.show_id \
                     WHERE e.file_id = ? AND e.show_id != ? AND s.tmdb_id IS NULL \
                     ORDER BY e.id LIMIT 1",
                )
                .bind(file_id)
                .bind(show_id)
                .fetch_optional(&db.pool)
                .await?;
                if let Some((ep_id, s, e)) = holder {
                    let slot = if *episode == 0 && e > 0 {
                        (s, e)
                    } else {
                        (*season, *episode)
                    };
                    move_episode(db, (ep_id, slot.0, slot.1, file_id), show_id).await?;
                }
            }
            // Skip the per-episode round-trip unless the lookup is DUE. "Due"
            // folds in the old `title IS NOT NULL` guard AND the negative cache:
            // a permanently-404 episode (mis-numbered anime/alt-cut) is skipped
            // until its cooldown elapses instead of being re-probed every scan.
            if !episode_lookup_due(db, show_id, *season, *episode, Utc::now()).await? {
                return Ok(false);
            }
            let ep = match matched {
                Some(tmdb_id) => {
                    lookup_episode(db, tmdb, (show_id, tmdb_id), *season, *episode, Some(path))
                        .await?
                }
                None => TmdbFetch::Transient,
            };
            let missed = matches!(ep, TmdbFetch::DefinitiveMiss);
            let backfilled =
                apply_episode_backfill(db, show_id, *season, *episode, file_id, ep).await?;
            // A file no row holds takes its free slot on the matched row even
            // when TMDB has no such episode, as a newly indexed file does
            // (`index_file` binds it either way); else the row this match
            // just made stays empty and is swept with its file unbound.
            if matched.is_some() && *episode > 0 && episode_holder(db, file_id).await?.is_none() {
                let taken: Option<i64> = sqlx::query_scalar(
                    "SELECT id FROM episodes WHERE show_id = ? AND season = ? AND episode = ?",
                )
                .bind(show_id)
                .bind(*season)
                .bind(*episode)
                .fetch_optional(&db.pool)
                .await?;
                if taken.is_none() {
                    upsert_episode(db, show_id, *season, *episode, file_id, None).await?;
                    // The miss was stamped before the row existed.
                    if missed {
                        record_episode_lookup_failure(db, show_id, *season, *episode).await?;
                    }
                    return Ok(true);
                }
            }
            Ok(backfilled)
        }
        ParsedName::Unknown => Ok(false),
    }
}

/// Upsert a movie keyed on its backing `file_id` (one movie per media file).
/// When a TMDB match is present, the canonical title/year are preferred and the
/// metadata columns are populated.
pub(super) async fn upsert_movie(
    db: &Db,
    title: &str,
    year: Option<i64>,
    file_id: i64,
    added_at: &str,
    tmdb: Option<&TmdbMatch>,
) -> Result<(), AppError> {
    // A film an admin bound (Fix Match) keeps its match: a file it holds, or
    // a copy beside it, updates that row, and another film's match for the
    // file is dropped rather than written over the admin's choice.
    let locked = locked_movie_for(db, file_id).await?;
    let tmdb = match locked {
        Some((_, bound)) if tmdb.is_some_and(|m| m.tmdb_id != bound) => None,
        _ => tmdb,
    };
    let final_title = tmdb.map(|m| m.title.as_str()).unwrap_or(title);
    let final_year = tmdb.and_then(|m| m.year).or(year);
    let tmdb_id = tmdb.map(|m| m.tmdb_id);
    let imdb_id = tmdb.and_then(|m| m.imdb_id.clone());
    let overview = tmdb.and_then(|m| m.overview.clone());
    let poster_path = tmdb.and_then(|m| m.poster_path.clone());
    let content_rating = tmdb.and_then(|m| m.content_rating.clone());

    // Resolve the existing row to update. A movie is identified first by its
    // TMDB id (so multiple files for one film — a 1080p and a 4K rip — collapse
    // onto a single row instead of colliding on the UNIQUE tmdb_id), then by
    // file_id (a re-scan of the same file, or a movie with no TMDB match where
    // tmdb_id is NULL and so cannot dedup by id). Mirrors `upsert_show`'s
    // norm_title dedup.
    let existing: Option<i64> = match (locked, tmdb_id) {
        (Some((id, _)), _) => Some(id),
        (None, Some(tid)) => {
            match sqlx::query_scalar::<_, i64>("SELECT id FROM movies WHERE tmdb_id = ?")
                .bind(tid)
                .fetch_optional(&db.pool)
                .await?
            {
                Some(id) => Some(id),
                None => {
                    sqlx::query_scalar("SELECT id FROM movies WHERE file_id = ?")
                        .bind(file_id)
                        .fetch_optional(&db.pool)
                        .await?
                }
            }
        }
        (None, None) => {
            sqlx::query_scalar("SELECT id FROM movies WHERE file_id = ?")
                .bind(file_id)
                .fetch_optional(&db.pool)
                .await?
        }
    };
    // Without a TMDB id to find it by (keyless, a failed lookup, an unmatched
    // film), a replacement file would get a row of its own, and the prune of
    // the vanished file would cascade-delete the old row and its watch state.
    let existing = match existing {
        Some(id) => Some(id),
        None => replaced_movie(db, title, year, file_id).await?,
    };

    match existing {
        Some(id) => {
            // A renamed file arrives as a new media_files row; follow it once the
            // old path is gone, or pruning that path cascade-deletes the movie.
            // A second rip of a film whose first file is still there leaves it be.
            let current: Option<String> = sqlx::query_scalar(
                "SELECT f.path FROM movies m JOIN media_files f ON f.id = m.file_id WHERE m.id = ?",
            )
            .bind(id)
            .fetch_optional(&db.pool)
            .await?;
            let follow = match current {
                Some(path) => !tokio::fs::try_exists(&path).await.unwrap_or(true),
                None => true,
            };
            sqlx::query(
                "UPDATE movies SET \
                 title = CASE WHEN ? IS NULL AND tmdb_id IS NOT NULL THEN title ELSE ? END, \
                 year = CASE WHEN ? IS NULL AND tmdb_id IS NOT NULL THEN year ELSE ? END, \
                 tmdb_id = COALESCE(?, tmdb_id), \
                 imdb_id = COALESCE(?, imdb_id), overview = COALESCE(?, overview), \
                 poster_path = COALESCE(?, poster_path), \
                 content_rating = COALESCE(?, content_rating), \
                 file_id = CASE WHEN ? THEN ? ELSE file_id END WHERE id = ?",
            )
            // A scan without TMDB keeps a matched row's TMDB title and year
            // rather than the ones read from the file name.
            .bind(tmdb_id)
            .bind(final_title)
            .bind(tmdb_id)
            .bind(final_year)
            .bind(tmdb_id)
            .bind(&imdb_id)
            .bind(&overview)
            .bind(&poster_path)
            .bind(&content_rating)
            .bind(follow)
            .bind(file_id)
            .bind(id)
            .execute(&db.pool)
            .await?;
        }
        None => {
            sqlx::query(
                "INSERT INTO movies \
                 (tmdb_id, imdb_id, title, year, overview, poster_path, content_rating, \
                  added_at, file_id) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(tmdb_id)
            .bind(&imdb_id)
            .bind(final_title)
            .bind(final_year)
            .bind(&overview)
            .bind(&poster_path)
            .bind(&content_rating)
            .bind(added_at)
            .bind(file_id)
            .execute(&db.pool)
            .await?;
        }
    }
    Ok(())
}

/// The movie row `incoming` replaces on disk: a row whose file sat in the
/// same folder, is gone, and whose name read as the same title and year
/// (a Radarr upgrade or rename). `None` unless exactly one row qualifies.
pub(super) async fn replaced_movie(
    db: &Db,
    title: &str,
    year: Option<i64>,
    incoming: i64,
) -> Result<Option<i64>, AppError> {
    let path: Option<String> = sqlx::query_scalar("SELECT path FROM media_files WHERE id = ?")
        .bind(incoming)
        .fetch_optional(&db.pool)
        .await?;
    let Some(folder) = path.as_deref().and_then(|p| Path::new(p).parent()) else {
        return Ok(None);
    };
    let Some(dir) = folder.to_str() else {
        return Ok(None);
    };
    // Every path under `dir/` sorts in `[dir/, dir0)`; see `folder_show_ids`.
    let rows: Vec<(i64, i64, String)> = sqlx::query_as(
        "SELECT v.id, f.id, f.path FROM movies v JOIN media_files f ON f.id = v.file_id \
         WHERE f.path >= ? AND f.path < ? AND f.id != ?",
    )
    .bind(format!("{dir}/"))
    .bind(format!("{dir}0"))
    .bind(incoming)
    .fetch_all(&db.pool)
    .await?;
    let key = filename::normalize_show_name(title);
    let mut found = None;
    for (movie, file, old) in rows {
        let old = Path::new(&old);
        let Some(name) = old.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let same = old.parent() == Some(folder)
            && matches!(
                filename::classify(filename::RootKind::Movies, old, name),
                filename::ParsedName::Movie { title: t, year: y }
                    if y == year && filename::normalize_show_name(&t) == key
            );
        if same && replaces_vanished_file(db, file, incoming).await? {
            if found.is_some() {
                return Ok(None);
            }
            found = Some(movie);
        }
    }
    Ok(found)
}

/// Get-or-create a show, returning its id. A show is identified first by its
/// TMDB id (so two differently-spelled filename variants that resolve to the
/// same series — e.g. `Adventure Time` vs `Adventure Time With Finn And Jake` —
/// collapse onto a single row instead of colliding on the UNIQUE `tmdb_id`),
/// then by its NORMALIZED title (so `Adventure Time` / `Adventure Time 2008`
/// collapse even with no TMDB match). Mirrors `upsert_movie`'s tmdb_id-first
/// dedup. When a TMDB match is present, the metadata columns are populated.
pub(super) async fn upsert_show(
    db: &Db,
    display_title: &str,
    added_at: &str,
    tmdb: Option<&TmdbMatch>,
) -> Result<i64, AppError> {
    let mut key = filename::normalize_show_name(display_title);
    let final_title = tmdb.map(|m| m.title.as_str()).unwrap_or(display_title);
    let final_year = tmdb.and_then(|m| m.year);
    let tmdb_id = tmdb.map(|m| m.tmdb_id);
    let imdb_id = tmdb.and_then(|m| m.imdb_id.clone());
    let tvdb_id = tmdb.and_then(|m| m.tvdb_id);
    let overview = tmdb.and_then(|m| m.overview.clone());
    let poster_path = tmdb.and_then(|m| m.poster_path.clone());
    let content_rating = tmdb.and_then(|m| m.content_rating.clone());

    // Resolve the existing row to update: prefer the TMDB id (collapses
    // descriptive-suffix aliases onto one row and avoids the UNIQUE tmdb_id
    // collision that would otherwise surface as a scan error and silently drop
    // the show), falling back to the norm_title dedup key.
    let existing: Option<i64> = match tmdb_id {
        Some(tid) => {
            match sqlx::query_scalar::<_, i64>("SELECT id FROM shows WHERE tmdb_id = ?")
                .bind(tid)
                .fetch_optional(&db.pool)
                .await?
            {
                Some(id) => Some(id),
                None => {
                    // The year-stripped key collides for same-name series
                    // (Doctor Who 1963 / 2005): only an unmatched row is the
                    // same show. A row matched to another series stays put, and
                    // this one gets a key of its own (norm_title is UNIQUE).
                    let row: Option<(i64, Option<i64>)> =
                        sqlx::query_as("SELECT id, tmdb_id FROM shows WHERE norm_title = ?")
                            .bind(&key)
                            .fetch_optional(&db.pool)
                            .await?;
                    match row {
                        Some((id, None)) => Some(id),
                        Some(_) => {
                            key = format!("{key} tmdb{tid}");
                            None
                        }
                        None => None,
                    }
                }
            }
        }
        None => {
            sqlx::query_scalar("SELECT id FROM shows WHERE norm_title = ?")
                .bind(&key)
                .fetch_optional(&db.pool)
                .await?
        }
    };

    if let Some(id) = existing {
        // Backfill metadata onto the existing row when TMDB provided it.
        // The title too: a row first stored unmatched carries its filename
        // title ("Lost in Space (2018", "ONE PIECE 2023") until a match names
        // it. `norm_title` stays the parsed-name key.
        if tmdb.is_some() {
            sqlx::query(
                "UPDATE shows SET tmdb_id = COALESCE(?, tmdb_id), title = ?, \
                 imdb_id = COALESCE(?, imdb_id), tvdb_id = COALESCE(?, tvdb_id), \
                 year = COALESCE(?, year), overview = COALESCE(?, overview), \
                 poster_path = COALESCE(?, poster_path), \
                 content_rating = COALESCE(?, content_rating) \
                 WHERE id = ? AND (match_locked = 0 OR tmdb_id IS ?)",
            )
            .bind(tmdb_id)
            .bind(final_title)
            .bind(&imdb_id)
            .bind(tvdb_id)
            .bind(final_year)
            .bind(&overview)
            .bind(&poster_path)
            .bind(&content_rating)
            .bind(id)
            .bind(tmdb_id)
            .execute(&db.pool)
            .await?;
        }
        return Ok(id);
    }

    sqlx::query(
        "INSERT INTO shows \
         (tmdb_id, imdb_id, tvdb_id, title, norm_title, year, overview, poster_path, \
          content_rating, added_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(tmdb_id)
    .bind(&imdb_id)
    .bind(tvdb_id)
    .bind(final_title)
    .bind(&key)
    .bind(final_year)
    .bind(&overview)
    .bind(&poster_path)
    .bind(&content_rating)
    .bind(added_at)
    .execute(&db.pool)
    .await?;

    let id: i64 = sqlx::query_scalar("SELECT id FROM shows WHERE norm_title = ?")
        .bind(&key)
        .fetch_one(&db.pool)
        .await?;
    Ok(id)
}

/// Upsert an episode keyed on the UNIQUE `(show_id, season, episode)`. When
/// TMDB episode metadata is present, `title`/`air_date` are populated; missing
/// fields are left untouched (COALESCE) so a later enriched scan can backfill.
///
/// Dual-version handling: when an episode already has a backing file and a
/// second file for the same `(show, season, episode)` arrives (e.g. a 1080p and
/// a 2160p rip), the higher-resolution file wins deterministically — the
/// incoming `file_id` only replaces the existing one when its `video_height` is
/// strictly greater. Mirrors the quality preference movies get via tmdb_id
/// dedup; without it, scan order alone (last-wins) decided which file streamed.
pub(super) async fn upsert_episode(
    db: &Db,
    show_id: i64,
    season: i64,
    episode: i64,
    file_id: i64,
    tmdb: Option<&TmdbEpisode>,
) -> Result<(), AppError> {
    let title = tmdb.and_then(|e| e.title.clone());
    let air_date = tmdb.and_then(|e| e.air_date.clone());

    let existing: Option<(i64, i64)> = sqlx::query_as(
        "SELECT id, file_id FROM episodes WHERE show_id = ? AND season = ? AND episode = ?",
    )
    .bind(show_id)
    .bind(season)
    .bind(episode)
    .fetch_optional(&db.pool)
    .await?;

    match existing {
        Some((id, existing_file_id)) => {
            // Decide whether the incoming file should back this episode. Keep
            // the existing file unless the incoming one is higher-resolution
            // (or the incoming row IS the existing one — a plain re-scan). A
            // NULL height sorts below any known height so a probed file beats
            // an unprobed one, and ties keep the incumbent (no churn).
            let keep_incoming = if file_id == existing_file_id {
                true
            } else if replaces_vanished_file(db, existing_file_id, file_id).await? {
                // A replacement (Sonarr upgrade, rename) is indexed before the
                // prune drops the vanished file's row, and that row's cascade
                // would take this episode and its watch state with it.
                true
            } else {
                let incoming_h: Option<i64> = file_video_height(db, file_id).await?;
                let existing_h: Option<i64> = file_video_height(db, existing_file_id).await?;
                incoming_h.unwrap_or(0) > existing_h.unwrap_or(0)
            };
            let new_file_id = if keep_incoming {
                file_id
            } else {
                existing_file_id
            };
            sqlx::query(
                "UPDATE episodes SET file_id = ?, title = COALESCE(?, title), \
                 air_date = COALESCE(?, air_date) WHERE id = ?",
            )
            .bind(new_file_id)
            .bind(&title)
            .bind(&air_date)
            .bind(id)
            .execute(&db.pool)
            .await?;
        }
        None => {
            sqlx::query(
                "INSERT INTO episodes (show_id, season, episode, title, air_date, file_id) \
                 VALUES (?, ?, ?, ?, ?, ?)",
            )
            .bind(show_id)
            .bind(season)
            .bind(episode)
            .bind(&title)
            .bind(&air_date)
            .bind(file_id)
            .execute(&db.pool)
            .await?;
        }
    }
    Ok(())
}

/// Whether `incoming` replaces `existing` on disk: the existing file is gone
/// and the incoming one is there. Paths only; a row without a path is never
/// replaced this way.
pub(super) async fn replaces_vanished_file(
    db: &Db,
    existing: i64,
    incoming: i64,
) -> Result<bool, AppError> {
    let path = |id: i64| async move {
        sqlx::query_scalar::<_, String>("SELECT path FROM media_files WHERE id = ?")
            .bind(id)
            .fetch_optional(&db.pool)
            .await
    };
    let (Some(old), Some(new)) = (path(existing).await?, path(incoming).await?) else {
        return Ok(false);
    };
    let there = |p: String| async move { tokio::fs::try_exists(p).await.unwrap_or(true) };
    Ok(!there(old).await && there(new).await)
}

/// Video extensions the scanner considers. Shared so tests and the walker
/// agree. A `.m2ts` is a whole film copied off a Blu-ray as one file; the
/// numbered clips of a full disc copy sit under `BDMV` ([`EXTRAS_DIRS`]).
pub const VIDEO_EXTENSIONS: &[&str] = &["mkv", "mp4", "m4v", "mov", "avi", "ts", "m2ts", "webm"];

pub fn is_video_file(name: &str) -> bool {
    name.rsplit_once('.')
        .map(|(_, ext)| VIDEO_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

/// Bonus-content directory names (matched case-insensitively as whole path
/// components below the library root). The list is Plex's local-extras
/// folder convention plus "Plex Versions" (Plex's optimized-transcode cache)
/// and "BDMV", a full Blu-ray disc copy: menus, trailers and film pieces under
/// numbers ("00001.m2ts"), none of them a title of its own.
/// "Specials" is deliberately absent — it is the season-0 convention for TV.
const EXTRAS_DIRS: &[&str] = &[
    "featurettes",
    "behind the scenes",
    "deleted scenes",
    "interviews",
    "scenes",
    "shorts",
    "trailers",
    "extras",
    "other",
    "sample",
    "samples",
    "plex versions",
    "bdmv",
];

/// `true` for a release's sample clip ("show.s08.special.sample.mkv",
/// "Sample.mkv"): a minute of an episode the release also carries whole. Read
/// as an episode it took a slot of its own, and its folder became a show.
pub fn is_sample_file(name: &str) -> bool {
    let stem = name
        .rsplit_once('.')
        .map_or(name, |(stem, _)| stem)
        .to_ascii_lowercase();
    stem == "sample"
        || ['.', '-', '_', ' ']
            .iter()
            .any(|sep| stem.ends_with(&format!("{sep}sample")))
}

/// `true` when any directory component of `path` below `root` is a known
/// bonus-content folder or a hidden (dot-prefixed) folder. Plex and Sonarr
/// both ignore hidden folders, so they are where files get parked out of the
/// library (`.pokemon_foreign_quarantine`, `.Trash-*`); indexing them served
/// quarantined foreign-dub episodes as the only copy. The filename itself is
/// not checked.
pub fn in_extras_dir(path: &Path, root: &Path) -> bool {
    let rel = path.strip_prefix(root).unwrap_or(path);
    let Some(dir) = rel.parent() else {
        return false;
    };
    dir.components().any(|c| match c {
        std::path::Component::Normal(os) => os.to_str().is_some_and(|s| {
            s.starts_with('.') || EXTRAS_DIRS.contains(&s.to_lowercase().as_str())
        }),
        _ => false,
    })
}
