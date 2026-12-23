//! Web-claimed device pairing, the port of routes/deviceLink.ts. An Apple
//! device has no browser session (tvOS has no web view), so it shows a short
//! code; a member signed in on the web (any provider) claims it, and the
//! device's next poll mints a device token for that member: the same JWE and
//! `device_tokens` row as every other pairing.
//!
//!   POST /api/auth/device/link/start  {device_id, device_name, device_platform}
//!   POST /api/auth/device/link/inspect {code}            (RequireAuth)
//!   POST /api/auth/device/link/claim  {code, typed, allow_admin}  (RequireAuth)
//!   POST /api/auth/device/link/poll   {code, device_id}

use std::net::{IpAddr, Ipv6Addr};

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde::Serialize;
use serde_json::{Value, json};

use crate::device_tokens::{self, MintInput};
use crate::outcome::{Outcome, Phase, Provider, Reason, Reporter};
use crate::ratelimit::Kind;
use crate::signin::{error, internal, json_body, text};
use crate::{
    AuthMode, AuthState, Error, RequireAuth, Result, Role, client_address, js_space, js_trim,
};

/// No 0/O/1/I, so the code survives being read off a TV and typed on a phone.
const CODE_ALPHABET: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
const CODE_LENGTH: usize = 8;
/// Long enough for a first-time guest to scan the code and sign in by email
/// before approving; a device shows a new one after.
pub const LINK_CODE_TTL_SECS: i64 = 600;
const POLL_INTERVAL_SECS: i64 = 2;
const MAX_BODY_BYTES: usize = 2048;

pub(crate) fn routes() -> Router<AuthState> {
    Router::new()
        .route("/api/auth/device/link/start", post(start))
        .route("/api/auth/device/link/inspect", post(inspect))
        .route("/api/auth/device/link/claim", post(claim))
        .route("/api/auth/device/link/poll", post(poll))
}

/// 8 chars from the 32-letter alphabet (256 % 32 == 0, so unbiased).
pub fn generate_code() -> String {
    (0..CODE_LENGTH)
        .map(|_| CODE_ALPHABET[usize::from(rand::random::<u8>()) % CODE_ALPHABET.len()] as char)
        .collect()
}

/// Trimmed, upper-cased, spaces and dashes dropped ("abcd-efgh" works).
pub(crate) fn normalize_code(raw: Option<&Value>) -> String {
    raw.and_then(Value::as_str)
        .map(|s| {
            js_trim(s)
                .to_uppercase()
                .chars()
                .filter(|c| !js_space(*c) && *c != '-')
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) fn code_shape(code: &str) -> bool {
    code.len() == CODE_LENGTH
        && code
            .bytes()
            .all(|b| b.is_ascii_uppercase() || (b'2'..=b'9').contains(&b))
}

#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[cfg_attr(test, schemars(rename = "DeviceLinkStarted"))]
pub(crate) struct Started {
    code: String,
    verify_url: String,
    expires_in: i64,
    interval: i64,
}

/// What the member is about to approve. The name and platform are the
/// device's own claims.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[cfg_attr(test, schemars(rename = "DeviceLinkPending"))]
pub(crate) struct Pending {
    device_name: String,
    device_platform: String,
    age_secs: i64,
    expires_in: i64,
    same_network: SameNetwork,
}

/// Whether the member and the device asked from one network. IPv4 against IPv6
/// is Unknown: one household has both.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
enum SameNetwork {
    Yes,
    No,
    Unknown,
}

fn same_network(device: Option<&str>, member: Option<&str>) -> SameNetwork {
    let v6 = |n: &str| n.contains(':');
    match (device, member) {
        (Some(d), Some(m)) if d == m => SameNetwork::Yes,
        (Some(d), Some(m)) if v6(d) == v6(m) => SameNetwork::No,
        _ => SameNetwork::Unknown,
    }
}

#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[cfg_attr(test, schemars(rename = "DeviceLinkClaimed"))]
pub(crate) struct Claimed {
    ok: bool,
    device_name: String,
    device_platform: String,
}

#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[cfg_attr(test, schemars(rename = "DeviceLinkDenied"))]
pub(crate) struct Denied {
    status: &'static str,
    reason: &'static str,
}

#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[cfg_attr(test, schemars(rename = "DeviceLinkAuthorized"))]
pub(crate) struct Authorized<'a> {
    status: &'static str,
    token: String,
    server_id: String,
    user: LinkedUser<'a>,
}

#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[cfg_attr(test, schemars(rename = "DeviceTokenUser"))]
pub(crate) struct LinkedUser<'a> {
    sub: &'a str,
    username: &'a str,
    role: Role,
}

