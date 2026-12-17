//! Theme tunes: GET /theme/show/{id} serves `<data>/themes/{id}.mp3`, where
//! `scripts/sync-plex-themes.sh` puts them. A show without one is a 404.

use super::*;

pub(super) async fn show_theme(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> AppResult<axum::response::Response> {
    // Read whole: a tune is about half a megabyte.
    let bytes = tokio::fs::read(state.config.themes_dir.join(format!("{id}.mp3")))
        .await
        .map_err(|_| AppError::NotFound)?;
    Ok((
        [
            (axum::http::header::CONTENT_TYPE, "audio/mpeg"),
            (axum::http::header::CACHE_CONTROL, "private, max-age=604800"),
        ],
        bytes,
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::testsupport::*;

    use std::sync::Arc;
    use tower::ServiceExt;

    #[tokio::test]
    async fn serves_a_shows_tune_and_404s_without_one() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("7.mp3"), b"tune").unwrap();
        let base = test_state().await;
        let mut config = (*base.config).clone();
        config.themes_dir = tmp.path().to_path_buf();
        let app = crate::build_router(AppState {
            config: Arc::new(config),
            ..base
        });
        let get = |path: &'static str| app.clone().oneshot(req("GET", path));

        let found = get("/api/media/theme/show/7").await.unwrap();
        assert_eq!(found.status(), StatusCode::OK);
        assert_eq!(found.headers()["content-type"], "audio/mpeg");
        let body = axum::body::to_bytes(found.into_body(), 64).await.unwrap();
        assert_eq!(&body[..], b"tune");

        let none = get("/api/media/theme/show/8").await.unwrap();
        assert_eq!(none.status(), StatusCode::NOT_FOUND);
        let escape = get("/api/media/theme/show/..%2F7").await.unwrap();
        assert_eq!(escape.status(), StatusCode::BAD_REQUEST);
    }
}
