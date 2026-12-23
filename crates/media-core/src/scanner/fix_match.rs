//! Fix Match: bind one movie or show to the TMDB title an admin picked and
//! lock it there (`match_locked`, migration 0027), then refresh it the way
//! [`super::refresh`] does. Nothing is written until TMDB has answered for
//! the picked title (and, for a show, for every episode it holds).
//!
//! The lock is what keeps later scans off the admin's choice: the show
//! re-match pass ([`super::reconcile_show_matches`]) skips a locked row and
//! [`super::rebind_show`] refuses one; a locked show counts as settled, so
//! the backfill never re-searches it; a new or changed file of a locked
//! title (or a same-name file beside it) is looked up on the bound title
//! instead of searched ([`super::locked_show_for`],
//! [`super::locked_movie_for`]); [`super::upsert_movie`] drops a match
//! for another film and [`super::upsert_show`] never moves a locked row's
//! TMDB id.
//!
//! When another row of the kind already holds the picked TMDB id the rows
//! merge the way the scan merges two rows matched to one title: the row
//! asked for folds into the one holding the id, which survives, takes the
//! lock and keeps the watch state, markers, playlist and collection entries
//! of both. A movie survivor plays the better of the two files
//! ([`better_file`]); the other stays on disk with no row, a second copy.
//!
//! The choice is kept per file too (`match_overrides`, migration 0028): a
//! fix binds every file of the title by its path to the picked TMDB id,
//! replacing what an earlier fix of the title wrote. The scan reads a file's
//! override before any search ([`bind_movie_override`],
//! [`bind_show_override`]), so a file left without a row by a merge, or put
//! back at its path after its locked row was pruned, comes back as the
//! picked title and never as the one its name would search to.

use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::path::Path;

use super::refresh::{
    MovieSnapshot, Refresh, RefreshOutcome, ShowSnapshot, lookup_all, movie_snapshot,
    refresh_movie_with, refresh_show_with, show_snapshot,
};
use super::{
    SHOW_MATCH_RULE, merge_show_into, move_content_marks, move_episode, movie_key, now_rfc3339,
    upsert_movie, upsert_show,
};
use crate::db::Db;
use crate::error::AppError;
use crate::tmdb::{TmdbClient, TmdbFetch, TmdbMatch};

/// What a fix did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Fix {
    /// Bound, locked and refreshed. `id` is the row holding the title now:
    /// the one asked for, or the row that already held the TMDB id.
    Done { id: i64, outcome: RefreshOutcome },
    /// TMDB failed: nothing was written.
    TmdbUnavailable,
    /// TMDB has no title under the picked id: nothing was written.
    NoSuchTitle,
}

/// Movie-keyed rows that follow a folded movie to its survivor. A row the
/// survivor already has (the same member's watch state, the same marker,
/// playlist or collection) is kept and the folded one dropped.
const MOVIE_ITEM_MOVES: [(&str, &str); 4] = [
    (
        "UPDATE OR IGNORE media_watch_state SET media_id = ? WHERE media_kind = 'movie' AND media_id = ?",
        "DELETE FROM media_watch_state WHERE media_kind = 'movie' AND media_id = ?",
    ),
    (
        "UPDATE OR IGNORE media_markers SET media_id = ? WHERE media_kind = 'movie' AND media_id = ?",
        "DELETE FROM media_markers WHERE media_kind = 'movie' AND media_id = ?",
    ),
    (
        "UPDATE OR IGNORE playlist_items SET media_id = ? WHERE media_kind = 'movie' AND media_id = ?",
        "DELETE FROM playlist_items WHERE media_kind = 'movie' AND media_id = ?",
    ),
    (
        "UPDATE OR IGNORE collection_items SET media_id = ? WHERE media_kind = 'movie' AND media_id = ?",
        "DELETE FROM collection_items WHERE media_kind = 'movie' AND media_id = ?",
    ),
];

/// Fold movie row `from` into `into` and delete it.
async fn fold_movie_into(db: &Db, from: i64, into: i64) -> Result<(), AppError> {
    for (moved, left) in MOVIE_ITEM_MOVES {
        sqlx::query(moved)
            .bind(into)
            .bind(from)
            .execute(&db.pool)
            .await?;
        sqlx::query(left).bind(from).execute(&db.pool).await?;
    }
    move_content_marks(db, "movie", from, into).await?;
    sqlx::query("DELETE FROM movies WHERE id = ?")
        .bind(from)
        .execute(&db.pool)
        .await?;
    Ok(())
}

async fn locked(db: &Db, table: &str, id: i64) -> Result<bool, AppError> {
    let sql = match table {
        "movies" => "SELECT match_locked = 1 FROM movies WHERE id = ?",
        _ => "SELECT match_locked = 1 FROM shows WHERE id = ?",
    };
    Ok(sqlx::query_scalar::<_, bool>(sql)
        .bind(id)
        .fetch_optional(&db.pool)
        .await?
        .unwrap_or(false))
}

