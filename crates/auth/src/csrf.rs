//! CSRF defense as axum layers. Port of middleware/csrf.ts.
//!
//! Session cookies are SameSite=None in prod (the SPA and the API live on
//! different origins), so a browser attaches them to any cross-site request.
//! A state-changing request must therefore carry an Origin from
//! ALLOWED_ORIGINS, or the request's own host. Reads pass: serving a GET to a
//! forged origin leaks nothing. The few GETs with side effects (the
//! suggestions route writes recently_shown) mount [`require_trusted_origin`].
//!
//! Mount with `axum::middleware::from_fn_with_state(config, require_safe_origin)`.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

use crate::AuthState;
use crate::config::Config;
use crate::reconcile::live_device_bearer;

/// Cookieless, Origin-less token-mint endpoints the native app calls before it
/// holds any token. No ambient credential rides them, so they pass; any Origin
/// marks a browser and gets the normal check. The cookie-authed
/// /device/link/claim and the web cookie sign-in /plex/check (session
/// fixation) stay gated.
const NATIVE_BOOTSTRAP_PATHS: &[&str] = &[
    "/api/auth/device/poll",
    "/api/auth/apple",
    "/api/auth/google",
    "/api/auth/device/link/start",
    "/api/auth/device/link/poll",
    "/api/auth/workos/native/start",
    "/api/auth/workos/native",
];

/// Origins our packaged TV apps send: Tizen and webOS load their page from the
/// device ("null", which any sandboxed page can also send) and Android TV from
/// WebViewAssetLoader's reserved host. Not proof of identity: see
/// [`packaged_app_access`].
pub const PACKAGED_APP_ORIGINS: &[&str] = &["null", "https://appassets.androidplatform.net"];

/// The link-code bootstrap a packaged TV app starts from. A minted token is
/// worthless until a signed-in member claims its code on another device.
const PACKAGED_APP_BOOTSTRAP_PATHS: &[&str] =
    &["/api/auth/device/link/start", "/api/auth/device/link/poll"];

/// The routes that authenticate by a `?t=` stream token. Scoped: an unscoped
/// exemption would disarm the gate on the cookie-minting auth POSTs.
const TOKEN_AUTH_PREFIXES: &[&str] = &["/api/transcode/session/"];

/// The media a player fetches with the `?t=` stream token as its credential. A
/// `<video crossorigin>` cannot send a bearer, so a packaged app needs these
/// replies readable by token alone. Not the m3u export, which lists channels.
const STREAM_PREFIXES: &[&str] = &[
    "/api/transcode/session/",
    "/api/media/stream/",
    "/api/iptv/stream/",
    "/api/dvr/recordings/",
    "/api/tmdb/trailer/",
];

/// The global gate: POST/PUT/PATCH/DELETE need a trusted Origin unless they
/// carry no ambient credential (Bearer-only, `?t=`-only on a token route, or a
/// native bootstrap).
pub async fn require_safe_origin(
    State(config): State<Arc<Config>>,
    req: Request,
    next: Next,
) -> Response {
    let state_changing = matches!(
        *req.method(),
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    );
    if !state_changing
        || bearer_only(req.headers())
        || stream_token_only(req.uri(), req.headers())
        || native_bootstrap(req.uri(), req.headers())
        || packaged_app_bootstrap(req.uri(), req.headers())
    {
        return next.run(req).await;
    }
    gate(&config, req, next).await
}

/// The same check for every method: for read routes with side effects.
pub async fn require_trusted_origin(
    State(config): State<Arc<Config>>,
    req: Request,
    next: Next,
) -> Response {
    if bearer_only(req.headers()) {
        return next.run(req).await;
    }
    gate(&config, req, next).await
}

