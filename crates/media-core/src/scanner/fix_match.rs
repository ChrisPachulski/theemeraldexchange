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
//! of both. A movie survivor also takes the folded row's file: that is the
//! file the admin identified, and a file without a row would be searched by
//! its name again and come back as the film it was moved off.

use super::refresh::{
    MovieSnapshot, Refresh, RefreshOutcome, ShowSnapshot, lookup_all, movie_snapshot,
    refresh_movie_with, refresh_show_with, show_snapshot,
};
use super::{SHOW_MATCH_RULE, merge_show_into};
use crate::db::Db;
use crate::error::AppError;
use crate::tmdb::{TmdbClient, TmdbFetch};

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
    .bind(file_id)
    .bind(survivor)
    .execute(&db.pool)
    .await?;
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
