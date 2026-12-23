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
//! The same list holds what the files' length would change for a title
//! that already has a match: a same-name film picked by the file's runtime
//! ([`TmdbClient::pick_film`]), a same-name series picked by the folder's
//! median episode runtime (the last step of [`crate::show_match::rank`]).
//! A title with no match yet is matched with that evidence in every mode.
//! One that has a match (and is not bound) keeps it under `off` and
//! `dry-run`, where the runtime is left out of the pick that is stored;
//! `dry-run` also makes the pick with it and lists the two when they
//! differ (`standing_tmdb_id` is set on such a row), from the documents
//! the stored pick already fetched or `on` would have. `on` applies it.
//!
//! The only cost of a dry run is that one more search for an unmatched film
//! (under the film's match negative cache, like the first) or show (once
//! per show folder per scan, like the first), spent so the list can say
//! what would be matched. Episode proposals are local.

use std::path::Path;

use super::{
    fix_match, now_rfc3339, rebind_show, replaced_movie, replaces_vanished_file,
    second_reading_for, upsert_movie,
};
use crate::config::SecondReading;
use crate::db::Db;
use crate::error::AppError;
use crate::filename::{ParsedName, RootKind};
use crate::tmdb::{FilmSearch, TmdbClient, TmdbFetch, TmdbMatch};