/// The rules for [`PACKAGED_APP_ORIGINS`], outside [`require_safe_origin`]. A
/// page there may pair, and may act and read replies with a live device token.
/// Any other write is refused, and any other reply carries no CORS headers,
/// except media that the server served on its `?t=` token alone.
/// Allow-credentials is never sent, and a request with a cookie never qualifies.
pub async fn packaged_app_access(
    State(st): State<AuthState>,
    req: Request,
    next: Next,
) -> Response {
    if !packaged_app_origin(req.headers()) {
        return next.run(req).await;
    }
    let Some(origin) = req.headers().get(header::ORIGIN).cloned() else {
        return next.run(req).await;
    };
    if req.method() == Method::OPTIONS
        && req
            .headers()
            .contains_key(header::ACCESS_CONTROL_REQUEST_METHOD)
        && req.uri().path().starts_with("/api/")
    {
        // A preflight never carries the token, so the request itself decides.
        let mut res = StatusCode::NO_CONTENT.into_response();
        allow_origin(res.headers_mut(), origin);
        res.headers_mut().insert(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static("GET,POST,PUT,PATCH,DELETE,OPTIONS"),
        );
        res.headers_mut().insert(
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            HeaderValue::from_static(
                "content-type,x-eex-expected-sub,authorization,x-app-version,range",
            ),
        );
        return res;
    }
    let pairing = *req.method() == Method::POST && packaged_app_bootstrap(req.uri(), req.headers());
    let trusted = pairing
        || (!req.headers().contains_key(header::COOKIE)
            && match live_device_bearer(&st, req.headers()).await {
                Ok(live) => live,
                Err(e) => {
                    tracing::error!(event = "auth_packaged_app", error = %e, "auth store error");
                    false
                }
            });
    let by_stream_token = !trusted
        && matches!(*req.method(), Method::GET | Method::HEAD)
        && !req.headers().contains_key(header::COOKIE)
        && has_stream_token(req.uri())
        && STREAM_PREFIXES
            .iter()
            .any(|p| req.uri().path().starts_with(p));
    if !trusted && !matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS) {
        return forbidden("bad_origin");
    }
    let mut res = next.run(req).await;
    let status = res.status();
    let h = res.headers_mut();
    // The allow-list's CORS layer sets this on every reply.
    h.remove(header::ACCESS_CONTROL_ALLOW_CREDENTIALS);
    // A success on these routes means the token was accepted: nothing else on
    // the request could have authorized it.
    if trusted || (by_stream_token && status.is_success()) {
        allow_origin(h, origin);
        h.insert(
            header::ACCESS_CONTROL_EXPOSE_HEADERS,
            HeaderValue::from_static("retry-after,x-request-id"),
        );
    }
    res
}

fn allow_origin(h: &mut HeaderMap, origin: HeaderValue) {
    h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
    h.append(header::VARY, HeaderValue::from_static("origin"));
}

fn forbidden(reason: &str) -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(serde_json::json!({ "error": "forbidden", "reason": reason })),
    )
        .into_response()
}

async fn gate(config: &Config, req: Request, next: Next) -> Response {
    let origin = header_str(req.headers(), header::ORIGIN);
    if same_host(origin, header_str(req.headers(), header::HOST)) {
        return next.run(req).await;
    }
    match origin_rejection(config, origin) {
        None => next.run(req).await,
        Some(reason) => forbidden(reason),
    }
}

/// The trimmed value, as Fetch Headers hands it to Hono. Non-ASCII reads as
/// absent.
fn header_str(headers: &HeaderMap, name: header::HeaderName) -> Option<&str> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.trim_matches([' ', '\t']))
}

/// A non-empty Cookie header (Hono's truthy `c.req.header('cookie')`).
pub(crate) fn has_cookie_value(headers: &HeaderMap) -> bool {
    headers
        .get_all(header::COOKIE)
        .iter()
        .any(|v| !v.as_bytes().trim_ascii().is_empty())
}

/// `Authorization: Bearer` and no cookie: a browser never auto-attaches an
/// Authorization header, so there is nothing for a forged request to ride. A
/// Bearer beside a cookie stays gated.
pub(crate) fn bearer_only(headers: &HeaderMap) -> bool {
    headers
        .get(header::AUTHORIZATION)
        .is_some_and(|v| v.as_bytes().trim_ascii().starts_with(b"Bearer "))
        && !has_cookie_value(headers)
}

