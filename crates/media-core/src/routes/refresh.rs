//! Per-title metadata refresh: `POST /refresh/{kind}/{id}`, kind `movie` or
//! `show`, id the row id `/movies/{id}` and `/shows/{id}` use. The title's
//! TMDB metadata is re-fetched and written the way the scan writes it
//! ([`crate::scanner::refresh`]), synchronously.
//!
//! Admin only, behind the same gate as `POST /scan` ([`authorize_scan`]).
//! The refresh takes the `scanning` slot for its run, so it never races a
//! scan: while a scan runs it answers `409 {"status":"scan_running"}`, and a
//! scan asked for during a refresh is refused (manual) or skipped
//! (scheduled) as it is during another scan. TMDB failing answers `502
//! {"status":"tmdb_unavailable"}` with nothing written.
//!
//! TMDB artwork needs no invalidation: its cache is keyed by TMDB file
//! name, and a changed poster is a new name. The new poster is fetched in
//! the background so its placeholder is ready for the next listing.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use super::scan::authorize_scan;
use super::*;
use crate::scanner::refresh::{Refresh, RefreshOutcome, refresh_movie, refresh_show};

/// How long the request waits for the refresh before answering 202 and letting
/// it finish in the background; under the gateway's 15 s first-byte limit.
pub(super) const ANSWER_WITHIN: std::time::Duration = if cfg!(test) {
    std::time::Duration::from_millis(1500)
} else {
    std::time::Duration::from_secs(10)
};

/// Releases the `scanning` slot when the refresh ends, a panic included.
pub(super) struct SlotGuard(pub(super) Arc<AtomicBool>);

impl Drop for SlotGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

pub(super) async fn refresh_title(
    State(state): State<AppState>,
    claims: Option<Extension<InternalClaims>>,
    Path((kind, id)): Path<(String, String)>,
) -> AppResult<axum::response::Response> {
    let claims = claims.map(|Extension(c)| c);
    if let Err(rejection) = authorize_scan(&claims, &state.config.principal_mode) {
        return Ok(rejection.into_response());
    }
    if kind != "movie" && kind != "show" {
        return Err(AppError::BadRequest("kind must be movie or show".into()));
    }
    let id: i64 = id
        .parse()
        .map_err(|_| AppError::BadRequest("id must be an integer".into()))?;

    if state
        .scanning
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return Ok((
            StatusCode::CONFLICT,
            Json(json!({ "status": "scan_running" })),
        )
            .into_response());
    }
    // CANCELLATION SAFETY, as in trigger_scan: the slot's guard moves into
    // the spawned task with no await in between, so a dropped handler (the
    // client or the gateway giving up) still finishes the refresh and
    // releases the slot.
    let guard = SlotGuard(state.scanning.clone());
    let task = {
        let (state, kind) = (state.clone(), kind.clone());
        tokio::spawn(async move {
            let _guard = guard;
            let started = std::time::Instant::now();
            let out = if kind == "movie" {
                refresh_movie(&state.db, &state.tmdb, id).await
            } else {
                refresh_show(&state.db, &state.tmdb, id).await
            };
            let took_ms = started.elapsed().as_millis() as u64;
            let (outcome, changed) = match &out {
                Ok(Refresh::Done(o)) => ("refreshed", o.changed),
                Ok(Refresh::TmdbUnavailable) => ("tmdb_unavailable", false),
                Err(AppError::NotFound) => ("not_found", false),
                Err(_) => ("error", false),
            };
            tracing::info!(
                kind,
                id,
                changed,
                took_ms,
                outcome,
                "title metadata refresh"
            );
            if let Ok(Refresh::Done(o)) = &out {
                prefetch_poster(&state, o);
            }
            out
        })
    };
    // The gateway waits 15 s for media-core's first byte. A long show refresh
    // answers 202 before that and finishes on its own (the slot stays held),
    // so the client never sees a gateway timeout, retries, and hits 409.
    let out = match tokio::time::timeout(ANSWER_WITHIN, task).await {
        Ok(joined) => joined.map_err(|e| AppError::Internal(e.to_string()))??,
        Err(_) => {
            return Ok((
                StatusCode::ACCEPTED,
                Json(json!({ "status": "running", "kind": kind, "id": id })),
            )
                .into_response());
        }
    };
    Ok(match out {
        Refresh::TmdbUnavailable => (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "status": "tmdb_unavailable" })),
        )
            .into_response(),
        Refresh::Done(o) => Json(outcome_body(&kind, id, &o)).into_response(),
    })
}

