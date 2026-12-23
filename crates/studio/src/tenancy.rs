//! Which tenant is this request for? Decided ONCE, here, from the `Host`
//! header, before any handler runs. Nothing else in a request can choose the
//! tenant: not a path segment, not a query or body field, not
//! `X-Forwarded-Host`, and the dev header only when dev mode is on.

use crate::ids::TenantId;
use crate::state::AppState;
use axum::extract::{Request, State};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

#[derive(Clone, Debug)]
pub struct TenantCtx {
    pub id: TenantId,
    pub slug: String,
}

#[derive(Clone, Debug)]
pub enum HostCtx {
    /// The bare base domain: the platform operator's host.
    Platform,
    Tenant(TenantCtx),
    /// A real tenant the operator has suspended.
    Suspended,
    Unknown,
}

pub const DEV_TENANT_HEADER: &str = "x-studio-tenant";

/// Lowercased host without port, or `None` if it is not a plain DNS name.
pub fn clean_host(raw: &str) -> Option<String> {
    let h = raw.trim().to_ascii_lowercase();
    let h = match h.rsplit_once(':') {
        Some((name, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => {
            name.to_string()
        }
        _ => h,
    };
    let h = h.trim_end_matches('.').to_string();
    let ok = !h.is_empty()
        && h.len() <= 253
        && h.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-');
    ok.then_some(h)
}

fn request_host(req: &Request) -> Option<String> {
    // Exactly one Host header; a request with several is refused.
    let mut hosts = req.headers().get_all(header::HOST).iter();
    let first = hosts.next();
    if hosts.next().is_some() {
        return None;
    }
    let raw = match first {
        Some(v) => v.to_str().ok()?.to_string(),
        None => req.uri().authority()?.as_str().to_string(),
    };
    clean_host(&raw)
}

pub async fn resolve(state: &AppState, host: Option<String>, dev_slug: Option<String>) -> HostCtx {
    let platform = state.db.platform();
    let found = |rec: Option<crate::db::TenantRecord>| match rec {
        Some(r) if r.suspended => HostCtx::Suspended,
        Some(r) => HostCtx::Tenant(TenantCtx {
            id: r.id,
            slug: r.slug,
        }),
        None => HostCtx::Unknown,
    };
    if state.cfg.dev_mode
        && let Some(slug) = dev_slug
    {
        return found(
            platform
                .tenant_by_slug(&slug.to_ascii_lowercase())
                .await
                .ok()
                .flatten(),
        );
    }
    let Some(host) = host else {
        return HostCtx::Unknown;
    };
    let base = state.cfg.base_domain.as_str();
    if host == base {
        return HostCtx::Platform;
    }
    if let Some(slug) = host.strip_suffix(base).and_then(|p| p.strip_suffix('.')) {
        if slug.contains('.') {
            return HostCtx::Unknown;
        }
        return found(platform.tenant_by_slug(slug).await.ok().flatten());
    }
    found(platform.tenant_by_domain(&host).await.ok().flatten())
}

const PAGE_CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data:; media-src 'self' blob:; connect-src 'self'; worker-src 'self' blob:; font-src 'self'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'";
const DATA_CSP: &str = "default-src 'none'; frame-ancestors 'none'; sandbox";

fn same_origin(req: &Request) -> bool {
    // Browsers attach Origin to every cross-origin write and Sec-Fetch-Site
    // to every request; a write that says it comes from elsewhere is refused.
    if req
        .headers()
        .get("sec-fetch-site")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v == "cross-site")
    {
        return false;
    }
    let Some(origin) = req
        .headers()
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
    else {
        return true;
    };
    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    origin
        .split_once("://")
        .is_some_and(|(_, o)| !host.is_empty() && o.eq_ignore_ascii_case(host))
}

fn log_path(path: &str) -> String {
    // Playback tokens are bearer credentials: never log them.
    match path.strip_prefix("/media/hls/") {
        Some(rest) => {
            let tail = rest.split_once('/').map(|(_, t)| t).unwrap_or("");
            format!("/media/hls/<token>/{tail}")
        }
        None => path.to_string(),
    }
}

/// The outermost layer: resolve the tenant, refuse cross-site writes, add the
/// security headers, and write one structured log line per request.
pub async fn guard(State(state): State<AppState>, mut req: Request, next: Next) -> Response {
    let started = std::time::Instant::now();
    let method = req.method().clone();
    let path = log_path(req.uri().path());
    let host = request_host(&req);
    let dev_slug = req
        .headers()
        .get(DEV_TENANT_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let ctx = resolve(&state, host, dev_slug).await;
    let tenant = match &ctx {
        HostCtx::Tenant(t) => t.slug.clone(),
        HostCtx::Platform => "<platform>".into(),
        HostCtx::Suspended => "<suspended>".into(),
        HostCtx::Unknown => "<unknown>".into(),
    };
    req.extensions_mut().insert(ctx);

    let unsafe_method = !matches!(method, Method::GET | Method::HEAD | Method::OPTIONS);
    let mut res = if unsafe_method && !same_origin(&req) {
        crate::error::ApiError::Csrf.into_response()
    } else {
        next.run(req).await
    };

    let is_html = res
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("text/html"));
    let h = res.headers_mut();
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(if is_html { PAGE_CSP } else { DATA_CSP }),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    // Playback URLs carry a token in the path; never send them as a referrer.
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    h.insert(
        "cross-origin-resource-policy",
        HeaderValue::from_static("same-origin"),
    );
    h.insert(
        "cross-origin-opener-policy",
        HeaderValue::from_static("same-origin"),
    );
    if state.cfg.secure_cookies {
        h.insert(
            header::STRICT_TRANSPORT_SECURITY,
            HeaderValue::from_static("max-age=31536000"),
        );
    }
    if !h.contains_key(header::CACHE_CONTROL) {
        h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    if res.status() == StatusCode::METHOD_NOT_ALLOWED {
        // Do not advertise which methods a path has.
        res.headers_mut().remove(header::ALLOW);
    }
    tracing::info!(
        target: "studio::http",
        method = %method,
        path = %path,
        status = res.status().as_u16(),
        tenant = %tenant,
        elapsed_us = started.elapsed().as_micros() as u64,
        "request"
    );
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_cleaning() {
        assert_eq!(
            clean_host("Fit.Example.com:8443").as_deref(),
            Some("fit.example.com")
        );
        assert_eq!(
            clean_host("fit.example.com.").as_deref(),
            Some("fit.example.com")
        );
        assert_eq!(clean_host("a b"), None);
        assert_eq!(clean_host("fit.example.com/evil"), None);
        assert_eq!(clean_host("fit.example.com@evil"), None);
        assert_eq!(clean_host(""), None);
    }

    #[test]
    fn tokens_are_not_logged() {
        assert_eq!(
            log_path("/media/hls/SECRET.SIG/v0/seg_00000.m4s"),
            "/media/hls/<token>/v0/seg_00000.m4s"
        );
        assert_eq!(log_path("/api/session"), "/api/session");
    }
}
