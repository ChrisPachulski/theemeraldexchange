//! One title's metadata refresh (`POST /refresh/{kind}/{id}`): the same
//! TMDB reads and row writes the scan makes for that title, fetched afresh.
//!
//! A matched title is re-read by its stored TMDB id; an unmatched one runs
//! the scan's matcher. Every TMDB answer comes from a client with an empty
//! cache of its own ([`TmdbClient::uncached`]) and the negative-cache
//! stamps are not consulted, so the title is really re-fetched while no
//! other title's cached state changes. Writes go through the scan's own
//! upserts, which never null a field TMDB left out. On a TMDB failure
//! nothing is written: a show's episodes are all looked up before the
//! first write.

use std::path::Path;
use std::sync::Arc;

use super::{
    backfill_metadata, filed_reading, lookup_episode, new_show_siblings, representative_file,
    second_reading, shown_title, upsert_episode_metadata, upsert_movie, upsert_show,
};
use crate::db::Db;
use crate::error::AppError;
use crate::filename::{self, ParsedName, RootKind};
use crate::tmdb::{TmdbClient, TmdbEpisode, TmdbFetch};

/// What a refresh did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Refresh {
    Done(RefreshOutcome),
    /// TMDB failed (an outage, an error, no key, or the stored id is gone):
    /// nothing was written.
    TmdbUnavailable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RefreshOutcome {
    /// The row's title after the refresh.
    pub title: String,
    /// Whether any stored field of the title (or of its episodes) changed.
    pub changed: bool,
    /// Episode rows whose title or air date changed (shows only).
    pub episodes_updated: Option<usize>,
    /// The title's new poster path, when the refresh changed it.
    pub new_poster: Option<String>,
}

/// One episode row a show refresh re-reads: `(season, episode, title,
/// air_date, file path)`.
type EpisodeRow = (i64, i64, Option<String>, Option<String>, String);

/// Episode lookups in flight at once for one show.
const EPISODE_LOOKUPS: usize = 8;

