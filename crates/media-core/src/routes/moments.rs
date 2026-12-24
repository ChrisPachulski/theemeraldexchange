//! Lines of the library's films and episodes (`crate::moments`).

use super::*;

/// The gateway drops what the member may not see, so it asks for more than
/// it shows.
const MAX_LIMIT: usize = 100;
const QUERY_MAX_CHARS: usize = 500;

#[derive(Debug, Deserialize)]
pub(super) struct MomentQuery {
    query: String,
    limit: Option<usize>,
}

fn store(state: &AppState) -> AppResult<&crate::moments::store::Store> {
    state
        .moments
        .as_ref()
        .ok_or_else(|| AppError::FeatureDisabled("moments (MOMENTS_ENABLED)".into()))
}

/// `POST /api/media/moments/search`: the best moments for a remembered line.
///
/// For the gateway's own `/api/search/moments` only, which applies the
/// member's rating cap: a line is a title's content, and nothing here knows
/// the cap. So it takes a service principal, never a member's, whatever path
/// a request found here. A POST so that the words never stand in a URL.
pub(super) async fn search_moments(
    State(state): State<AppState>,
    claims: Option<Extension<InternalClaims>>,
    Json(q): Json<MomentQuery>,
) -> AppResult<Json<Value>> {
    let service = claims.is_some_and(|Extension(c)| c.role == "service");
    if state.config.principal_mode != PrincipalMode::Off && !service {
        return Err(AppError::Forbidden("services only".into()));
    }
    let store = store(&state)?;
    if q.query.chars().count() > QUERY_MAX_CHARS {
        return Err(AppError::BadRequest("query too long".into()));
    }
    let limit = q.limit.unwrap_or(10).clamp(1, MAX_LIMIT);
    let moments = crate::moments::find(&state, store, &q.query, limit).await?;
    Ok(Json(json!({ "moments": moments })))
}

/// `GET /api/media/moments`: how far the index has got, and how many files
/// have no text subtitles. Admin.
pub(super) async fn moments_status(
    State(state): State<AppState>,
    claims: Option<Extension<InternalClaims>>,
) -> AppResult<Json<Value>> {
    let claims = claims.map(|Extension(c)| c);
    require_admin(&claims, &state.config.principal_mode)?;
    Ok(Json(crate::moments::status(&state, store(&state)?).await?))
}

#[cfg(test)]
mod tests {
    use super::super::testsupport::{signed_principal, test_state_enforce};
    use super::*;
    use axum::body::Body;

    const SECRET: &str = "moments-test-secret-0123456789abcdef";

    async fn ask(state: &AppState, method: &str, path: &str, role: &str) -> (StatusCode, Value) {
        let request = axum::http::Request::builder()
            .method(method)
            .uri(path)
            .header(
                "authorization",
                format!("Bearer {}", signed_principal(SECRET, role)),
            )
            .header("content-type", "application/json")
            .body(Body::from(r#"{"query":"never tell me the odds"}"#))
            .unwrap();
        let response = router(state.clone()).oneshot(request).await.unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
    }

    #[tokio::test]
    async fn lines_are_for_the_gateway_and_progress_for_admins() {
        const SEARCH: &str = "/api/media/moments/search";
        const STATUS: &str = "/api/media/moments";
        let mut state = test_state_enforce(SECRET).await;
        let (status, _) = ask(&state, "POST", SEARCH, "service").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "off by default");

        state.moments = Some(crate::moments::store::Store::open_memory().await.unwrap());
        for member in ["user", "admin"] {
            let (status, _) = ask(&state, "POST", SEARCH, member).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{member}");
        }
        assert_eq!(
            ask(&state, "POST", SEARCH, "service").await,
            (StatusCode::OK, json!({ "moments": [] }))
        );
        let (status, _) = ask(&state, "GET", STATUS, "user").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(
            ask(&state, "GET", STATUS, "admin").await,
            (
                StatusCode::OK,
                json!({ "files": 0, "pending": 0, "by_status": {} })
            )
        );
    }
}
