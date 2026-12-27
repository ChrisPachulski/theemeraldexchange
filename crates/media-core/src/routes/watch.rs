//! Watch state.

use super::catalog::{fetch_episode_meta, fetch_movie_meta, media_exists};
use super::*;

#[derive(Debug, Deserialize)]
pub struct WatchQuery {
    pub sub: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct WatchUpsert {
    pub media_kind: String,
    pub media_id: i64,
    pub position_secs: i64,
    #[serde(default)]
    pub duration_secs: Option<i64>,
    #[serde(default)]
    pub completed: bool,
    pub watch_epoch: Option<i64>,
    pub watch_sequence: Option<i64>,
}

/// An abandoned grant must not suspend reports from the active player. Keep
/// that player's cursor until the newest grant sends its first sample.
pub(super) async fn reserve_epoch(
    state: &AppState,
    sub: &str,
    kind: &str,
    id: i64,
) -> AppResult<i64> {
    let epoch = sqlx::query_scalar(
        "INSERT INTO watch_order (sub, media_kind, media_id) VALUES (?, ?, ?) \
         ON CONFLICT(sub, media_kind, media_id) DO UPDATE SET epoch = excluded.epoch \
         RETURNING epoch",
    )
    .bind(sub)
    .bind(kind)
    .bind(id)
    .fetch_one(&state.db.pool)
    .await?;
    Ok(epoch)
}

/// Sequence and progress commit together. A later rewind is valid even when
/// its position is smaller. Legacy clients retain their original wire format.
async fn accept_sample(
    db: &mut sqlx::SqliteConnection,
    sub: &str,
    body: &WatchUpsert,
) -> AppResult<bool> {
    let (epoch, sequence) = match (body.watch_epoch, body.watch_sequence) {
        (None, None) => return Ok(true),
        (Some(epoch), Some(sequence)) if epoch > 0 && sequence > 0 => (epoch, sequence),
        _ => {
            return Err(AppError::BadRequest(
                "watch_epoch and watch_sequence must both be positive".into(),
            ));
        }
    };
    let accepted = sqlx::query(
        "UPDATE watch_order SET active_epoch = ?1, last_sequence = ?2 \
         WHERE sub = ?3 AND media_kind = ?4 AND media_id = ?5 \
           AND ((active_epoch = ?1 AND last_sequence < ?2) \
             OR (epoch = ?1 AND active_epoch < ?1))",
    )
    .bind(epoch)
    .bind(sequence)
    .bind(sub)
    .bind(&body.media_kind)
    .bind(body.media_id)
    .execute(db)
    .await?;
    Ok(accepted.rows_affected() == 1)
}

pub(super) async fn get_watch(
    State(state): State<AppState>,
    claims: Option<Extension<InternalClaims>>,
    Query(q): Query<WatchQuery>,
) -> AppResult<Json<Value>> {
    let claims = claims.map(|Extension(c)| c);
    let sub = acting_sub(&claims, q.sub, &state.config.principal_mode)?;
    let rows = sqlx::query_as::<_, WatchStateRow>(
        "SELECT sub, media_kind, media_id, position_secs, duration_secs, watched_at, completed \
         FROM media_watch_state WHERE sub = ? ORDER BY watched_at DESC",
    )
    .bind(&sub)
    .fetch_all(&state.db.pool)
    .await?;

    // Enrich each row with display metadata (title / poster / season / episode)
    // so the client's "continue watching" shelf renders a real title and poster
    // without a second round-trip or a local library join — the Home tab has
    // neither the show nor episode catalogs loaded, so an un-enriched episode row
    // could only show a generic "Episode" with no art. Extra fields are additive;
    // existing consumers ignore them.
    let movie_ids: Vec<i64> = rows
        .iter()
        .filter(|r| r.media_kind == "movie")
        .map(|r| r.media_id)
        .collect();
    let episode_ids: Vec<i64> = rows
        .iter()
        .filter(|r| r.media_kind == "episode")
        .map(|r| r.media_id)
        .collect();
    let movie_meta = fetch_movie_meta(&state, &movie_ids).await?;
    let episode_meta = fetch_episode_meta(&state, &episode_ids).await?;

    let items: Vec<Value> = rows
        .iter()
        .map(|r| {
            let mut v = json!({
                "sub": r.sub,
                "media_kind": r.media_kind,
                "media_id": r.media_id,
                "position_secs": r.position_secs,
                "duration_secs": r.duration_secs,
                "watched_at": r.watched_at,
                "completed": r.completed,
            });
            let obj = v.as_object_mut().expect("json object");
            match r.media_kind.as_str() {
                "movie" => {
                    if let Some(title_meta) = movie_meta.get(&r.media_id) {
                        obj.insert("movie_tmdb_id".into(), json!(title_meta.tmdb_id));
                        obj.insert("title".into(), json!(title_meta.title));
                        obj.insert("poster_path".into(), json!(title_meta.poster_path));
                        obj.insert("poster_blurhash".into(), json!(title_meta.blurhash));
                    }
                }
                "episode" => {
                    if let Some(e) = episode_meta.get(&r.media_id) {
                        obj.insert("title".into(), json!(e.episode_title));
                        obj.insert("show_title".into(), json!(e.show_title));
                        obj.insert("show_id".into(), json!(e.show_id));
                        obj.insert("show_tmdb_id".into(), json!(e.show_tmdb_id));
                        obj.insert("poster_path".into(), json!(e.poster_path));
                        obj.insert("poster_blurhash".into(), json!(e.poster_blurhash));
                        obj.insert("season".into(), json!(e.season));
                        obj.insert("episode".into(), json!(e.episode));
                    }
                }
                _ => {}
            }
            v
        })
        .collect();

    Ok(Json(json!({ "items": items })))
}

pub(super) async fn post_watch(
    State(state): State<AppState>,
    claims: Option<Extension<InternalClaims>>,
    Query(q): Query<WatchQuery>,
    Json(body): Json<WatchUpsert>,
) -> AppResult<(StatusCode, Json<Value>)> {
    let claims = claims.map(|Extension(c)| c);
    let sub = acting_sub(&claims, q.sub, &state.config.principal_mode)?;

    // §7-8: validate (media_kind, media_id) against a real title before writing.
    // Without this an arbitrary/stale id silently creates an orphan or forgeable
    // watch row (no SQL FK can guard a polymorphic id). Unknown kind → 400;
    // known kind but absent id → 404. (The schema CHECK already constrains the
    // stored kind, but rejecting early gives the client a clear, non-500 error.)
    match media_exists(&state, &body.media_kind, body.media_id).await? {
        Some(true) => {}
        Some(false) => return Err(AppError::NotFound),
        None => {
            return Err(AppError::BadRequest(
                "media_kind must be one of movie, episode, track, audiobook, podcast_episode, video"
                    .into(),
            ));
        }
    }

    let mut tx = state.db.pool.begin().await?;
    if !accept_sample(&mut tx, &sub, &body).await? {
        tx.rollback().await?;
        // Distinct success status so the gateway does not emit a watched signal.
        return Ok((
            StatusCode::ACCEPTED,
            Json(json!({"ok": true, "ignored": true})),
        ));
    }
    let watched_at = chrono::Utc::now().to_rfc3339();
    let completed = i64::from(body.completed);

    sqlx::query(
        "INSERT INTO media_watch_state \
         (sub, media_kind, media_id, position_secs, duration_secs, watched_at, completed) \
         VALUES (?, ?, ?, ?, ?, ?, ?) \
         ON CONFLICT(sub, media_kind, media_id) DO UPDATE SET \
         position_secs = excluded.position_secs, \
         duration_secs = excluded.duration_secs, \
         watched_at = excluded.watched_at, \
         completed = excluded.completed",
    )
    .bind(&sub)
    .bind(&body.media_kind)
    .bind(body.media_id)
    .bind(body.position_secs)
    .bind(body.duration_secs)
    .bind(&watched_at)
    .bind(completed)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok((
        StatusCode::OK,
        Json(json!({ "ok": true, "watched_at": watched_at })),
    ))
}

/// Drop every watch row (and content report) for the acting user. Backs the exchange server's
/// self-service account deletion; idempotent, and the acting sub is resolved
/// exactly like the reads, so a member can only ever erase their own rows.
pub(super) async fn delete_watch(
    State(state): State<AppState>,
    claims: Option<Extension<InternalClaims>>,
    Query(q): Query<WatchQuery>,
) -> AppResult<Json<Value>> {
    let claims = claims.map(|Extension(c)| c);
    let sub = acting_sub(&claims, q.sub, &state.config.principal_mode)?;
    let mut tx = state.db.pool.begin().await?;
    sqlx::query("DELETE FROM watch_order WHERE sub = ?")
        .bind(&sub)
        .execute(&mut *tx)
        .await?;
    let result = sqlx::query("DELETE FROM media_watch_state WHERE sub = ?")
        .bind(&sub)
        .execute(&mut *tx)
        .await?;
    // The member's family-filter reports are theirs too; `deleted` stays the
    // watch-row count its callers read.
    sqlx::query("DELETE FROM content_reports WHERE sub = ?")
        .bind(&sub)
        .execute(&mut *tx)
        .await?;
    // What a Plex import noted about this member is history too.
    sqlx::query("DELETE FROM plex_import_seen WHERE scope = 'watch:' || ?")
        .bind(&sub)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Json(
        json!({ "ok": true, "deleted": result.rows_affected() }),
    ))
}

