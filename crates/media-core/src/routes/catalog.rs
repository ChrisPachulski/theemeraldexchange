//! Catalog lookups shared by the shelves.
//!
//! Watch state, playlists, and collections all render polymorphic
//! `(media_kind, media_id)` rows, so they all need the same two things: an
//! existence check the DB cannot express as a foreign key, and a batched
//! title/poster resolve that avoids an N+1 per shelf.

use super::*;

/// Show + episode display metadata for one watched episode (Bug: Home "continue
/// watching" rows showed a bare "Episode" with no art because the client had no
/// episode→show catalog to join against).
pub(super) struct EpisodeMeta {
    pub(super) episode_title: Option<String>,
    pub(super) show_title: String,
    /// The show row and its TMDB series: two shows can share a title
    /// ("Cowboy Bebop" the anime and the live-action series).
    pub(super) show_id: i64,
    pub(super) show_tmdb_id: Option<i64>,
    pub(super) poster_path: Option<String>,
    pub(super) poster_blurhash: Option<String>,
    pub(super) season: i64,
    pub(super) episode: i64,
}

/// Bind the entire ID set once. Long histories can exceed SQLite's variable
/// limit, and a fixed statement also avoids a cache entry for every list length.
pub(super) async fn fetch_by_ids<R, T>(
    state: &AppState,
    ids: &[i64],
    sql_for: impl FnOnce(&str) -> String,
    map: impl Fn(R) -> (i64, T),
) -> AppResult<std::collections::HashMap<i64, T>>
where
    R: for<'r> sqlx::FromRow<'r, sqlx::sqlite::SqliteRow> + Send + Unpin,
{
    if ids.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    let sql = sql_for("SELECT value FROM json_each(?)");
    Ok(sqlx::query_as::<_, R>(sqlx::AssertSqlSafe(sql))
        .bind(serde_json::to_string(ids).expect("i64 array is valid JSON"))
        .fetch_all(&state.db.pool)
        .await?
        .into_iter()
        .map(map)
        .collect())
}

/// Catalog identity travels with art so remakes can be distinguished before
/// a client has loaded its entire local library.
pub(super) struct TitleMeta {
    pub title: String,
    pub poster_path: Option<String>,
    pub blurhash: Option<String>,
    pub tmdb_id: Option<i64>,
}

type TitleMetaRow = (i64, String, Option<String>, Option<String>, Option<i64>);

/// Batch-resolve `{table}.id → TitleMeta` for movies or shows, the poster's
/// blurhash joined from `images` (NULL until the backfill describes it).
pub(super) async fn fetch_title_meta(
    state: &AppState,
    table: &'static str,
    ids: &[i64],
) -> AppResult<std::collections::HashMap<i64, TitleMeta>> {
    fetch_by_ids(
        state,
        ids,
        |ph| {
            format!(
                "SELECT t.id, t.title, t.poster_path, i.blurhash, t.tmdb_id FROM {table} t \
                 LEFT JOIN images i ON i.key = 'tmdb' || t.poster_path WHERE t.id IN ({ph})"
            )
        },
        |(id, title, poster_path, blurhash, tmdb_id): TitleMetaRow| {
            (
                id,
                TitleMeta {
                    title,
                    poster_path,
                    blurhash,
                    tmdb_id,
                },
            )
        },
    )
    .await
}

/// [`fetch_title_meta`] for movies (the watch, playlist and collection shelves).
pub(super) async fn fetch_movie_meta(
    state: &AppState,
    ids: &[i64],
) -> AppResult<std::collections::HashMap<i64, TitleMeta>> {
    fetch_title_meta(state, "movies", ids).await
}

/// One `fetch_episode_meta` row: episode id and title, show title, id and
/// TMDB id, poster path and blurhash, season, episode.
type EpisodeMetaRow = (
    i64,
    Option<String>,
    String,
    i64,
    Option<i64>,
    Option<String>,
    Option<String>,
    i64,
    i64,
);

/// Batch-resolve `episodes.id → EpisodeMeta` (joined to the parent show for its
/// title + poster) for the watch shelf.
pub(super) async fn fetch_episode_meta(
    state: &AppState,
    ids: &[i64],
) -> AppResult<std::collections::HashMap<i64, EpisodeMeta>> {
    fetch_by_ids(
        state,
        ids,
        |ph| {
            format!(
                "SELECT e.id, e.title, s.title, s.id, s.tmdb_id, s.poster_path, i.blurhash, \
                 e.season, e.episode \
                 FROM episodes e JOIN shows s ON e.show_id = s.id \
                 LEFT JOIN images i ON i.key = 'tmdb' || s.poster_path WHERE e.id IN ({ph})"
            )
        },
        |(
            id,
            episode_title,
            show_title,
            show_id,
            show_tmdb_id,
            poster_path,
            poster_blurhash,
            season,
            episode,
        ): EpisodeMetaRow| {
            (
                id,
                EpisodeMeta {
                    episode_title,
                    show_title,
                    show_id,
                    show_tmdb_id,
                    poster_path,
                    poster_blurhash,
                    season,
                    episode,
                },
            )
        },
    )
    .await
}

/// True iff `(media_kind, media_id)` names a row that currently exists. Used to
/// keep watch-state from referencing titles that never existed or were deleted.
/// The relationship is polymorphic (media_kind ∈ {movie, episode}), so a SQL
/// foreign key cannot enforce it (§7-8); this is the in-handler equivalent.
/// `Ok(None)` distinguishes an unknown `media_kind` (→ 400) from a known kind
/// whose id is absent (`Ok(Some(false))` → 404).
pub(super) async fn media_exists(
    state: &AppState,
    media_kind: &str,
    media_id: i64,
) -> AppResult<Option<bool>> {
    let table = match media_kind {
        "movie" => "movies",
        "episode" => "episodes",
        "track" => "tracks",
        "audiobook" => "audiobooks",
        "video" => "youtube_videos",
        "podcast_episode" => "podcast_episodes",
        _ => return Ok(None),
    };
    // `table` is from the fixed allow-list above (never user input), so the
    // format! is injection-safe; `media_id` is still bound as a parameter.
    // sqlx 0.9 requires an explicit safety assertion for non-'static SQL.
    let sql = format!("SELECT 1 FROM {table} WHERE id = ? LIMIT 1");
    let found: Option<i64> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(media_id)
        .fetch_optional(&state.db.pool)
        .await?;
    Ok(Some(found.is_some()))
}