/// The other row of `table` holding TMDB id `to`, if any.
async fn holder(db: &Db, table: &str, to: i64, id: i64) -> Result<Option<i64>, AppError> {
    let sql = match table {
        "movies" => "SELECT id FROM movies WHERE tmdb_id = ? AND id != ?",
        _ => "SELECT id FROM shows WHERE tmdb_id = ? AND id != ?",
    };
    Ok(sqlx::query_scalar(sql)
        .bind(to)
        .bind(id)
        .fetch_optional(&db.pool)
        .await?)
}

/// Bind movie row `id` to TMDB movie `to`, lock it and refresh it.
pub(crate) async fn fix_movie(
    db: &Db,
    tmdb: &TmdbClient,
    id: i64,
    to: i64,
) -> Result<Fix, AppError> {
    let tmdb = tmdb.uncached();
    let before: MovieSnapshot = movie_snapshot(db, id).await?.ok_or(AppError::NotFound)?;
    let was_locked = locked(db, "movies", id).await?;
    let found = match tmdb.title_by_id("movie", to).await {
        TmdbFetch::Found(m) => m,
        TmdbFetch::DefinitiveMiss => return Ok(Fix::NoSuchTitle),
        TmdbFetch::Transient => return Ok(Fix::TmdbUnavailable),
    };
    let from = before.2;
    let file_id: i64 = sqlx::query_scalar("SELECT file_id FROM movies WHERE id = ?")
        .bind(id)
        .fetch_one(&db.pool)
        .await?;
    let merged_into = holder(db, "movies", to, id).await?;
    let survivor = merged_into.unwrap_or(id);
    // Every file of the title is bound by its path: its own, the held row's
    // on a merge (with the copies beside each that no row holds) and those
    // an earlier fix bound to the old match.
    let mut paths: BTreeSet<String> = movie_file_paths(db, file_id).await?.into_iter().collect();
    let keep = match merged_into {
        Some(into) => {
            let theirs: i64 = sqlx::query_scalar("SELECT file_id FROM movies WHERE id = ?")
                .bind(into)
                .fetch_one(&db.pool)
                .await?;
            paths.extend(movie_file_paths(db, theirs).await?);
            better_file(db, file_id, theirs).await?
        }
        None => file_id,
    };
    paths.extend(overridden_paths(db, "movie", from).await?);
    if let Some(into) = merged_into {
        fold_movie_into(db, id, into).await?;
    }
    // Everything the old match wrote describes another film: overwritten,
    // its language left for the gate to fetch again, its negcaches reset.
    sqlx::query(
        "UPDATE movies SET \
         original_language = CASE WHEN tmdb_id IS ? THEN original_language ELSE NULL END, \
         tmdb_id = ?, imdb_id = ?, title = ?, year = COALESCE(?, year), overview = ?, \
         poster_path = ?, content_rating = ?, match_locked = 1, \
         match_lookup_attempts = 0, match_lookup_failed_at = NULL, \
         rating_lookup_attempts = 0, rating_lookup_failed_at = NULL, \
         file_id = CASE WHEN ? THEN ? ELSE file_id END WHERE id = ?",
    )
    .bind(to)
    .bind(to)
    .bind(&found.imdb_id)
    .bind(&found.title)
    .bind(found.year)
    .bind(&found.overview)
    .bind(&found.poster_path)
    .bind(&found.content_rating)
    .bind(merged_into.is_some())
    .bind(keep)
    .bind(survivor)
    .execute(&db.pool)
    .await?;
    write_overrides(db, "movie", &paths, to).await?;
    log_fix("movie", id, from, to, merged_into);

    let refreshed = refresh_movie_with(db, &tmdb, survivor).await?;
    let after = movie_snapshot(db, survivor)
        .await?
        .ok_or(AppError::NotFound)?;
    if refreshed == Refresh::TmdbUnavailable {
        tracing::warn!(
            kind = "movie",
            id = survivor,
            "fixed match bound, refresh failed"
        );
    }
    Ok(Fix::Done {
        id: survivor,
        outcome: RefreshOutcome {
            changed: merged_into.is_some() || !was_locked || after != before,
            new_poster: after.5.clone().filter(|p| before.5.as_ref() != Some(p)),
            title: after.0,
            episodes_updated: None,
        },
    })
}

