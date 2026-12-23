//! The storefront, tenant admin and operator pages, embedded in the binary.
//! The HTML is static: no tenant data is ever written into markup on the
//! server. The pages fetch JSON and render it with `textContent` only.

use crate::error::ApiError;
use crate::tenancy::HostCtx;
use axum::Extension;
use axum::extract::Path;
use axum::http::{HeaderValue, header};
use axum::response::{IntoResponse, Response};

const INDEX_HTML: &str = include_str!("../assets/index.html");
const ADMIN_HTML: &str = include_str!("../assets/admin.html");
const OPERATOR_HTML: &str = include_str!("../assets/operator.html");
const APP_CSS: &str = include_str!("../assets/app.css");
const APP_JS: &str = include_str!("../assets/app.js");
const COMMON_JS: &str = include_str!("../assets/common.js");
const ADMIN_JS: &str = include_str!("../assets/admin.js");
const MOVE_JS: &str = include_str!("../assets/move.js");
const OPERATOR_JS: &str = include_str!("../assets/operator.js");
const HLS_JS: &str = include_str!("../assets/vendor/hls.light.min.js");

fn page(body: &'static str) -> Response {
    ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], body).into_response()
}

pub async fn index(Extension(ctx): Extension<HostCtx>) -> Result<Response, ApiError> {
    match ctx {
        HostCtx::Platform => Ok(page(OPERATOR_HTML)),
        HostCtx::Tenant(_) => Ok(page(INDEX_HTML)),
        HostCtx::Suspended => Err(ApiError::Unavailable),
        HostCtx::Unknown => Err(ApiError::NotFound),
    }
}

pub async fn admin_page(Extension(ctx): Extension<HostCtx>) -> Result<Response, ApiError> {
    match ctx {
        HostCtx::Tenant(_) => Ok(page(ADMIN_HTML)),
        HostCtx::Suspended => Err(ApiError::Unavailable),
        _ => Err(ApiError::NotFound),
    }
}

pub async fn asset(
    Extension(ctx): Extension<HostCtx>,
    Path(file): Path<String>,
) -> Result<Response, ApiError> {
    if matches!(ctx, HostCtx::Unknown) {
        return Err(ApiError::NotFound);
    }
    let (body, ctype) = match file.as_str() {
        "app.css" => (APP_CSS, "text/css; charset=utf-8"),
        "app.js" => (APP_JS, "text/javascript; charset=utf-8"),
        "common.js" => (COMMON_JS, "text/javascript; charset=utf-8"),
        "admin.js" => (ADMIN_JS, "text/javascript; charset=utf-8"),
        "move.js" => (MOVE_JS, "text/javascript; charset=utf-8"),
        "operator.js" => (OPERATOR_JS, "text/javascript; charset=utf-8"),
        "hls.js" => (HLS_JS, "text/javascript; charset=utf-8"),
        _ => return Err(ApiError::NotFound),
    };
    let mut res = ([(header::CONTENT_TYPE, ctype)], body).into_response();
    res.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=300"),
    );
    Ok(res)
}
