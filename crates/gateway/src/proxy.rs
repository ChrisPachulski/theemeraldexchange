//! The streaming proxies to the internal services: /api/media (media-core),
//! /api/transcode (transcoder HLS), /api/iptv and /api/dvr (the iptv
//! service).
//!
//! Every request takes the same steps. `path::resolve` decodes the path
//! once and matches it against the service's own route table (no match is a
//! 404 that authenticates, mints and sends nothing); `gate` looks up the
//! caller; `policy` decides, from one policy per route; and
//! [`Proxy::send`], the one forwarder, takes only the `policy::Cleared`
//! that decision makes and sends the path it was made on: request headers
//! from an allowlist plus an internal principal, a time-to-first-byte deadline only (a byte stream then runs as
//! long as the viewer watches), redirects never followed, and the response
//! body passed through unbuffered. A client that hangs up drops the body,
//! which closes the upstream socket: that is how the services learn to free a
//! stream slot. A timeout or connect error is 504 `{error, service}`.

#[cfg(test)]
pub(crate) mod fake;
mod gate;
#[cfg(test)]
mod goldens;
pub mod iptv;
pub mod media;
mod path;
mod policy;
pub mod transcode;

use std::time::Duration;

use axum::Json;
use axum::body::Body;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use self::policy::Cleared;
use crate::AppState;
use crate::principal::Caller;
use crate::routes::err;

/// media-core and the transcoder answer headers within the LAN budget.
pub const MEDIA_TTFB: Duration = Duration::from_secs(15);
/// A live grant can sit behind the 15 s panel probe and a raw tune behind
/// the upstream drain wait.
pub const IPTV_TTFB: Duration = Duration::from_secs(60);

pub struct Timings {
    /// How long a playback grant waits for the transcoder's first segment
    /// (wall clock: a slow probe counts against it).
    pub ready_deadline: Duration,
    pub ready_poll: Duration,
}

impl Default for Timings {
    fn default() -> Self {
        Timings {
            ready_deadline: Duration::from_secs(12),
            ready_poll: Duration::from_millis(500),
        }
    }
}

pub struct Proxy {
    client: emerald_fetch::InternalFetcher,
    /// For a body its service reads only when its turn comes: see
    /// [`Proxy::send_waiting`].
    patient: emerald_fetch::InternalFetcher,
    pub timings: Timings,
}

impl Proxy {
    pub fn new(timings: Timings, config: &crate::config::Config) -> Proxy {
        // The services never redirect; a redirect is never followed to
        // wherever it points.
        let builder = || {
            emerald_fetch::InternalFetcher::builder()
                .origins([
                    config.media_core_url.as_str(),
                    &config.transcoder_url,
                    &config.auth.iptv_service_url,
                ])
                .no_redirects()
        };
        Proxy {
            client: builder().build().expect("static client config"),
            patient: builder()
                .unread_timeout(media_core::playback_budget::ROOM_TTFB)
                .build()
                .expect("static client config"),
            timings,
        }
    }

    /// Forward what the policy core cleared, on the path it cleared, and wait
    /// for the response headers only (`ttfb`). `query` is empty or `?...`.
    pub async fn send(
        &self,
        st: &AppState,
        cleared: &Cleared,
        query: &str,
        headers: HeaderMap,
        body: Option<impl Into<reqwest::Body>>,
        ttfb: Duration,
    ) -> Result<reqwest::Response, Response> {
        let service = cleared.service();
        let url = format!("{}{}{query}", service.base(&st.config), cleared.path());
        let method = cleared.method().clone();
        self.dial(service.name(), method, &url, headers, body, ttfb)
            .await
    }

    /// [`Proxy::send`] for a body the service leaves unread until its turn
    /// comes: the usual connection is dropped after 30 seconds of that.
    pub async fn send_waiting(
        &self,
        st: &AppState,
        cleared: &Cleared,
        query: &str,
        headers: HeaderMap,
        body: impl Into<reqwest::Body>,
        ttfb: Duration,
    ) -> Result<reqwest::Response, Response> {
        let service = cleared.service();
        let url = format!("{}{}{query}", service.base(&st.config), cleared.path());
        let req = self
            .patient
            .request(cleared.method().clone(), url)
            .headers(headers)
            .body(body);
        await_headers(service.name(), req, ttfb).await
    }

    async fn dial(
        &self,
        service: &'static str,
        method: Method,
        url: &str,
        headers: HeaderMap,
        body: Option<impl Into<reqwest::Body>>,
        ttfb: Duration,
    ) -> Result<reqwest::Response, Response> {
        let mut req = self.client.request(method, url).headers(headers);
        if let Some(body) = body {
            req = req.body(body);
        }
        await_headers(service, req, ttfb).await
    }
}