/// Bind show row `id` to TMDB series `to`, lock it and refresh it and its
/// episodes. Every episode is looked up on the new series before the first
/// write, so an outage leaves the row as it was.
pub(crate) async fn fix_show(
    db: &Db,
    tmdb: &TmdbClient,
    id: i64,
    to: i64,
) -> Result<Fix, AppError> {
    let tmdb = tmdb.uncached();
    let before: ShowSnapshot = show_snapshot(db, id).await?.ok_or(AppError::NotFound)?;
    let was_locked = locked(db, "shows", id).await?;
    let found = match tmdb.title_by_id("tv", to).await {
        TmdbFetch::Found(m) => m,
        TmdbFetch::DefinitiveMiss => return Ok(Fix::NoSuchTitle),
        TmdbFetch::Transient => return Ok(Fix::TmdbUnavailable),
    };
    let from = before.2;
    let merged_into = holder(db, "shows", to, id).await?;
    let survivor = merged_into.unwrap_or(id);
    // Reachability before any write: the refresh after the bind looks the
    // same episodes up again (a season listing from this client's cache).
    let slots: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT season, episode FROM episodes \
         WHERE show_id = ? AND season >= 0 AND episode >= 1 ORDER BY season, episode",
    )
    .bind(id)
    .fetch_all(&db.pool)
    .await?;
    if lookup_all(db, &tmdb, (survivor, to), &slots)
        .await?
        .is_none()
    {
        return Ok(Fix::TmdbUnavailable);
    }
    // Every episode file of the title is bound by its path: the row's, the
    // held row's on a merge, and those an earlier fix bound to the old match.
    let mut paths: BTreeSet<String> = sqlx::query_scalar::<_, String>(
        "SELECT m.path FROM episodes e JOIN media_files m ON m.id = e.file_id \
         WHERE e.show_id = ? OR e.show_id = ?",
    )
    .bind(id)
    .bind(survivor)
    .fetch_all(&db.pool)
    .await?
    .into_iter()
    .collect();
    paths.extend(overridden_paths(db, "show", from).await?);

    // An episode's title, air date and TMDB episode pin came from the old
    // series: cleared, so a miss on the new one leaves it untitled for the
    // backfill and the file-name pass, never the old series' (as
    // [`super::rebind_show`] does).
    const CLEAR: &str = "UPDATE episodes SET title = NULL, air_date = NULL, tmdb_episode = NULL, \
         tmdb_lookup_attempts = 0, tmdb_lookup_failed_at = NULL";
    if let Some(into) = merged_into {
        let moved = merge_show_into(db, id, into).await?;
        for (season, episode) in moved {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "{CLEAR} WHERE show_id = ? AND season = ? AND episode = ?"
            )))
            .bind(into)
            .bind(season)
            .bind(episode)
            .execute(&db.pool)
            .await?;
        }
    } else if from != Some(to) {
        // A same-name row's key carries its series ("one piece tmdb111110").
        let key: Option<String> = sqlx::query_scalar("SELECT norm_title FROM shows WHERE id = ?")
            .bind(id)
            .fetch_one(&db.pool)
            .await?;
        let rekey = match (key, from) {
            (Some(k), Some(old)) => k
                .strip_suffix(&format!(" tmdb{old}"))
                .map(|base| format!("{base} tmdb{to}")),
            _ => None,
        };
        let rekey = match rekey {
            Some(k) => sqlx::query_scalar::<_, i64>("SELECT id FROM shows WHERE norm_title = ?")
                .bind(&k)
                .fetch_optional(&db.pool)
                .await?
                .is_none()
                .then_some(k),
            None => None,
        };
        sqlx::query(
            "UPDATE shows SET tmdb_id = ?, tvdb_id = ?, imdb_id = ?, title = ?, \
             year = COALESCE(?, year), overview = ?, poster_path = ?, content_rating = ?, \
             original_language = NULL, tmdb_split_key = NULL, tmdb_split_chain = NULL, \
             tmdb_episode_group_key = NULL, tmdb_episode_group = NULL, \
             norm_title = COALESCE(?, norm_title) WHERE id = ?",
        )
        .bind(to)
        .bind(found.tvdb_id)
        .bind(&found.imdb_id)
        .bind(&found.title)
        .bind(found.year)
        .bind(&found.overview)
        .bind(&found.poster_path)
        .bind(&found.content_rating)
        .bind(&rekey)
        .bind(id)
        .execute(&db.pool)
        .await?;
        sqlx::query(sqlx::AssertSqlSafe(format!("{CLEAR} WHERE show_id = ?")))
            .bind(id)
            .execute(&db.pool)
            .await?;
    }
    // Checked under the current rule too, so nothing treats it as unsettled.
    sqlx::query("UPDATE shows SET match_locked = 1, tmdb_match_rule = ? WHERE id = ?")
        .bind(SHOW_MATCH_RULE)
        .bind(survivor)
        .execute(&db.pool)
        .await?;
    write_overrides(db, "show", &paths, to).await?;
    log_fix("show", id, from, to, merged_into);

    let refreshed = refresh_show_with(db, &tmdb, survivor).await?;
    let after = show_snapshot(db, survivor)
        .await?
        .ok_or(AppError::NotFound)?;
    let episodes_updated = match refreshed {
        Refresh::Done(o) => o.episodes_updated.unwrap_or(0),
        Refresh::TmdbUnavailable => {
            tracing::warn!(
                kind = "show",
                id = survivor,
                "fixed match bound, refresh failed"
            );
            0
        }
    };
    Ok(Fix::Done {
        id: survivor,
        outcome: RefreshOutcome {
            changed: merged_into.is_some()
                || !was_locked
                || after != before
                || episodes_updated > 0,
            new_poster: after.6.clone().filter(|p| before.6.as_ref() != Some(p)),
            title: after.0,
            episodes_updated: Some(episodes_updated),
        },
    })
}

