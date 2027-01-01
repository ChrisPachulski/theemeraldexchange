//! The writing half of the gateway's Jellyfin import, for the install where
//! the gateway may only read media.db. It matches there and hands each
//! member's history over; this service owns the file, so it makes the backup
//! and does the writing, by `crate::plex_import`'s rules.
//!
//! Both take a service principal, never a member's, not even an admin's: whose
//! history goes to whom is checked by the gateway's own route. The work runs
//! on a task of its own, so a caller that hangs up cannot cut a backup short.

use std::path::Path as FsPath;

use super::*;
use crate::plex_import::{Handover, WatchChanges};

const BACKUP_PREFIX: &str = "pre-jellyfin-import";
const BACKUPS_KEPT: usize = 5;
/// About a hundred bytes a title: some 300,000 watched ones.
pub(super) const IMPORT_BODY_LIMIT: usize = 32 * 1024 * 1024;

fn services_only(state: &AppState, claims: &Option<Extension<InternalClaims>>) -> AppResult<()> {
    let service = claims
        .as_ref()
        .is_some_and(|Extension(c)| c.role == "service");
    if state.config.principal_mode != PrincipalMode::Off && !service {
        return Err(AppError::Forbidden("services only".into()));
    }
    Ok(())
}

fn stopped(e: tokio::task::JoinError) -> AppError {
    AppError::Internal(format!("import task: {e}"))
}

/// `POST /api/media/import/backup`: copy media.db to `backups` beside it.
/// The path in the answer is the one this service sees.
pub(super) async fn import_backup(
    State(state): State<AppState>,
    claims: Option<Extension<InternalClaims>>,
) -> AppResult<Json<Value>> {
    services_only(&state, &claims)?;
    let work = tokio::spawn(async move {
        let dir = FsPath::new(&state.config.db_path).with_file_name("backups");
        let mut conn = state.db.pool.acquire().await?;
        let now = chrono::Utc::now();
        crate::backup::snapshot(&mut conn, &dir, BACKUP_PREFIX, BACKUPS_KEPT, now)
            .await
            .map_err(|e| AppError::Internal(format!("import backup: {e}")))
    });
    let file = work.await.map_err(stopped)??;
    Ok(Json(json!({ "backup": file.display().to_string() })))
}

/// `POST /api/media/import/watch`: write one member's history, all of it or
/// none. Sending it again changes nothing.
pub(super) async fn import_watch(
    State(state): State<AppState>,
    claims: Option<Extension<InternalClaims>>,
    Json(member): Json<Handover>,
) -> AppResult<Json<WatchChanges>> {
    services_only(&state, &claims)?;
    if member.sub.is_empty() {
        return Err(AppError::BadRequest("sub is empty".into()));
    }
    let work = tokio::spawn(async move {
        let mut conn = state.db.pool.acquire().await?;
        Ok::<_, AppError>(member.apply(&mut conn).await?)
    });
    Ok(Json(work.await.map_err(stopped)??))
}

#[cfg(test)]
mod tests {
    use super::super::testsupport::{signed_principal, test_state_enforce};
    use super::*;
    use axum::body::Body;
    use axum::http::Request as HttpRequest;

    const SECRET: &str = "test-import-secret";
    const BACKUP: &str = "/api/media/import/backup";
    const WATCH: &str = "/api/media/import/watch";

    async fn ask(state: &AppState, path: &str, role: &str, body: &Value) -> (StatusCode, Value) {
        let token = signed_principal(SECRET, role);
        let req = HttpRequest::post(path)
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let resp = crate::build_router(state.clone())
            .oneshot(req)
            .await
            .unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn watched(state: &AppState) -> Vec<(String, String, i64, i64, i64)> {
        sqlx::query_as(
            "SELECT sub, media_kind, media_id, position_secs, completed \
             FROM media_watch_state ORDER BY media_id",
        )
        .fetch_all(&state.db.pool)
        .await
        .unwrap()
    }

    fn play(kind: &str, id: i64, done: bool, secs: i64) -> Value {
        json!([kind, id, { "at": 1_790_000_000, "added": null, "done": done, "position_secs": secs }])
    }

    async fn library(state: &AppState) {
        sqlx::raw_sql(
            "INSERT INTO media_files (id, path, size_bytes, mtime, duration_secs, \
             audio_tracks_json, subtitle_tracks_json, scanned_at) \
             VALUES (1, '/m/a.mkv', 1, '0', 100, '[]', '[]', '0'), \
             (2, '/m/b.mkv', 1, '0', 100, '[]', '[]', '0'); \
             INSERT INTO movies (id, title, added_at, file_id) \
             VALUES (1, 'A', '2026-01-01', 1), (2, 'B', '2026-01-01', 2)",
        )
        .execute(&state.db.pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_members_history_is_written_once_and_only_for_the_gateway() {
        let state = test_state_enforce(SECRET).await;
        library(&state).await;
        let mut plays = vec![play("movie", 1, true, 0), play("movie", 2, false, 900)];
        // Titles that are gone are left out, and a long history fits.
        plays.extend((10..30_000).map(|id| play("movie", id, true, 0)));
        let body = json!({ "sub": "local:1", "old_positions": true, "plays": plays });
        assert!(body.to_string().len() > 2 * 1024 * 1024);
        for role in ["user", "admin"] {
            for path in [BACKUP, WATCH] {
                let (status, _) = ask(&state, path, role, &body).await;
                assert_eq!(status, StatusCode::FORBIDDEN, "{role} {path}");
            }
        }
        assert!(watched(&state).await.is_empty());

        let (status, sum) = ask(&state, WATCH, "service", &body).await;
        assert_eq!(status, StatusCode::OK, "{sum}");
        assert_eq!(
            sum,
            json!({ "watched": 1, "resume": 1, "kept": 0, "already": 0, "old_positions": 0 })
        );
        let rows = watched(&state).await;
        let row = |id, secs, done| ("local:1".to_string(), "movie".to_string(), id, secs, done);
        // The position is cut to the file's length, which is read here.
        assert_eq!(rows, [row(1, 0, 1), row(2, 100, 0)]);

        let (_, again) = ask(&state, WATCH, "service", &body).await;
        assert_eq!(
            (&again["watched"], &again["already"]),
            (&json!(0), &json!(2))
        );
        assert_eq!(watched(&state).await, rows);
    }

    #[tokio::test]
    async fn a_failed_write_leaves_nothing_of_that_member() {
        let state = test_state_enforce(SECRET).await;
        library(&state).await;
        sqlx::raw_sql(
            "CREATE TRIGGER full BEFORE INSERT ON media_watch_state WHEN NEW.media_id = 2 \
             BEGIN SELECT RAISE(ABORT, 'disk full'); END",
        )
        .execute(&state.db.pool)
        .await
        .unwrap();
        let plays = [play("movie", 1, true, 0), play("movie", 2, true, 0)];
        let body = json!({ "sub": "local:1", "old_positions": false, "plays": plays });
        let (status, _) = ask(&state, WATCH, "service", &body).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(watched(&state).await.is_empty());
    }

    #[tokio::test]
    async fn a_history_it_cannot_read_whole_is_refused() {
        let state = test_state_enforce(SECRET).await;
        for body in [
            json!({ "sub": "", "old_positions": false, "plays": [] }),
            json!({ "sub": "local:1", "old_positions": false, "plays": [play("show", 1, true, 0)] }),
            json!({ "sub": "local:1", "old_positions": false, "plays": [], "more": 1 }),
        ] {
            let (status, _) = ask(&state, WATCH, "service", &body).await;
            assert!(status.is_client_error(), "{status} {body}");
        }
    }
}
