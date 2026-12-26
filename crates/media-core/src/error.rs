use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::json;

#[derive(Debug, thiserror::Error)]
pub enum AppError {
    #[error("not found")]
    NotFound,
    #[error("unauthorized: {0}")]
    Unauthorized(String),
    /// Authenticated, but not allowed to act on this resource (wrong owner).
    #[error("forbidden: {0}")]
    Forbidden(String),
    #[error("bad request: {0}")]
    BadRequest(String),
    /// Valid, but not in the resource's current state.
    #[error("conflict: {0}")]
    Conflict(String),
    #[error("transcoder required")]
    TranscoderRequired,
    #[error("transcode_planning_timeout")]
    TranscodePlanningTimeout,
    #[error("dolby_vision_unsupported")]
    DolbyVisionUnsupported,
    /// All direct-play stream slots are in use (§7-2 concurrency cap). Kept
    /// distinct from [`AppError::TranscoderRequired`] so clients/ops can tell
    /// "back off and retry, the server is at capacity" from "this file needs
    /// an offline transcoder" — both are 503, but conflating them made a
    /// busy server look like an M4 outage.
    #[error("stream_slots_exhausted")]
    StreamSlotsExhausted,
    /// An optional feature (subtitle download, Whisper transcription) whose
    /// prerequisite env (API key / binary) is not configured. 503 with the
    /// feature named so the client can explain what to wire up.
    #[error("feature_disabled: {0}")]
    FeatureDisabled(String),
    #[error(transparent)]
    Db(#[from] sqlx::Error),
    /// A source file that exists but cannot be decoded (HEIC, corrupt).
    #[error("unsupported media: {0}")]
    Unsupported(String),
    /// An upstream origin failed or answered with something refused.
    #[error("upstream: {0}")]
    Upstream(String),
    #[error("{0}")]
    Internal(String),
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let (status, msg) = match &self {
            AppError::NotFound => (StatusCode::NOT_FOUND, self.to_string()),
            AppError::Unauthorized(_) => (StatusCode::UNAUTHORIZED, self.to_string()),
            AppError::Forbidden(_) => (StatusCode::FORBIDDEN, self.to_string()),
            AppError::BadRequest(_) => (StatusCode::BAD_REQUEST, self.to_string()),
            AppError::Conflict(_) => (StatusCode::CONFLICT, self.to_string()),
            // M3-only deployments have no transcoder: a file that needs one
            // is 503 per §3.5, telling the client to back off (M4 offline).
            AppError::TranscoderRequired => (
                StatusCode::SERVICE_UNAVAILABLE,
                "transcoder required (M4 offline)".to_string(),
            ),
            AppError::TranscodePlanningTimeout => (StatusCode::GATEWAY_TIMEOUT, self.to_string()),
            AppError::DolbyVisionUnsupported => {
                (StatusCode::UNSUPPORTED_MEDIA_TYPE, self.to_string())
            }
            // Distinct machine-readable code (verified unmatched by the Hono
            // proxy/SPA, which pass 503 bodies through opaquely) so capacity
            // exhaustion is distinguishable from a transcoder outage in logs
            // and client error handling.
            AppError::StreamSlotsExhausted => (
                StatusCode::SERVICE_UNAVAILABLE,
                "stream_slots_exhausted".to_string(),
            ),
            AppError::FeatureDisabled(_) => (StatusCode::SERVICE_UNAVAILABLE, self.to_string()),
            AppError::Unsupported(_) => (StatusCode::UNSUPPORTED_MEDIA_TYPE, self.to_string()),
            AppError::Upstream(_) => (StatusCode::BAD_GATEWAY, self.to_string()),
            AppError::Db(e) => {
                tracing::error!("db error: {e}");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal error".to_string(),
                )
            }
            AppError::Internal(m) => {
                tracing::error!("internal error: {m}");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal error".to_string(),
                )
            }
        };
        (status, Json(json!({ "error": msg }))).into_response()
    }
}

pub type AppResult<T> = Result<T, AppError>;