/// How far back `GET /watch/next-up` looks: a show last played longer ago
/// than this has been left, not paused. 16 weeks is Plex's default window.
const NEXT_UP_DAYS: i64 = 112;
/// Most rows `GET /watch/next-up` returns.
const NEXT_UP_LIMIT: i64 = 40;

/// One query for every show's next episode. `latest` is each show's most
/// recently watched episode row for the member (ties, as a bulk mark leaves
/// them, go to the furthest episode). A show qualifies when that row is
/// completed, it was played inside the window, and no episode of the show is
/// part-way through (those already sit in Continue Watching). Its next episode
/// is the first in (season, episode) order after the latest one, the order
/// `list_episodes` plays, that the member has not completed and that is not
/// the file just watched (a two-part file holds two slots). Specials (season
/// 0) are skipped unless the latest episode was one. Every episode row has a
/// file (`episodes.file_id` is NOT NULL), so a slot with no file on disk has
/// no row and is passed over; a finished show yields no next episode and no
/// row.
const NEXT_UP_SQL: &str = "\
    WITH mine AS ( \
      SELECT w.media_id, w.watched_at, w.completed, w.position_secs, \
             e.show_id, e.season, e.episode, e.file_id \
      FROM media_watch_state w JOIN episodes e ON e.id = w.media_id \
      WHERE w.sub = ?1 AND w.media_kind = 'episode' \
    ), latest AS ( \
      SELECT show_id, watched_at, completed, season, episode, file_id, \
             ROW_NUMBER() OVER ( \
               PARTITION BY show_id ORDER BY watched_at DESC, season DESC, episode DESC \
             ) AS rn \
      FROM mine \
    ), shows_up AS ( \
      SELECT l.show_id, l.watched_at, \
        (SELECT e.id FROM episodes e JOIN media_files f ON f.id = e.file_id \
         WHERE e.show_id = l.show_id \
           AND (e.season > l.season OR (e.season = l.season AND e.episode > l.episode)) \
           AND (e.season <> 0 OR l.season = 0) \
           AND e.file_id <> l.file_id \
           AND NOT EXISTS (SELECT 1 FROM mine d WHERE d.media_id = e.id AND d.completed = 1) \
         ORDER BY e.season, e.episode LIMIT 1) AS next_id \
      FROM latest l \
      WHERE l.rn = 1 AND l.completed = 1 AND l.watched_at >= ?2 \
        AND NOT EXISTS (SELECT 1 FROM mine p \
                        WHERE p.show_id = l.show_id AND p.completed = 0 AND p.position_secs > 0) \
    ) \
    SELECT u.next_id, u.watched_at, f.duration_secs \
    FROM shows_up u JOIN episodes e ON e.id = u.next_id JOIN media_files f ON f.id = e.file_id \
    ORDER BY u.watched_at DESC LIMIT ?3";

