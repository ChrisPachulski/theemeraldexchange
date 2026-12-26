//! Fix Match for one movie or show, kind `movie` or `show`, id the row id
//! `/movies/{id}` and `/shows/{id}` use:
//!
//! - `GET /match/{kind}/{id}/candidates?q=&year=` lists up to ten TMDB
//!   titles for `q` (default: the stored title) in TMDB's search order,
//!   `current` marking the one the row is matched to now.
//! - `POST /match/{kind}/{id}` with `{"tmdb_id": n}` binds the row to that
//!   title, locks it there so no later scan re-matches it, binds each of
//!   its files by path to the title (`match_overrides`, outliving the row),
//!   and refreshes it
//!   ([`crate::scanner::fix_match`]). It answers like `POST /refresh`;
//!   `id` is the row holding the title afterwards, which differs from the
//!   one asked for when another row already held the TMDB id and the two
//!   were merged.
//!
//! Admin only, behind the same gate as `POST /scan` ([`authorize_scan`]).
//! The bind takes the `scanning` slot as a refresh does: `409
//! {"status":"scan_running"}` while a scan runs. TMDB failing answers `502
//! {"status":"tmdb_unavailable"}`, with nothing written. A fix still running
//! after [`ANSWER_WITHIN`] answers `202 {"status":"running","kind","id"}`
//! (`id` the row asked for) and finishes on its own, holding the slot, as a
//! long refresh does.

use std::sync::atomic::Ordering;

use super::refresh::{ANSWER_WITHIN, SlotGuard, outcome_body, prefetch_poster};
use super::scan::authorize_scan;
use super::*;
use crate::scanner::fix_match::{Fix, fix_movie, fix_show};
use crate::tmdb::TmdbFetch;

/// Most candidates one search lists.
const MAX_CANDIDATES: usize = 10;

#[derive(Debug, Deserialize)]
pub(super) struct CandidatesQuery {
    q: Option<String>,
    year: Option<i64>,
}

fn tmdb_unavailable() -> axum::response::Response {
    (
        StatusCode::BAD_GATEWAY,
        Json(json!({ "status": "tmdb_unavailable" })),
    )
        .into_response()
}

/// The kind and row id of a match route, checked.
fn match_target(kind: &str, id: &str) -> AppResult<i64> {
    if kind != "movie" && kind != "show" {
        return Err(AppError::BadRequest("kind must be movie or show".into()));
    }
    id.parse()
        .map_err(|_| AppError::BadRequest("id must be an integer".into()))
}

pub(super) async fn match_candidates(
    State(state): State<AppState>,
    claims: Option<Extension<InternalClaims>>,
    Path((kind, id)): Path<(String, String)>,
    Query(query): Query<CandidatesQuery>,
) -> AppResult<axum::response::Response> {
    let claims = claims.map(|Extension(c)| c);
    if let Err(rejection) = authorize_scan(&claims, &state.config.principal_mode) {
        return Ok(rejection.into_response());
    }
    let id = match_target(&kind, &id)?;
    let sql = if kind == "movie" {
        "SELECT title, tmdb_id FROM movies WHERE id = ?"
    } else {
        "SELECT title, tmdb_id FROM shows WHERE id = ?"
    };
    let row: Option<(String, Option<i64>)> = sqlx::query_as(sql)
        .bind(id)
        .fetch_optional(&state.db.pool)
        .await?;
    let (title, current) = row.ok_or(AppError::NotFound)?;
    let q = query
        .q
        .map(|q| q.trim().to_string())
        .filter(|q| !q.is_empty())
        .unwrap_or(title);
    let tmdb_kind = if kind == "movie" { "movie" } else { "tv" };
    let found = state
        .tmdb
        .search_titles(tmdb_kind, &q, query.year, MAX_CANDIDATES)
        .await;
    let TmdbFetch::Found(found) = found else {
        return Ok(tmdb_unavailable());
    };
    let items: Vec<Value> = found
        .into_iter()
        .map(|m| {
            json!({
                "tmdb_id": m.tmdb_id,
                "title": m.title,
                "year": m.year,
                "overview": m.overview,
                "poster_path": m.poster_path,
                "current": Some(m.tmdb_id) == current,
            })
        })
        .collect();
    Ok(Json(json!({ "items": items })).into_response())
}