async fn await_headers(
    service: &'static str,
    req: emerald_fetch::RequestBuilder,
    ttfb: Duration,
) -> Result<reqwest::Response, Response> {
    match tokio::time::timeout(ttfb, req.send()).await {
        Ok(Ok(res)) => Ok(res),
        // without_url: the URL carries the client's ?t=/?u= stream token.
        Ok(Err(e)) => Err(upstream_down(
            service,
            "upstream_unreachable",
            &e.without_url(),
        )),
        Err(_) => Err(upstream_down(
            service,
            "upstream_timeout",
            &"This operation was aborted",
        )),
    }
}

fn upstream_down(service: &str, reason: &str, e: &dyn std::fmt::Display) -> Response {
    tracing::error!(event = "proxy", "{service} {reason}: {e}");
    (
        StatusCode::GATEWAY_TIMEOUT,
        Json(json!({ "error": reason, "service": service })),
    )
        .into_response()
}

/// The upstream response streamed back: every header but the hop-by-hop
/// ones (`allow` None), or only `allow` with an octet-stream default type.
pub fn respond(res: reqwest::Response, allow: Option<&[&str]>) -> Response {
    let status = res.status();
    let mut out = HeaderMap::new();
    match allow {
        None => {
            for (name, value) in res.headers() {
                if !HOP_BY_HOP.contains(&name.as_str()) {
                    out.append(name.clone(), value.clone());
                }
            }
        }
        Some(names) => {
            copy(res.headers(), &mut out, names);
            out.entry(header::CONTENT_TYPE)
                .or_insert(HeaderValue::from_static("application/octet-stream"));
        }
    }
    let mut r = Response::new(Body::from_stream(res.bytes_stream()));
    *r.status_mut() = status;
    *r.headers_mut() = out;
    r
}

const HOP_BY_HOP: &[&str] = &[
    "connection",
    "keep-alive",
    "transfer-encoding",
    "te",
    "trailer",
    "upgrade",
    "proxy-authenticate",
    "proxy-authorization",
];

/// Copy each named header that is present and non-empty.
pub fn copy(src: &HeaderMap, dst: &mut HeaderMap, names: &[&str]) {
    for name in names {
        if let Some(v) = src.get(*name).filter(|v| !v.is_empty()) {
            dst.insert(
                HeaderName::from_bytes(name.as_bytes()).expect("static name"),
                v.clone(),
            );
        }
    }
}

/// A verified stream token's holder: playback never needs admin, and the
/// auth mode is the sub's provider.
pub fn token_caller(sub: &str) -> Caller<'_> {
    Caller {
        sub,
        role: "user",
        auth_mode: sub.split(':').next().unwrap_or_default(),
        device_id: None,
        login_id: None,
    }
}

/// `Bearer <principal>` for an internal-service call as `caller`, or None in
/// the dev posture (no INTERNAL_PRINCIPAL_SECRET, or server_id unresolved).
/// A failed mint is the 502 `principal_mint_failed`: never forward
/// unauthenticated when a principal is expected.
async fn principal(
    st: &AppState,
    caller: &Caller<'_>,
    req_id: Option<&str>,
) -> Result<Option<HeaderValue>, Response> {
    let secret = st.config.auth.internal_principal_secret.as_deref();
    if secret.is_none() {
        return Ok(None);
    }
    let Some(server_id) = crate::recommender::server_id(st).await else {
        return Ok(None);
    };
    crate::principal::mint(secret, caller, &server_id, req_id)
        .ok()
        .and_then(|t| HeaderValue::from_str(&format!("Bearer {t}")).ok())
        .map(Some)
        .ok_or_else(|| {
            tracing::error!(
                event = "proxy",
                "failed to mint internal-principal, failing closed"
            );
            err(StatusCode::BAD_GATEWAY, "principal_mint_failed")
        })
}

/// The headers a forward starts from: the principal of the cleared caller.
async fn principal_headers(
    st: &AppState,
    cleared: &Cleared,
    inbound: &HeaderMap,
) -> Result<HeaderMap, Response> {
    let mut headers = HeaderMap::new();
    let caller = cleared.actor().caller();
    if let Some(bearer) = principal(st, &caller, req_id(inbound)).await? {
        headers.insert(header::AUTHORIZATION, bearer);
    }
    Ok(headers)
}

/// The inbound request id for the principal (absent only outside the edge).
pub fn req_id(headers: &HeaderMap) -> Option<&str> {
    Some(crate::app::request_id_of(headers)).filter(|id| *id != "-")
}