pub(super) type MovieSnapshot = (
    String,
    Option<i64>,
    Option<i64>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

pub(super) async fn movie_snapshot(db: &Db, id: i64) -> Result<Option<MovieSnapshot>, AppError> {
    Ok(sqlx::query_as(
        "SELECT title, year, tmdb_id, imdb_id, overview, poster_path, content_rating \
         FROM movies WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(&db.pool)
    .await?)
}

/// Refresh movie row `id`: by its stored TMDB id, else by the scan's
/// matcher on the title and year its file name gives. A definitive
/// no-match of an unmatched movie is a refresh that changed nothing.
pub(crate) async fn refresh_movie(
    db: &Db,
    tmdb: &TmdbClient,
    id: i64,
) -> Result<Refresh, AppError> {
    refresh_movie_with(db, &tmdb.uncached(), id).await
}

/// [`refresh_movie`] on a client the caller already made
/// [`TmdbClient::uncached`] (so a caller's earlier lookups share its cache).
pub(super) async fn refresh_movie_with(
    db: &Db,
    tmdb: &TmdbClient,
    id: i64,
) -> Result<Refresh, AppError> {
    let row: Option<(i64, String, String, Option<i64>)> = sqlx::query_as(
        "SELECT m.file_id, f.path, m.added_at, m.tmdb_id FROM movies m \
         JOIN media_files f ON f.id = m.file_id WHERE m.id = ?",
    )
    .bind(id)
    .fetch_optional(&db.pool)
    .await?;
    let Some((file_id, path, added_at, tmdb_id)) = row else {
        return Err(AppError::NotFound);
    };
    let before = movie_snapshot(db, id).await?.ok_or(AppError::NotFound)?;
    // The title and year the scan reads from the file; the row's own when
    // the name parses to none.
    let file = Path::new(&path);
    let parsed = file
        .file_name()
        .and_then(|n| n.to_str())
        .map(|name| filename::classify(RootKind::Movies, file, name));
    let (title, year) = match parsed {
        Some(ParsedName::Movie { title, year }) => (title, year),
        _ => (before.0.clone(), before.1),
    };
    let fetched = match tmdb_id {
        Some(tid) => tmdb.title_by_id("movie", tid).await,
        None => {
            let duration: Option<i64> =
                sqlx::query_scalar("SELECT duration_secs FROM media_files WHERE id = ?")
                    .bind(file_id)
                    .fetch_optional(&db.pool)
                    .await?
                    .flatten();
            second_reading::match_film(db, tmdb, &path, (&title, year), duration).await?
        }
    };
    let found = match fetched {
        TmdbFetch::Found(m) => m,
        TmdbFetch::DefinitiveMiss if tmdb_id.is_none() => {
            return Ok(Refresh::Done(RefreshOutcome {
                title: before.0,
                changed: false,
                episodes_updated: None,
                new_poster: None,
            }));
        }
        TmdbFetch::DefinitiveMiss | TmdbFetch::Transient => return Ok(Refresh::TmdbUnavailable),
    };
    upsert_movie(db, &title, year, file_id, &added_at, Some(&found)).await?;
    let after = movie_snapshot(db, id).await?.ok_or(AppError::NotFound)?;
    Ok(Refresh::Done(RefreshOutcome {
        changed: after != before,
        new_poster: after.5.clone().filter(|p| before.5.as_ref() != Some(p)),
        title: after.0,
        episodes_updated: None,
    }))
}

pub(super) type ShowSnapshot = (
    String,
    Option<i64>,
    Option<i64>,
    Option<String>,
    Option<i64>,
    Option<String>,
    Option<String>,
    Option<String>,
);

pub(super) async fn show_snapshot(db: &Db, id: i64) -> Result<Option<ShowSnapshot>, AppError> {
    Ok(sqlx::query_as(
        "SELECT title, year, tmdb_id, imdb_id, tvdb_id, overview, poster_path, content_rating \
         FROM shows WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(&db.pool)
    .await?)
}

/// Refresh show row `id` and its episodes. A matched show is re-read by
/// its stored TMDB id and every episode row it holds is looked up the way
/// the scan looks it up ([`lookup_episode`]: its TVDB or TV order, its
/// split chain, its file's name on TMDB's own season); an unmatched show
/// runs the scan's matcher and its files the scan's backfill.
pub(crate) async fn refresh_show(db: &Db, tmdb: &TmdbClient, id: i64) -> Result<Refresh, AppError> {
    refresh_show_with(db, &tmdb.uncached(), id).await
}

/// [`refresh_show`] on a client the caller already made
/// [`TmdbClient::uncached`].
pub(super) async fn refresh_show_with(
    db: &Db,
    tmdb: &TmdbClient,
    id: i64,
) -> Result<Refresh, AppError> {
    let before = show_snapshot(db, id).await?.ok_or(AppError::NotFound)?;
    match before.2 {
        Some(tmdb_id) => refresh_matched_show(db, tmdb, id, tmdb_id, before).await,
        None => refresh_unmatched_show(db, tmdb, id, before).await,
    }
}

async fn refresh_matched_show(
    db: &Db,
    tmdb: &TmdbClient,
    id: i64,
    tmdb_id: i64,
    before: ShowSnapshot,
) -> Result<Refresh, AppError> {
    let TmdbFetch::Found(found) = tmdb.title_by_id("tv", tmdb_id).await else {
        return Ok(Refresh::TmdbUnavailable);
    };
    let rows: Vec<EpisodeRow> = sqlx::query_as(
        "SELECT e.season, e.episode, e.title, e.air_date, m.path FROM episodes e \
         JOIN media_files m ON m.id = e.file_id \
         WHERE e.show_id = ? AND e.season >= 0 AND e.episode >= 1 ORDER BY e.season, e.episode",
    )
    .bind(id)
    .fetch_all(&db.pool)
    .await?;
    let slots: Vec<(i64, i64)> = rows.iter().map(|r| (r.0, r.1)).collect();
    let Some(fetched) = lookup_all(db, tmdb, (id, tmdb_id), &slots).await? else {
        return Ok(Refresh::TmdbUnavailable);
    };

    let added_at: String = sqlx::query_scalar("SELECT added_at FROM shows WHERE id = ?")
        .bind(id)
        .fetch_one(&db.pool)
        .await?;
    upsert_show(db, &before.0, &added_at, Some(&found)).await?;
    let mut updated = 0usize;
    for ((season, episode, title, air_date, path), got) in rows.into_iter().zip(fetched) {
        // A miss leaves the row as it is: a refresh never clears a title.
        let TmdbFetch::Found(ep) = got else {
            continue;
        };
        // A TMDB title that names no episode gives way to the file name's,
        // as in the scan; a field TMDB left out keeps the stored one.
        let merged = TmdbEpisode {
            title: shown_title(ep.title.as_deref(), Path::new(&path)).or(title.clone()),
            air_date: ep.air_date.or(air_date.clone()),
        };
        if merged.title != title || merged.air_date != air_date {
            upsert_episode_metadata(db, id, season, episode, &merged).await?;
            updated += 1;
        }
    }
    let after = show_snapshot(db, id).await?.ok_or(AppError::NotFound)?;
    Ok(Refresh::Done(RefreshOutcome {
        changed: after != before || updated > 0,
        new_poster: after.6.clone().filter(|p| before.6.as_ref() != Some(p)),
        title: after.0,
        episodes_updated: Some(updated),
    }))
}

/// [`lookup_episode`] for every `(season, episode)` of show `show_id`, a
/// season at a time: its first slot alone (which fills the client's season
/// listing and episode-order caches), then the rest [`EPISODE_LOOKUPS`] at
/// a time. `None` at the first transient failure.
pub(super) async fn lookup_all(
    db: &Db,
    tmdb: &TmdbClient,
    (show_id, tmdb_id): (i64, i64),
    slots: &[(i64, i64)],
) -> Result<Option<Vec<TmdbFetch<TmdbEpisode>>>, AppError> {
    let mut out: Vec<Option<TmdbFetch<TmdbEpisode>>> = vec![None; slots.len()];
    let gate = Arc::new(tokio::sync::Semaphore::new(EPISODE_LOOKUPS));
    let mut start = 0;
    while start < slots.len() {
        let season = slots[start].0;
        let end = start + slots[start..].iter().take_while(|s| s.0 == season).count();
        let (s, e) = slots[start];
        let first = lookup_episode(db, tmdb, (show_id, tmdb_id), s, e, None).await?;
        if matches!(first, TmdbFetch::Transient) {
            return Ok(None);
        }
        out[start] = Some(first);
        // Dropping the set on an early return aborts the lookups left.
        let mut set = tokio::task::JoinSet::new();
        for (i, &(s, e)) in slots.iter().enumerate().take(end).skip(start + 1) {
            let (db, tmdb, gate) = (db.clone(), tmdb.clone(), gate.clone());
            set.spawn(async move {
                let _permit = gate.acquire_owned().await;
                (
                    i,
                    lookup_episode(&db, &tmdb, (show_id, tmdb_id), s, e, None).await,
                )
            });
        }
        while let Some(joined) = set.join_next().await {
            let (i, got) = joined.map_err(|e| AppError::Internal(e.to_string()))?;
            let got = got?;
            if matches!(got, TmdbFetch::Transient) {
                return Ok(None);
            }
            out[i] = Some(got);
        }
        start = end;
    }
    Ok(Some(
        out.into_iter()
            .map(|o| o.unwrap_or(TmdbFetch::Transient))
            .collect(),
    ))
}

async fn refresh_unmatched_show(
    db: &Db,
    tmdb: &TmdbClient,
    id: i64,
    before: ShowSnapshot,
) -> Result<Refresh, AppError> {
    let unchanged = |title: String| {
        Ok(Refresh::Done(RefreshOutcome {
            title,
            changed: false,
            episodes_updated: Some(0),
            new_poster: None,
        }))
    };
    let paths: Vec<String> = sqlx::query_scalar(
        "SELECT m.path FROM episodes e JOIN media_files m ON m.id = e.file_id \
         WHERE e.show_id = ? ORDER BY e.season = 0, e.season, e.episode",
    )
    .bind(id)
    .fetch_all(&db.pool)
    .await?;
    // The scan searches by the name the show's files parse to.
    let searched = representative_file(&paths).and_then(|p| {
        let path = Path::new(p);
        let name = path.file_name()?.to_str()?;
        match filename::classify_without_fallback(RootKind::Shows, path, name) {
            ParsedName::Episode { show, .. } => Some((show, p)),
            _ => None,
        }
    });
    let Some((title, file)) = searched else {
        return unchanged(before.0);
    };
    // Decide reachability before any write: the backfill below swallows a
    // transient failure. Its own pick then reads this client's cache.
    let siblings = new_show_siblings(db, file, None).await?;
    let ev = tmdb.evidence_for_file(Path::new(file)).await;
    let picked = match tmdb.pick_show(&title, &ev, None, &siblings).await {
        TmdbFetch::Found(m) => m,
        TmdbFetch::DefinitiveMiss => return unchanged(before.0),
        TmdbFetch::Transient => return Ok(Refresh::TmdbUnavailable),
    };
    let mut updated = 0usize;
    for path in &paths {
        let p = Path::new(path);
        let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let parsed = filed_reading(db, tmdb.second_reading(), RootKind::Shows, p, name).await?;
        if backfill_metadata(db, path, &parsed, tmdb).await? {
            updated += 1;
        }
    }
    // The row can have been folded into the one already holding the match.
    let after = show_snapshot(db, id).await?;
    let changed = after.as_ref() != Some(&before) || updated > 0;
    let new_poster = after
        .as_ref()
        .and_then(|a| a.6.clone())
        .filter(|p| before.6.as_ref() != Some(p));
    Ok(Refresh::Done(RefreshOutcome {
        title: after.map_or(picked.title, |a| a.0),
        changed,
        episodes_updated: Some(updated),
        new_poster,
    }))
}