#[derive(sqlx::FromRow)]
struct Row {
    device_id: String,
    device_name: String,
    device_platform: String,
    created_at: i64,
    expires_at: i64,
    network: Option<String>,
    claimed_sub: Option<String>,
    claimed_username: Option<String>,
    claimed_role: Option<String>,
    claimed_auth_mode: Option<String>,
    consumed_at: Option<i64>,
    admin_allowed: bool,
}

async fn row(st: &AuthState, code: &str) -> Result<Option<Row>> {
    Ok(sqlx::query_as(
        "SELECT device_id, device_name, device_platform, created_at, expires_at, network, claimed_sub, \
         claimed_username, claimed_role, claimed_auth_mode, consumed_at, admin_allowed \
         FROM device_link_codes WHERE code = ?",
    )
    .bind(code)
    .fetch_optional(&st.pool)
    .await?)
}

/// The SPA origin for verify_url: the request's own origin when the backend
/// serves the SPA, else the first allowed origin, else the request's.
fn spa_origin(st: &AuthState, uri: &Uri, headers: &HeaderMap) -> String {
    let own = || crate::workos::request_origin(uri, headers).unwrap_or_default();
    if st.config.serve_spa {
        own()
    } else {
        st.config
            .allowed_origins
            .first()
            .cloned()
            .unwrap_or_else(own)
    }
}

fn invalid(outcome: &Reporter, r: Response) -> Response {
    outcome.record(Outcome::Invalid, Reason::InvalidRequest);
    r
}

async fn start(State(st): State<AuthState>, uri: Uri, headers: HeaderMap, body: Body) -> Response {
    let outcome = Reporter::new(&headers, Provider::Link, Phase::Check);
    outcome
        .run(start_inner(&st, &uri, &headers, body, &outcome))
        .await
        .unwrap_or_else(internal)
}