/// The query re-serialized as URLSearchParams does, minus every `t` (the
/// services authenticate by the principal, not the stream token); empty, or
/// `?...`.
pub fn query_without_token(uri: &Uri) -> String {
    let pairs: Vec<(String, String)> = crate::arr::shared::query_pairs(uri)
        .into_iter()
        .filter(|(k, _)| k != "t")
        .collect();
    if pairs.is_empty() {
        return String::new();
    }
    let mut url = reqwest::Url::parse("http://q/").expect("static url");
    url.query_pairs_mut().extend_pairs(pairs);
    format!("?{}", url.query().unwrap_or_default())
}

/// JS `decodeURIComponent`: None on a malformed escape or invalid UTF-8.
pub fn decode_uri_component(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            // from_str_radix alone also takes a sign ("%+f").
            let digit = |b: u8| char::from(b).to_digit(16);
            let hex = bytes.get(i + 1..i + 3)?;
            out.push((digit(hex[0])? * 16 + digit(hex[1])?) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// JS `encodeURIComponent`.
pub fn encode_uri_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// An iptv `/internal/*` call (the service answers these only for an admin
/// principal, so one is minted for `sub`). The error text never carries the
/// path: it names the member and lands in logs.
pub async fn iptv_internal(
    st: &AppState,
    method: Method,
    path: &str,
    sub: &str,
    body: Option<Value>,
    timeout: Duration,
) -> Result<Value, String> {
    let label = method.to_string();
    let mut req = st
        .upstream
        .client()
        .request(method, format!("{}{path}", st.config.auth.iptv_service_url));
    if let Some(body) = body {
        req = req
            .header(header::CONTENT_TYPE, "application/json")
            .body(body.to_string());
    }
    let admin = Caller {
        role: "admin",
        ..token_caller(sub)
    };
    if let Some(bearer) = principal(st, &admin, None)
        .await
        .map_err(|_| "failed to mint internal-principal".to_string())?
    {
        req = req.header(header::AUTHORIZATION, bearer);
    }
    let call = async {
        let res = req.send().await.map_err(|e| e.without_url().to_string())?;
        if !res.status().is_success() {
            return Err(format!(
                "iptv internal {label} answered {}",
                res.status().as_u16()
            ));
        }
        res.json::<Value>()
            .await
            .map_err(|e| e.without_url().to_string())
    };
    tokio::time::timeout(timeout, call)
        .await
        .map_err(|_| "The operation was aborted due to timeout".to_string())?
}

/// media-core's `/moments/search`, which answers with lines of any title and
/// only to a service principal. For [`crate::moments`], which puts each of
/// them through the caller's cap. The response, or None when there is none.
pub async fn search_moments(
    st: &AppState,
    inbound: &HeaderMap,
    body: String,
    ttfb: Duration,
) -> Result<Option<reqwest::Response>, Response> {
    let (me, path) = ("service:gateway-moments", "/api/media/moments/search");
    media_core_as_service(st, me, req_id(inbound), path, body, ttfb).await
}

/// media-core's `/import/{step}`, for [`crate::jellyfin_import`]: the writes
/// this process may not make itself. The response, or None when there is none.
pub async fn import_step(
    st: &AppState,
    step: &str,
    body: String,
) -> Result<Option<reqwest::Response>, Response> {
    let path = format!("/api/media/import/{step}");
    let ttfb = media_core::playback_budget::ROOM_TTFB;
    media_core_as_service(st, "service:gateway-import", None, &path, body, ttfb).await
}

/// POST to a route media-core keeps for the gateway itself.
async fn media_core_as_service(
    st: &AppState,
    sub: &str,
    req_id: Option<&str>,
    path: &str,
    body: String,
    ttfb: Duration,
) -> Result<Option<reqwest::Response>, Response> {
    let service = Caller {
        sub,
        role: "service",
        auth_mode: "service",
        device_id: None,
        login_id: None,
    };
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    if let Some(bearer) = principal(st, &service, req_id).await? {
        headers.insert(header::AUTHORIZATION, bearer);
    }
    let service = policy::Service::MediaCore;
    let url = format!("{}{path}", service.base(&st.config));
    let sent = st.proxy.dial(
        service.name(),
        Method::POST,
        &url,
        headers,
        Some(body),
        ttfb,
    );
    Ok(sent.await.ok())
}

#[cfg(test)]
mod login_test;
#[cfg(test)]
mod room_e2e_test;
#[cfg(test)]
pub(crate) mod room_test;
#[cfg(test)]
mod tests;