/// The next unwatched episode of every show the member is between episodes
/// of, newest show first. Rows have the `GET /watch` episode shape with no
/// progress (`position_secs` 0, `completed` 0) and the show's latest
/// `watched_at`; nothing is written.
pub(super) async fn get_next_up(
    State(state): State<AppState>,
    claims: Option<Extension<InternalClaims>>,
    Query(q): Query<WatchQuery>,
) -> AppResult<Json<Value>> {
    let claims = claims.map(|Extension(c)| c);
    let sub = acting_sub(&claims, q.sub, &state.config.principal_mode)?;
    let since = (chrono::Utc::now() - chrono::Duration::days(NEXT_UP_DAYS)).to_rfc3339();
    let rows: Vec<(i64, String, Option<i64>)> = sqlx::query_as(NEXT_UP_SQL)
        .bind(&sub)
        .bind(&since)
        .bind(NEXT_UP_LIMIT)
        .fetch_all(&state.db.pool)
        .await?;
    let ids: Vec<i64> = rows.iter().map(|r| r.0).collect();
    let meta = fetch_episode_meta(&state, &ids).await?;
    let items: Vec<Value> = rows
        .iter()
        .map(|(media_id, watched_at, duration_secs)| {
            let mut v = json!({
                "sub": sub,
                "media_kind": "episode",
                "media_id": media_id,
                "position_secs": 0,
                "duration_secs": duration_secs,
                "watched_at": watched_at,
                "completed": 0,
            });
            if let Some(e) = meta.get(media_id) {
                let obj = v.as_object_mut().expect("json object");
                obj.insert("title".into(), json!(e.episode_title));
                obj.insert("show_title".into(), json!(e.show_title));
                obj.insert("show_id".into(), json!(e.show_id));
                obj.insert("show_tmdb_id".into(), json!(e.show_tmdb_id));
                obj.insert("poster_path".into(), json!(e.poster_path));
                obj.insert("poster_blurhash".into(), json!(e.poster_blurhash));
                obj.insert("season".into(), json!(e.season));
                obj.insert("episode".into(), json!(e.episode));
            }
            v
        })
        .collect();
    Ok(Json(json!({ "items": items })))
}

#[derive(Debug, Deserialize)]
pub struct WatchBulk {
    pub show_id: i64,
    #[serde(default)]
    pub season: Option<i64>,
    pub completed: bool,
}

/// The episodes `POST /watch/bulk` covers: one season of show ?2 when ?3 is
/// set, else every season but the specials.
const BULK_EPISODES: &str = "e.show_id = ?2 \
    AND (CASE WHEN ?3 IS NULL THEN e.season <> 0 ELSE e.season = ?3 END)";

/// Mark a whole show (specials aside) or one season of it watched or
/// unwatched for the acting member, in one transaction. Watched upserts each
/// episode completed at position 0; an episode already completed keeps its
/// row and its `watched_at`. Unwatched deletes the rows, so the episodes read
/// unwatched and leave Continue Watching. `updated` counts the rows changed.
/// The gateway's recommender "watched" signal fires on `POST /watch` only,
/// so a whole show marked here is not taken for a run of plays.
pub(super) async fn post_watch_bulk(
    State(state): State<AppState>,
    claims: Option<Extension<InternalClaims>>,
    Query(q): Query<WatchQuery>,
    Json(body): Json<WatchBulk>,
) -> AppResult<Json<Value>> {
    let claims = claims.map(|Extension(c)| c);
    let sub = acting_sub(&claims, q.sub, &state.config.principal_mode)?;
    let mut tx = state.db.pool.begin().await?;
    let show: Option<i64> = sqlx::query_scalar("SELECT id FROM shows WHERE id = ?")
        .bind(body.show_id)
        .fetch_optional(&mut *tx)
        .await?;
    if show.is_none() {
        return Err(AppError::NotFound);
    }
    let invalidate = format!(
        "DELETE FROM watch_order WHERE sub = ?1 AND media_kind = 'episode' \
         AND media_id IN (SELECT e.id FROM episodes e WHERE {BULK_EPISODES})"
    );
    sqlx::query(sqlx::AssertSqlSafe(invalidate))
        .bind(&sub)
        .bind(body.show_id)
        .bind(body.season)
        .execute(&mut *tx)
        .await?;
    let result = if body.completed {
        let sql = format!(
            "INSERT INTO media_watch_state \
             (sub, media_kind, media_id, position_secs, duration_secs, watched_at, completed) \
             SELECT ?1, 'episode', e.id, 0, f.duration_secs, ?4, 1 \
             FROM episodes e JOIN media_files f ON f.id = e.file_id \
             WHERE {BULK_EPISODES} \
             ON CONFLICT(sub, media_kind, media_id) DO UPDATE SET \
             position_secs = 0, \
             duration_secs = COALESCE(media_watch_state.duration_secs, excluded.duration_secs), \
             watched_at = excluded.watched_at, \
             completed = 1 \
             WHERE media_watch_state.completed = 0"
        );
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(&sub)
            .bind(body.show_id)
            .bind(body.season)
            .bind(chrono::Utc::now().to_rfc3339())
            .execute(&mut *tx)
            .await?
    } else {
        let sql = format!(
            "DELETE FROM media_watch_state \
             WHERE sub = ?1 AND media_kind = 'episode' \
             AND media_id IN (SELECT e.id FROM episodes e WHERE {BULK_EPISODES})"
        );
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(&sub)
            .bind(body.show_id)
            .bind(body.season)
            .execute(&mut *tx)
            .await?
    };
    tx.commit().await?;
    Ok(Json(
        json!({ "ok": true, "updated": result.rows_affected() }),
    ))
}

