//! The second reading's dry run (`MEDIA_SECOND_READING`,
//! [`SecondReading`]): the list of what it would change.
//!
//! The second reading is the path parser's
//! ([`crate::release_name::parse_path`]) answer where the scanner's own
//! gives up: an episode number for a name filed at episode 0
//! ([`super::filed_reading`]), and one more TMDB search under its title for
//! a film or show the first search does not find
//! ([`TmdbClient::search_movie_at`], [`TmdbClient::search_show_with`]).
//! Under `dry-run` none of it is applied; each proposal is a row of
//! `second_reading_proposals` (migration 0030), read at
//! `GET /api/media/second-reading`. Under `on` the proposals are applied
//! and their rows go; under `off` nothing is read twice or proposed.
//!
//! The only cost of a dry run is that one more search for an unmatched film
//! (under the film's match negative cache, like the first) or show (once
//! per show folder per scan, like the first), spent so the list can say
//! what would be matched. Episode proposals are local.

use std::path::Path;

use super::{fix_match, now_rfc3339, second_reading_for, upsert_movie};
use crate::config::SecondReading;
use crate::db::Db;
use crate::error::AppError;
use crate::filename::{ParsedName, RootKind};
use crate::tmdb::{TmdbClient, TmdbFetch, TmdbMatch};

/// A title, year, season and episode: one side of a proposal.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Reading {
    pub title: Option<String>,
    pub year: Option<i64>,
    pub season: Option<i64>,
    pub episode: Option<i64>,
}

impl Reading {
    fn of(parsed: &ParsedName) -> Self {
        match parsed {
            ParsedName::Episode {
                show,
                season,
                episode,
            } => Reading {
                title: Some(show.clone()),
                year: None,
                season: Some(*season),
                episode: Some(*episode),
            },
            ParsedName::Movie { title, year } => Reading {
                title: Some(title.clone()),
                year: *year,
                ..Reading::default()
            },
            ParsedName::Unknown => Reading::default(),
        }
    }

    fn titled(title: &str, year: Option<i64>) -> Self {
        Reading {
            title: Some(title.to_string()),
            year,
            ..Reading::default()
        }
    }
}

/// List (or refresh) the proposal for `path`: `first_seen` is kept, the
/// rest is as of now.
async fn record(
    db: &Db,
    path: &str,
    kind: &str,
    standing: &Reading,
    proposed: &Reading,
    matched: Option<&TmdbMatch>,
) -> Result<(), AppError> {
    let now = now_rfc3339();
    sqlx::query(
        "INSERT INTO second_reading_proposals (path, kind, standing_title, standing_year, \
         standing_season, standing_episode, proposed_title, proposed_year, proposed_season, \
         proposed_episode, proposed_tmdb_id, proposed_tmdb_title, first_seen, last_seen) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
         ON CONFLICT(path) DO UPDATE SET kind = excluded.kind, \
         standing_title = excluded.standing_title, standing_year = excluded.standing_year, \
         standing_season = excluded.standing_season, standing_episode = excluded.standing_episode, \
         proposed_title = excluded.proposed_title, proposed_year = excluded.proposed_year, \
         proposed_season = excluded.proposed_season, proposed_episode = excluded.proposed_episode, \
         proposed_tmdb_id = excluded.proposed_tmdb_id, \
         proposed_tmdb_title = excluded.proposed_tmdb_title, last_seen = excluded.last_seen",
    )
    .bind(path)
    .bind(kind)
    .bind(&standing.title)
    .bind(standing.year)
    .bind(standing.season)
    .bind(standing.episode)
    .bind(&proposed.title)
    .bind(proposed.year)
    .bind(proposed.season)
    .bind(proposed.episode)
    .bind(matched.map(|m| m.tmdb_id))
    .bind(matched.map(|m| m.title.as_str()))
    .bind(&now)
    .bind(&now)
    .execute(&db.pool)
    .await?;
    Ok(())
}

/// Drop the proposal for `path`, if there is one.
pub(super) async fn forget(db: &Db, path: &str) -> Result<(), AppError> {
    sqlx::query("DELETE FROM second_reading_proposals WHERE path = ?")
        .bind(path)
        .execute(&db.pool)
        .await?;
    Ok(())
}