pub(super) async fn fix_match(
    State(state): State<AppState>,
    claims: Option<Extension<InternalClaims>>,
    Path((kind, id)): Path<(String, String)>,
    body: axum::body::Bytes,
) -> AppResult<axum::response::Response> {
    let claims = claims.map(|Extension(c)| c);
    if let Err(rejection) = authorize_scan(&claims, &state.config.principal_mode) {
        return Ok(rejection.into_response());
    }
    let id = match_target(&kind, &id)?;
    let to = serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|v| v.get("tmdb_id").and_then(Value::as_i64))
        .filter(|t| *t > 0)
        .ok_or_else(|| AppError::BadRequest("tmdb_id must be a positive integer".into()))?;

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
    // CANCELLATION SAFETY, as in refresh_title: the slot's guard moves into
    // the spawned task with no await in between.
    let guard = SlotGuard(state.scanning.clone());
    let task = {
        let (state, kind) = (state.clone(), kind.clone());
        tokio::spawn(async move {
            let _guard = guard;
            let out = if kind == "movie" {
                fix_movie(&state.db, &state.tmdb, id, to).await
            } else {
                fix_show(&state.db, &state.tmdb, id, to).await
            };
            match &out {
                Ok(Fix::Done { outcome, .. }) => prefetch_poster(&state, outcome),
                Ok(Fix::TmdbUnavailable) => {
                    tracing::warn!(kind, id, to_tmdb = to, "fix match: TMDB unavailable");
                }
                Ok(Fix::NoSuchTitle) | Err(_) => {}
            }
            out
        })
    };
    // The gateway waits 15 s for media-core's first byte (see refresh_title).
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
        Fix::TmdbUnavailable => tmdb_unavailable(),
        Fix::NoSuchTitle => {
            return Err(AppError::BadRequest(format!(
                "TMDB has no {kind} with id {to}"
            )));
        }
        Fix::Done { id, outcome } => Json(outcome_body(&kind, id, &outcome)).into_response(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::testsupport::*;
    use crate::tmdb::stub::StubServer;

    use axum::body::Body;
    use axum::http::Request as HttpRequest;
    use tower::ServiceExt;

    const SECRET: &str = "test-fix-match-secret";

    const MATRIX: &str = r#"{"id":603,"title":"The Matrix","release_date":"1999-03-30",
        "overview":"Old overview","poster_path":"/matrix.jpg"}"#;
    const RELOADED: &str = r#"{"id":604,"title":"The Matrix Reloaded","release_date":"2003-05-15",
        "overview":"Neo fights on","poster_path":"/reloaded.jpg"}"#;
    const HOTD: &str = r#"{"id":94997,"name":"House of the Dragon","first_air_date":"2022-08-21",
        "overview":"Targaryens","poster_path":"/hotd.jpg"}"#;
    const HOTD_SEASON: &str = r#"{"episodes":[
        {"season_number":1,"episode_number":1,"name":"The Heirs of the Dragon","air_date":"2022-08-21"},
        {"season_number":1,"episode_number":2,"name":"The Rogue Prince","air_date":"2022-08-28"}]}"#;

    /// Enforce-mode state whose TMDB client talks to `stub`.
    async fn state_on(stub: &StubServer) -> AppState {
        let mut state = test_state_enforce(SECRET).await;
        state.tmdb = crate::tmdb::TmdbClient::with_base(Some("k".into()), stub.base.clone());
        state
    }

    /// The stub's answer for a path (query dropped) from `routes`, else 404.
    fn answer(routes: &[(&str, &str)], path: &str) -> (u16, String) {
        let path = path.split('?').next().unwrap_or(path);
        routes
            .iter()
            .find(|(p, _)| *p == path)
            .map_or((404, "{}".into()), |(_, body)| (200, (*body).to_string()))
    }

    /// A stub answering the Matrix films and House of the Dragon.
    fn tmdb_stub() -> StubServer {
        StubServer::start(|path| {
            answer(
                &[
                    (
                        "/3/search/movie",
                        r#"{"results":[{"id":603,"title":"The Matrix","release_date":"1999-03-30"}]}"#,
                    ),
                    ("/3/movie/603", MATRIX),
                    ("/3/movie/604", RELOADED),
                    ("/3/tv/94997", HOTD),
                    ("/3/tv/94997/season/1", HOTD_SEASON),
                    (
                        "/3/tv/94997/season/1/episode/1",
                        r#"{"name":"The Heirs of the Dragon","air_date":"2022-08-21"}"#,
                    ),
                    (
                        "/3/tv/94997/season/1/episode/2",
                        r#"{"name":"The Rogue Prince","air_date":"2022-08-28"}"#,
                    ),
                ],
                path,
            )
        })
    }

    async fn send(state: &AppState, req: HttpRequest<Body>) -> (StatusCode, Value) {
        let resp = crate::build_router(state.clone())
            .oneshot(req)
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

    /// `(status, body)` of GET /match/{kind}/{id}/candidates{query} as `role`.
    async fn candidates(
        state: &AppState,
        role: &str,
        kind: &str,
        id: &str,
        query: &str,
    ) -> (StatusCode, Value) {
        let token = signed_principal(SECRET, role);
        let uri = format!("/api/media/match/{kind}/{id}/candidates{query}");
        send(state, bearer_req("GET", uri, &token)).await
    }

    /// `(status, body)` of POST /match/{kind}/{id} with `body` as `role`.
    async fn fix(
        state: &AppState,
        role: &str,
        kind: &str,
        id: &str,
        body: &str,
    ) -> (StatusCode, Value) {
        let token = signed_principal(SECRET, role);
        let req = HttpRequest::builder()
            .method("POST")
            .uri(format!("/api/media/match/{kind}/{id}"))
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        send(state, req).await
    }

    async fn seed_movie(state: &AppState, path: &str, tmdb_id: i64, title: &str) -> i64 {
        let file = seed_media_file(state, path).await;
        sqlx::query(
            "INSERT INTO movies (tmdb_id, title, year, overview, added_at, file_id) \
             VALUES (?, ?, 1999, 'Old overview', '2026-01-01T00:00:00Z', ?)",
        )
        .bind(tmdb_id)
        .bind(title)
        .bind(file)
        .execute(&state.db.pool)
        .await
        .unwrap()
        .last_insert_rowid()
    }

    async fn seed_show(state: &AppState, tmdb_id: i64, title: &str) -> i64 {
        sqlx::query(
            "INSERT INTO shows (tmdb_id, title, norm_title, overview, added_at) \
             VALUES (?, ?, ?, 'Old', '2026-01-01T00:00:00Z')",
        )
        .bind(tmdb_id)
        .bind(title)
        .bind(crate::filename::normalize_show_name(title))
        .execute(&state.db.pool)
        .await
        .unwrap()
        .last_insert_rowid()
    }

    async fn seed_episode(state: &AppState, show: i64, path: &str, n: i64, title: &str) -> i64 {
        let file = seed_media_file(state, path).await;
        sqlx::query(
            "INSERT INTO episodes (show_id, season, episode, title, file_id) VALUES (?, 1, ?, ?, ?)",
        )
        .bind(show)
        .bind(n)
        .bind(title)
        .bind(file)
        .execute(&state.db.pool)
        .await
        .unwrap()
        .last_insert_rowid()
    }

    async fn watch(state: &AppState, sub: &str, kind: &str, id: i64, position: i64) {
        sqlx::query(
            "INSERT INTO media_watch_state (sub, media_kind, media_id, position_secs, watched_at) \
             VALUES (?, ?, ?, ?, '2026-01-01T00:00:00Z')",
        )
        .bind(sub)
        .bind(kind)
        .bind(id)
        .bind(position)
        .execute(&state.db.pool)
        .await
        .unwrap();
    }

    async fn watch_rows(state: &AppState, kind: &str, id: i64) -> Vec<(String, i64)> {
        sqlx::query_as(
            "SELECT sub, position_secs FROM media_watch_state \
             WHERE media_kind = ? AND media_id = ? ORDER BY sub",
        )
        .bind(kind)
        .bind(id)
        .fetch_all(&state.db.pool)
        .await
        .unwrap()
    }

    /// `(tmdb_id, title, overview, match_locked)` of movie `id`.
    async fn movie(
        state: &AppState,
        id: i64,
    ) -> Option<(Option<i64>, String, Option<String>, i64)> {
        sqlx::query_as("SELECT tmdb_id, title, overview, match_locked FROM movies WHERE id = ?")
            .bind(id)
            .fetch_optional(&state.db.pool)
            .await
            .unwrap()
    }

    /// `(tmdb_id, title, match_locked)` of show `id`.
    async fn show(state: &AppState, id: i64) -> Option<(Option<i64>, String, i64)> {
        sqlx::query_as("SELECT tmdb_id, title, match_locked FROM shows WHERE id = ?")
            .bind(id)
            .fetch_optional(&state.db.pool)
            .await
            .unwrap()
    }

    async fn episode_titles(state: &AppState, show: i64) -> Vec<(i64, Option<String>)> {
        sqlx::query_as("SELECT episode, title FROM episodes WHERE show_id = ? ORDER BY episode")
            .bind(show)
            .fetch_all(&state.db.pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn candidates_list_tmdb_order_and_mark_the_current_match() {
        let stub = StubServer::start(|path| {
            if path.starts_with("/3/search/movie") {
                let mut results = vec![
                    json!({"id":604,"title":"The Matrix Reloaded","release_date":"2003-05-15",
                           "overview":"Neo fights on","poster_path":"/reloaded.jpg"}),
                    json!({"id":603,"title":"The Matrix","release_date":"1999-03-30",
                           "overview":""}),
                ];
                for id in 700..710 {
                    results.push(json!({"id":id,"title":format!("Matrix {id}")}));
                }
                return (200, json!({ "results": results }).to_string());
            }
            if path.starts_with("/3/search/tv") {
                return (
                    200,
                    r#"{"results":[{"id":1399,"name":"Game of Thrones","first_air_date":"2011-04-17"}]}"#
                        .into(),
                );
            }
            (404, "{}".into())
        });
        let state = state_on(&stub).await;
        let id = seed_movie(
            &state,
            "/lib/movies/The Matrix (1999)/The Matrix (1999).mkv",
            603,
            "The Matrix",
        )
        .await;

        let (status, body) =
            candidates(&state, "admin", "movie", &id.to_string(), "?year=1999").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let items = body["items"].as_array().unwrap();
        assert_eq!(items.len(), 10, "at most ten");
        assert_eq!(
            items[0],
            json!({"tmdb_id":604,"title":"The Matrix Reloaded","year":2003,
                   "overview":"Neo fights on","poster_path":"/reloaded.jpg","current":false})
        );
        assert_eq!(
            items[1],
            json!({"tmdb_id":603,"title":"The Matrix","year":1999,
                   "overview":null,"poster_path":null,"current":true})
        );
        assert_eq!(items[2]["tmdb_id"], 700);
        assert_eq!(items[2]["year"], Value::Null);
        // The stored title is the default query; the year narrows it.
        let hit = stub.hits().pop().unwrap();
        assert!(
            hit.contains("query=The+Matrix") || hit.contains("query=The%20Matrix"),
            "{hit}"
        );
        assert!(hit.contains("primary_release_year=1999"), "{hit}");

        let (status, _) =
            candidates(&state, "admin", "movie", &id.to_string(), "?q=Reloaded").await;
        assert_eq!(status, StatusCode::OK);
        let hit = stub.hits().pop().unwrap();
        assert!(
            hit.contains("query=Reloaded") && !hit.contains("year"),
            "{hit}"
        );

        let show = seed_show(&state, 1399, "Game of Thrones").await;
        let (status, body) = candidates(&state, "admin", "show", &show.to_string(), "").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body["items"],
            json!([{"tmdb_id":1399,"title":"Game of Thrones","year":2011,
                    "overview":null,"poster_path":null,"current":true}])
        );
    }

    #[tokio::test]
    async fn non_admin_is_refused_and_nothing_is_asked_or_written() {
        let stub = tmdb_stub();
        let state = state_on(&stub).await;
        let id = seed_movie(&state, "/lib/m/The Matrix (1999).mkv", 603, "The Matrix").await;
        let (status, body) = candidates(&state, "user", "movie", &id.to_string(), "").await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["error"], "admin role required");
        let (status, _) = fix(
            &state,
            "user",
            "movie",
            &id.to_string(),
            r#"{"tmdb_id":604}"#,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(stub.total_hits(), 0);
        assert_eq!(
            movie(&state, id).await,
            Some((
                Some(603),
                "The Matrix".into(),
                Some("Old overview".into()),
                0
            ))
        );
    }

    #[tokio::test]
    async fn bad_requests_unknown_ids_and_a_running_scan() {
        let stub = tmdb_stub();
        let state = state_on(&stub).await;
        let id = seed_movie(&state, "/lib/m/The Matrix (1999).mkv", 603, "The Matrix").await;
        let id = id.to_string();
        let ok = r#"{"tmdb_id":604}"#;
        assert_eq!(
            candidates(&state, "admin", "movie", "999", "").await.0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            candidates(&state, "admin", "show", "999", "").await.0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            candidates(&state, "admin", "episode", &id, "").await.0,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            fix(&state, "admin", "movie", "999", ok).await.0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            fix(&state, "admin", "show", "999", ok).await.0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            fix(&state, "admin", "episode", &id, ok).await.0,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            fix(&state, "admin", "movie", "abc", ok).await.0,
            StatusCode::BAD_REQUEST
        );
        for bad in [
            "",
            "{}",
            r#"{"tmdb_id":"604"}"#,
            r#"{"tmdb_id":0}"#,
            r#"{"tmdb_id":-3}"#,
            "[604]",
        ] {
            let (status, body) = fix(&state, "admin", "movie", &id, bad).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}: {body}");
        }
        // TMDB has no such title.
        let (status, _) = fix(&state, "admin", "movie", &id, r#"{"tmdb_id":999999}"#).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(!state.scanning.load(Ordering::SeqCst), "slot released");

        state.scanning.store(true, Ordering::SeqCst);
        let (status, body) = fix(&state, "admin", "movie", &id, ok).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body, json!({ "status": "scan_running" }));
        assert!(
            state.scanning.load(Ordering::SeqCst),
            "the scan keeps its slot"
        );
        assert_eq!(
            movie(&state, id.parse().unwrap()).await.map(|m| (m.0, m.3)),
            Some((Some(603), 0))
        );
    }

    #[tokio::test]
    async fn a_movie_rebinds_to_the_picked_title_and_locks() {
        let stub = tmdb_stub();
        let state = state_on(&stub).await;
        let id = seed_movie(
            &state,
            "/lib/m/The Matrix (1999)/The Matrix (1999).mkv",
            603,
            "The Matrix",
        )
        .await;
        let (status, body) = fix(
            &state,
            "admin",
            "movie",
            &id.to_string(),
            r#"{"tmdb_id":604}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body,
            json!({"kind":"movie","id":id,"title":"The Matrix Reloaded","changed":true})
        );
        assert_eq!(
            movie(&state, id).await,
            Some((
                Some(604),
                "The Matrix Reloaded".into(),
                Some("Neo fights on".into()),
                1
            ))
        );
        let year: Option<i64> = sqlx::query_scalar("SELECT year FROM movies WHERE id = ?")
            .bind(id)
            .fetch_one(&state.db.pool)
            .await
            .unwrap();
        assert_eq!(year, Some(2003));
        assert!(!state.scanning.load(Ordering::SeqCst), "slot released");
        // Binding it again to what it holds changes nothing.
        let (status, body) = fix(
            &state,
            "admin",
            "movie",
            &id.to_string(),
            r#"{"tmdb_id":604}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["changed"], false);
    }

    // The fix outlives the scan: unchanged (the backfill), changed (the
    // index) and a second rip beside it all stay on the picked film.
    #[tokio::test]
    #[cfg(unix)]
    async fn a_scan_after_a_locked_rebind_does_not_move_it_back() {
        let stub = tmdb_stub();
        let state = state_on(&stub).await;
        let probe_dir = tempfile::tempdir().unwrap();
        let probe = crate::probe::write_echoing_stub_path(probe_dir.path());
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("The Matrix (1999)");
        std::fs::create_dir_all(&folder).unwrap();
        let file = folder.join("The Matrix (1999).mkv");
        std::fs::write(&file, b"x").unwrap();
        let roots = vec![crate::config::LibraryRoot {
            path: root.path().to_path_buf(),
            kind: crate::filename::RootKind::Movies,
        }];
        let scan = || async {
            crate::scanner::scan_once_with_probe_bin(
                &state.db,
                &roots,
                &state.tmdb,
                probe.to_str().unwrap(),
            )
            .await
            .unwrap()
        };
        scan().await;
        let id: i64 = sqlx::query_scalar("SELECT id FROM movies WHERE tmdb_id = 603")
            .fetch_one(&state.db.pool)
            .await
            .unwrap();
        let (status, body) = fix(
            &state,
            "admin",
            "movie",
            &id.to_string(),
            r#"{"tmdb_id":604}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let searches = stub.hit_count_containing("/search/");
        let rows = || async {
            sqlx::query_as::<_, (i64, Option<i64>, String, i64)>(
                "SELECT id, tmdb_id, title, match_locked FROM movies ORDER BY id",
            )
            .fetch_all(&state.db.pool)
            .await
            .unwrap()
        };
        let bound = vec![(id, Some(604), "The Matrix Reloaded".to_string(), 1)];

        scan().await;
        assert_eq!(rows().await, bound, "unchanged file");
        std::fs::write(&file, b"changed").unwrap();
        std::fs::write(folder.join("The Matrix (1999) Bluray-2160p.mkv"), b"y").unwrap();
        scan().await;
        assert_eq!(rows().await, bound, "changed file and a second rip");
        scan().await;
        assert_eq!(rows().await, bound, "steady");
        assert_eq!(
            stub.hit_count_containing("/search/"),
            searches,
            "nothing of the bound film is searched again"
        );
    }

    /// `(path, tmdb_id)` of every override of `kind`, by path.
    async fn overrides(state: &AppState, kind: &str) -> Vec<(String, i64)> {
        sqlx::query_as("SELECT path, tmdb_id FROM match_overrides WHERE kind = ? ORDER BY path")
            .bind(kind)
            .fetch_all(&state.db.pool)
            .await
            .unwrap()
    }

    /// The path of the file movie `id` plays.
    async fn movie_path(state: &AppState, id: i64) -> Option<String> {
        sqlx::query_scalar(
            "SELECT f.path FROM movies m JOIN media_files f ON f.id = m.file_id WHERE m.id = ?",
        )
        .bind(id)
        .fetch_optional(&state.db.pool)
        .await
        .unwrap()
    }

    /// `(id, tmdb_id, title, match_locked)` of every movie row.
    async fn movie_rows(state: &AppState) -> Vec<(i64, Option<i64>, String, i64)> {
        sqlx::query_as("SELECT id, tmdb_id, title, match_locked FROM movies ORDER BY id")
            .fetch_all(&state.db.pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_merge_keeps_the_better_file_and_binds_the_other_by_its_path() {
        const ASKED: &str = "/lib/m/The Matrix (1999)/The Matrix (1999).mkv";
        const HELD: &str = "/lib/m/Reloaded/Reloaded.mkv";
        // (height, size, seconds) of the asked row's file and the held
        // row's, and the file the survivor plays.
        let cases = [
            ((1080, 1_000_000, 3600), (2160, 1_000_000, 3600), HELD),
            ((2160, 1_000_000, 3600), (1080, 1_000_000, 3600), ASKED),
            // One resolution: the higher bitrate, though smaller.
            ((1080, 1_500_000, 3600), (1080, 1_000_000, 1800), HELD),
            // One resolution and bitrate: the larger file.
            ((1080, 2_000_000, 7200), (1080, 1_000_000, 3600), ASKED),
        ];
        for (asked_q, held_q, kept) in cases {
            let stub = tmdb_stub();
            let state = state_on(&stub).await;
            let asked = seed_movie(&state, ASKED, 603, "The Matrix").await;
            let held = seed_movie(&state, HELD, 604, "The Matrix Reloaded").await;
            for (path, (height, size, secs)) in [(ASKED, asked_q), (HELD, held_q)] {
                sqlx::query(
                    "UPDATE media_files SET video_height = ?, size_bytes = ?, duration_secs = ? \
                     WHERE path = ?",
                )
                .bind(height)
                .bind(size)
                .bind(secs)
                .bind(path)
                .execute(&state.db.pool)
                .await
                .unwrap();
            }
            let (status, body) = fix(
                &state,
                "admin",
                "movie",
                &asked.to_string(),
                r#"{"tmdb_id":604}"#,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["id"], held);
            assert_eq!(
                movie_path(&state, held).await.as_deref(),
                Some(kept),
                "{asked_q:?} against {held_q:?}"
            );
            assert_eq!(movie(&state, asked).await, None);
            // Both files are the picked film's by their paths; the one the
            // survivor does not play stays indexed with no row.
            assert_eq!(
                overrides(&state, "movie").await,
                vec![(HELD.to_string(), 604), (ASKED.to_string(), 604)]
            );
            let files: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM media_files")
                .fetch_one(&state.db.pool)
                .await
                .unwrap();
            assert_eq!(files, 2);
        }
    }

    /// A real scan of `root` (a movies root) with the echoing probe stub.
    #[cfg(unix)]
    async fn scan_movies(state: &AppState, root: &std::path::Path, probe: &std::path::Path) {
        let roots = vec![crate::config::LibraryRoot {
            path: root.to_path_buf(),
            kind: crate::filename::RootKind::Movies,
        }];
        crate::scanner::scan_once_with_probe_bin(
            &state.db,
            &roots,
            &state.tmdb,
            probe.to_str().unwrap(),
        )
        .await
        .unwrap();
    }

    // The film merged away is not searched back: its file, left without a
    // row because the survivor's own copy was better, is bound by its path.
    #[tokio::test]
    #[cfg(unix)]
    async fn after_a_merge_a_scan_does_not_recreate_the_wrong_film() {
        let stub = StubServer::start(|path| {
            if path.starts_with("/3/search/movie") {
                let found = if path.contains("Reloaded") {
                    r#"{"results":[{"id":604,"title":"The Matrix Reloaded","release_date":"2003-05-15"}]}"#
                } else {
                    r#"{"results":[{"id":603,"title":"The Matrix","release_date":"1999-03-30"}]}"#
                };
                return (200, found.into());
            }
            answer(
                &[("/3/movie/603", MATRIX), ("/3/movie/604", RELOADED)],
                path,
            )
        });
        let state = state_on(&stub).await;
        let probe_dir = tempfile::tempdir().unwrap();
        let probe = crate::probe::write_echoing_stub_path(probe_dir.path());
        let root = tempfile::tempdir().unwrap();
        let wrong = root.path().join("The Matrix (1999)/The Matrix (1999).mkv");
        let right = root
            .path()
            .join("The Matrix Reloaded (2003)/The Matrix Reloaded (2003).mkv");
        for (file, body) in [(&wrong, &b"x"[..]), (&right, &b"a larger, better copy"[..])] {
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, body).unwrap();
        }
        scan_movies(&state, root.path(), &probe).await;
        let id_of = |tmdb_id: i64| {
            let pool = state.db.pool.clone();
            async move {
                sqlx::query_scalar::<_, i64>("SELECT id FROM movies WHERE tmdb_id = ?")
                    .bind(tmdb_id)
                    .fetch_one(&pool)
                    .await
                    .unwrap()
            }
        };
        let (asked, held) = (id_of(603).await, id_of(604).await);
        let (status, body) = fix(
            &state,
            "admin",
            "movie",
            &asked.to_string(),
            r#"{"tmdb_id":604}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["id"], held);
        let right = right.to_str().unwrap().to_string();
        assert_eq!(movie_path(&state, held).await, Some(right.clone()));
        let searches = stub.hit_count_containing("/search/");
        let bound = vec![(held, Some(604), "The Matrix Reloaded".to_string(), 1)];

        scan_movies(&state, root.path(), &probe).await;
        assert_eq!(movie_rows(&state).await, bound, "unchanged files");
        std::fs::write(&wrong, b"changed").unwrap();
        scan_movies(&state, root.path(), &probe).await;
        assert_eq!(movie_rows(&state).await, bound, "the row-less file changed");
        scan_movies(&state, root.path(), &probe).await;
        assert_eq!(movie_rows(&state).await, bound, "steady");
        assert_eq!(movie_path(&state, held).await, Some(right));
        assert_eq!(
            stub.hit_count_containing("/search/"),
            searches,
            "{:?}",
            stub.hits()
        );
    }

    // A lock dies with its row; the override does not.
    #[tokio::test]
    #[cfg(unix)]
    async fn a_pruned_locked_movie_comes_back_on_its_override_unsearched() {
        let stub = tmdb_stub();
        let state = state_on(&stub).await;
        let probe_dir = tempfile::tempdir().unwrap();
        let probe = crate::probe::write_echoing_stub_path(probe_dir.path());
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("The Matrix (1999)");
        std::fs::create_dir_all(&folder).unwrap();
        let file = folder.join("The Matrix (1999).mkv");
        std::fs::write(&file, b"x").unwrap();
        scan_movies(&state, root.path(), &probe).await;
        let id: i64 = sqlx::query_scalar("SELECT id FROM movies WHERE tmdb_id = 603")
            .fetch_one(&state.db.pool)
            .await
            .unwrap();
        let (status, body) = fix(
            &state,
            "admin",
            "movie",
            &id.to_string(),
            r#"{"tmdb_id":604}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let searches = stub.hit_count_containing("/search/");

        // This is an intentional removal of the last file, not a lost mount.
        std::fs::write(root.path().join(".emerald-prune-missing"), "").unwrap();
        std::fs::remove_file(&file).unwrap();
        scan_movies(&state, root.path(), &probe).await;
        assert_eq!(movie_rows(&state).await, vec![]);
        let path = file.to_str().unwrap().to_string();
        assert_eq!(overrides(&state, "movie").await, vec![(path, 604)]);
        // And downloads it again to the same path.
        let fetches = stub.hit_count_containing("/3/movie/604");
        std::fs::write(&file, b"y").unwrap();
        scan_movies(&state, root.path(), &probe).await;
        let rows = movie_rows(&state).await;
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(
            (rows[0].1, rows[0].2.as_str(), rows[0].3),
            (Some(604), "The Matrix Reloaded", 1)
        );
        assert_eq!(
            stub.hit_count_containing("/search/"),
            searches,
            "no search: {:?}",
            stub.hits()
        );
        assert!(stub.hit_count_containing("/3/movie/604") > fetches);
        scan_movies(&state, root.path(), &probe).await;
        assert_eq!(movie_rows(&state).await, rows, "steady");
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn fixing_twice_ends_on_the_second_pick_and_the_scan_keeps_it() {
        let stub = tmdb_stub();
        let state = state_on(&stub).await;
        let probe_dir = tempfile::tempdir().unwrap();
        let probe = crate::probe::write_echoing_stub_path(probe_dir.path());
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("The Matrix (1999)");
        std::fs::create_dir_all(&folder).unwrap();
        let file = folder.join("The Matrix (1999).mkv");
        std::fs::write(&file, b"x").unwrap();
        scan_movies(&state, root.path(), &probe).await;
        let id: i64 = sqlx::query_scalar("SELECT id FROM movies WHERE tmdb_id = 603")
            .fetch_one(&state.db.pool)
            .await
            .unwrap();
        // Reloaded, then back to the film it was.
        for to in [604, 603] {
            let (status, body) = fix(
                &state,
                "admin",
                "movie",
                &id.to_string(),
                &format!(r#"{{"tmdb_id":{to}}}"#),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
        }
        let path = file.to_str().unwrap().to_string();
        assert_eq!(overrides(&state, "movie").await, vec![(path, 603)]);
        let searches = stub.hit_count_containing("/search/");
        let back = vec![(id, Some(603), "The Matrix".to_string(), 1)];
        assert_eq!(movie_rows(&state).await, back);

        std::fs::write(&file, b"changed").unwrap();
        scan_movies(&state, root.path(), &probe).await;
        assert_eq!(movie_rows(&state).await, back, "changed file");
        // Gone and back at its path: the override decides, so a stale one
        // would bring Reloaded back. Confirm intentional last-file removal.
        std::fs::write(root.path().join(".emerald-prune-missing"), "").unwrap();
        std::fs::remove_file(&file).unwrap();
        scan_movies(&state, root.path(), &probe).await;
        assert_eq!(movie_rows(&state).await, vec![]);
        std::fs::write(&file, b"y").unwrap();
        scan_movies(&state, root.path(), &probe).await;
        let rows = movie_rows(&state).await;
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(
            (rows[0].1, rows[0].2.as_str(), rows[0].3),
            (Some(603), "The Matrix", 1)
        );
        assert_eq!(stub.hit_count_containing("/search/"), searches);
    }

    #[tokio::test]
    async fn a_show_rebind_retitles_its_episodes() {
        let stub = tmdb_stub();
        let state = state_on(&stub).await;
        let id = seed_show(&state, 1399, "Game of Thrones").await;
        for (n, title) in [(1, "Winter Is Coming"), (2, "The Kingsroad")] {
            seed_episode(
                &state,
                id,
                &format!("/lib/tv/Game of Thrones/Season 01/Game of Thrones - S01E0{n}.mkv"),
                n,
                title,
            )
            .await;
        }
        let (status, body) = fix(
            &state,
            "admin",
            "show",
            &id.to_string(),
            r#"{"tmdb_id":94997}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body,
            json!({"kind":"show","id":id,"title":"House of the Dragon","changed":true,
                   "episodes_updated":2})
        );
        assert_eq!(
            show(&state, id).await,
            Some((Some(94997), "House of the Dragon".into(), 1))
        );
        assert_eq!(
            episode_titles(&state, id).await,
            vec![
                (1, Some("The Heirs of the Dragon".into())),
                (2, Some("The Rogue Prince".into()))
            ]
        );
        // The files still find the row by their names.
        let key: String = sqlx::query_scalar("SELECT norm_title FROM shows WHERE id = ?")
            .bind(id)
            .fetch_one(&state.db.pool)
            .await
            .unwrap();
        assert_eq!(key, crate::filename::normalize_show_name("Game of Thrones"));
    }

    #[tokio::test]
    async fn binding_a_movie_to_a_held_id_merges_and_keeps_watch_state() {
        let stub = tmdb_stub();
        let state = state_on(&stub).await;
        let asked = seed_movie(
            &state,
            "/lib/m/The Matrix (1999)/The Matrix (1999).mkv",
            603,
            "The Matrix",
        )
        .await;
        let held = seed_movie(
            &state,
            "/lib/m/Reloaded/Reloaded.mkv",
            604,
            "The Matrix Reloaded",
        )
        .await;
        let asked_file: i64 = sqlx::query_scalar("SELECT file_id FROM movies WHERE id = ?")
            .bind(asked)
            .fetch_one(&state.db.pool)
            .await
            .unwrap();
        watch(&state, "plex:a", "movie", asked, 100).await;
        watch(&state, "plex:b", "movie", held, 200).await;
        watch(&state, "plex:c", "movie", asked, 300).await;
        watch(&state, "plex:c", "movie", held, 400).await;
        let collection = sqlx::query(
            "INSERT INTO collections (sub, name, created_at, updated_at) VALUES ('plex:a', 'Neo', 't', 't')",
        )
        .execute(&state.db.pool)
        .await
        .unwrap()
        .last_insert_rowid();
        sqlx::query("INSERT INTO collection_items VALUES (?, 'movie', ?, 't')")
            .bind(collection)
            .bind(asked)
            .execute(&state.db.pool)
            .await
            .unwrap();

        let (status, body) = fix(
            &state,
            "admin",
            "movie",
            &asked.to_string(),
            r#"{"tmdb_id":604}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["id"], held, "the row holding the id survives");
        assert_eq!(body["title"], "The Matrix Reloaded");
        assert_eq!(body["changed"], true);
        assert_eq!(movie(&state, asked).await, None);
        assert_eq!(
            movie(&state, held).await.map(|m| (m.0, m.3)),
            Some((Some(604), 1))
        );
        let file: i64 = sqlx::query_scalar("SELECT file_id FROM movies WHERE id = ?")
            .bind(held)
            .fetch_one(&state.db.pool)
            .await
            .unwrap();
        assert_eq!(
            file, asked_file,
            "the survivor plays the file the admin fixed"
        );
        assert_eq!(
            watch_rows(&state, "movie", held).await,
            vec![
                ("plex:a".into(), 100),
                ("plex:b".into(), 200),
                ("plex:c".into(), 400)
            ]
        );
        assert_eq!(watch_rows(&state, "movie", asked).await, vec![]);
        let item: i64 = sqlx::query_scalar(
            "SELECT media_id FROM collection_items WHERE collection_id = ? AND media_kind = 'movie'",
        )
        .bind(collection)
        .fetch_one(&state.db.pool)
        .await
        .unwrap();
        assert_eq!(item, held);
    }

    #[tokio::test]
    async fn binding_a_show_to_a_held_id_merges_and_keeps_watch_state() {
        let stub = tmdb_stub();
        let state = state_on(&stub).await;
        let asked = seed_show(&state, 1399, "Game of Thrones").await;
        let moved = seed_episode(
            &state,
            asked,
            "/lib/tv/Game of Thrones/Season 01/Game of Thrones - S01E01.mkv",
            1,
            "Winter Is Coming",
        )
        .await;
        let held = seed_show(&state, 94997, "House of the Dragon").await;
        seed_episode(
            &state,
            held,
            "/lib/tv/House of the Dragon/Season 01/House of the Dragon - S01E02.mkv",
            2,
            "The Rogue Prince",
        )
        .await;
        watch(&state, "plex:a", "episode", moved, 600).await;

        let (status, body) = fix(
            &state,
            "admin",
            "show",
            &asked.to_string(),
            r#"{"tmdb_id":94997}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["id"], held);
        assert_eq!(body["title"], "House of the Dragon");
        assert_eq!(show(&state, asked).await, None);
        assert_eq!(
            show(&state, held).await.map(|s| (s.0, s.2)),
            Some((Some(94997), 1))
        );
        assert_eq!(
            episode_titles(&state, held).await,
            vec![
                (1, Some("The Heirs of the Dragon".into())),
                (2, Some("The Rogue Prince".into()))
            ]
        );
        let show_of: i64 = sqlx::query_scalar("SELECT show_id FROM episodes WHERE id = ?")
            .bind(moved)
            .fetch_one(&state.db.pool)
            .await
            .unwrap();
        assert_eq!(show_of, held, "the episode row moved with its id");
        assert_eq!(
            watch_rows(&state, "episode", moved).await,
            vec![("plex:a".into(), 600)]
        );
    }

    #[tokio::test]
    async fn a_slow_fix_answers_202_and_still_finishes() {
        let stub = StubServer::start(|path| {
            if path.split('?').next() == Some("/3/movie/604") {
                std::thread::sleep(std::time::Duration::from_millis(2500));
            }
            answer(&[("/3/movie/604", RELOADED)], path)
        });
        let state = state_on(&stub).await;
        let id = seed_movie(&state, "/lib/m/The Matrix (1999).mkv", 603, "The Matrix").await;
        let (status, body) = fix(
            &state,
            "admin",
            "movie",
            &id.to_string(),
            r#"{"tmdb_id":604}"#,
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        assert_eq!(body, json!({"status":"running","kind":"movie","id":id}));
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
        assert_eq!(
            movie(&state, id).await.map(|m| (m.0, m.3)),
            Some((Some(604), 1))
        );
    }

    #[tokio::test]
    async fn a_tmdb_failure_is_502_and_writes_nothing() {
        let stub = StubServer::start(|path| {
            if path.starts_with("/3/tv/94997/season") {
                return (503, "{}".into());
            }
            if path.starts_with("/3/tv/94997") {
                return (200, HOTD.into());
            }
            (502, "{}".into())
        });
        let state = state_on(&stub).await;
        let id = seed_movie(&state, "/lib/m/The Matrix (1999).mkv", 603, "The Matrix").await;
        let before = movie(&state, id).await;
        let (status, body) = fix(
            &state,
            "admin",
            "movie",
            &id.to_string(),
            r#"{"tmdb_id":604}"#,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(body, json!({ "status": "tmdb_unavailable" }));
        assert_eq!(movie(&state, id).await, before);

        let (status, body) = candidates(&state, "admin", "movie", &id.to_string(), "").await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(body, json!({ "status": "tmdb_unavailable" }));

        // The series answers, its episodes do not: still nothing written.
        let show_id = seed_show(&state, 1399, "Game of Thrones").await;
        seed_episode(
            &state,
            show_id,
            "/lib/tv/Game of Thrones/Season 01/Game of Thrones - S01E01.mkv",
            1,
            "Winter Is Coming",
        )
        .await;
        let (status, body) = fix(
            &state,
            "admin",
            "show",
            &show_id.to_string(),
            r#"{"tmdb_id":94997}"#,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(body, json!({ "status": "tmdb_unavailable" }));
        assert_eq!(
            show(&state, show_id).await,
            Some((Some(1399), "Game of Thrones".into(), 0))
        );
        assert_eq!(
            episode_titles(&state, show_id).await,
            vec![(1, Some("Winter Is Coming".into()))]
        );
        assert!(!state.scanning.load(Ordering::SeqCst), "slot released");
    }
}