/// A title, year, season and episode: one side of a proposal.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Reading {
    pub title: Option<String>,
    pub year: Option<i64>,
    pub season: Option<i64>,
    pub episode: Option<i64>,
    /// The TMDB id a standing title holds (`standing_tmdb_id`).
    pub tmdb_id: Option<i64>,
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
                tmdb_id: None,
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

    /// A title that holds TMDB match `tmdb_id`.
    fn matched(title: &str, year: Option<i64>, tmdb_id: i64) -> Self {
        Reading {
            tmdb_id: Some(tmdb_id),
            ..Reading::titled(title, year)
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
         proposed_episode, proposed_tmdb_id, proposed_tmdb_title, standing_tmdb_id, \
         first_seen, last_seen) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
         ON CONFLICT(path) DO UPDATE SET kind = excluded.kind, \
         standing_tmdb_id = excluded.standing_tmdb_id, \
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
    .bind(standing.tmdb_id)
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
/// it under `tmdb`'s second reading.
///
/// A film with no match yet ([`standing_film`] is `None`) is searched with
/// its length in every mode, except that a matched film moved to another
/// folder ([`moved_film`]) keeps its match unless the mode is `On`. `On`: the second search's match when one ran.
/// `DryRun`: the first search's outcome, and a second search that found a
/// film is listed (one that found nothing drops the listing).
///
/// A film that holds a match keeps it unless the mode is `On`. `Off`: the
/// search without the file's length, as before runtimes were read.
/// `DryRun`: the same pick is returned, and the one its length (or, when
/// the search finds nothing, the path parser's title) gives instead is
/// listed against the match that stands. `On`: as for a new film.
///
/// The callers are past the checks for a bound film; a path with an
/// override or a locked row is not listed even so.
pub(super) async fn match_film(
    db: &Db,
    tmdb: &TmdbClient,
    path: &str,
    (title, year): (&str, Option<i64>),
    duration_secs: Option<i64>,
) -> Result<TmdbFetch<TmdbMatch>, AppError> {
    let mode = tmdb.second_reading();
    let standing = standing_film(db, path, (title, year)).await?;
    let Some(standing) = standing.filter(|_| mode != SecondReading::On) else {
        let search = if mode == SecondReading::On {
            tmdb.search_movie_at(path, title, year, duration_secs).await
        } else {
            let pick = tmdb.match_movie_both(title, year, duration_secs).await;
            let first = match (pick.plain, pick.by_runtime) {
                (TmdbFetch::Found(plain), Some(by_length)) => {
                    if let Some(standing) = moved_film(db, path, plain.tmdb_id).await? {
                        if mode == SecondReading::DryRun && !film_bound(db, path).await? {
                            let proposed = Reading::titled(&by_length.title, by_length.year);
                            record(db, path, "film", &standing, &proposed, Some(&by_length))
                                .await?;
                        }
                        return Ok(TmdbFetch::Found(plain));
                    }
                    TmdbFetch::Found(tmdb.enrich("movie", by_length).await)
                }
                (plain, _) => plain,
            };
            let second = match first {
                TmdbFetch::DefinitiveMiss => {
                    tmdb.search_movie_second(path, title, duration_secs).await
                }
                _ => None,
            };
            FilmSearch { first, second }
        };
        let Some((other, other_year, second)) = search.second else {
            return Ok(search.first);
        };
        if mode == SecondReading::On {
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
        return Ok(search.first);
    };
    if mode == SecondReading::Off {
        return Ok(tmdb.match_movie_outcome(title, year, None).await);
    }
    // Dry run, for a film that holds a match.
    let pick = tmdb.match_movie_both(title, year, duration_secs).await;
    let other = match (&pick.plain, pick.by_runtime) {
        (TmdbFetch::Found(_), by_runtime) => {
            by_runtime.map(|m| (Reading::titled(&m.title, m.year), m))
        }
        (TmdbFetch::DefinitiveMiss, _) => {
            match tmdb.search_movie_second(path, title, duration_secs).await {
                Some((other, other_year, TmdbFetch::Found(m))) => {
                    Some((Reading::titled(&other, other_year), m))
                }
                _ => None,
            }
        }
        (TmdbFetch::Transient, _) => return Ok(pick.plain),
    };
    match other {
        Some((proposed, m)) if m.tmdb_id != standing.tmdb_id.unwrap_or(0) => {
            if film_bound(db, path).await? {
                forget(db, path).await?;
            } else {
                record(db, path, "film", &standing, &proposed, Some(&m)).await?;
            }
        }
        _ => forget(db, path).await?,
    }
    Ok(pick.plain)
}

/// The match the film file at `path` already holds, with its title: the
/// row holding the file, or the row of the file it replaces on disk
/// ([`replaced_movie`]: an upgrade is indexed as a new file and takes the
/// old file's row). `None` for a film with no match yet. `title` and `year`
/// are the file name's.
async fn standing_film(
    db: &Db,
    path: &str,
    (title, year): (&str, Option<i64>),
) -> Result<Option<Reading>, AppError> {
    let file_id: Option<i64> = sqlx::query_scalar("SELECT id FROM media_files WHERE path = ?")
        .bind(path)
        .fetch_optional(&db.pool)
        .await?;
    let Some(file_id) = file_id else {
        return Ok(None);
    };
    let held: Option<i64> = sqlx::query_scalar("SELECT id FROM movies WHERE file_id = ?")
        .bind(file_id)
        .fetch_optional(&db.pool)
        .await?;
    let movie = match held {
        Some(id) => Some(id),
        None => replaced_movie(db, title, year, file_id).await?,
    };
    let Some(movie) = movie else {
        return Ok(None);
    };
    let row: Option<(String, Option<i64>, Option<i64>)> =
        sqlx::query_as("SELECT title, year, tmdb_id FROM movies WHERE id = ?")
            .bind(movie)
            .fetch_optional(&db.pool)
            .await?;
    Ok(row.and_then(|(title, year, tmdb_id)| Some(Reading::matched(&title, year, tmdb_id?))))
}

/// The match of the film row holding `tmdb_id` when its file is gone from disk
/// and the one at `path` is there: the film was moved to another folder.
/// Another pick for the new path would leave that row to the prune of the old
/// one, and its watch state with it.
async fn moved_film(db: &Db, path: &str, tmdb_id: i64) -> Result<Option<Reading>, AppError> {
    let row: Option<(String, Option<i64>, i64, i64)> = sqlx::query_as(
        "SELECT v.title, v.year, v.file_id, n.id FROM movies v JOIN media_files n ON n.path = ? \
         WHERE v.tmdb_id = ? AND v.file_id != n.id",
    )
    .bind(path)
    .bind(tmdb_id)
    .fetch_optional(&db.pool)
    .await?;
    let Some((title, year, old, new)) = row else {
        return Ok(None);
    };
    Ok(replaces_vanished_file(db, old, new)
        .await?
        .then(|| Reading::matched(&title, year, tmdb_id)))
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
///
/// `median_runtime_secs` (the folder's) is weighed straight away for a
/// show with no match, and for one this scan first matched
/// ([`TmdbClient::is_new_show`]). A show that held `stored` before the
/// scan keeps the pick made without it unless the mode is `On`; a dry run
/// lists the pick made with it when that is another series
/// ([`list_show_runtime`]).
pub(super) async fn match_show(
    db: &Db,
    tmdb: &TmdbClient,
    (show, file): (&str, &Path),
    stored: Option<i64>,
    siblings: &[i64],
    median_runtime_secs: Option<i64>,
) -> Result<Option<TmdbMatch>, AppError> {
    let mode = tmdb.second_reading();
    if let Some(held) = stored.filter(|s| mode != SecondReading::On && !tmdb.is_new_show(*s)) {
        let picked = tmdb
            .search_show_with(show, file, stored, siblings, None)
            .await
            .picked;
        if let (SecondReading::DryRun, Some(secs), Some(plain)) =
            (mode, median_runtime_secs, &picked)
        {
            let weighed = tmdb
                .pick_show_by_runtime(show, file, stored, siblings, secs)
                .await;
            if let Some(weighed) = weighed {
                list_show_runtime(db, file, held, plain.tmdb_id, &weighed).await?;
            }
        }
        return Ok(picked);
    }
    let search = tmdb
        .search_show_with(show, file, stored, siblings, median_runtime_secs)
        .await;
    if let (None, Some(m)) = (stored, &search.picked) {
        tmdb.note_new_show(m.tmdb_id);
    }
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

/// A dry run's runtime proposal for the show holding series `held`, whose
/// file `file` is: `weighed` is the pick with the folder's median runtime,
/// `plain` the series picked without it (the one that stands after this
/// pick). Listed under the show's folder when they differ, against the row
/// that holds `held`; dropped when they agree.
pub(super) async fn list_show_runtime(
    db: &Db,
    file: &Path,
    held: i64,
    plain: i64,
    weighed: &TmdbMatch,
) -> Result<(), AppError> {
    let folder = crate::show_match::show_folder(file);
    let Some(folder) = folder.as_deref().and_then(Path::to_str) else {
        return Ok(());
    };
    let row: Option<(String, Option<i64>, bool)> =
        sqlx::query_as("SELECT title, year, match_locked = 1 FROM shows WHERE tmdb_id = ?")
            .bind(held)
            .fetch_optional(&db.pool)
            .await?;
    match row {
        Some((title, year, false)) if weighed.tmdb_id != plain && weighed.tmdb_id != held => {
            let standing = Reading::matched(&title, year, held);
            let proposed = Reading::titled(&weighed.title, weighed.year);
            record(db, folder, "show", &standing, &proposed, Some(weighed)).await
        }
        _ => {
            sqlx::query(
                "DELETE FROM second_reading_proposals WHERE path = ? AND kind = 'show' \
                 AND standing_tmdb_id = ?",
            )
            .bind(folder)
            .bind(held)
            .execute(&db.pool)
            .await?;
            Ok(())
        }
    }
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

/// End of a scan: drop every proposal that no by_length applies, and under
/// `on` apply the films a dry run listed. Returns what is left.
///
/// No by_length applies: the file (or, for a show, every file under the
/// folder) is gone; an episode file the second reading no by_length numbers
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
    let rows: Vec<(String, String, Option<i64>, Option<i64>)> = sqlx::query_as(
        "SELECT path, kind, proposed_tmdb_id, standing_tmdb_id FROM second_reading_proposals",
    )
    .fetch_all(&db.pool)
    .await?;
    for (path, kind, proposed_id, standing_id) in rows {
        let open = match (kind.as_str(), standing_id) {
            ("episode", _) => episode_open(db, &path).await?,
            ("film", _) => film_open(db, tmdb, &path, proposed_id, standing_id).await?,
            (_, None) => show_open(db, &path).await?,
            (_, Some(held)) => matched_show_open(db, tmdb, &path, proposed_id, held).await?,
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

/// `(file, title, year, added_at, tmdb id)` of an unbound film row.
type UnboundFilm = (i64, String, Option<i64>, String, Option<i64>);

/// Whether the film proposal for `path` still applies; under `on` it is
/// applied here. A film with no match (`standing_id` is `None`) while its
/// row is unmatched; a film that held `standing_id` while its row still
/// does. Never a bound one.
async fn film_open(
    db: &Db,
    tmdb: &TmdbClient,
    path: &str,
    proposed_id: Option<i64>,
    standing_id: Option<i64>,
) -> Result<bool, AppError> {
    let row: Option<UnboundFilm> = sqlx::query_as(
        "SELECT v.file_id, v.title, v.year, v.added_at, v.tmdb_id FROM movies v \
         JOIN media_files f ON f.id = v.file_id WHERE f.path = ? AND v.match_locked = 0",
    )
    .bind(path)
    .fetch_optional(&db.pool)
    .await?;
    let Some((file_id, title, year, added_at, held)) = row else {
        return Ok(false);
    };
    if held != standing_id || held == proposed_id {
        return Ok(false);
    }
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
                from = ?held,
                tmdb_id = m.tmdb_id,
                "listed film match applied"
            );
            false
        }
        TmdbFetch::DefinitiveMiss => false,
        TmdbFetch::Transient => true,
    })
}

/// Whether the runtime proposal for the show in `folder` that held series
/// `held` still applies: an unbound row with files there still holds it.
/// Under `on` it is applied here, by the listed id ([`rebind_show`], as the
/// post-scan re-match moves a show): the dry run already stamped the show
/// as checked, so no pass would pick it again.
async fn matched_show_open(
    db: &Db,
    tmdb: &TmdbClient,
    folder: &str,
    proposed_id: Option<i64>,
    held: i64,
) -> Result<bool, AppError> {
    let show: Option<i64> = sqlx::query_scalar(
        "SELECT s.id FROM shows s JOIN episodes e ON e.show_id = s.id \
         JOIN media_files m ON m.id = e.file_id \
         WHERE s.tmdb_id = ? AND s.match_locked = 0 AND m.path >= ? AND m.path < ? LIMIT 1",
    )
    .bind(held)
    .bind(format!("{folder}/"))
    .bind(format!("{folder}0"))
    .fetch_optional(&db.pool)
    .await?;
    let (Some(show), Some(id)) = (show, proposed_id.filter(|id| *id != held)) else {
        return Ok(false);
    };
    if tmdb.second_reading() != SecondReading::On {
        return Ok(true);
    }
    Ok(match tmdb.title_by_id("tv", id).await {
        TmdbFetch::Found(m) => {
            rebind_show(db, tmdb, show, held, &m).await?;
            tracing::info!(
                target: "media_core::scanner",
                folder,
                from = held,
                tmdb_id = m.tmdb_id,
                "listed show match applied"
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