/// List the episode slot the second reading gives the file at `path`,
/// which stands at `standing`.
pub(super) async fn record_episode(
    db: &Db,
    path: &str,
    standing: &ParsedName,
    proposed: &ParsedName,
) -> Result<(), AppError> {
    let (standing, proposed) = (Reading::of(standing), Reading::of(proposed));
    record(db, path, "episode", &standing, &proposed, None).await
}

/// The film at `path`, searched as `title` and `year`, as the scan matches
/// it under `tmdb`'s second reading. `On`: the second search's match when
/// one ran. `DryRun`: the first search's outcome, and a second search that
/// found a film is listed (one that found nothing drops the listing). The
/// callers are past the checks for a bound film; a path with an override
/// or a locked row is not listed even so.
pub(super) async fn match_film(
    db: &Db,
    tmdb: &TmdbClient,
    path: &str,
    (title, year): (&str, Option<i64>),
    duration_secs: Option<i64>,
) -> Result<TmdbFetch<TmdbMatch>, AppError> {
    let search = tmdb.search_movie_at(path, title, year, duration_secs).await;
    let Some((other, other_year, second)) = search.second else {
        return Ok(search.first);
    };
    if tmdb.second_reading() == SecondReading::On {
        return Ok(second);
    }
    match &second {
        TmdbFetch::Found(m) if !film_bound(db, path).await? => {
            let standing = Reading::titled(title, year);
            let proposed = Reading::titled(&other, other_year);
            record(db, path, "film", &standing, &proposed, Some(m)).await?;
        }
        TmdbFetch::Found(_) | TmdbFetch::DefinitiveMiss => forget(db, path).await?,
        TmdbFetch::Transient => {}
    }
    Ok(search.first)
}

/// `true` when an admin bound the film file at `path`: by its path, or the
/// row holding it.
async fn film_bound(db: &Db, path: &str) -> Result<bool, AppError> {
    if fix_match::override_for(db, "movie", path).await?.is_some() {
        return Ok(true);
    }
    let locked: Option<i64> = sqlx::query_scalar(
        "SELECT v.id FROM movies v JOIN media_files f ON f.id = v.file_id \
         WHERE f.path = ? AND v.match_locked = 1 LIMIT 1",
    )
    .bind(path)
    .fetch_optional(&db.pool)
    .await?;
    Ok(locked.is_some())
}

/// The show of the episode file at `file`, named `show`, as the scan
/// matches it ([`TmdbClient::search_show_with`]); a dry run's second pick
/// is listed under the show's folder. The callers are past the checks for
/// a bound show.
pub(super) async fn match_show(
    db: &Db,
    tmdb: &TmdbClient,
    (show, file): (&str, &Path),
    stored: Option<i64>,
    siblings: &[i64],
    median_runtime_secs: Option<i64>,
) -> Result<Option<TmdbMatch>, AppError> {
    let search = tmdb
        .search_show_with(show, file, stored, siblings, median_runtime_secs)
        .await;
    if let Some((name, m)) = &search.proposed {
        let folder = crate::show_match::show_folder(file);
        if let Some(folder) = folder.as_deref().and_then(Path::to_str) {
            let standing = Reading::titled(show, None);
            let proposed = Reading::titled(name, m.year);
            record(db, folder, "show", &standing, &proposed, Some(m)).await?;
        }
    }
    Ok(search.picked)
}

/// Open proposals by kind after [`settle`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Counts {
    pub episode: i64,
    pub film: i64,
    pub show: i64,
}

/// `(episode, film, show)` proposals listed now.
pub(crate) async fn counts(db: &Db) -> Result<Counts, AppError> {
    let rows: Vec<(String, i64)> =
        sqlx::query_as("SELECT kind, COUNT(*) FROM second_reading_proposals GROUP BY kind")
            .fetch_all(&db.pool)
            .await?;
    let mut counts = Counts::default();
    for (kind, n) in rows {
        match kind.as_str() {
            "episode" => counts.episode = n,
            "film" => counts.film = n,
            _ => counts.show = n,
        }
    }
    Ok(counts)
}

