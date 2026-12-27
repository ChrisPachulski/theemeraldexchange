//! Negative-cache guards and show or episode lookup helpers for library scans.

use super::*;

/// How long a failed per-episode TMDB lookup is cached before it may be
/// re-probed. Sized in days: the mis-numbered episodes that 404 are permanent
/// (an absolute-numbered anime never renumbers), so a long cooldown all but
/// eliminates the re-probe storm while still letting a rare renumber/backfill
/// recover on a monthly cadence.
pub(super) const EPISODE_LOOKUP_COOLDOWN_DAYS: i64 = 30;

/// After this many failed lookups (each at least one cooldown apart) the
/// episode is treated as permanently unresolvable and never re-probed. Bounds
/// the worst case for a genuinely dead id to ~6 monthly retries rather than
/// forever.
pub(super) const EPISODE_LOOKUP_MAX_ATTEMPTS: i64 = 6;

/// Pure negative-cache decision: should a fresh TMDB episode lookup be
/// attempted for a row in this state? The historical short-circuit was only
/// `title IS NOT NULL`; this broadens it so a permanently-unresolvable episode
/// (title still NULL, prior failures recorded) is skipped until its cooldown
/// elapses, and dropped entirely past the attempt cap.
pub(super) fn should_attempt_episode_lookup(
    title_present: bool,
    attempts: i64,
    failed_at: Option<&str>,
    now: DateTime<Utc>,
) -> bool {
    // Already enriched — nothing to look up (the pre-existing guard).
    if title_present {
        return false;
    }
    // Exhausted the retry budget: treat as permanently unresolvable.
    if attempts >= EPISODE_LOOKUP_MAX_ATTEMPTS {
        return false;
    }
    match failed_at {
        // Never failed yet (or column NULL): a lookup is due.
        None => true,
        Some(ts) => match DateTime::parse_from_rfc3339(ts) {
            // Due only once the cooldown since the last failure has elapsed.
            Ok(t) => {
                now.signed_duration_since(t.with_timezone(&Utc))
                    >= chrono::Duration::days(EPISODE_LOOKUP_COOLDOWN_DAYS)
            }
            // Corrupt timestamp: don't wedge the episode as un-retryable.
            Err(_) => true,
        },
    }
}

/// DB-backed wrapper over [`should_attempt_episode_lookup`]: reads the episode
/// row's title + negative-cache columns and decides whether to hit TMDB. A
/// missing row (first index of a brand-new file) is always due. Replaces the
/// old `SELECT title IS NOT NULL` short-circuit at both call sites.
pub(super) async fn episode_lookup_due(
    db: &Db,
    show_id: i64,
    season: i64,
    episode: i64,
    now: DateTime<Utc>,
) -> Result<bool, AppError> {
    let row: Option<(Option<String>, i64, Option<String>)> = sqlx::query_as(
        "SELECT title, tmdb_lookup_attempts, tmdb_lookup_failed_at FROM episodes \
         WHERE show_id = ? AND season = ? AND episode = ?",
    )
    .bind(show_id)
    .bind(season)
    .bind(episode)
    .fetch_optional(&db.pool)
    .await?;
    Ok(match row {
        None => true,
        Some((title, attempts, failed_at)) => {
            should_attempt_episode_lookup(title.is_some(), attempts, failed_at.as_deref(), now)
        }
    })
}

/// Stamp a failed per-episode TMDB lookup into the negative cache: bump the
/// attempt count and record the failure time so the next scan honours the
/// cooldown instead of re-probing a permanently-404 episode every pass. The
/// episode row must already exist (both call sites upsert it first); a missing
/// row is a harmless no-op.
pub(super) async fn record_episode_lookup_failure(
    db: &Db,
    show_id: i64,
    season: i64,
    episode: i64,
) -> Result<(), AppError> {
    sqlx::query(
        "UPDATE episodes \
         SET tmdb_lookup_attempts = tmdb_lookup_attempts + 1, tmdb_lookup_failed_at = ? \
         WHERE show_id = ? AND season = ? AND episode = ?",
    )
    .bind(now_rfc3339())
    .bind(show_id)
    .bind(season)
    .bind(episode)
    .execute(&db.pool)
    .await?;
    Ok(())
}