/// The one info line a match change logs.
fn log_fix(kind: &str, id: i64, from: Option<i64>, to: i64, merged_into: Option<i64>) {
    tracing::info!(
        kind,
        id,
        from_tmdb = ?from,
        to_tmdb = to,
        merged_into = ?merged_into,
        "title match fixed and locked"
    );
}

/// `(video_height, size_bytes, duration_secs)` of a media file.
type FileQuality = (Option<i64>, i64, Option<i64>);

/// How file `a` compares with file `b` as a copy to play: the higher
/// resolution, then the higher bitrate (bytes over seconds, when both have
/// a duration), then the larger file.
fn file_order((h_a, size_a, secs_a): FileQuality, (h_b, size_b, secs_b): FileQuality) -> Ordering {
    let bitrate = |size: i64, secs: Option<i64>| secs.filter(|s| *s > 0).map(|s| size / s);
    h_a.unwrap_or(0)
        .cmp(&h_b.unwrap_or(0))
        .then_with(
            || match (bitrate(size_a, secs_a), bitrate(size_b, secs_b)) {
                (Some(a), Some(b)) => a.cmp(&b),
                _ => Ordering::Equal,
            },
        )
        .then(size_a.cmp(&size_b))
}

/// The file a merged movie keeps of `ours` (the folded row's) and `theirs`
/// (the survivor's): the better one ([`file_order`]), `ours`, the file the
/// admin identified, on a tie.
async fn better_file(db: &Db, ours: i64, theirs: i64) -> Result<i64, AppError> {
    let quality = |id: i64| async move {
        sqlx::query_as::<_, FileQuality>(
            "SELECT video_height, size_bytes, duration_secs FROM media_files WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&db.pool)
        .await
    };
    Ok(match (quality(ours).await?, quality(theirs).await?) {
        (Some(a), Some(b)) if file_order(b, a) == Ordering::Greater => theirs,
        _ => ours,
    })
}

/// The path of movie file `file_id` and of each copy of it no movie row
/// holds: a file in its folder whose name gives the same title and year,
/// as [`super::locked_movie_for`] reads a copy.
async fn movie_file_paths(db: &Db, file_id: i64) -> Result<Vec<String>, AppError> {
    let path: Option<String> = sqlx::query_scalar("SELECT path FROM media_files WHERE id = ?")
        .bind(file_id)
        .fetch_optional(&db.pool)
        .await?;
    let Some(path) = path else {
        return Ok(Vec::new());
    };
    let file = Path::new(&path);
    let (Some(key), Some(folder)) = (movie_key(file), file.parent()) else {
        return Ok(vec![path]);
    };
    let Some(dir) = folder.to_str() else {
        return Ok(vec![path]);
    };
    // Every path under `dir/` sorts in `[dir/, dir0)`; see `folder_show_ids`.
    let copies: Vec<String> = sqlx::query_scalar(
        "SELECT f.path FROM media_files f WHERE f.path >= ? AND f.path < ? AND f.id != ? \
         AND NOT EXISTS (SELECT 1 FROM movies v WHERE v.file_id = f.id)",
    )
    .bind(format!("{dir}/"))
    .bind(format!("{dir}0"))
    .bind(file_id)
    .fetch_all(&db.pool)
    .await?;
    let mut out: Vec<String> = copies
        .into_iter()
        .filter(|c| {
            let c = Path::new(c);
            c.parent() == Some(folder) && movie_key(c).as_ref() == Some(&key)
        })
        .collect();
    out.push(path);
    Ok(out)
}

/// The paths an override binds to `kind` title `from`: the files an
/// earlier fix bound to it, with a row or none.
async fn overridden_paths(db: &Db, kind: &str, from: Option<i64>) -> Result<Vec<String>, AppError> {
    let Some(from) = from else {
        return Ok(Vec::new());
    };
    Ok(
        sqlx::query_scalar("SELECT path FROM match_overrides WHERE kind = ? AND tmdb_id = ?")
            .bind(kind)
            .bind(from)
            .fetch_all(&db.pool)
            .await?,
    )
}

/// Bind each of `paths` to `kind` title `to`, replacing an earlier fix's.
async fn write_overrides(
    db: &Db,
    kind: &str,
    paths: &BTreeSet<String>,
    to: i64,
) -> Result<(), AppError> {
    let now = now_rfc3339();
    for path in paths {
        sqlx::query(
            "INSERT INTO match_overrides (path, kind, tmdb_id, set_at) VALUES (?, ?, ?, ?) \
             ON CONFLICT(path) DO UPDATE SET kind = excluded.kind, \
             tmdb_id = excluded.tmdb_id, set_at = excluded.set_at",
        )
        .bind(path)
        .bind(kind)
        .bind(to)
        .bind(&now)
        .execute(&db.pool)
        .await?;
    }
    Ok(())
}

/// The TMDB id an admin bound the file at `path` to (Fix Match), for
/// `kind` `movie` or `show`. It outlives every row: the scan reads it
/// before any search.
pub(super) async fn override_for(db: &Db, kind: &str, path: &str) -> Result<Option<i64>, AppError> {
    Ok(
        sqlx::query_scalar("SELECT tmdb_id FROM match_overrides WHERE path = ? AND kind = ?")
            .bind(path)
            .bind(kind)
            .fetch_optional(&db.pool)
            .await?,
    )
}

/// Bind movie file `file_id` (named `title`, `year`), which an override
/// binds to TMDB movie `to`, as the scan binds a file its search matched
/// to `to`, with no search: the row holding `to` takes it as a copy
/// ([`upsert_movie`]; it follows the file only when its own is gone), else
/// a row is made from TMDB's title for `to`. That row is locked.
/// `Some(true)` when TMDB was asked for the title, `Some(false)` when a
/// row already had it; `None` when TMDB could not name it: nothing is
/// written and the next scan tries again.
pub(super) async fn bind_movie_override(
    db: &Db,
    tmdb: &TmdbClient,
    to: i64,
    file_id: i64,
    (title, year): (&str, Option<i64>),
    added_at: &str,
) -> Result<Option<bool>, AppError> {
    type Stored = (
        String,
        Option<i64>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let stored: Option<Stored> = sqlx::query_as(
        "SELECT title, year, imdb_id, overview, poster_path, content_rating \
         FROM movies WHERE tmdb_id = ?",
    )
    .bind(to)
    .fetch_optional(&db.pool)
    .await?;
    let (found, asked) = match stored {
        Some((title, year, imdb_id, overview, poster_path, content_rating)) => (
            TmdbMatch {
                tmdb_id: to,
                title,
                year,
                imdb_id,
                tvdb_id: None,
                overview,
                poster_path,
                content_rating,
            },
            false,
        ),
        None => match tmdb.title_by_id("movie", to).await {
            TmdbFetch::Found(m) => (m, true),
            TmdbFetch::DefinitiveMiss | TmdbFetch::Transient => return Ok(None),
        },
    };
    upsert_movie(db, title, year, file_id, added_at, Some(&found)).await?;
    sqlx::query("UPDATE movies SET match_locked = 1 WHERE tmdb_id = ? AND match_locked = 0")
        .bind(to)
        .execute(&db.pool)
        .await?;
    Ok(Some(asked))
}

/// Bind episode file `file_id` (slot `season`, `episode` of show `show`
/// by its name), which an override binds to TMDB series `to`, with no
/// search: to the row holding `to`, else a row made from TMDB's title for
/// `to` ([`upsert_show`]). That row is locked and counts as checked under
/// the current rule; an episode row of another show holding the file moves
/// to it ([`move_episode`]). `(show id, to)`; `None` when TMDB could not
/// name the series: nothing is written and the next scan tries again.
pub(super) async fn bind_show_override(
    db: &Db,
    tmdb: &TmdbClient,
    to: i64,
    file_id: i64,
    (show, season, episode): (&str, i64, i64),
    added_at: &str,
) -> Result<Option<(i64, i64)>, AppError> {
    let held: Option<i64> = sqlx::query_scalar("SELECT id FROM shows WHERE tmdb_id = ?")
        .bind(to)
        .fetch_optional(&db.pool)
        .await?;
    let show_id = match held {
        Some(id) => id,
        None => match tmdb.title_by_id("tv", to).await {
            TmdbFetch::Found(m) => upsert_show(db, show, added_at, Some(&m)).await?,
            TmdbFetch::DefinitiveMiss | TmdbFetch::Transient => return Ok(None),
        },
    };
    sqlx::query(
        "UPDATE shows SET match_locked = 1, tmdb_match_rule = ? \
         WHERE id = ? AND (match_locked = 0 OR tmdb_match_rule IS NOT ?)",
    )
    .bind(SHOW_MATCH_RULE)
    .bind(show_id)
    .bind(SHOW_MATCH_RULE)
    .execute(&db.pool)
    .await?;
    let elsewhere: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM episodes WHERE file_id = ? AND show_id != ? ORDER BY id LIMIT 1",
    )
    .bind(file_id)
    .bind(show_id)
    .fetch_optional(&db.pool)
    .await?;
    if let Some(ep_id) = elsewhere {
        move_episode(db, (ep_id, season, episode, file_id), show_id).await?;
    }
    Ok(Some((show_id, to)))
}

#[cfg(test)]
mod tests {
    use super::super::{backfill_metadata, index_file, rebind_show, reconcile_show_matches};
    use super::*;
    use crate::filename::ParsedName;
    use crate::models::FileProbe;
    use crate::tmdb::TmdbMatch;
    use crate::tmdb::stub::StubServer;

    const FOLDER: &str = "/lib/tv/Game of Thrones";

    /// A show bound to House of the Dragon (94997) and locked, holding two
    /// "Game of Thrones" files whose names a search would match elsewhere,
    /// keyed under another name (as a row that took a folded row's files
    /// is), so no file finds it by its name.
    async fn locked_show(db: &Db) -> i64 {
        let show = sqlx::query(
            "INSERT INTO shows (tmdb_id, title, norm_title, added_at, match_locked) \
             VALUES (94997, 'House of the Dragon', 'house of the dragon', 't', 1)",
        )
        .execute(&db.pool)
        .await
        .unwrap()
        .last_insert_rowid();
        for n in 1..=2 {
            let path = format!("{FOLDER}/Season 01/Game of Thrones - S01E0{n}.mkv");
            let file = file_row(db, &path).await;
            sqlx::query(
                "INSERT INTO episodes (show_id, season, episode, title, file_id) \
                 VALUES (?, 1, ?, 'Titled', ?)",
            )
            .bind(show)
            .bind(n)
            .bind(file)
            .execute(&db.pool)
            .await
            .unwrap();
        }
        show
    }

    async fn file_row(db: &Db, path: &str) -> i64 {
        sqlx::query(
            "INSERT INTO media_files (path, size_bytes, mtime, audio_tracks_json, \
             subtitle_tracks_json, scanned_at) VALUES (?, 1, 't', '[]', '[]', 't')",
        )
        .bind(path)
        .execute(&db.pool)
        .await
        .unwrap()
        .last_insert_rowid()
    }

    /// Every search answers Game of Thrones (1399); House of the Dragon's
    /// episode 3 answers by its own name.
    fn stub() -> StubServer {
        StubServer::start(|path| {
            if path.starts_with("/3/search/tv") {
                return (
                    200,
                    r#"{"results":[{"id":1399,"name":"Game of Thrones","first_air_date":"2011-04-17"}]}"#
                        .into(),
                );
            }
            if path.starts_with("/3/tv/94997/season/1/episode/3") {
                return (
                    200,
                    r#"{"name":"The Queen Who Never Was","air_date":"2022-09-04"}"#.into(),
                );
            }
            (404, "{}".into())
        })
    }

    async fn shows(db: &Db) -> Vec<(i64, Option<i64>, i64)> {
        sqlx::query_as("SELECT id, tmdb_id, match_locked FROM shows ORDER BY id")
            .fetch_all(&db.pool)
            .await
            .unwrap()
    }

    /// Folding two rows of one title used to drop an admin's decisions with
    /// the row that went, and the film then played unfiltered.
    #[tokio::test]
    async fn family_filter_marks_follow_a_folded_movie_and_episode() {
        let db = Db::connect_memory().await.unwrap();
        let mut movies = Vec::new();
        for name in ["old", "kept"] {
            let file = file_row(&db, &format!("/lib/{name}.mkv")).await;
            let id = sqlx::query(
                "INSERT INTO movies (title, file_id, added_at) VALUES ('Film', ?, 't')",
            )
            .bind(file)
            .execute(&db.pool)
            .await
            .unwrap()
            .last_insert_rowid();
            movies.push(id);
        }
        let from_show = locked_show(&db).await;
        let to_show = sqlx::query("INSERT INTO shows (title, added_at) VALUES ('Other', 't')")
            .execute(&db.pool)
            .await
            .unwrap()
            .last_insert_rowid();
        let file = file_row(&db, "/lib/tv/Other/S01E01.mkv").await;
        let kept_episode = sqlx::query(
            "INSERT INTO episodes (show_id, season, episode, file_id) VALUES (?, 1, 1, ?)",
        )
        .bind(to_show)
        .bind(file)
        .execute(&db.pool)
        .await
        .unwrap()
        .last_insert_rowid();
        let (old_episode, old_file): (i64, i64) =
            sqlx::query_as("SELECT id, file_id FROM episodes WHERE show_id = ? AND episode = 1")
                .bind(from_show)
                .fetch_one(&db.pool)
                .await
                .unwrap();
        for (kind, id) in [("movie", movies[0]), ("episode", old_episode)] {
            for sql in [
                "INSERT INTO content_marks (media_kind, media_id, category, level, start_ms, \
                 end_ms, action, source, status, reviewed_at, created_at) \
                 VALUES (?, ?, 'violence', 3, 1000, 9000, 'skip', 'detected', 'approved', 't', 't')",
                "INSERT INTO content_analysis (media_kind, media_id, analyzer_version, \
                 analyzed_at, duration_ms, checked, reviewed) \
                 VALUES (?, ?, '2', 't', 60000, 'violence', 'violence')",
                "INSERT INTO content_reports (media_kind, media_id, sub, kind, position_ms, \
                 created_at) VALUES (?, ?, 'a', 'missed', 5, 't')",
            ] {
                sqlx::query(sql)
                    .bind(kind)
                    .bind(id)
                    .execute(&db.pool)
                    .await
                    .unwrap();
            }
        }
        fold_movie_into(&db, movies[0], movies[1]).await.unwrap();
        move_episode(&db, (old_episode, 1, 1, old_file), to_show)
            .await
            .unwrap();
        for table in ["content_marks", "content_analysis", "content_reports"] {
            let rows: Vec<(String, i64)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
                "SELECT media_kind, media_id FROM {table} ORDER BY media_kind DESC"
            )))
            .fetch_all(&db.pool)
            .await
            .unwrap();
            assert_eq!(
                rows,
                [
                    ("movie".to_string(), movies[1]),
                    ("episode".to_string(), kept_episode)
                ],
                "{table}"
            );
        }
    }

    #[tokio::test]
    async fn the_show_rematch_pass_and_rebind_leave_a_locked_show_alone() {
        let db = Db::connect_memory().await.unwrap();
        let show = locked_show(&db).await;
        let stub = stub();
        let tmdb = TmdbClient::with_base(Some("k".into()), stub.base.clone());
        // Never checked under the rule: the pass would re-pick it.
        sqlx::query("UPDATE shows SET tmdb_match_rule = NULL")
            .execute(&db.pool)
            .await
            .unwrap();
        let report = reconcile_show_matches(&db, &tmdb).await.unwrap();
        assert_eq!((report.checked, report.rematched), (0, 0), "{report:?}");
        assert_eq!(stub.hit_count_containing("/search/"), 0);
        let got = TmdbMatch {
            tmdb_id: 1399,
            title: "Game of Thrones".into(),
            year: Some(2011),
            imdb_id: None,
            tvdb_id: None,
            overview: None,
            poster_path: None,
            content_rating: None,
        };
        assert_eq!(
            rebind_show(&db, &tmdb, show, 94997, &got).await.unwrap(),
            (0, None)
        );
        assert_eq!(shows(&db).await, vec![(show, Some(94997), 1)]);
    }

    // A lock dies with its row; the overrides of its files do not.
    #[tokio::test]
    async fn a_pruned_locked_show_comes_back_on_its_overrides_unsearched() {
        let db = Db::connect_memory().await.unwrap();
        let stub = StubServer::start(|path| {
            let path = path.split('?').next().unwrap_or(path);
            if path.starts_with("/3/search/tv") {
                return (
                    200,
                    r#"{"results":[{"id":1399,"name":"Game of Thrones","first_air_date":"2011-04-17"}]}"#
                        .into(),
                );
            }
            match path {
                "/3/tv/94997" => (
                    200,
                    r#"{"id":94997,"name":"House of the Dragon","first_air_date":"2022-08-21"}"#
                        .into(),
                ),
                "/3/tv/94997/season/1" => (
                    200,
                    r#"{"episodes":[
                        {"season_number":1,"episode_number":1,"name":"The Heirs of the Dragon"},
                        {"season_number":1,"episode_number":2,"name":"The Rogue Prince"},
                        {"season_number":1,"episode_number":3,"name":"Second of His Name"}]}"#
                        .into(),
                ),
                "/3/tv/94997/season/1/episode/1" => {
                    (200, r#"{"name":"The Heirs of the Dragon"}"#.into())
                }
                "/3/tv/94997/season/1/episode/2" => (200, r#"{"name":"The Rogue Prince"}"#.into()),
                "/3/tv/94997/season/1/episode/3" => {
                    (200, r#"{"name":"Second of His Name"}"#.into())
                }
                _ => (404, "{}".into()),
            }
        });
        let tmdb = TmdbClient::with_base(Some("k".into()), stub.base.clone());
        let path = |n| format!("{FOLDER}/Season 01/Game of Thrones - S01E0{n}.mkv");
        // The scan matched the folder to Game of Thrones; the admin fixed it.
        let show = sqlx::query(
            "INSERT INTO shows (tmdb_id, title, norm_title, added_at) \
             VALUES (1399, 'Game of Thrones', 'game of thrones', 't')",
        )
        .execute(&db.pool)
        .await
        .unwrap()
        .last_insert_rowid();
        for n in 1..=2 {
            let file = file_row(&db, &path(n)).await;
            sqlx::query(
                "INSERT INTO episodes (show_id, season, episode, file_id) VALUES (?, 1, ?, ?)",
            )
            .bind(show)
            .bind(n)
            .bind(file)
            .execute(&db.pool)
            .await
            .unwrap();
        }
        let fixed = fix_show(&db, &tmdb, show, 94997).await.unwrap();
        assert!(
            matches!(fixed, Fix::Done { id, .. } if id == show),
            "{fixed:?}"
        );
        let bound: Vec<(String, i64)> = sqlx::query_as(
            "SELECT path, tmdb_id FROM match_overrides WHERE kind = 'show' ORDER BY path",
        )
        .fetch_all(&db.pool)
        .await
        .unwrap();
        assert_eq!(bound, vec![(path(1), 94997), (path(2), 94997)]);

        // Sonarr deletes the files and the prune sweeps the row; then the
        // files come back at their paths, with a new episode beside them.
        sqlx::query("DELETE FROM media_files")
            .execute(&db.pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM shows")
            .execute(&db.pool)
            .await
            .unwrap();
        let searches = stub.hit_count_containing("/search/");
        let parsed = |n| ParsedName::Episode {
            show: "Game of Thrones".into(),
            season: 1,
            episode: n,
        };
        let probe = FileProbe::default();
        for n in 1..=3 {
            index_file(&db, &path(n), 2, "t2", &probe, &parsed(n), &tmdb)
                .await
                .unwrap();
        }
        assert_eq!(
            stub.hit_count_containing("/search/"),
            searches,
            "{:?}",
            stub.hits()
        );
        let rows = shows(&db).await;
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!((rows[0].1, rows[0].2), (Some(94997), 1));
        let episodes: Vec<(i64, i64, Option<String>)> =
            sqlx::query_as("SELECT show_id, episode, title FROM episodes ORDER BY episode")
                .fetch_all(&db.pool)
                .await
                .unwrap();
        let back = rows[0].0;
        assert_eq!(
            episodes,
            vec![
                (back, 1, Some("The Heirs of the Dragon".into())),
                (back, 2, Some("The Rogue Prince".into())),
                (back, 3, Some("Second of His Name".into())),
            ]
        );
    }

    #[tokio::test]
    async fn a_new_episode_of_a_locked_show_takes_the_bound_series_unsearched() {
        let db = Db::connect_memory().await.unwrap();
        let show = locked_show(&db).await;
        let stub = stub();
        let tmdb = TmdbClient::with_base(Some("k".into()), stub.base.clone());
        let parsed = |n| ParsedName::Episode {
            show: "Game of Thrones".into(),
            season: 1,
            episode: n,
        };
        // A changed (re-indexed) file the row holds, and a new one beside it.
        let held = format!("{FOLDER}/Season 01/Game of Thrones - S01E01.mkv");
        let new = format!("{FOLDER}/Season 01/Game of Thrones - S01E03.mkv");
        let probe = FileProbe::default();
        for (path, n) in [(&held, 1), (&new, 3)] {
            index_file(&db, path, 2, "t2", &probe, &parsed(n), &tmdb)
                .await
                .unwrap();
        }
        // An unchanged file no row holds yet (the backfill's re-match path).
        let late = format!("{FOLDER}/Season 01/Game of Thrones - S01E04.mkv");
        file_row(&db, &late).await;
        backfill_metadata(&db, &late, &parsed(4), &tmdb)
            .await
            .unwrap();

        assert_eq!(
            stub.hit_count_containing("/search/"),
            0,
            "{:?}",
            stub.hits()
        );
        assert_eq!(shows(&db).await, vec![(show, Some(94997), 1)]);
        let episodes: Vec<(i64, i64, Option<String>)> =
            sqlx::query_as("SELECT show_id, episode, title FROM episodes ORDER BY episode")
                .fetch_all(&db.pool)
                .await
                .unwrap();
        assert_eq!(
            episodes,
            vec![
                (show, 1, Some("Titled".into())),
                (show, 2, Some("Titled".into())),
                (show, 3, Some("The Queen Who Never Was".into())),
                (show, 4, None),
            ]
        );
    }
}