/// Fetch a refreshed title's new poster in the background, so its
/// placeholder is ready for the next listing.
pub(super) fn prefetch_poster(state: &AppState, o: &RefreshOutcome) {
    let Some(poster) = o.new_poster.as_deref() else {
        return;
    };
    let file = poster.trim_start_matches('/').to_string();
    if crate::artwork::valid_tmdb_name(&file) {
        let state = state.clone();
        tokio::spawn(async move {
            let base = &state.config.tmdb_image_base;
            if let Err(e) =
                crate::artwork::tmdb_original(&state.db, &state.artwork, base, &file).await
            {
                tracing::debug!(file, "refreshed poster prefetch failed: {e}");
            }
        });
    }
}

/// The refresh answer: `{"kind","id","title","changed","episodes_updated"?}`.
pub(super) fn outcome_body(kind: &str, id: i64, o: &RefreshOutcome) -> Value {
    let mut body = json!({
        "kind": kind,
        "id": id,
        "title": o.title,
        "changed": o.changed,
    });
    if let Some(n) = o.episodes_updated {
        body["episodes_updated"] = json!(n);
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::testsupport::*;
    use crate::tmdb::stub::StubServer;

    use tower::ServiceExt;

    const SECRET: &str = "test-refresh-secret";

    /// Enforce-mode state whose TMDB client talks to `stub`.
    async fn state_on(stub: &StubServer) -> AppState {
        let mut state = test_state_enforce(SECRET).await;
        state.tmdb = crate::tmdb::TmdbClient::with_base(Some("k".into()), stub.base.clone());
        state
    }

    /// `(status, body)` of POST /refresh/{kind}/{id} as `role`.
    async fn refresh(state: &AppState, role: &str, kind: &str, id: &str) -> (StatusCode, Value) {
        let token = signed_principal(SECRET, role);
        let resp = crate::build_router(state.clone())
            .oneshot(bearer_req(
                "POST",
                format!("/api/media/refresh/{kind}/{id}"),
                &token,
            ))
            .await
            .unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    /// The stub's answer for a path (query dropped) from `routes`, else 404.
    fn answer(routes: &[(&str, &str)], path: &str) -> (u16, String) {
        let path = path.split('?').next().unwrap_or(path);
        routes
            .iter()
            .find(|(p, _)| *p == path)
            .map_or((404, "{}".into()), |(_, body)| (200, (*body).to_string()))
    }

    async fn seed_matrix(state: &AppState) -> i64 {
        let file =
            seed_media_file(state, "/lib/movies/The Matrix (1999)/The Matrix (1999).mkv").await;
        sqlx::query(
            "INSERT INTO movies (tmdb_id, imdb_id, title, year, overview, poster_path, \
             content_rating, added_at, file_id) \
             VALUES (603, 'tt0133093', 'The Matrix', 1999, 'Old overview', '/old.jpg', 'R', \
             '2026-01-01T00:00:00Z', ?)",
        )
        .bind(file)
        .execute(&state.db.pool)
        .await
        .unwrap()
        .last_insert_rowid()
    }

    async fn movie_fields(
        state: &AppState,
        id: i64,
    ) -> (String, Option<String>, Option<String>, Option<String>) {
        sqlx::query_as(
            "SELECT title, overview, poster_path, content_rating FROM movies WHERE id = ?",
        )
        .bind(id)
        .fetch_one(&state.db.pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn admin_refresh_writes_a_changed_overview_and_poster() {
        let stub = StubServer::start(|path| {
            answer(
                &[(
                    "/3/movie/603",
                    r#"{"id":603,"title":"The Matrix","release_date":"1999-03-30",
                        "overview":"New overview","poster_path":"/new.jpg"}"#,
                )],
                path,
            )
        });
        let state = state_on(&stub).await;
        let id = seed_matrix(&state).await;

        let (status, body) = refresh(&state, "admin", "movie", &id.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["kind"], "movie");
        assert_eq!(body["id"], id);
        assert_eq!(body["title"], "The Matrix");
        assert_eq!(body["changed"], true);
        assert!(body.get("episodes_updated").is_none(), "shows only");
        let (title, overview, poster, rating) = movie_fields(&state, id).await;
        assert_eq!(title, "The Matrix");
        assert_eq!(overview.as_deref(), Some("New overview"));
        assert_eq!(poster.as_deref(), Some("/new.jpg"));
        // The rating request 404'd: the stored rating stays.
        assert_eq!(rating.as_deref(), Some("R"));
        assert!(!state.scanning.load(Ordering::SeqCst), "slot released");

        // The same answer again changes nothing.
        let (status, body) = refresh(&state, "admin", "movie", &id.to_string()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["changed"], false);
    }

    #[tokio::test]
    async fn every_refresh_asks_tmdb_and_leaves_the_shared_cache_alone() {
        let stub = StubServer::start(|path| {
            answer(
                &[
                    (
                        "/3/movie/603",
                        r#"{"id":603,"title":"The Matrix","overview":"New overview"}"#,
                    ),
                    ("/3/tv/1399", r#"{"id":1399,"name":"Game of Thrones"}"#),
                ],
                path,
            )
        });
        let state = state_on(&stub).await;
        // Another title's answer sits in the process-wide scan cache.
        let cached = state.tmdb.show_name(1399).await;
        assert_eq!(
            cached,
            crate::tmdb::TmdbFetch::Found("Game of Thrones".into())
        );
        let id = seed_matrix(&state).await;
        refresh(&state, "admin", "movie", &id.to_string()).await;
        refresh(&state, "admin", "movie", &id.to_string()).await;
        assert_eq!(stub.hit_count_containing("/3/movie/603?"), 2);
        // Still cached: the refresh cleared nothing for other titles.
        assert_eq!(state.tmdb.show_name(1399).await, cached);
        assert_eq!(stub.hit_count_containing("/3/tv/1399?"), 1);
    }

    #[tokio::test]
    async fn a_slow_refresh_answers_202_and_still_finishes() {
        let stub = StubServer::start(|path| {
            if path.starts_with("/3/movie/603?") || path == "/3/movie/603" {
                std::thread::sleep(std::time::Duration::from_millis(2500));
            }
            answer(
                &[(
                    "/3/movie/603",
                    r#"{"id":603,"title":"The Matrix","overview":"Slow overview"}"#,
                )],
                path,
            )
        });
        let state = state_on(&stub).await;
        let id = seed_matrix(&state).await;

        let (status, body) = refresh(&state, "admin", "movie", &id.to_string()).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        assert_eq!(body["status"], "running");
        assert_eq!(body["id"], id);
        assert!(
            state.scanning.load(Ordering::SeqCst),
            "slot held while it runs"
        );

        for _ in 0..400 {
            if !state.scanning.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(
            !state.scanning.load(Ordering::SeqCst),
            "slot released after"
        );
        let (_, overview, _, _) = movie_fields(&state, id).await;
        assert_eq!(overview.as_deref(), Some("Slow overview"));
    }

    #[tokio::test]
    async fn non_admin_is_refused_like_scan() {
        let stub = StubServer::start(|_| (500, "{}".into()));
        let state = state_on(&stub).await;
        let id = seed_matrix(&state).await;
        let (status, body) = refresh(&state, "user", "movie", &id.to_string()).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["error"], "admin role required");
        assert_eq!(stub.total_hits(), 0);
        assert_eq!(
            movie_fields(&state, id).await.1.as_deref(),
            Some("Old overview")
        );
    }

    #[tokio::test]
    async fn a_tmdb_failure_is_502_and_changes_nothing() {
        let stub = StubServer::start(|_| (502, "{}".into()));
        let state = state_on(&stub).await;
        let id = seed_matrix(&state).await;
        let before = movie_fields(&state, id).await;
        let (status, body) = refresh(&state, "admin", "movie", &id.to_string()).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(body, json!({ "status": "tmdb_unavailable" }));
        assert_eq!(movie_fields(&state, id).await, before);
        assert!(!state.scanning.load(Ordering::SeqCst), "slot released");
    }

    #[tokio::test]
    async fn unknown_id_is_404_bad_kind_400_running_scan_409() {
        let stub = StubServer::start(|_| (500, "{}".into()));
        let state = state_on(&stub).await;
        assert_eq!(
            refresh(&state, "admin", "movie", "999").await.0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            refresh(&state, "admin", "show", "999").await.0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            refresh(&state, "admin", "episode", "1").await.0,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            refresh(&state, "admin", "movie", "abc").await.0,
            StatusCode::BAD_REQUEST
        );

        let id = seed_matrix(&state).await;
        state.scanning.store(true, Ordering::SeqCst);
        let (status, body) = refresh(&state, "admin", "movie", &id.to_string()).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body, json!({ "status": "scan_running" }));
        assert!(
            state.scanning.load(Ordering::SeqCst),
            "the scan keeps its slot"
        );
        assert_eq!(stub.total_hits(), 0);
    }

    #[tokio::test]
    async fn a_show_refresh_updates_the_show_and_an_episode_title() {
        let stub = StubServer::start(|path| {
            answer(
                &[
                    (
                        "/3/tv/1399",
                        r#"{"id":1399,"name":"Game of Thrones","first_air_date":"2011-04-17",
                            "overview":"New show overview","poster_path":"/got.jpg"}"#,
                    ),
                    (
                        "/3/tv/1399/season/1",
                        r#"{"episodes":[
                            {"season_number":1,"episode_number":1,"name":"Winter Is Coming","air_date":"2011-04-17"},
                            {"season_number":1,"episode_number":2,"name":"The Kingsroad","air_date":"2011-04-24"}]}"#,
                    ),
                    (
                        "/3/tv/1399/season/1/episode/1",
                        r#"{"name":"Winter Is Coming","air_date":"2011-04-17"}"#,
                    ),
                    (
                        "/3/tv/1399/season/1/episode/2",
                        r#"{"name":"The Kingsroad","air_date":"2011-04-24"}"#,
                    ),
                ],
                path,
            )
        });
        let state = state_on(&stub).await;
        let show: i64 = sqlx::query(
            "INSERT INTO shows (tmdb_id, title, norm_title, year, overview, poster_path, added_at) \
             VALUES (1399, 'Game of Thrones', 'game of thrones', 2011, 'Old', '/old.jpg', \
             '2026-01-01T00:00:00Z')",
        )
        .execute(&state.db.pool)
        .await
        .unwrap()
        .last_insert_rowid();
        for (n, title) in [(1, "Old Title"), (2, "The Kingsroad")] {
            let file = seed_media_file(
                &state,
                &format!("/lib/tv/Game of Thrones/Season 01/Game of Thrones - S01E0{n}.mkv"),
            )
            .await;
            sqlx::query(
                "INSERT INTO episodes (show_id, season, episode, title, air_date, file_id) \
                 VALUES (?, 1, ?, ?, '2011-04-24', ?)",
            )
            .bind(show)
            .bind(n)
            .bind(title)
            .bind(file)
            .execute(&state.db.pool)
            .await
            .unwrap();
        }

        let (status, body) = refresh(&state, "admin", "show", &show.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["kind"], "show");
        assert_eq!(body["title"], "Game of Thrones");
        assert_eq!(body["changed"], true);
        assert_eq!(body["episodes_updated"], 1);
        let episodes: Vec<(i64, Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT episode, title, air_date FROM episodes WHERE show_id = ? ORDER BY episode",
        )
        .bind(show)
        .fetch_all(&state.db.pool)
        .await
        .unwrap();
        assert_eq!(
            episodes,
            vec![
                (
                    1,
                    Some("Winter Is Coming".into()),
                    Some("2011-04-17".into())
                ),
                (2, Some("The Kingsroad".into()), Some("2011-04-24".into())),
            ]
        );
        let (overview, poster): (Option<String>, Option<String>) =
            sqlx::query_as("SELECT overview, poster_path FROM shows WHERE id = ?")
                .bind(show)
                .fetch_one(&state.db.pool)
                .await
                .unwrap();
        assert_eq!(overview.as_deref(), Some("New show overview"));
        assert_eq!(poster.as_deref(), Some("/got.jpg"));
    }

    #[tokio::test]
    async fn a_show_episode_outage_writes_nothing() {
        let stub = StubServer::start(|path| {
            if path.starts_with("/3/tv/1399/season") {
                return (503, "{}".into());
            }
            answer(
                &[(
                    "/3/tv/1399",
                    r#"{"id":1399,"name":"Game of Thrones","overview":"New"}"#,
                )],
                path,
            )
        });
        let state = state_on(&stub).await;
        let show: i64 = sqlx::query(
            "INSERT INTO shows (tmdb_id, title, norm_title, overview, added_at) \
             VALUES (1399, 'Game of Thrones', 'game of thrones', 'Old', '2026-01-01T00:00:00Z')",
        )
        .execute(&state.db.pool)
        .await
        .unwrap()
        .last_insert_rowid();
        let file =
            seed_media_file(&state, "/lib/tv/Game of Thrones/Season 01/GoT - S01E01.mkv").await;
        sqlx::query(
            "INSERT INTO episodes (show_id, season, episode, title, file_id) VALUES (?, 1, 1, 'Old', ?)",
        )
        .bind(show)
        .bind(file)
        .execute(&state.db.pool)
        .await
        .unwrap();
        let (status, body) = refresh(&state, "admin", "show", &show.to_string()).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(body, json!({ "status": "tmdb_unavailable" }));
        let overview: Option<String> =
            sqlx::query_scalar("SELECT overview FROM shows WHERE id = ?")
                .bind(show)
                .fetch_one(&state.db.pool)
                .await
                .unwrap();
        assert_eq!(
            overview.as_deref(),
            Some("Old"),
            "the show row is not written either"
        );
    }
}
