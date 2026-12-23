//! API errors. Bodies are fixed strings: nothing a client sent, and nothing
//! read from the database, is ever echoed in an error. "Not yours" and "does
//! not exist" are the same variant, so they are the same bytes on the wire.

use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};

#[derive(Debug)]
pub enum ApiError {
    NotFound,
    Unauthorized,
    Forbidden,
    Csrf,
    BadRequest(&'static str),
    Conflict,
    PaymentRequired,
    /// The provider said no; the reason is one of our own words.
    PaymentFailed(&'static str),
    /// It is not known yet whether a payment went through. It is being
    /// finished in the background and will not be charged twice.
    PaymentPending,
    /// No payment provider is configured.
    PaymentsUnavailable,
    /// A billing command that does not apply now. The text is one of the
    /// engine's fixed sentences.
    Refused(String),
    TooLarge,
    TooMany(u64),
    Unavailable,
    Internal,
}

pub type ApiResult<T> = Result<T, ApiError>;

pub fn json_response(status: StatusCode, body: String) -> Response {
    let mut r = (status, body).into_response();
    r.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    r
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        if let ApiError::Refused(why) = &self {
            return json_response(
                StatusCode::CONFLICT,
                serde_json::json!({ "error": "not_possible", "reason": why }).to_string(),
            );
        }
        let (status, code, field) = match self {
            ApiError::Refused(_) => (StatusCode::CONFLICT, "not_possible", None),
            ApiError::PaymentFailed(why) => {
                (StatusCode::PAYMENT_REQUIRED, "payment_failed", Some(why))
            }
            ApiError::PaymentPending => (StatusCode::SERVICE_UNAVAILABLE, "payment_pending", None),
            ApiError::PaymentsUnavailable => (
                StatusCode::SERVICE_UNAVAILABLE,
                "payments_unavailable",
                None,
            ),
            ApiError::NotFound => (StatusCode::NOT_FOUND, "not_found", None),
            ApiError::Unauthorized => (StatusCode::UNAUTHORIZED, "sign_in_required", None),
            ApiError::Forbidden => (StatusCode::FORBIDDEN, "forbidden", None),
            ApiError::Csrf => (StatusCode::FORBIDDEN, "csrf", None),
            ApiError::BadRequest(f) => (StatusCode::BAD_REQUEST, "invalid", Some(f)),
            ApiError::Conflict => (StatusCode::CONFLICT, "conflict", None),
            ApiError::PaymentRequired => (StatusCode::PAYMENT_REQUIRED, "not_entitled", None),
            ApiError::TooLarge => (StatusCode::PAYLOAD_TOO_LARGE, "too_large", None),
            ApiError::TooMany(_) => (StatusCode::TOO_MANY_REQUESTS, "slow_down", None),
            ApiError::Unavailable => (StatusCode::SERVICE_UNAVAILABLE, "unavailable", None),
            ApiError::Internal => (StatusCode::INTERNAL_SERVER_ERROR, "internal", None),
        };
        let body = match field {
            Some(f) => serde_json::json!({ "error": code, "field": f }),
            None => serde_json::json!({ "error": code }),
        };
        let mut r = json_response(status, body.to_string());
        if let ApiError::TooMany(secs) = self
            && let Ok(v) = HeaderValue::from_str(&secs.to_string())
        {
            r.headers_mut().insert(header::RETRY_AFTER, v);
        }
        r
    }
}

impl From<crate::db::DbError> for ApiError {
    fn from(e: crate::db::DbError) -> Self {
        use crate::db::DbError;
        match e {
            DbError::NotFound => ApiError::NotFound,
            DbError::Conflict => ApiError::Conflict,
            DbError::Invalid(f) => ApiError::BadRequest(f),
            DbError::Busy => ApiError::PaymentPending,
            DbError::Billing(err) => {
                tracing::error!(error = %err, "billing state error");
                ApiError::Internal
            }
            DbError::Sqlx(err) => {
                tracing::error!(error = %err, "database error");
                ApiError::Internal
            }
        }
    }
}

impl From<std::io::Error> for ApiError {
    fn from(e: std::io::Error) -> Self {
        tracing::error!(error = %e, "io error");
        ApiError::Internal
    }
}
