//! /api/iptv and /api/dvr (routes/iptv.ts, dvr.ts, services/iptvService.ts):
//! gated proxies to the iptv service, which owns iptv.db and is the only
//! process that dials the provider. Paths, queries and bodies pass through
//! unchanged (a gzipped guide stays gzipped, Content-Encoding and all); the
//! gateway only decides who may reach them.
//!
//! Who may use each route, and why, is [`super::policy`]. The tokens it asks
//! for are checked here:
//!
//! - stream bytes: a `?t=` (or `?u=` for segments) stream token's signature,
//!   time window and membership; its kind and resource at the service.
//! - `playlist.m3u`: a playlist token's, and the member it names is then
//!   judged as if signed in (VLC refetches it for 90 days). A revoked
//!   member's playlist tokens are revoked.
//! - a recording's play route: a `?t=` recording token, or the session.

use std::time::Duration;

use axum::Router;
use axum::extract::{Request, State};
use axum::http::{HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use emerald_contracts::routes::IptvRoute;
use serde_json::json;

use super::gate::{self, Gated, Who};
use super::path::Target;
use super::policy::{Access, Actor, Guarded};
use super::{IPTV_TTFB, copy, principal_headers};
use crate::AppState;
use crate::arr::shared::query_first;

/// Range for seeking, Accept-Encoding for the gzipped guide, the client IP
/// pair for the sessions widget.
const FORWARD_REQUEST: &[&str] = &[
    "range",
    "if-range",
    "accept-encoding",
    "content-type",
    "cf-connecting-ip",
    "x-forwarded-for",
];

const INTERNAL_TIMEOUT: Duration = Duration::from_secs(10);

pub fn router(st: &AppState) -> Router<AppState> {
    let mut r = Router::new();
    if !st.config.auth.iptv_disabled {
        r = r
            .route("/api/iptv", any(proxy))
            .route("/api/iptv/{*rest}", any(proxy));
    }
    if st.config.dvr_mounted() {
        r = r.route("/api/dvr/{*rest}", any(proxy));
    }
    r
}

/// The TS `detail` strings for a refused stream token.
fn legacy(e: emerald_contracts::stream_token::TokenError) -> &'static str {
    use emerald_contracts::stream_token::TokenError;
    match e {
        TokenError::Expired => "expired_token",
        TokenError::NotYetValid => "token_not_yet_valid",
        TokenError::UnsupportedVersion | TokenError::BadPayload => "token_version_unsupported",
        _ => "invalid_signature",
    }
}

/// Signature and time window; the claims' sub, or the 401.
// The 401 is the cold path; boxing it buys nothing.
#[allow(clippy::result_large_err)]
fn verify_token(st: &AppState, token: &str) -> Result<String, Response> {
    use emerald_contracts::stream_token;
    let secret = st.config.auth.stream_token_secret.as_bytes();
    stream_token::verify(secret, token)
        .and_then(|c| {
            stream_token::enforce_time_window(&c, chrono::Utc::now().timestamp()).map(|()| c.sub)
        })
        .map_err(|e| invalid(legacy(e)))
}

fn invalid(detail: &str) -> Response {
    (
        StatusCode::UNAUTHORIZED,
        axum::Json(json!({ "error": "invalid_token", "detail": detail })),
    )
        .into_response()
}

/// The token, a well-formed sub, an allowed member.
async fn token_member(st: &AppState, token: &str) -> Result<Who, Response> {
    let sub = match verify_token(st, token) {
        Ok(sub) => sub,
        Err(res) => return Ok(gate::invalid(res)),
    };
    if emerald_contracts::parse_sub(&sub).is_err() {
        return Ok(gate::invalid(invalid("sub_invalid_format")));
    }
    gate::holder(st, sub).await
}

/// The member a playlist token names, with the role they have now.
async fn playlist_member(st: &AppState, token: &str) -> Result<Who, Response> {
    let sub = match verify_token(st, token) {
        Ok(sub) => sub,
        Err(res) => return Ok(gate::invalid(res)),
    };
    let admin_subs = &st.config.auth.admin_subs;
    match auth::member_status(&st.auth.pool, admin_subs, &sub).await {
        Ok(auth::members::MemberStatus::Allowed) => {}
        Ok(status) => {
            // A revoked member's tokens die with the membership, not at
            // their 90-day exp.
            if status == auth::members::MemberStatus::Revoked
                && let Err(e) = super::iptv_internal(
                    st,
                    Method::POST,
                    &format!(
                        "/internal/members/{}/revoke-playlist-tokens",
                        super::encode_uri_component(&sub)
                    ),
                    &sub,
                    None,
                    INTERNAL_TIMEOUT,
                )
                .await
            {
                tracing::error!(event = "iptv", error = %e, "playlist-token revoke failed");
            }
            return Ok(gate::revoked());
        }
        Err(e) => return Err(e.into_response()),
    }
    // No cookie here: the role is ADMIN_SUBS plus the members row.
    match auth::effective_role(&st.auth.pool, admin_subs, &sub).await {
        Ok(role) => Ok(Who::Member(Actor::from_sub(sub, role))),
        Err(e) => Err(e.into_response()),
    }
}

impl Gated for IptvRoute {
    async fn token(
        st: &AppState,
        target: &Target<Self>,
        query: &[(String, String)],
    ) -> Result<Option<Who>, Response> {
        let t = query_first(query, "t");
        match target.id().policy().access {
            Access::MemberByToken => playlist_member(st, t.unwrap_or_default()).await.map(Some),
            Access::Token => {
                let token = t.or_else(|| query_first(query, "u")).unwrap_or_default();
                token_member(st, token).await.map(Some)
            }
            _ => match t.filter(|t| !t.is_empty()) {
                Some(token) => token_member(st, token).await.map(Some),
                None => Ok(None),
            },
        }
    }
}

/// Forward the request under the caller's principal and stream the reply.
async fn proxy(State(st): State<AppState>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let (_, cleared) = match gate::gate::<IptvRoute>(&st, &parts).await {
        Ok(ok) => ok,
        Err(res) => return res,
    };
    let mut headers = match principal_headers(&st, &cleared, &parts.headers).await {
        Ok(h) => h,
        Err(res) => return res,
    };
    copy(&parts.headers, &mut headers, FORWARD_REQUEST);
    // Playlist URLs are minted against the public origin the client used.
    let inbound = |name: &str| parts.headers.get(name).cloned();
    let proto = inbound("x-forwarded-proto").unwrap_or_else(|| {
        HeaderValue::from_static(if parts.uri.scheme_str() == Some("https") {
            "https"
        } else {
            "http"
        })
    });
    headers.insert("x-forwarded-proto", proto);
    if let Some(host) = inbound("x-forwarded-host")
        .or_else(|| inbound("host"))
        .or_else(|| {
            parts
                .uri
                .authority()
                .and_then(|a| HeaderValue::from_str(a.as_str()).ok())
        })
    {
        headers.insert("x-forwarded-host", host);
    }
    let body = if matches!(parts.method, Method::GET | Method::HEAD) {
        None
    } else {
        Some(
            axum::body::to_bytes(body, usize::MAX)
                .await
                .unwrap_or_default(),
        )
    };
    let query = parts.uri.query().map_or(String::new(), |q| format!("?{q}"));
    let sent = st
        .proxy
        .send(&st, &cleared, &query, headers, body, IPTV_TTFB);
    match sent.await {
        Ok(res) => super::respond(res, None),
        Err(res) => res,
    }
}