async fn start_inner(
    st: &AuthState,
    uri: &Uri,
    headers: &HeaderMap,
    body: Body,
    outcome: &Reporter,
) -> Result<Response> {
    if let Err(r) = st.limiter.check(headers, Kind::Pin, outcome) {
        return Ok(r);
    }
    let body = match json_body(body, MAX_BODY_BYTES).await {
        Ok(b) => b,
        Err(r) => return Ok(invalid(outcome, r)),
    };
    let field = |k: &str| text(&body, k).map(js_trim).unwrap_or_default();
    let (device_id, device_name, device_platform) = (
        field("device_id"),
        field("device_name"),
        field("device_platform"),
    );
    if device_id.is_empty() || device_name.is_empty() || device_platform.is_empty() {
        return Ok(invalid(
            outcome,
            error(
                StatusCode::BAD_REQUEST,
                json!({ "error": "missing_device_fields" }),
            ),
        ));
    }
    let now = st.now();
    sqlx::query("DELETE FROM device_link_codes WHERE expires_at < ?")
        .bind(now - LINK_CODE_TTL_SECS)
        .execute(&st.pool)
        .await?;
    // A device shows one code, so its earlier unclaimed one is dead.
    sqlx::query("DELETE FROM device_link_codes WHERE device_id = ? AND claimed_sub IS NULL")
        .bind(device_id)
        .execute(&st.pool)
        .await?;
    let code = generate_code();
    sqlx::query(
        "INSERT INTO device_link_codes \
         (code, device_id, device_name, device_platform, created_at, expires_at, network) \
         VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&code)
    .bind(device_id)
    .bind(device_name)
    .bind(device_platform)
    .bind(now)
    .bind(now + LINK_CODE_TTL_SECS)
    .bind(member_network(st, headers))
    .execute(&st.pool)
    .await?;
    outcome.record(Outcome::Authorized, Reason::DeviceLink);
    Ok(Json(Started {
        verify_url: format!("{}/#/link/{code}", spa_origin(st, uri, headers)),
        code,
        expires_in: LINK_CODE_TTL_SECS,
        interval: POLL_INTERVAL_SECS,
    })
    .into_response())
}

/// The network a trusted client address is on: an IPv4 address, or an IPv6
/// /64 (the block one household gets). None when the address is untrusted,
/// absent or not an address.
fn network(headers: &HeaderMap, trust_proxy_headers: bool) -> Option<String> {
    let (_, address) = client_address::trusted(headers, trust_proxy_headers)?;
    Some(match address.parse::<IpAddr>().ok()?.to_canonical() {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => {
            let [a, b, c, d, ..] = v6.segments();
            format!("{}/64", Ipv6Addr::new(a, b, c, d, 0, 0, 0, 0))
        }
    })
}

fn member_network(st: &AuthState, headers: &HeaderMap) -> Option<String> {
    network(headers, st.config.trust_client_ip_headers)
}

fn already_claimed() -> Response {
    error(StatusCode::CONFLICT, json!({ "error": "already_claimed" }))
}

/// The open code `body` names, or the refusal: 400 no code, 404 unknown,
/// 410 expired, 409 claimed.
async fn open_code(
    st: &AuthState,
    body: &Value,
) -> Result<std::result::Result<(String, Row), Response>> {
    let refuse = |status, code: &str| Ok(Err(error(status, json!({ "error": code }))));
    let code = normalize_code(body.get("code"));
    if !code_shape(&code) {
        return refuse(StatusCode::BAD_REQUEST, "invalid_code");
    }
    let Some(row) = row(st, &code).await? else {
        return refuse(StatusCode::NOT_FOUND, "unknown_code");
    };
    if row.expires_at < st.now() {
        return refuse(StatusCode::GONE, "expired");
    }
    if row.claimed_sub.is_some() {
        return Ok(Err(already_claimed()));
    }
    Ok(Ok((code, row)))
}

/// What a code would sign in, for the member to look at before approving.
/// Changes nothing. It counts against the polling limit, so a member cannot
/// use it to search for other people's codes.
async fn inspect(
    State(st): State<AuthState>,
    RequireAuth(_): RequireAuth,
    headers: HeaderMap,
    body: Body,
) -> Result<Response> {
    let outcome = Reporter::new(&headers, Provider::Link, Phase::Check);
    if let Err(r) = st.limiter.check(&headers, Kind::Check, &outcome) {
        return Ok(r);
    }
    let body = match json_body(body, MAX_BODY_BYTES).await {
        Ok(b) => b,
        Err(r) => return Ok(r),
    };
    let (_, row) = match open_code(&st, &body).await? {
        Ok(found) => found,
        Err(r) => return Ok(r),
    };
    let now = st.now();
    Ok(Json(Pending {
        device_name: row.device_name,
        device_platform: row.device_platform,
        age_secs: (now - row.created_at).max(0),
        expires_in: row.expires_at - now,
        same_network: same_network(
            row.network.as_deref(),
            member_network(&st, &headers).as_deref(),
        ),
    })
    .into_response())
}

/// Bind the signed-in member (sub, name, live role, provider) to a code.
///
/// A link someone sent carries a code from the sender's network, so one tap is
/// enough only when both are on one network. Otherwise the member must have
/// `typed` the code off the device's screen.
async fn claim(
    State(st): State<AuthState>,
    RequireAuth(p): RequireAuth,
    headers: HeaderMap,
    body: Body,
) -> Result<Response> {
    let body = match json_body(body, MAX_BODY_BYTES).await {
        Ok(b) => b,
        Err(r) => return Ok(r),
    };
    let (code, row) = match open_code(&st, &body).await? {
        Ok(found) => found,
        Err(r) => return Ok(r),
    };
    // An app that predates `typed` leaves it out. It asks in its own sheet, so
    // it passes until it sends the field; a browser is never excused.
    let typed = body
        .get("typed")
        .and_then(Value::as_bool)
        .unwrap_or(p.device.is_some() && body.get("typed").is_none());
    let near = same_network(
        row.network.as_deref(),
        member_network(&st, &headers).as_deref(),
    );
    if !typed && near != SameNetwork::Yes {
        return Ok(error(
            StatusCode::FORBIDDEN,
            json!({ "error": "confirm_required" }),
        ));
    }
    let now = st.now();
    let s = &p.session;
    // A device without admin is Role::User here, so it cannot hand admin on.
    // An app that predates `allow_admin` leaves it out and hands on its own
    // role, as it always has; a browser has to say so.
    let admin_allowed = s.role == Role::Admin
        && body
            .get("allow_admin")
            .and_then(Value::as_bool)
            .unwrap_or(p.device.is_some() && body.get("allow_admin").is_none());
    // Guarded on claimed_sub so two racing claims cannot both bind.
    let bound = sqlx::query(
        "UPDATE device_link_codes SET claimed_sub = ?, claimed_username = ?, claimed_role = ?, \
         claimed_auth_mode = ?, claimed_at = ?, admin_allowed = ? WHERE code = ? AND claimed_sub IS NULL",
    )
    .bind(&s.sub)
    .bind(&s.username)
    .bind(s.role)
    .bind(s.auth_mode.as_str())
    .bind(now)
    .bind(admin_allowed)
    .bind(&code)
    .execute(&st.pool)
    .await?
    .rows_affected();
    if bound == 0 {
        return Ok(already_claimed());
    }
    Ok(Json(Claimed {
        ok: true,
        device_name: row.device_name,
        device_platform: row.device_platform,
    })
    .into_response())
}

async fn poll(State(st): State<AuthState>, headers: HeaderMap, body: Body) -> Response {
    let outcome = Reporter::new(&headers, Provider::Link, Phase::Check);
    outcome
        .run(poll_inner(&st, &headers, body, &outcome))
        .await
        .unwrap_or_else(internal)
}

async fn poll_inner(
    st: &AuthState,
    headers: &HeaderMap,
    body: Body,
    outcome: &Reporter,
) -> Result<Response> {
    if let Err(r) = st.limiter.check(headers, Kind::Check, outcome) {
        return Ok(r);
    }
    let body = match json_body(body, MAX_BODY_BYTES).await {
        Ok(b) => b,
        Err(r) => return Ok(invalid(outcome, r)),
    };
    let code = normalize_code(body.get("code"));
    let device_id = text(&body, "device_id").map(js_trim).unwrap_or_default();
    if !code_shape(&code) || device_id.is_empty() {
        return Ok(invalid(
            outcome,
            error(
                StatusCode::BAD_REQUEST,
                json!({ "error": "invalid_request" }),
            ),
        ));
    }
    let denied = |reason| {
        invalid(
            outcome,
            Json(Denied {
                status: "denied",
                reason,
            })
            .into_response(),
        )
    };
    let now = st.now();
    // A wrong device_id answers exactly like an unknown code, so the poll
    // cannot be used to probe which codes exist.
    let row = match row(st, &code).await? {
        Some(r) if r.device_id == device_id && r.consumed_at.is_none() => r,
        _ => return Ok(denied("unknown_code")),
    };
    if row.expires_at < now {
        return Ok(denied("expired"));
    }
    let Some(sub) = row.claimed_sub.as_deref() else {
        return Ok(Json(json!({ "status": "pending" })).into_response());
    };
    let role = row
        .claimed_role
        .as_deref()
        .and_then(Role::parse)
        .filter(|_| row.admin_allowed)
        .unwrap_or(Role::User);
    let username = row.claimed_username.as_deref().unwrap_or(sub);
    // A claim always records the mode (TS's `?? 'plex'` default had no row to
    // serve), so a row without one is refused rather than guessed.
    let Some(auth_mode) = row.claimed_auth_mode.as_deref().and_then(AuthMode::parse) else {
        return Ok(denied("unknown_code"));
    };
    let keys = st.device_keys.as_deref().ok_or(Error::NoDeviceSecret)?;
    // Consume before minting, guarded, so two racing polls mint one token.
    let won = sqlx::query(
        "UPDATE device_link_codes SET consumed_at = ? WHERE code = ? AND consumed_at IS NULL",
    )
    .bind(now)
    .bind(&code)
    .execute(&st.pool)
    .await?
    .rows_affected();
    if won == 0 {
        return Ok(denied("unknown_code"));
    }
    let server_id = crate::ensure_server_id(&st.pool).await?;
    let token = device_tokens::mint(
        &st.pool,
        keys,
        &MintInput {
            sub,
            role,
            admin_allowed: row.admin_allowed,
            auth_mode,
            device_id: &row.device_id,
            device_platform: &row.device_platform,
            device_name: &row.device_name,
            username: Some(username),
            server_id: &server_id,
        },
    )
    .await?;
    outcome.record(Outcome::Authorized, Reason::DeviceLink);
    Ok(Json(Authorized {
        status: "authorized",
        token,
        server_id,
        user: LinkedUser {
            sub,
            username,
            role,
        },
    })
    .into_response())
}

#[cfg(test)]
mod tests;
