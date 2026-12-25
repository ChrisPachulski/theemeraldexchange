//! Library read APIs.

use super::stream::{mint_transcoder_principal, transcoder_http};
use super::*;

/// Clients load a whole library page by page, so every paged listing here ends
/// its ORDER BY with the row id: equal titles must never swap between pages.
pub(super) async fn list_movies(
    State(state): State<AppState>,
    Query(q): Query<ListQuery>,
) -> AppResult<Json<Value>> {
    let (limit, offset) = paginate(q.limit, q.offset);

    // §7-7: case/diacritic-insensitive, index-backed search via FTS5 MATCH —
    // replaces the old leading-wildcard `LIKE '%'||?||'%'` (full table scan +
    // a second full-scan COUNT, and ASCII-case-only with no diacritic folding).
    // The FTS join also yields the count without a second scan.
    let (rows, total) = match q.q.as_deref().and_then(fts_query) {
        Some(expr) => {
            let rows = sqlx::query_as::<_, MovieRow>(
                "SELECT m.id, m.tmdb_id, m.imdb_id, m.title, m.year, m.added_at, m.file_id, \
                 m.overview, m.poster_path, i.blurhash AS poster_blurhash, m.content_rating \
                 FROM movies m JOIN movies_fts f ON f.rowid = m.id \
                 LEFT JOIN images i ON i.key = 'tmdb' || m.poster_path \
                 WHERE movies_fts MATCH ? ORDER BY m.title, m.id LIMIT ? OFFSET ?",
            )
            .bind(&expr)
            .bind(limit)
            .bind(offset)
            .fetch_all(&state.db.pool)
            .await?;
            let total: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM movies m JOIN movies_fts f ON f.rowid = m.id \
                 WHERE movies_fts MATCH ?",
            )
            .bind(&expr)
            .fetch_one(&state.db.pool)
            .await?;
            (rows, total)
        }
        _ => {
            let rows = sqlx::query_as::<_, MovieRow>(
                "SELECT id, tmdb_id, imdb_id, title, year, added_at, file_id, overview, \
                 poster_path, i.blurhash AS poster_blurhash, content_rating \
                 FROM movies LEFT JOIN images i ON i.key = 'tmdb' || poster_path \
                 ORDER BY title, id LIMIT ? OFFSET ?",
            )
            .bind(limit)
            .bind(offset)
            .fetch_all(&state.db.pool)
            .await?;
            let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM movies")
                .fetch_one(&state.db.pool)
                .await?;
            (rows, total)
        }
    };

    Ok(Json(json!({ "items": rows, "total": total })))
}