/// Should a file whose ffprobe previously failed be re-probed this pass? A file
/// with no cached failure is always due. A cached failure is bypassed (re-probed
/// now) when the on-disk `(size_bytes, mtime)` differs from what was recorded —
/// a re-encode/repair — otherwise the cooldown/attempt-cap rules apply exactly
/// like the TMDB episode negcache: skip until the cooldown elapses, and drop
/// permanently past the cap.
pub(super) async fn probe_lookup_due(
    db: &Db,
    path: &str,
    size_bytes: i64,
    mtime: &str,
    now: DateTime<Utc>,
) -> Result<bool, AppError> {
    let row: Option<(i64, String, i64, String)> = sqlx::query_as(
        "SELECT size_bytes, mtime, attempts, failed_at FROM probe_failures WHERE path = ?",
    )
    .bind(path)
    .fetch_optional(&db.pool)
    .await?;
    Ok(match row {
        // Never failed, or the file changed since the failure (re-encode): probe.
        None => true,
        Some((s, m, _, _)) if s != size_bytes || m != mtime => true,
        Some((_, _, attempts, failed_at)) => {
            if attempts >= PROBE_LOOKUP_MAX_ATTEMPTS {
                false
            } else {
                match DateTime::parse_from_rfc3339(&failed_at) {
                    Ok(t) => {
                        now.signed_duration_since(t.with_timezone(&Utc))
                            >= chrono::Duration::days(PROBE_LOOKUP_COOLDOWN_DAYS)
                    }
                    // Corrupt timestamp: don't wedge the file as un-probeable.
                    Err(_) => true,
                }
            }
        }
    })
}

/// Record (or update) a probe failure in the negative cache. When the file is
/// unchanged since the last failure the attempt count bumps; when it changed
/// (re-encode) the count resets to 1 and the new stat/`error` are stored.
pub(super) async fn record_probe_failure(
    db: &Db,
    path: &str,
    size_bytes: i64,
    mtime: &str,
    error: &str,
    now: DateTime<Utc>,
) -> Result<(), AppError> {
    sqlx::query(
        "INSERT INTO probe_failures (path, size_bytes, mtime, attempts, failed_at, error) \
         VALUES (?, ?, ?, 1, ?, ?) \
         ON CONFLICT(path) DO UPDATE SET \
         attempts = CASE \
             WHEN size_bytes = excluded.size_bytes AND mtime = excluded.mtime \
             THEN attempts + 1 ELSE 1 END, \
         size_bytes = excluded.size_bytes, mtime = excluded.mtime, \
         failed_at = excluded.failed_at, error = excluded.error",
    )
    .bind(path)
    .bind(size_bytes)
    .bind(mtime)
    .bind(now.to_rfc3339())
    .bind(error)
    .execute(&db.pool)
    .await?;
    Ok(())
}

/// Clear a path's cached probe failure after a successful probe.
pub(super) async fn clear_probe_failure(db: &Db, path: &str) -> Result<(), AppError> {
    sqlx::query("DELETE FROM probe_failures WHERE path = ?")
        .bind(path)
        .execute(&db.pool)
        .await?;
    Ok(())
}

/// The stored show row for a display title's normalized key: `(id, tmdb_id,
/// settled)` ([`SETTLED_SHOW`]). Drives the steady-state fast path in
/// [`backfill_metadata`] that skips the per-file show re-match once a show is
/// fully enriched.
pub(super) async fn stored_show_match(
    db: &Db,
    display_title: &str,
) -> Result<Option<(i64, Option<i64>, bool)>, AppError> {
    let key = filename::normalize_show_name(display_title);
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT id, tmdb_id, {SETTLED_SHOW} FROM shows WHERE norm_title = ?"
    )))
    .bind(SHOW_MATCH_RULE)
    .bind(&key)
    .fetch_optional(&db.pool)
    .await?)
}

/// A matched show the backfill has nothing left to re-match for: rated, or
/// checked under the current [`SHOW_MATCH_RULE`] (that check fetched its
/// ratings, so an unrated row there is one TMDB has no rating for: "The
/// Great British Bake Off", 164 files re-searched on every scan until
/// 2026-11-28). A row an admin bound (`match_locked`, Fix Match) is settled
/// too: its match is never re-searched. Binds the rule.
const SETTLED_SHOW: &str = "(content_rating IS NOT NULL OR COALESCE(tmdb_match_rule, 0) >= ? \
     OR match_locked = 1)";

/// `true` when show `show_id` is settled ([`SETTLED_SHOW`]).
pub(super) async fn show_settled(db: &Db, show_id: i64) -> Result<bool, AppError> {
    let settled: Option<bool> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT {SETTLED_SHOW} FROM shows WHERE id = ?"
    )))
    .bind(SHOW_MATCH_RULE)
    .bind(show_id)
    .fetch_optional(&db.pool)
    .await?;
    Ok(settled.unwrap_or(false))
}