/// A non-empty first `t` query value.
fn has_stream_token(uri: &Uri) -> bool {
    let token = uri.query().and_then(|q| {
        q.split('&').find_map(|kv| {
            let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
            (k == "t").then_some(v)
        })
    });
    token.is_some_and(|t| !t.is_empty())
}

/// A non-empty first `t` query value, no cookie, on a token-authed route.
pub(crate) fn stream_token_only(uri: &Uri, headers: &HeaderMap) -> bool {
    has_stream_token(uri)
        && !has_cookie_value(headers)
        && TOKEN_AUTH_PREFIXES
            .iter()
            .any(|p| uri.path().starts_with(p))
}

/// Presence, not value: an empty Cookie or Origin header still disqualifies.
pub(crate) fn native_bootstrap(uri: &Uri, headers: &HeaderMap) -> bool {
    !headers.contains_key(header::COOKIE)
        && !headers.contains_key(header::ORIGIN)
        && NATIVE_BOOTSTRAP_PATHS.contains(&uri.path())
}

/// Whether the one Origin header is a packaged TV app's.
fn packaged_app_origin(headers: &HeaderMap) -> bool {
    let mut origins = headers.get_all(header::ORIGIN).iter();
    let (Some(origin), None) = (origins.next(), origins.next()) else {
        return false;
    };
    PACKAGED_APP_ORIGINS
        .iter()
        .any(|o| origin.as_bytes() == o.as_bytes())
}

/// Pairing from a packaged TV app. Any Cookie header disqualifies it.
fn packaged_app_bootstrap(uri: &Uri, headers: &HeaderMap) -> bool {
    !headers.contains_key(header::COOKIE)
        && packaged_app_origin(headers)
        && PACKAGED_APP_BOOTSTRAP_PATHS.contains(&uri.path())
}

/// The Origin's host (`new URL(origin).host`: lowercased, default port
/// dropped) equals the Host header. A hostile page cannot make the browser
/// stamp the target's own origin. The scheme is ignored so a TLS-terminating
/// sidecar in front of plain-http still matches.
pub(crate) fn same_host(origin: Option<&str>, host: Option<&str>) -> bool {
    let (Some(origin), Some(host)) = (origin, host) else {
        return false;
    };
    let Ok(uri) = origin.parse::<Uri>() else {
        return false;
    };
    let (Some(scheme), Some(name)) = (uri.scheme_str(), uri.host()) else {
        return false;
    };
    let default_port = match scheme {
        "http" | "ws" => Some(80),
        "https" | "wss" => Some(443),
        _ => None,
    };
    let origin_host = match uri.port_u16() {
        Some(p) if Some(p) != default_port => format!("{}:{p}", name.to_ascii_lowercase()),
        _ => name.to_ascii_lowercase(),
    };
    origin_host == host
}

/// Whether a request is from a device's own code (no Origin) or the site's own
/// page. Any other page that can reach a route is someone else's.
pub(crate) fn device_or_own_site(config: &Config, headers: &HeaderMap) -> bool {
    let mut origins = headers.get_all(header::ORIGIN).iter();
    match (origins.next(), origins.next()) {
        (None, _) => true,
        (Some(_), Some(_)) => false,
        (Some(_), None) => {
            let origin = header_str(headers, header::ORIGIN);
            same_host(origin, header_str(headers, header::HOST))
                || origin.is_some_and(|o| config.allowed_origins.iter().any(|a| a == o))
        }
    }
}

/// None when the Origin is trusted. An empty allowlist passes in dev (the Vite
/// proxy is same-origin) and fails closed in production, behind config's own
/// boot check.
fn origin_rejection(config: &Config, origin: Option<&str>) -> Option<&'static str> {
    if config.allowed_origins.is_empty() {
        return config.is_prod.then_some("csrf_misconfigured");
    }
    match origin {
        Some(o) if config.allowed_origins.iter().any(|a| a == o) => None,
        _ => Some("bad_origin"),
    }
}

#[cfg(test)]
mod tests;
