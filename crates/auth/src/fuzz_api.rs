//! Fuzz entry points: one function per parser of bytes auth did not produce
//! (cookies, bearer tokens, provider JSON and XML, request headers and
//! bodies). Driven by `crates/fuzz-harness`.

use axum::http::{HeaderMap, HeaderName, HeaderValue, Uri};
use serde_json::Value;

use crate::{admin, client_address, csrf, device_link, jwks, plex, ratelimit, reconcile, session};
use crate::{js_len, js_slice, js_trim, workos};

fn text(data: &[u8]) -> std::borrow::Cow<'_, str> {
    String::from_utf8_lossy(data)
}

/// A session cookie, a compact JWT and a JWKS document. None may verify or
/// panic: the test key signs nothing the fuzzer can produce.
pub fn tokens(data: &[u8]) {
    static KEY: std::sync::OnceLock<session::SessionKey> = std::sync::OnceLock::new();
    let key = KEY.get_or_init(|| session::SessionKey::from_secret("fuzz-secret-fuzz-secret-fuzz"));
    let s = text(data);
    assert!(
        session::verify(key, &s, 0).is_none(),
        "a forged cookie verified"
    );
    let _ = ratelimit::unverified_jwt_sub(&s);
    assert!(jwks::header_len(&s) <= s.len());
    for part in s.split('.') {
        let _ = jwks::json_object(part);
    }
    let _ = jwks::parse_jwks(data);
    let _ = emerald_contracts::parse_sub(&s);
}

/// Request headers as `name: value` lines; the first line is the request URI.
pub fn headers(data: &[u8]) {
    let mut lines = data.split(|&b| b == b'\n');
    let uri: Uri = lines
        .next()
        .and_then(|l| Uri::try_from(l).ok())
        .unwrap_or_default();
    let mut h = HeaderMap::new();
    for line in lines.take(64) {
        let Some(at) = line.iter().position(|&b| b == b':') else {
            continue;
        };
        if let (Ok(k), Ok(v)) = (
            HeaderName::from_bytes(&line[..at]),
            HeaderValue::from_bytes(line[at + 1..].trim_ascii_start()),
        ) {
            h.append(k, v);
        }
    }
    let cookie = session::read_cookie(&h);
    if let Some(c) = cookie {
        assert!(!c.contains([';', '\\']));
    }
    if csrf::bearer_only(&h) || csrf::stream_token_only(&uri, &h) {
        assert!(
            cookie.is_none_or(str::is_empty),
            "a cookie request skipped CSRF"
        );
    }
    let _ = csrf::native_bootstrap(&uri, &h);
    let get = |k: &str| h.get(k).and_then(|v| v.to_str().ok());
    let _ = csrf::same_host(get("origin"), get("host"));
    let _ = reconcile::bearer(&h);
    assert!(client_address::trusted(&h, false).is_none());
    let _ = client_address::trusted(&h, true);
    let _ = workos::request_origin(&uri, &h);
}

/// plex.tv's XML friend lists, pending JSON and Retry-After header.
pub fn plex_payload(data: &[u8]) {
    let s = text(data);
    let _ = plex::parse_users(&s);
    let _ = plex::parse_shared_servers(&s);
    let _ = plex::parse_accounts(&s);
    if let Ok(v) = serde_json::from_slice::<Value>(data) {
        let _ = plex::signin::pin_id(&v);
        let _ = plex::parse_pending(v);
    }
    let retry = plex::normalized_retry_after(Some(&s));
    assert!(HeaderValue::from_str(&retry).is_ok());
    assert!(plex::retry_after_seconds(&retry) <= 30);
    let _ = plex::parse_http_date(&s);
}

/// Sign-in and admin bodies.
pub fn bodies(data: &[u8]) {
    let s = text(data);
    if let Some(e) = workos::normalize_email(&s) {
        assert!(e.len() <= 254 && !e.contains(['\r', '\n', ' ']));
    }
    let _ = workos::code_shape(&s);
    let _ = workos::token_shape(&s, 1..=64);
    for n in [0, 1, 7, 120] {
        assert!(js_len(js_slice(&s, n)) <= n);
    }
    assert!(js_trim(&s).len() <= s.len());
    if let Ok(v) = serde_json::from_slice::<Value>(data) {
        let code = device_link::normalize_code(v.get("code"));
        let _ = device_link::code_shape(&code);
        if let Ok(o) = admin::issue_options(&v) {
            assert!(o.max_uses >= 1);
            assert!(o.label.is_none_or(|l| js_len(&l) <= 120));
        }
    }
}