/// Forget ONE title's progress for the acting member: it reads unwatched and
/// leaves Continue Watching. Idempotent (a missing row is fine); an unknown
/// kind is 400. Other titles and other members are untouched; erasing a
/// member's whole history is `DELETE /watch`.
pub(super) async fn delete_watch_one(
    State(state): State<AppState>,
    claims: Option<Extension<InternalClaims>>,
    Path((kind, id)): Path<(String, i64)>,
    Query(q): Query<WatchQuery>,
) -> AppResult<Json<Value>> {
    let claims = claims.map(|Extension(c)| c);
    let sub = acting_sub(&claims, q.sub, &state.config.principal_mode)?;
    if media_exists(&state, &kind, id).await?.is_none() {
        return Err(AppError::BadRequest(
            "media_kind must be one of movie, episode, track, audiobook, podcast_episode, video"
                .into(),
        ));
    }
    let mut tx = state.db.pool.begin().await?;
    for sql in [
        "DELETE FROM watch_order WHERE sub = ? AND media_kind = ? AND media_id = ?",
        "DELETE FROM media_watch_state WHERE sub = ? AND media_kind = ? AND media_id = ?",
    ] {
        sqlx::query(sql)
            .bind(&sub)
            .bind(&kind)
            .bind(id)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(Json(json!({ "ok": true })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::testsupport::*;

    use tower::ServiceExt;

    #[tokio::test]
    async fn long_history_resolves_metadata_beyond_the_sqlite_bind_limit() {
        let state = test_state().await;
        let file = seed_media_file(&state, "/lib/last.mp4").await;
        let movie = seed_movie_for_file(&state, file).await;
        let mut ids: Vec<i64> = (1..=40_000).map(|id| -id).collect();
        ids.push(movie);
        let found = fetch_movie_meta(&state, &ids).await.unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[&movie].title, "Sample");
    }

    #[tokio::test]
    async fn ordered_watch_keeps_completion_and_allows_rewinds_and_new_players() {
        let state = test_state().await;
        let file = seed_media_file(&state, "/lib/ordered.mp4").await;
        let id = seed_movie_for_file(&state, file).await;
        let app = crate::build_router(state.clone());
        let grant = async |sub: &str| {
            let response = app
                .clone()
                .oneshot(json_req(
                    "POST",
                    format!("/api/media/play/movie/{id}/grant?sub={sub}"),
                    json!({"ordered_progress": true}).to_string(),
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            body_json(response).await["watchEpoch"]
                .as_i64()
                .expect("an epoch")
        };
        let save = async |epoch: i64, seq: i64, pos: i64| {
            let response = app
                .clone()
                .oneshot(json_req(
                    "POST",
                    "/api/media/watch?sub=plex:1",
                    json!({"media_kind":"movie","media_id":id,"position_secs":pos,
                       "duration_secs":40,"completed":pos==40,
                       "watch_epoch":epoch,"watch_sequence":seq})
                    .to_string(),
                ))
                .await
                .unwrap();
            response.status()
        };
        let stored = async || {
            sqlx::query_as::<_, (i64, i64)>(
                "SELECT position_secs,completed FROM media_watch_state WHERE sub='plex:1'",
            )
            .fetch_optional(&state.db.pool)
            .await
            .unwrap()
        };
        let first = grant("plex:1").await;
        assert_eq!(stored().await, None, "a grant alone creates no history");
        assert_eq!(save(first, 2, 40).await, StatusCode::OK);
        assert_eq!(save(first, 1, 25).await, StatusCode::ACCEPTED);
        assert_eq!(save(first, 2, 20).await, StatusCode::ACCEPTED);
        assert_eq!(stored().await, Some((40, 1)));
        let second = grant("plex:1").await;
        // A failed load or abandoned grant cannot silence the current player.
        assert_eq!(save(first, 3, 4).await, StatusCode::OK);
        assert_eq!(stored().await, Some((4, 0)));
        assert_eq!(save(second, 1, 6).await, StatusCode::OK);
        assert_eq!(save(first, 4, 40).await, StatusCode::ACCEPTED);
        assert_eq!(
            save(grant("plex:2").await, 9, 40).await,
            StatusCode::ACCEPTED
        );
        assert_eq!(save(second, 0, 25).await, StatusCode::BAD_REQUEST);
        assert_eq!(stored().await, Some((6, 0)));

        for url in [
            format!("/api/media/watch/movie/{id}?sub=plex:1"),
            "/api/media/watch?sub=plex:1".to_owned(),
        ] {
            let active = grant("plex:1").await;
            assert_eq!(save(active, 1, 10).await, StatusCode::OK);
            assert_eq!(
                app.clone()
                    .oneshot(req("DELETE", url))
                    .await
                    .unwrap()
                    .status(),
                StatusCode::OK
            );
            let next = grant("plex:1").await;
            assert!(next > active);
            assert_eq!(save(active, 2, 40).await, StatusCode::ACCEPTED);
            assert_eq!(stored().await, None);
        }
    }

    #[tokio::test]
    async fn watch_state_round_trips() {
        let state = test_state().await;
        // §7-8: watch-state now requires the title to exist, so seed a movie.
        let file_id = seed_media_file(&state, "/lib/watch.mp4").await;
        let movie_id = seed_movie_for_file(&state, file_id).await;
        sqlx::query("UPDATE movies SET tmdb_id = 411 WHERE id = ?")
            .bind(movie_id)
            .execute(&state.db.pool)
            .await
            .unwrap();
        let app = crate::build_router(state);

        let post = app
            .clone()
            .oneshot(json_req(
                "POST",
                "/api/media/watch?sub=plex:1",
                json!({
                    "media_kind": "movie",
                    "media_id": movie_id,
                    "position_secs": 120,
                    "duration_secs": 3600,
                    "completed": false
                })
                .to_string(),
            ))
            .await
            .unwrap();
        assert_eq!(post.status(), StatusCode::OK);

        let get = app
            .oneshot(req("GET", "/api/media/watch?sub=plex:1"))
            .await
            .unwrap();
        assert_eq!(get.status(), StatusCode::OK);
        let v = body_json(get).await;
        let items = v["items"].as_array().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["sub"], "plex:1");
        assert_eq!(items[0]["media_id"], movie_id);
        assert_eq!(items[0]["movie_tmdb_id"], 411);
        assert_eq!(items[0]["position_secs"], 120);
    }

    // Two shows can share a title; the row names which one it is.
    #[tokio::test]
    async fn episode_watch_rows_carry_the_show_id_and_tmdb_id() {
        let state = test_state().await;
        let mut episodes = Vec::new();
        for (i, tmdb) in [Some(30991_i64), None].into_iter().enumerate() {
            let file_id = seed_media_file(&state, &format!("/lib/bebop{i}.mkv")).await;
            let show: i64 = sqlx::query(
                "INSERT INTO shows (title, added_at, tmdb_id) VALUES ('Cowboy Bebop', 't', ?)",
            )
            .bind(tmdb)
            .execute(&state.db.pool)
            .await
            .unwrap()
            .last_insert_rowid();
            let episode: i64 = sqlx::query(
                "INSERT INTO episodes (show_id, season, episode, title, file_id) \
                 VALUES (?, 1, 1, 'Asteroid Blues', ?)",
            )
            .bind(show)
            .bind(file_id)
            .execute(&state.db.pool)
            .await
            .unwrap()
            .last_insert_rowid();
            episodes.push((episode, show, tmdb));
        }
        let app = crate::build_router(state);
        for (episode, _, _) in &episodes {
            let post = app
                .clone()
                .oneshot(json_req(
                    "POST",
                    "/api/media/watch?sub=plex:1",
                    json!({"media_kind": "episode", "media_id": episode, "position_secs": 60})
                        .to_string(),
                ))
                .await
                .unwrap();
            assert_eq!(post.status(), StatusCode::OK);
        }

        let get = app
            .oneshot(req("GET", "/api/media/watch?sub=plex:1"))
            .await
            .unwrap();
        let v = body_json(get).await;
        let items = v["items"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        for (episode, show, tmdb) in episodes {
            let row = items.iter().find(|r| r["media_id"] == episode).unwrap();
            assert_eq!(row["show_title"], "Cowboy Bebop");
            assert_eq!(row["show_id"], show);
            assert_eq!(row["show_tmdb_id"], json!(tmdb));
        }
    }

    #[tokio::test]
    async fn delete_watch_erases_only_the_acting_user() {
        let state = test_state().await;
        let file_id = seed_media_file(&state, "/lib/erase.mp4").await;
        let movie_id = seed_movie_for_file(&state, file_id).await;
        let app = crate::build_router(state.clone());

        for sub in ["plex:1", "plex:2"] {
            let post = app
                .clone()
                .oneshot(json_req(
                    "POST",
                    format!("/api/media/watch?sub={sub}"),
                    json!({ "media_kind": "movie", "media_id": movie_id, "position_secs": 10 })
                        .to_string(),
                ))
                .await
                .unwrap();
            assert_eq!(post.status(), StatusCode::OK);
        }

        sqlx::query(
            "INSERT INTO plex_import_seen VALUES \
             ('watch:plex:1', 'movie', 1, 9), ('watch:plex:2', 'movie', 1, 9)",
        )
        .execute(&state.db.pool)
        .await
        .unwrap();

        let del = app
            .clone()
            .oneshot(req("DELETE", "/api/media/watch?sub=plex:1"))
            .await
            .unwrap();
        assert_eq!(del.status(), StatusCode::OK);
        assert_eq!(body_json(del).await["deleted"], 1);

        // Idempotent replay reports nothing left to delete.
        let again = app
            .clone()
            .oneshot(req("DELETE", "/api/media/watch?sub=plex:1"))
            .await
            .unwrap();
        assert_eq!(body_json(again).await["deleted"], 0);

        let remaining: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM media_watch_state")
            .fetch_one(&state.db.pool)
            .await
            .unwrap();
        assert_eq!(remaining, 1, "the other member's row must survive");
        let noted: Vec<String> = sqlx::query_scalar("SELECT scope FROM plex_import_seen")
            .fetch_all(&state.db.pool)
            .await
            .unwrap();
        assert_eq!(noted, ["watch:plex:2"], "their Plex import notes go too");
    }

    #[tokio::test]
    async fn watch_state_accepts_track_kind() {
        // Migration 0007 widened the kind CHECK; per-track resume must round-trip.
        let state = test_state().await;
        let (_, _, track_id) =
            seed_track(&state, "Artist", "Album", "Song", 1, "/music/a.flac").await;
        let app = crate::build_router(state);
        let post = app
            .clone()
            .oneshot(json_req(
                "POST",
                "/api/media/watch?sub=plex:1",
                json!({
                    "media_kind": "track",
                    "media_id": track_id,
                    "position_secs": 42,
                    "duration_secs": 200,
                    "completed": false
                })
                .to_string(),
            ))
            .await
            .unwrap();
        assert_eq!(post.status(), StatusCode::OK);
        let v = body_json(
            app.oneshot(req("GET", "/api/media/watch?sub=plex:1"))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(v["items"][0]["media_kind"], "track");
        assert_eq!(v["items"][0]["position_secs"], 42);
    }

    #[tokio::test]
    async fn post_watch_rejects_unknown_media_id() {
        // §7-8: posting watch-state for a nonexistent title must 404, not
        // silently create an orphan row.
        let state = test_state().await;
        let app = crate::build_router(state.clone());
        let resp = app
            .oneshot(json_req(
                "POST",
                "/api/media/watch?sub=plex:1",
                json!({
                    "media_kind": "movie",
                    "media_id": 9999,
                    "position_secs": 10,
                    "completed": false
                })
                .to_string(),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM media_watch_state")
            .fetch_one(&state.db.pool)
            .await
            .unwrap();
        assert_eq!(count, 0, "rejected watch must not create a row");
    }

    #[tokio::test]
    async fn post_watch_rejects_unknown_kind() {
        let state = test_state().await;
        let app = crate::build_router(state);
        let resp = app
            .oneshot(json_req(
                "POST",
                "/api/media/watch?sub=plex:1",
                json!({
                    "media_kind": "playlist",
                    "media_id": 1,
                    "position_secs": 10,
                    "completed": false
                })
                .to_string(),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn gc_removes_orphaned_watch_rows() {
        // §7-8: the GC reaps watch rows whose (kind,id) no longer resolves
        // (title deleted / pre-validation forged rows) and keeps valid ones.
        let state = test_state().await;
        let file_id = seed_media_file(&state, "/lib/gc.mp4").await;
        let movie_id = seed_movie_for_file(&state, file_id).await;

        // A valid row (via the validated handler) + a forged orphan (direct).
        let _ = post_watch(
            State(state.clone()),
            None,
            Query(WatchQuery {
                sub: Some("plex:1".into()),
            }),
            Json(WatchUpsert {
                media_kind: "movie".into(),
                media_id: movie_id,
                position_secs: 5,
                duration_secs: None,
                completed: false,
                watch_epoch: None,
                watch_sequence: None,
            }),
        )
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO media_watch_state \
             (sub, media_kind, media_id, position_secs, watched_at, completed) \
             VALUES ('plex:1', 'movie', 4242, 0, '0', 0)",
        )
        .execute(&state.db.pool)
        .await
        .unwrap();

        let before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM media_watch_state")
            .fetch_one(&state.db.pool)
            .await
            .unwrap();
        assert_eq!(before, 2);

        let removed = crate::scanner::gc_orphan_watch_state(&state.db)
            .await
            .unwrap();
        assert_eq!(removed, 1, "exactly the orphan row is reaped");
        let after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM media_watch_state")
            .fetch_one(&state.db.pool)
            .await
            .unwrap();
        assert_eq!(after, 1, "the valid watch row survives GC");
    }

    /// Cross-platform continue-watching contract (M3 crit 4/5): resume position
    /// is scoped to the ACCOUNT (`sub`), never the device. Two device tokens for
    /// the same account — e.g. the web SPA and the native tvOS client — both
    /// resolve to the same `sub`, so progress written from one device is the
    /// resume point on the other; a different account sees none of it. This is
    /// the backend half of the sync the Apple client (sibling repo, native
    /// continue-watching) consumes over `/api/media/watch`.
    #[tokio::test]
    async fn resume_state_is_account_scoped_across_devices() {
        use emerald_contracts::internal_principal::{DEFAULT_TTL_SECS, InternalClaims};

        let now = 1_748_000_000;
        let device = |sub: &str, device_id: &str| {
            Some(InternalClaims {
                iss: "eex".into(),
                sub: sub.into(),
                role: "user".into(),
                auth_mode: "plex".into(),
                server_id: "srv".into(),
                device_id: Some(device_id.into()),
                req_id: "r1".into(),
                iat: now,
                exp: now + DEFAULT_TTL_SECS,
            })
        };

        // (1) Auth layer: the SAME account on two DIFFERENT devices resolves to
        // one identity; a different account is isolated. Device id is irrelevant
        // to the resume key by construction.
        let web = device("plex:42", "web-session-A");
        let tv = device("plex:42", "appletv-B");
        let other = device("plex:99", "web-session-C");
        assert_eq!(
            acting_sub(&web, None, &PrincipalMode::Enforce).unwrap(),
            acting_sub(&tv, None, &PrincipalMode::Enforce).unwrap(),
            "same account, different device → same resume identity"
        );
        assert_eq!(
            acting_sub(&tv, None, &PrincipalMode::Enforce).unwrap(),
            "plex:42"
        );
        assert_ne!(
            acting_sub(&other, None, &PrincipalMode::Enforce).unwrap(),
            "plex:42",
            "a different account must not share the resume identity"
        );

        // (2) Store layer: write progress as the resolved sub (web), read it back
        // as the same sub (tvOS) → same position. A different account reads none.
        // This is exactly the SQL the get/post_watch handlers run, keyed only on
        // `sub` — there is no device column in media_watch_state.
        let state = test_state().await;
        let watched_at = "2026-06-17T00:00:00Z";
        sqlx::query(
            "INSERT INTO media_watch_state \
             (sub, media_kind, media_id, position_secs, duration_secs, watched_at, completed) \
             VALUES (?, 'movie', 7, 1800, 5400, ?, 0)",
        )
        .bind("plex:42")
        .bind(watched_at)
        .execute(&state.db.pool)
        .await
        .unwrap();

        let resume_on_tv: Option<i64> = sqlx::query_scalar(
            "SELECT position_secs FROM media_watch_state WHERE sub = ? AND media_id = 7",
        )
        .bind("plex:42")
        .fetch_optional(&state.db.pool)
        .await
        .unwrap();
        assert_eq!(
            resume_on_tv,
            Some(1800),
            "progress written by web is the resume point on tvOS (same account)"
        );

        let leak: Option<i64> = sqlx::query_scalar(
            "SELECT position_secs FROM media_watch_state WHERE sub = ? AND media_id = 7",
        )
        .bind("plex:99")
        .fetch_optional(&state.db.pool)
        .await
        .unwrap();
        assert_eq!(leak, None, "a different account sees no resume state");
    }

    // --- next-up, bulk marking, forgetting one title ------------------------------

    /// A show with one file per (season, episode); returns the show id and the
    /// episode ids in the order given.
    async fn seed_show(state: &AppState, name: &str, slots: &[(i64, i64)]) -> (i64, Vec<i64>) {
        let show: i64 =
            sqlx::query("INSERT INTO shows (title, added_at, tmdb_id) VALUES (?, 't', NULL)")
                .bind(name)
                .execute(&state.db.pool)
                .await
                .unwrap()
                .last_insert_rowid();
        let mut ids = Vec::new();
        for (season, episode) in slots {
            let file =
                seed_media_file(state, &format!("/lib/{name}/s{season}e{episode}.mkv")).await;
            ids.push(seed_episode(state, show, *season, *episode, file).await);
        }
        (show, ids)
    }

    async fn seed_episode(
        state: &AppState,
        show: i64,
        season: i64,
        episode: i64,
        file: i64,
    ) -> i64 {
        sqlx::query(
            "INSERT INTO episodes (show_id, season, episode, title, file_id) VALUES (?, ?, ?, ?, ?)",
        )
        .bind(show)
        .bind(season)
        .bind(episode)
        .bind(format!("S{season}E{episode}"))
        .bind(file)
        .execute(&state.db.pool)
        .await
        .unwrap()
        .last_insert_rowid()
    }

    /// Minutes ago, as the handlers stamp `watched_at`.
    fn ago(minutes: i64) -> String {
        (chrono::Utc::now() - chrono::Duration::minutes(minutes)).to_rfc3339()
    }

    async fn seed_watch(
        state: &AppState,
        sub: &str,
        kind: &str,
        id: i64,
        pos: i64,
        done: bool,
        at: &str,
    ) {
        sqlx::query(
            "INSERT INTO media_watch_state \
             (sub, media_kind, media_id, position_secs, duration_secs, watched_at, completed) \
             VALUES (?, ?, ?, ?, 3600, ?, ?)",
        )
        .bind(sub)
        .bind(kind)
        .bind(id)
        .bind(pos)
        .bind(at)
        .bind(i64::from(done))
        .execute(&state.db.pool)
        .await
        .unwrap();
    }

    async fn next_up(state: &AppState, sub: &str) -> Vec<Value> {
        let resp = crate::build_router(state.clone())
            .oneshot(req("GET", format!("/api/media/watch/next-up?sub={sub}")))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        body_json(resp).await["items"].as_array().unwrap().clone()
    }

    async fn next_ids(state: &AppState, sub: &str) -> Vec<i64> {
        next_up(state, sub)
            .await
            .iter()
            .map(|r| r["media_id"].as_i64().unwrap())
            .collect()
    }

    #[tokio::test]
    async fn next_up_is_the_episode_after_the_last_finished_one() {
        let state = test_state().await;
        let (show, eps) = seed_show(&state, "Bebop", &[(1, 1), (1, 2), (1, 3)]).await;
        let at = ago(5);
        seed_watch(&state, "plex:1", "episode", eps[0], 0, true, &at).await;

        let items = next_up(&state, "plex:1").await;
        assert_eq!(items.len(), 1);
        let row = &items[0];
        assert_eq!(row["media_kind"], "episode");
        assert_eq!(row["media_id"], eps[1]);
        assert_eq!(row["position_secs"], 0);
        assert_eq!(row["duration_secs"], 3600);
        assert_eq!(row["completed"], 0);
        assert_eq!(row["watched_at"], at);
        assert_eq!(row["show_id"], show);
        assert_eq!(row["show_title"], "Bebop");
        assert_eq!(row["title"], "S1E2");
        assert_eq!(
            (row["season"].as_i64(), row["episode"].as_i64()),
            (Some(1), Some(2))
        );
        // Nothing was written, and another member has no next-up of their own.
        assert!(next_up(&state, "plex:2").await.is_empty());
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM media_watch_state")
            .fetch_one(&state.db.pool)
            .await
            .unwrap();
        assert_eq!(rows, 1);
    }

    #[tokio::test]
    async fn next_up_skips_a_finished_show_and_one_part_way_through() {
        let state = test_state().await;
        // Finished: the last episode is the latest and completed.
        let (_, done) = seed_show(&state, "Done", &[(1, 1), (1, 2)]).await;
        seed_watch(&state, "plex:1", "episode", done[0], 0, true, &ago(30)).await;
        seed_watch(&state, "plex:1", "episode", done[1], 0, true, &ago(20)).await;
        // Latest play is part-way through: Continue Watching has it.
        let (_, mid) = seed_show(&state, "Mid", &[(1, 1), (1, 2), (1, 3)]).await;
        seed_watch(&state, "plex:1", "episode", mid[0], 0, true, &ago(30)).await;
        seed_watch(&state, "plex:1", "episode", mid[1], 900, false, &ago(10)).await;
        // An older part-way episode also holds the show back.
        let (_, old) = seed_show(&state, "Old", &[(1, 1), (1, 2), (1, 3)]).await;
        seed_watch(&state, "plex:1", "episode", old[0], 900, false, &ago(30)).await;
        seed_watch(&state, "plex:1", "episode", old[1], 0, true, &ago(10)).await;
        // Last played seven months ago: left, not paused.
        let (_, stale) = seed_show(&state, "Stale", &[(1, 1), (1, 2)]).await;
        let long_ago = (chrono::Utc::now() - chrono::Duration::days(200)).to_rfc3339();
        seed_watch(&state, "plex:1", "episode", stale[0], 0, true, &long_ago).await;

        assert!(next_up(&state, "plex:1").await.is_empty());
    }

    #[tokio::test]
    async fn next_up_passes_over_gaps_watched_episodes_and_a_shared_file() {
        let state = test_state().await;
        // No S1E3 on disk; S1E4 already completed earlier; S1E5 next.
        let (show, eps) = seed_show(&state, "Gaps", &[(1, 1), (1, 2), (1, 4), (1, 5)]).await;
        seed_watch(&state, "plex:1", "episode", eps[2], 0, true, &ago(60)).await;
        seed_watch(&state, "plex:1", "episode", eps[1], 0, true, &ago(5)).await;
        assert_eq!(next_ids(&state, "plex:1").await, vec![eps[3]]);

        // A two-part file holds S1E6 and S1E7: finishing S1E6 finished both.
        let file = seed_media_file(&state, "/lib/Gaps/s1e6-e7.mkv").await;
        let e6 = seed_episode(&state, show, 1, 6, file).await;
        let _e7 = seed_episode(&state, show, 1, 7, file).await;
        let f8 = seed_media_file(&state, "/lib/Gaps/s1e8.mkv").await;
        let e8 = seed_episode(&state, show, 1, 8, f8).await;
        seed_watch(&state, "plex:1", "episode", e6, 0, true, &ago(1)).await;
        assert_eq!(next_ids(&state, "plex:1").await, vec![e8]);
    }

    #[tokio::test]
    async fn next_up_rolls_into_the_next_season_and_keeps_specials_apart() {
        let state = test_state().await;
        let (_, eps) =
            seed_show(&state, "Seasons", &[(0, 1), (0, 2), (1, 1), (1, 2), (2, 1)]).await;
        seed_watch(&state, "plex:1", "episode", eps[3], 0, true, &ago(5)).await;
        assert_eq!(
            next_ids(&state, "plex:1").await,
            vec![eps[4]],
            "S1E2 -> S2E1"
        );

        // A special as the latest play leads to the next special.
        seed_watch(&state, "plex:2", "episode", eps[0], 0, true, &ago(5)).await;
        assert_eq!(
            next_ids(&state, "plex:2").await,
            vec![eps[1]],
            "S0E1 -> S0E2"
        );
        // Past the last special, on into season 1 (S1E1 not watched yet).
        seed_watch(&state, "plex:2", "episode", eps[1], 0, true, &ago(1)).await;
        assert_eq!(
            next_ids(&state, "plex:2").await,
            vec![eps[2]],
            "S0E2 -> S1E1"
        );
    }

    #[tokio::test]
    async fn next_up_lists_the_most_recently_watched_show_first() {
        let state = test_state().await;
        let (_, a) = seed_show(&state, "A", &[(1, 1), (1, 2)]).await;
        let (_, b) = seed_show(&state, "B", &[(1, 1), (1, 2)]).await;
        seed_watch(&state, "plex:1", "episode", a[0], 0, true, &ago(10)).await;
        seed_watch(&state, "plex:1", "episode", b[0], 0, true, &ago(5)).await;
        assert_eq!(next_ids(&state, "plex:1").await, vec![b[1], a[1]]);
    }

    async fn bulk(state: &AppState, sub: &str, body: Value) -> (StatusCode, Value) {
        let resp = crate::build_router(state.clone())
            .oneshot(json_req(
                "POST",
                format!("/api/media/watch/bulk?sub={sub}"),
                body.to_string(),
            ))
            .await
            .unwrap();
        let status = resp.status();
        (status, body_json(resp).await)
    }

    /// `(media_id, position_secs, completed, watched_at)` rows of `sub`, by id.
    async fn watch_rows(state: &AppState, sub: &str) -> Vec<(i64, i64, i64, String)> {
        sqlx::query_as(
            "SELECT media_id, position_secs, completed, watched_at FROM media_watch_state \
             WHERE sub = ? ORDER BY media_id",
        )
        .bind(sub)
        .fetch_all(&state.db.pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn bulk_marks_a_show_watched_without_specials_and_keeps_old_watch_times() {
        let state = test_state().await;
        let (show, eps) = seed_show(&state, "Bulk", &[(0, 1), (1, 1), (1, 2), (2, 1)]).await;
        let old = ago(600);
        seed_watch(&state, "plex:1", "episode", eps[1], 0, true, &old).await;
        seed_watch(&state, "plex:1", "episode", eps[2], 700, false, &ago(60)).await;
        seed_watch(&state, "plex:2", "episode", eps[2], 300, false, &old).await;

        let (status, v) = bulk(
            &state,
            "plex:1",
            json!({ "show_id": show, "completed": true }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(v["ok"], true);
        assert_eq!(
            v["updated"], 2,
            "S1E2 finished, S2E1 added; S1E1 already was"
        );

        let rows = watch_rows(&state, "plex:1").await;
        assert_eq!(rows.len(), 3, "no row for the special: {rows:?}");
        assert!(rows.iter().all(|r| r.0 != eps[0]));
        assert!(rows.iter().all(|r| r.1 == 0 && r.2 == 1), "{rows:?}");
        assert_eq!(rows[0], (eps[1], 0, 1, old.clone()), "watched_at kept");
        // The other member's progress is theirs.
        assert_eq!(
            watch_rows(&state, "plex:2").await,
            vec![(eps[2], 300, 0, old)]
        );
        // Nothing left to watch.
        assert!(next_up(&state, "plex:1").await.is_empty());

        // Replaying changes nothing.
        let (_, v) = bulk(
            &state,
            "plex:1",
            json!({ "show_id": show, "completed": true }),
        )
        .await;
        assert_eq!(v["updated"], 0);
    }

    #[tokio::test]
    async fn bulk_marks_one_season_and_unmarks_by_deleting() {
        let state = test_state().await;
        let (show, eps) = seed_show(&state, "Season", &[(0, 1), (1, 1), (1, 2), (2, 1)]).await;
        seed_watch(&state, "plex:1", "episode", eps[0], 0, true, &ago(60)).await;

        let (status, v) = bulk(
            &state,
            "plex:1",
            json!({ "show_id": show, "season": 1, "completed": true }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(v["updated"], 2);
        let ids: Vec<i64> = watch_rows(&state, "plex:1")
            .await
            .iter()
            .map(|r| r.0)
            .collect();
        assert_eq!(ids, vec![eps[0], eps[1], eps[2]]);
        // Season 1 done: next up is season 2.
        assert_eq!(next_ids(&state, "plex:1").await, vec![eps[3]]);

        // Season 0 can be marked by name.
        let (_, v) = bulk(
            &state,
            "plex:1",
            json!({ "show_id": show, "season": 0, "completed": false }),
        )
        .await;
        assert_eq!(v["updated"], 1);

        seed_watch(&state, "plex:2", "episode", eps[1], 10, false, &ago(1)).await;
        let (_, v) = bulk(
            &state,
            "plex:1",
            json!({ "show_id": show, "completed": false }),
        )
        .await;
        assert_eq!(v["updated"], 2);
        assert!(watch_rows(&state, "plex:1").await.is_empty());
        assert_eq!(
            watch_rows(&state, "plex:2").await.len(),
            1,
            "other member untouched"
        );
    }

    #[tokio::test]
    async fn bulk_answers_404_for_an_unknown_show() {
        let state = test_state().await;
        let (status, _) = bulk(
            &state,
            "plex:1",
            json!({ "show_id": 4242, "completed": true }),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn forgetting_one_title_leaves_every_other_row_alone() {
        let state = test_state().await;
        let file_id = seed_media_file(&state, "/lib/forget.mp4").await;
        let movie = seed_movie_for_file(&state, file_id).await;
        let (_, eps) = seed_show(&state, "Forget", &[(1, 1)]).await;
        let at = ago(5);
        seed_watch(&state, "plex:1", "movie", movie, 600, false, &at).await;
        seed_watch(&state, "plex:1", "episode", eps[0], 0, true, &at).await;
        seed_watch(&state, "plex:2", "movie", movie, 900, false, &at).await;
        let app = crate::build_router(state.clone());

        for _ in 0..2 {
            let del = app
                .clone()
                .oneshot(req(
                    "DELETE",
                    format!("/api/media/watch/movie/{movie}?sub=plex:1"),
                ))
                .await
                .unwrap();
            assert_eq!(del.status(), StatusCode::OK, "idempotent");
            assert_eq!(body_json(del).await["ok"], true);
        }
        assert_eq!(
            watch_rows(&state, "plex:1").await,
            vec![(eps[0], 0, 1, at.clone())]
        );
        assert_eq!(
            watch_rows(&state, "plex:2").await,
            vec![(movie, 900, 0, at)]
        );

        let bad = app
            .oneshot(req("DELETE", "/api/media/watch/playlist/1?sub=plex:1"))
            .await
            .unwrap();
        assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
    }
}