pub(super) async fn get_movie(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> AppResult<Json<Value>> {
    let row = sqlx::query_as::<_, MovieRow>(
        "SELECT id, tmdb_id, imdb_id, title, year, added_at, file_id, overview, poster_path, \
         i.blurhash AS poster_blurhash, content_rating \
         FROM movies LEFT JOIN images i ON i.key = 'tmdb' || poster_path WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(&state.db.pool)
    .await?
    .ok_or(AppError::NotFound)?;
    Ok(Json(json!(row)))
}

pub(super) async fn list_shows(
    State(state): State<AppState>,
    Query(q): Query<ListQuery>,
) -> AppResult<Json<Value>> {
    let (limit, offset) = paginate(q.limit, q.offset);

    // §7-7: FTS5 MATCH instead of leading-wildcard LIKE (see list_movies).
    let (rows, total) = match q.q.as_deref().and_then(fts_query) {
        Some(expr) => {
            let rows = sqlx::query_as::<_, ShowRow>(
                "SELECT s.id, s.tmdb_id, s.tvdb_id, s.title, s.year, s.added_at, s.imdb_id, \
                 s.overview, s.poster_path, i.blurhash AS poster_blurhash, s.content_rating \
                 FROM shows s JOIN shows_fts f ON f.rowid = s.id \
                 LEFT JOIN images i ON i.key = 'tmdb' || s.poster_path \
                 WHERE shows_fts MATCH ? ORDER BY s.title, s.id LIMIT ? OFFSET ?",
            )
            .bind(&expr)
            .bind(limit)
            .bind(offset)
            .fetch_all(&state.db.pool)
            .await?;
            let total: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM shows s JOIN shows_fts f ON f.rowid = s.id \
                 WHERE shows_fts MATCH ?",
            )
            .bind(&expr)
            .fetch_one(&state.db.pool)
            .await?;
            (rows, total)
        }
        _ => {
            let rows = sqlx::query_as::<_, ShowRow>(
                "SELECT id, tmdb_id, tvdb_id, title, year, added_at, imdb_id, overview, \
                 poster_path, i.blurhash AS poster_blurhash, content_rating \
                 FROM shows LEFT JOIN images i ON i.key = 'tmdb' || poster_path \
                 ORDER BY title, id LIMIT ? OFFSET ?",
            )
            .bind(limit)
            .bind(offset)
            .fetch_all(&state.db.pool)
            .await?;
            let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM shows")
                .fetch_one(&state.db.pool)
                .await?;
            (rows, total)
        }
    };

    Ok(Json(json!({ "items": rows, "total": total })))
}

pub(super) async fn get_show(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> AppResult<Json<Value>> {
    let row = sqlx::query_as::<_, ShowRow>(
        "SELECT id, tmdb_id, tvdb_id, title, year, added_at, imdb_id, overview, poster_path, \
         i.blurhash AS poster_blurhash, content_rating \
         FROM shows LEFT JOIN images i ON i.key = 'tmdb' || poster_path WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(&state.db.pool)
    .await?
    .ok_or(AppError::NotFound)?;
    Ok(Json(json!(row)))
}

/// Only the show detail needs per-file facts. Project them from the existing
/// scan in one join. Never expose filesystem paths, track titles or raw JSON.
#[derive(sqlx::FromRow, serde::Serialize)]
struct EpisodeDetail {
    #[sqlx(flatten)]
    #[serde(flatten)]
    episode: EpisodeRow,
    #[sqlx(flatten)]
    file_info: EpisodeFileInfo,
}

#[derive(sqlx::FromRow, serde::Serialize)]
struct EpisodeFileInfo {
    duration_secs: Option<i64>,
    video_height: Option<i64>,
    video_codec: Option<String>,
    hdr_format: Option<String>,
    #[serde(rename = "audio", serialize_with = "serialize_audio")]
    audio_tracks_json: String,
    #[serde(rename = "subtitles", serialize_with = "serialize_subtitles")]
    subtitle_tracks_json: String,
}

fn serialize_audio<S: serde::Serializer>(raw: &str, serializer: S) -> Result<S::Ok, S::Error> {
    use serde::Serialize;
    let tracks = serde_json::from_str::<Vec<crate::models::AudioTrack>>(raw).unwrap_or_default();
    tracks
        .iter()
        .map(|t| json!({"language": t.language, "codec": t.codec, "channels": t.channels}))
        .collect::<Vec<_>>()
        .serialize(serializer)
}

fn serialize_subtitles<S: serde::Serializer>(raw: &str, serializer: S) -> Result<S::Ok, S::Error> {
    use serde::Serialize;
    let tracks = serde_json::from_str::<Vec<crate::models::SubtitleTrack>>(raw).unwrap_or_default();
    tracks
        .iter()
        .map(|t| json!({"language": t.language, "codec": t.codec, "forced": t.forced}))
        .collect::<Vec<_>>()
        .serialize(serializer)
}

pub(super) async fn list_episodes(
    State(state): State<AppState>,
    claims: Option<Extension<InternalClaims>>,
    Path(show_id): Path<i64>,
) -> AppResult<Json<Value>> {
    let rows = sqlx::query_as::<_, EpisodeDetail>(
        "SELECT e.id, e.show_id, e.season, e.episode, e.title, e.air_date, e.file_id,
                m.duration_secs, m.video_height, m.video_codec, m.hdr_format,
                m.audio_tracks_json, m.subtitle_tracks_json
         FROM episodes e JOIN media_files m ON m.id = e.file_id
         WHERE e.show_id = ? ORDER BY e.season, e.episode, e.id",
    )
    .bind(show_id)
    .fetch_all(&state.db.pool)
    .await?;
    // Fire-and-forget: warm the continue episode's keyframes while the user reads
    // this detail page, so a copy-remux first play scrubs instead of showing the
    // LIVE badge — no latency on the play path. Best-effort; never blocks the list.
    tokio::spawn(prewarm_continue_episode(
        state.clone(),
        claims.map(|Extension(c)| c),
        show_id,
    ));
    Ok(Json(json!({ "items": rows })))
}

/// Prefer the viewer's latest partial rewatch over an earlier unwatched
/// episode. With no partial, prefer the first unfinished episode. A completed
/// series starts over. Specials never displace the regular series Play target.
async fn continue_file(
    state: &AppState,
    show_id: i64,
    viewer: Option<&str>,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT m.path FROM episodes e JOIN media_files m ON m.id = e.file_id
         LEFT JOIN media_watch_state w ON w.sub = ? AND w.media_kind = 'episode' AND w.media_id = e.id
         WHERE e.show_id = ? AND e.season > 0
         ORDER BY CASE WHEN w.completed = 0 AND w.position_secs > 0 THEN w.watched_at END DESC,
                  CASE WHEN w.completed = 0 AND w.position_secs > 0 THEN e.season END DESC,
                  CASE WHEN w.completed = 0 AND w.position_secs > 0 THEN e.episode END DESC,
                  CASE WHEN w.completed = 0 AND w.position_secs > 0 THEN e.id END DESC,
                  COALESCE(w.completed, 0), e.season, e.episode, e.id
         LIMIT 1"
    ).bind(viewer).bind(show_id).fetch_optional(&state.db.pool).await
}

/// Browse-time keyframe prewarm (best-effort, fire-and-forget). The client calls
/// `list_episodes` when a show's detail page opens; we use that as the signal to
/// warm the keyframe cache for the episode the user is most likely to play — the
/// newest partial, breaking ties by later episode, then first unfinished
/// regular episode, else the first regular episode on a rewatch. This
/// mirrors the client's hero "continue episode". The ~17s probe runs while the
/// user reads the page, so by the time Play is pressed the copy-remux manifest is
/// a finite VOD (real scrubber) instead of AVPlayer's LIVE chrome — with NO added
/// latency on the play path. Any failure (no transcoder, no downloaded file,
/// DB/network error) is swallowed: this only ever makes the next play nicer. See
/// `POST /api/transcode/warm`.
pub(super) async fn prewarm_continue_episode(
    state: AppState,
    claims: Option<InternalClaims>,
    show_id: i64,
) {
    let viewer = claims.as_ref().map(|c| c.sub.as_str());
    if let Ok(Some(path)) = continue_file(&state, show_id, viewer).await {
        warm_path(&state, &claims, &path).await;
    }
}

/// On an episode play grant, warm the NEXT downloaded episode's keyframes so
/// autoplay-next also scrubs from its first play (same copy-remux EVENT-vs-VOD
/// reason as the browse prewarm). Best-effort, fire-and-forget; a no-op for the
/// last episode (or a movie, whose grant never calls this).
pub(super) async fn prewarm_next_episode(
    state: AppState,
    claims: Option<InternalClaims>,
    episode_id: i64,
) {
    let Ok(Some((show_id, season, episode))) = sqlx::query_as::<_, (i64, i64, i64)>(
        "SELECT show_id, season, episode FROM episodes WHERE id = ?",
    )
    .bind(episode_id)
    .fetch_optional(&state.db.pool)
    .await
    else {
        return;
    };
    // First downloaded episode strictly after this one in play order.
    let next = sqlx::query_as::<_, (String,)>(
        "SELECT m.path FROM episodes e JOIN media_files m ON m.id = e.file_id \
         WHERE e.show_id = ? AND e.file_id IS NOT NULL \
         AND (e.season > ? OR (e.season = ? AND e.episode > ?)) \
         ORDER BY e.season, e.episode LIMIT 1",
    )
    .bind(show_id)
    .bind(season)
    .bind(season)
    .bind(episode)
    .fetch_optional(&state.db.pool)
    .await
    .ok()
    .flatten();
    if let Some((path,)) = next {
        warm_path(&state, &claims, &path).await;
    }
}

/// Fire `POST /api/transcode/warm` for one file (best-effort). Shared by the
/// browse prewarm and the autoplay-next grant warm. Swallows every failure — a
/// warm only ever makes the next play nicer, it never blocks one.
pub(super) async fn warm_path(state: &AppState, claims: &Option<InternalClaims>, path: &str) {
    let Some(transcoder_url) = state.config.transcoder_url.as_deref() else {
        return;
    };
    let url = format!(
        "{}/api/transcode/warm",
        transcoder_url.trim_end_matches('/')
    );
    let mut request = transcoder_http(transcoder_url)
        .post(&url)
        .json(&json!({ "path": path }));
    if let Some(bearer) = mint_transcoder_principal(state, claims) {
        request = request.bearer_auth(bearer);
    }
    if let Err(e) = request.send().await {
        tracing::debug!(error = %e, "keyframe warm request failed (best-effort)");
    }
}

/// Flat, paginated episodes feed (mirrors `list_movies`): returns
/// `{items, total}` with optional `?q=` title filter and `?limit`/`?offset`.
/// Fixes the empty-body `GET /api/media/episodes` (no collection route).
pub(super) async fn list_episodes_all(
    State(state): State<AppState>,
    Query(q): Query<ListQuery>,
) -> AppResult<Json<Value>> {
    let (limit, offset) = paginate(q.limit, q.offset);

    // §7-7: FTS5 MATCH instead of leading-wildcard LIKE (see list_movies). The
    // episodes_fts index is on title+overview; ordering stays show/season/episode.
    let (rows, total) = match q.q.as_deref().and_then(fts_query) {
        Some(expr) => {
            let rows = sqlx::query_as::<_, EpisodeRow>(
                "SELECT e.id, e.show_id, e.season, e.episode, e.title, e.air_date, e.file_id \
                 FROM episodes e JOIN episodes_fts f ON f.rowid = e.id \
                 WHERE episodes_fts MATCH ? ORDER BY e.show_id, e.season, e.episode, e.id \
                 LIMIT ? OFFSET ?",
            )
            .bind(&expr)
            .bind(limit)
            .bind(offset)
            .fetch_all(&state.db.pool)
            .await?;
            let total: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM episodes e JOIN episodes_fts f ON f.rowid = e.id \
                 WHERE episodes_fts MATCH ?",
            )
            .bind(&expr)
            .fetch_one(&state.db.pool)
            .await?;
            (rows, total)
        }
        _ => {
            let rows = sqlx::query_as::<_, EpisodeRow>(
                "SELECT id, show_id, season, episode, title, air_date, file_id \
                 FROM episodes ORDER BY show_id, season, episode, id LIMIT ? OFFSET ?",
            )
            .bind(limit)
            .bind(offset)
            .fetch_all(&state.db.pool)
            .await?;
            let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM episodes")
                .fetch_one(&state.db.pool)
                .await?;
            (rows, total)
        }
    };

    Ok(Json(json!({ "items": rows, "total": total })))
}

pub(super) async fn get_episode(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> AppResult<Json<Value>> {
    let row = sqlx::query_as::<_, EpisodeRow>(
        "SELECT id, show_id, season, episode, title, air_date, file_id \
         FROM episodes WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(&state.db.pool)
    .await?
    .ok_or(AppError::NotFound)?;
    Ok(Json(json!(row)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::testsupport::*;

    use tower::ServiceExt;

    #[tokio::test]
    async fn continue_file_tracks_viewer_rewatch_and_ignores_specials() {
        let state = test_state().await;
        seed_show_with_episodes(&state, 4).await;
        let pool = &state.db.pool;
        let show: i64 = sqlx::query_scalar("SELECT id FROM shows WHERE title='Bar'")
            .fetch_one(pool)
            .await
            .unwrap();
        sqlx::query("UPDATE episodes SET season=0 WHERE show_id=? AND episode=4")
            .bind(show)
            .execute(pool)
            .await
            .unwrap();
        let target = |episode| Some(format!("/lib/bar_s1e{episode}.mp4"));
        assert_eq!(continue_file(&state, show, None).await.unwrap(), target(1));
        let viewer = Some("fixture");
        for (episode, done, at, expected) in [
            (1, 1, 1, 2),
            (2, 1, 2, 3),
            (3, 1, 3, 1),
            (3, 0, 4, 3),
            (2, 0, 5, 2),
            (4, 0, 6, 2),
            (3, 0, 5, 3), // same timestamp as E2, keep the later episode
        ] {
            sqlx::query("INSERT OR REPLACE INTO media_watch_state
                (sub, media_kind, media_id, position_secs, duration_secs, watched_at, completed)
                SELECT 'fixture','episode', id, 75, 3600, ?, ? FROM episodes WHERE show_id=? AND episode=?")
                .bind(format!("2026-01-0{at}")).bind(done).bind(show).bind(episode).execute(pool).await.unwrap();
            assert_eq!(
                continue_file(&state, show, viewer).await.unwrap(),
                target(expected)
            );
        }
        assert_eq!(
            continue_file(&state, show, Some("another")).await.unwrap(),
            target(1)
        );
    }

    #[tokio::test]
    async fn list_movies_returns_seeded_movie() {
        let state = test_state().await;
        let file_id = seed_media_file(&state, "/lib/a.mp4").await;
        sqlx::query("INSERT INTO movies (title, year, added_at, file_id) VALUES (?, ?, ?, ?)")
            .bind("The Matrix")
            .bind(1999_i64)
            .bind("2026-01-01T00:00:00Z")
            .bind(file_id)
            .execute(&state.db.pool)
            .await
            .unwrap();

        let app = crate::build_router(state);
        let resp = app.oneshot(req("GET", "/api/media/movies")).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let v = body_json(resp).await;
        assert_eq!(v["total"], 1);
        assert_eq!(v["items"].as_array().unwrap().len(), 1);
        assert_eq!(v["items"][0]["title"], "The Matrix");
    }

    #[tokio::test]
    async fn list_and_get_movie_expose_content_rating() {
        // S2 item S3: the /api/media movie payloads must carry the US
        // certification the Apple parental gate filters on. Red on origin/main
        // (no content_rating column, so the seed INSERT fails and the field is
        // absent from the response); green once migration 0010 + the SELECT
        // projection land.
        let state = test_state().await;
        let rated = seed_media_file(&state, "/lib/rated.mp4").await;
        let unrated = seed_media_file(&state, "/lib/unrated.mp4").await;
        sqlx::query(
            "INSERT INTO movies (title, year, added_at, file_id, content_rating) \
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind("Restricted Film")
        .bind(1999_i64)
        .bind("2026-01-01T00:00:00Z")
        .bind(rated)
        .bind("R")
        .execute(&state.db.pool)
        .await
        .unwrap();
        // A row with no rating must serialize the field as JSON null (unknown),
        // not omit it — the client decodes `content_rating: String?`.
        let unrated_id: i64 =
            sqlx::query("INSERT INTO movies (title, added_at, file_id) VALUES (?, ?, ?)")
                .bind("Unknown Rating")
                .bind("2026-01-01T00:00:00Z")
                .bind(unrated)
                .execute(&state.db.pool)
                .await
                .unwrap()
                .last_insert_rowid();

        let app = crate::build_router(state);

        let list = body_json(
            app.clone()
                .oneshot(req("GET", "/api/media/movies"))
                .await
                .unwrap(),
        )
        .await;
        let items = list["items"].as_array().unwrap();
        let rated_item = items
            .iter()
            .find(|i| i["title"] == "Restricted Film")
            .expect("rated movie present");
        assert_eq!(rated_item["content_rating"], "R");
        let unrated_item = items
            .iter()
            .find(|i| i["title"] == "Unknown Rating")
            .expect("unrated movie present");
        assert!(
            unrated_item["content_rating"].is_null(),
            "an un-enriched movie must expose content_rating: null, got {:?}",
            unrated_item["content_rating"]
        );

        // The single-item detail route projects it too.
        let detail = body_json(
            app.oneshot(req("GET", format!("/api/media/movies/{unrated_id}")))
                .await
                .unwrap(),
        )
        .await;
        assert!(detail["content_rating"].is_null());
    }

    #[tokio::test]
    async fn list_shows_exposes_content_rating() {
        // Show half of the S3 gate: the parental gate must see a show's rating
        // too. Red on origin/main (no column / no projection).
        let state = test_state().await;
        sqlx::query("INSERT INTO shows (title, added_at, content_rating) VALUES (?, ?, ?)")
            .bind("Mature Series")
            .bind("2026-01-01T00:00:00Z")
            .bind("TV-MA")
            .execute(&state.db.pool)
            .await
            .unwrap();

        let app = crate::build_router(state);
        let list = body_json(app.oneshot(req("GET", "/api/media/shows")).await.unwrap()).await;
        let item = list["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["title"] == "Mature Series")
            .expect("show present");
        assert_eq!(item["content_rating"], "TV-MA");
    }

    #[tokio::test]
    async fn get_movie_missing_is_404() {
        let state = test_state().await;
        let app = crate::build_router(state);
        let resp = app
            .oneshot(req("GET", "/api/media/movies/9999"))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn list_episodes_is_ordered() {
        let state = test_state().await;
        let show_id: i64 = sqlx::query("INSERT INTO shows (title, added_at) VALUES (?, ?)")
            .bind("Foo")
            .bind("2026-01-01T00:00:00Z")
            .execute(&state.db.pool)
            .await
            .unwrap()
            .last_insert_rowid();
        let f1 = seed_media_file(&state, "/lib/s1e2.mp4").await;
        let f2 = seed_media_file(&state, "/lib/s1e1.mp4").await;
        sqlx::query("UPDATE media_files SET duration_secs=2491,video_height=1080,video_codec='h264',audio_tracks_json=?,subtitle_tracks_json=? WHERE id=?")
            .bind(r#"[{"index":3,"codec":"aac","channels":2,"language":"eng","title":"private track description"}]"#)
            .bind(r#"[{"index":4,"language":"spa","codec":"srt","forced":true}]"#)
            .bind(f2).execute(&state.db.pool).await.unwrap();
        sqlx::query("UPDATE media_files SET audio_tracks_json='invalid' WHERE id=?")
            .bind(f1)
            .execute(&state.db.pool)
            .await
            .unwrap();
        // Insert out of order; query must return season,episode order.
        sqlx::query(
            "INSERT INTO episodes (show_id, season, episode, title, file_id) VALUES (?, ?, ?, ?, ?)",
        )
        .bind(show_id)
        .bind(1_i64)
        .bind(2_i64)
        .bind("Ep2")
        .bind(f1)
        .execute(&state.db.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO episodes (show_id, season, episode, title, file_id) VALUES (?, ?, ?, ?, ?)",
        )
        .bind(show_id)
        .bind(1_i64)
        .bind(1_i64)
        .bind("Ep1")
        .bind(f2)
        .execute(&state.db.pool)
        .await
        .unwrap();

        let app = crate::build_router(state);
        let resp = app
            .oneshot(req("GET", format!("/api/media/shows/{show_id}/episodes")))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let v = body_json(resp).await;
        let items = v["items"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["episode"], 1);
        assert_eq!(items[1]["episode"], 2);
        let info = &items[0]["file_info"];
        assert_eq!(info["duration_secs"], 2491);
        assert_eq!(info["video_height"], 1080);
        assert_eq!(info["audio"][0]["language"], "eng");
        assert_eq!(info["subtitles"][0]["forced"], true);
        assert_eq!(items[1]["file_info"]["audio"], json!([]));
        assert!(!v.to_string().contains("/lib/"));
        assert!(!v.to_string().contains("private track description"));
    }

    #[tokio::test]
    async fn movie_search_is_case_and_diacritic_insensitive() {
        // §7-7: FTS5 unicode61 + remove_diacritics=2 folds case and diacritics,
        // which the old ASCII-only leading-wildcard LIKE could not do.
        let state = test_state().await;
        let file_id = seed_media_file(&state, "/lib/amelie.mkv").await;
        sqlx::query("INSERT INTO movies (title, year, added_at, file_id) VALUES (?, ?, ?, ?)")
            .bind("Amélie")
            .bind(2001_i64)
            .bind("2026-01-01T00:00:00Z")
            .bind(file_id)
            .execute(&state.db.pool)
            .await
            .unwrap();

        async fn search(state: &AppState, term: &str) -> i64 {
            let v = list_movies(
                State(state.clone()),
                Query(ListQuery {
                    q: Some(term.to_string()),
                    limit: None,
                    offset: None,
                }),
            )
            .await
            .unwrap();
            v.0["total"].as_i64().unwrap()
        }

        assert_eq!(search(&state, "amelie").await, 1, "diacritic-folded match");
        assert_eq!(search(&state, "AMÉLIE").await, 1, "case-folded match");
        assert_eq!(search(&state, "ame").await, 1, "prefix match");
        assert_eq!(search(&state, "zzz").await, 0, "non-match returns nothing");
    }

    /// Every id a listing returns, fetched `limit` rows at a time.
    async fn walk_pages(app: &axum::Router, path: &str, limit: usize) -> Vec<i64> {
        let mut ids = Vec::new();
        loop {
            let sep = if path.contains('?') { '&' } else { '?' };
            let uri = format!("{path}{sep}limit={limit}&offset={}", ids.len());
            let page = body_json(app.clone().oneshot(req("GET", uri)).await.unwrap()).await;
            let items = page["items"].as_array().unwrap();
            ids.extend(items.iter().map(|i| i["id"].as_i64().unwrap()));
            assert!(ids.len() <= 20, "{path} never ran out of rows");
            if items.len() < limit {
                assert_eq!(page["total"], ids.len() as i64, "{path}");
                return ids;
            }
        }
    }

    #[tokio::test]
    async fn listings_page_through_equal_titles_once_each() {
        let state = test_state().await;
        let pool = &state.db.pool;
        let show: i64 = sqlx::query("INSERT INTO shows (title, added_at) VALUES ('Other', '')")
            .execute(pool)
            .await
            .unwrap()
            .last_insert_rowid();
        let (mut movies, mut shows, mut episodes) = (vec![], vec![], vec![]);
        for i in 0..5_i64 {
            let file = seed_media_file(&state, &format!("/lib/same{i}.mp4")).await;
            for (ids, sql) in [
                (
                    &mut movies,
                    "INSERT INTO movies (title, added_at, file_id) VALUES ('Same', '', ?1)",
                ),
                (
                    &mut shows,
                    "INSERT INTO shows (title, added_at) VALUES ('Same', '')",
                ),
                (
                    &mut episodes,
                    "INSERT INTO episodes (show_id, season, episode, title, file_id) \
                     VALUES (?2, 1, ?3, 'Same', ?1)",
                ),
            ] {
                let mut insert = sqlx::query(sql);
                if sql.contains("?1") {
                    insert = insert.bind(file);
                }
                if sql.contains("?2") {
                    insert = insert.bind(show).bind(i);
                }
                ids.push(insert.execute(pool).await.unwrap().last_insert_rowid());
            }
        }
        // Today's title index happens to hand equal titles back in id order.
        // These hand them back in reverse, so only the ORDER BY can fix the order.
        for sql in [
            "DROP INDEX idx_movies_title",
            "CREATE INDEX movies_reversed ON movies(title, id DESC)",
            "CREATE INDEX shows_reversed ON shows(title, id DESC)",
        ] {
            sqlx::query(sql).execute(pool).await.unwrap();
        }
        let all_shows: Vec<i64> = std::iter::once(show).chain(shows.clone()).collect();

        let app = crate::build_router(state.clone());
        let mut wrong = Vec::new();
        for (path, want) in [
            ("/api/media/movies", &movies),
            ("/api/media/movies?q=same", &movies),
            ("/api/media/shows", &all_shows),
            ("/api/media/shows?q=same", &shows),
            ("/api/media/episodes", &episodes),
            ("/api/media/episodes?q=same", &episodes),
        ] {
            for limit in [1, 2, 200, 200] {
                let got = walk_pages(&app, path, limit).await;
                if got != *want {
                    wrong.push(format!("{path} by {limit}: {got:?}, want {want:?}"));
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    async fn seed_show_with_episodes(state: &AppState, n: i64) {
        let show_id: i64 =
            sqlx::query("INSERT INTO shows (title, norm_title, added_at) VALUES (?, ?, ?)")
                .bind("Bar")
                .bind("bar")
                .bind("2026-01-01T00:00:00Z")
                .execute(&state.db.pool)
                .await
                .unwrap()
                .last_insert_rowid();
        for i in 1..=n {
            let f = seed_media_file(state, &format!("/lib/bar_s1e{i}.mp4")).await;
            sqlx::query(
                "INSERT INTO episodes (show_id, season, episode, title, file_id) \
                 VALUES (?, ?, ?, ?, ?)",
            )
            .bind(show_id)
            .bind(1_i64)
            .bind(i)
            .bind(format!("Ep{i}"))
            .bind(f)
            .execute(&state.db.pool)
            .await
            .unwrap();
        }
    }

    #[tokio::test]
    async fn list_episodes_all_returns_items_and_total() {
        let state = test_state().await;
        seed_show_with_episodes(&state, 3).await;
        let app = crate::build_router(state);
        let resp = app
            .oneshot(req("GET", "/api/media/episodes"))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let v = body_json(resp).await;
        assert_eq!(v["total"], 3);
        assert_eq!(v["items"].as_array().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn list_episodes_all_honors_limit() {
        let state = test_state().await;
        seed_show_with_episodes(&state, 3).await;
        let app = crate::build_router(state);
        let resp = app
            .oneshot(req("GET", "/api/media/episodes?limit=1"))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let v = body_json(resp).await;
        assert_eq!(v["total"], 3);
        assert_eq!(v["items"].as_array().unwrap().len(), 1);
    }
}