/// Shared tail of the episode backfill: bind a fetched episode, stamp the
/// negative cache ONLY on a definitive miss (404 / resolved-but-empty), and for
/// a real hit point the episode row at the best-quality file. A transient TMDB
/// failure leaves the retry budget untouched. Returns whether a row was
/// backfilled (drives `ScanReport::backfilled`).
pub(super) async fn apply_episode_backfill(
    db: &Db,
    show_id: i64,
    season: i64,
    episode: i64,
    file_id: i64,
    ep: TmdbFetch<TmdbEpisode>,
) -> Result<bool, AppError> {
    let ep_meta = match &ep {
        TmdbFetch::Found(e) => Some(e),
        _ => None,
    };
    if ep_meta.is_none() {
        if matches!(ep, TmdbFetch::DefinitiveMiss) {
            record_episode_lookup_failure(db, show_id, season, episode).await?;
        }
        return Ok(false);
    }
    // The episode row already exists (unchanged file); reuse its file_id so the
    // quality-preference logic in upsert_episode is a no-op tie.
    let existing_file_id: Option<i64> = sqlx::query_scalar(
        "SELECT file_id FROM episodes WHERE show_id = ? AND season = ? AND episode = ?",
    )
    .bind(show_id)
    .bind(season)
    .bind(episode)
    .fetch_optional(&db.pool)
    .await?;
    let fid = existing_file_id.unwrap_or(file_id);
    upsert_episode(db, show_id, season, episode, fid, ep_meta).await?;
    Ok(true)
}

/// The TMDB `(tmdb_id, season, episode)` a local episode is looked up at:
/// through the show's stored split chain ([`crate::tmdb_split`]) when it has
/// one for this match, else the local numbering on `tmdb_id`.
pub(super) async fn episode_target(
    db: &Db,
    show_id: i64,
    tmdb_id: i64,
    season: i64,
    episode: i64,
) -> Result<(i64, i64, i64), AppError> {
    let stored: Option<Option<String>> =
        sqlx::query_scalar("SELECT tmdb_split_chain FROM shows WHERE id = ?")
            .bind(show_id)
            .fetch_optional(&db.pool)
            .await?;
    let chain = stored
        .flatten()
        .and_then(|s| serde_json::from_str::<SplitChain>(&s).ok())
        .filter(|c| c.contains(tmdb_id));
    Ok(chain
        .and_then(|c| c.map(season, episode))
        .unwrap_or((tmdb_id, season, episode)))
}

/// [`TmdbClient::episode`] at the [`episode_target`] of a local episode.
/// A regular episode of a show looked up through its TVDB order
/// ([`show_episode_group`]) is that group's episode instead: its name and
/// air date ride in the group document, so no per-episode request. A show
/// numbered by its TV order ([`TV_ORDER`]) looks the episode up by the
/// slot's file, or `file` when no row holds the slot yet
/// ([`tv_order_lookup`]). Any other show's episode is the one its file's
/// name titles in TMDB's own season, or the gap rule's
/// ([`own_season_lookup`]), else TMDB's own episode at the slot.
pub(super) async fn lookup_episode(
    db: &Db,
    tmdb: &TmdbClient,
    (show_id, tmdb_id): (i64, i64),
    season: i64,
    episode: i64,
    file: Option<&str>,
) -> Result<TmdbFetch<TmdbEpisode>, AppError> {
    if season >= 1
        && let Some(group) = show_episode_group(db, show_id, tmdb_id).await?
    {
        if let Some(tv) = group.strip_prefix(TV_ORDER) {
            return tv_order_lookup(db, tmdb, (show_id, tmdb_id, tv), (season, episode), file)
                .await;
        }
        return Ok(match tmdb.episode_group(&group).await {
            TmdbFetch::Found(episodes) => group_episode(&episodes, season, episode),
            TmdbFetch::DefinitiveMiss => TmdbFetch::DefinitiveMiss,
            TmdbFetch::Transient => TmdbFetch::Transient,
        });
    }
    if season >= 1 {
        match own_season_lookup(db, tmdb, (show_id, tmdb_id), (season, episode), file).await? {
            OwnLookup::Titled(found) => return Ok(TmdbFetch::Found(found)),
            OwnLookup::Untitled => return Ok(TmdbFetch::DefinitiveMiss),
            OwnLookup::Slot => {}
        }
    }
    let (id, s, e) = episode_target(db, show_id, tmdb_id, season, episode).await?;
    Ok(tmdb.episode(id, s, e).await)
}