/// End of a scan: drop every proposal that no longer applies, and under
/// `on` apply the films a dry run listed. Returns what is left.
///
/// No longer applies: the file (or, for a show, every file under the
/// folder) is gone; an episode file the second reading no longer numbers
/// ([`second_reading_for`]: it holds a numbered slot, its show or path was
/// bound, the name parses now); a film that is matched or bound; a show
/// folder with no unmatched, unbound show left in it.
///
/// A listed film is the one proposal `on` cannot reach by itself in time:
/// the dry run's miss stamped the film's match negative cache, so its next
/// search is up to 30 days off. It is applied here from the list instead,
/// by the TMDB id that was listed (one details request, no search); a film
/// TMDB cannot name now stays listed for the next scan. Episodes and shows
/// are applied by the scan's own passes.
pub(super) async fn settle(db: &Db, tmdb: &TmdbClient) -> Result<Counts, AppError> {
    let rows: Vec<(String, String, Option<i64>)> =
        sqlx::query_as("SELECT path, kind, proposed_tmdb_id FROM second_reading_proposals")
            .fetch_all(&db.pool)
            .await?;
    for (path, kind, proposed_id) in rows {
        let open = match kind.as_str() {
            "episode" => episode_open(db, &path).await?,
            "film" => film_open(db, tmdb, &path, proposed_id).await?,
            _ => show_open(db, &path).await?,
        };
        if !open {
            forget(db, &path).await?;
        }
    }
    let left = counts(db).await?;
    tracing::info!(
        target: "media_core::scanner",
        mode = tmdb.second_reading().as_str(),
        episode = left.episode,
        film = left.film,
        show = left.show,
        "second reading: open proposals"
    );
    Ok(left)
}

async fn episode_open(db: &Db, path: &str) -> Result<bool, AppError> {
    let indexed: Option<i64> = sqlx::query_scalar("SELECT id FROM media_files WHERE path = ?")
        .bind(path)
        .fetch_optional(&db.pool)
        .await?;
    let file = Path::new(path);
    let Some(name) = file.file_name().and_then(|n| n.to_str()) else {
        return Ok(false);
    };
    Ok(indexed.is_some()
        && second_reading_for(db, RootKind::Shows, file, name)
            .await?
            .is_ok())
}

async fn film_open(
    db: &Db,
    tmdb: &TmdbClient,
    path: &str,
    proposed_id: Option<i64>,
) -> Result<bool, AppError> {
    // (file, title, year, added_at) of the unmatched, unbound row.
    let row: Option<(i64, String, Option<i64>, String)> = sqlx::query_as(
        "SELECT v.file_id, v.title, v.year, v.added_at FROM movies v \
         JOIN media_files f ON f.id = v.file_id \
         WHERE f.path = ? AND v.tmdb_id IS NULL AND v.match_locked = 0",
    )
    .bind(path)
    .fetch_optional(&db.pool)
    .await?;
    let Some((file_id, title, year, added_at)) = row else {
        return Ok(false);
    };
    if fix_match::override_for(db, "movie", path).await?.is_some() {
        return Ok(false);
    }
    let (SecondReading::On, Some(id)) = (tmdb.second_reading(), proposed_id) else {
        return Ok(true);
    };
    Ok(match tmdb.title_by_id("movie", id).await {
        TmdbFetch::Found(m) => {
            upsert_movie(db, &title, year, file_id, &added_at, Some(&m)).await?;
            tracing::info!(
                target: "media_core::scanner",
                path,
                tmdb_id = m.tmdb_id,
                "listed film match applied"
            );
            false
        }
        TmdbFetch::DefinitiveMiss => false,
        TmdbFetch::Transient => true,
    })
}

async fn show_open(db: &Db, folder: &str) -> Result<bool, AppError> {
    // Every path under `folder/` sorts in `[folder/, folder0)`.
    let unmatched: Option<i64> = sqlx::query_scalar(
        "SELECT s.id FROM shows s JOIN episodes e ON e.show_id = s.id \
         JOIN media_files m ON m.id = e.file_id \
         WHERE s.tmdb_id IS NULL AND s.match_locked = 0 AND m.path >= ? AND m.path < ? LIMIT 1",
    )
    .bind(format!("{folder}/"))
    .bind(format!("{folder}0"))
    .fetch_optional(&db.pool)
    .await?;
    Ok(unmatched.is_some())
}
