//! Personal sign-in links. A member (or an admin on a member's behalf) gets a
//! one-time address, `<spa-origin>/tv/ABCDE-FGHJK`. Typed into the Apple
//! app's server address box it picks the server and signs that device in as
//! the member: no second device, no provider sign-in. It is a bearer
//! credential, so it is one use, lives seven days, and a member has at most
//! one live link (a new mint revokes the old one). Only the code's sha256 hex
//! is stored; the plaintext is returned once, at mint, and never logged.
//!
//!   POST /api/auth/device/signin-link             (RequireAuth) mint for me
//!   POST /api/admin/members/{sub}/signin-link     (RequireAdmin) mint for a member
//!   POST /api/auth/device/signin-link/redeem      {code, device_id, device_name, device_platform}
//!
//! Redeem answers like a device-link poll (the same authorized body), so the
//! apps decode it with the poll result type. Membership and role are read
//! live at redeem; a revoked member's links are revoked with them.

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde::Serialize;
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::device_link::{
    Authorized, CODE_ALPHABET, Denied, LinkedUser, normalize_code, spa_origin,
};
use crate::device_tokens::{self, MintInput};
use crate::members::{self, MemberStatus};
use crate::outcome::{Outcome, Phase, Provider, Reason, Reporter};
use crate::ratelimit::Kind;
use crate::signin::{error, internal, json_body, text};
use crate::{
    AuthMode, AuthState, Error, RequireAdmin, RequireAuth, Result, Role, js_trim, sub_namespace,
};

const CODE_LENGTH: usize = 10;
pub const SIGNIN_LINK_TTL_SECS: i64 = 7 * 86_400;
const MAX_BODY_BYTES: usize = 2048;

pub(crate) fn routes() -> Router<AuthState> {
    Router::new()
        .route("/api/auth/device/signin-link", post(mint_own))
        .route("/api/auth/device/signin-link/redeem", post(redeem))
        .route(
            "/api/admin/members/{sub}/signin-link",
            post(mint_for_member),
        )
}

/// 10 chars from the 32-letter alphabet (256 % 32 == 0, so unbiased): 50 bits.
pub fn generate_code() -> String {
    (0..CODE_LENGTH)
        .map(|_| CODE_ALPHABET[usize::from(rand::random::<u8>()) % CODE_ALPHABET.len()] as char)
        .collect()
}

/// Exactly 10 alphabet characters (no 0, O, 1, I) after normalization.
fn code_shape(code: &str) -> bool {
    code.len() == CODE_LENGTH && code.bytes().all(|b| CODE_ALPHABET.contains(&b))
}

/// "ABCDE-FGHJK": the form a person reads and types.
fn dashed(code: &str) -> String {
    format!("{}-{}", &code[..5], &code[5..])
}

fn hash_code(code: &str) -> String {
    Sha256::digest(code.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[derive(Serialize)]
struct Minted {
    code: String,
    url: String,
    expires_at: i64,
    sub: String,
}

/// Who a link signs in as: the member's record, snapshotted at mint (the
/// role is not: redeem reads it live).
pub(crate) struct Holder {
    sub: String,
    username: String,
    auth_mode: AuthMode,
}

/// The holder for an allowed `sub`: display name and provider from its
/// active members row; an ADMIN_SUBS owner with no row yet takes the
/// provider from its sub. None when no provider can be named.
async fn holder(st: &AuthState, sub: &str, fallback_name: Option<&str>) -> Result<Option<Holder>> {
    let row: Option<(Option<String>, String)> = sqlx::query_as(
        "SELECT display_name, auth_mode FROM members WHERE sub = ? AND revoked_at IS NULL",
    )
    .bind(sub)
    .fetch_optional(&st.pool)
    .await?;
    let auth_mode = row
        .as_ref()
        .and_then(|(_, m)| AuthMode::parse(m))
        .or_else(|| AuthMode::parse(sub_namespace(sub)));
    let Some(auth_mode) = auth_mode else {
        return Ok(None);
    };
    let username = row
        .and_then(|(name, _)| name)
        .map(|n| js_trim(&n).to_string())
        .filter(|n| !n.is_empty())
        .or_else(|| fallback_name.map(String::from).filter(|n| !n.is_empty()))
        .unwrap_or_else(|| sub.to_string());
    Ok(Some(Holder {
        sub: sub.to_string(),
        username,
        auth_mode,
    }))
}

/// 201 with the plaintext code (the only time it leaves the server), or 404
/// when the authorization no longer holds under the write lock.
async fn issue(
    st: &AuthState,
    h: &Holder,
    issued_by: &str,
    uri: &Uri,
    headers: &HeaderMap,
) -> Result<Response> {
    let Some((code, expires_at)) = store_link(st, h, issued_by).await? else {
        return Ok(not_found());
    };
    tracing::info!(
        event = "signin_link",
        action = "minted",
        "sign-in link minted"
    );
    Ok((
        StatusCode::CREATED,
        Json(Minted {
            url: format!("{}/tv/{}", spa_origin(st, uri, headers), dashed(&code)),
            code,
            expires_at,
            sub: h.sub.clone(),
        }),
    )
        .into_response())
}

/// Store a fresh link for `h` and revoke their earlier unredeemed ones, in
/// one write transaction. The code and its expiry, or None when the
/// authorization no longer holds.
pub(crate) async fn store_link(
    st: &AuthState,
    h: &Holder,
    issued_by: &str,
) -> Result<Option<(String, i64)>> {
    let now = st.now();
    let code = generate_code();
    let expires_at = now + SIGNIN_LINK_TTL_SECS;
    let mut tx = st.pool.begin_with("BEGIN IMMEDIATE").await?;
    // Re-checked under the write lock: a revocation (or demotion) that
    // committed after the handler's check must not be followed by a live row.
    let admin_subs = &st.config.admin_subs;
    let holder_role = members::live_role(&mut tx, admin_subs, &h.sub).await?;
    let authorized = if issued_by == h.sub {
        holder_role.is_some()
    } else {
        holder_role == Some(Role::User)
            && members::live_role(&mut tx, admin_subs, issued_by).await? == Some(Role::Admin)
    };
    if !authorized {
        tx.rollback().await?;
        return Ok(None);
    }
    sqlx::query("DELETE FROM signin_links WHERE expires_at < ?")
        .bind(now - SIGNIN_LINK_TTL_SECS)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "UPDATE signin_links SET revoked_at = ? \
         WHERE sub = ? AND consumed_at IS NULL AND revoked_at IS NULL",
    )
    .bind(now)
    .bind(&h.sub)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO signin_links \
         (code_hash, sub, issued_by, username, auth_mode, created_at, expires_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(hash_code(&code))
    .bind(&h.sub)
    .bind(issued_by)
    .bind(&h.username)
    .bind(h.auth_mode.as_str())
    .bind(now)
    .bind(expires_at)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Some((code, expires_at)))
}

/// A link for the caller. Over a cookie the session's name stands in when
/// the member row has no display name; over a Bearer that name is the
/// device's, so it does not.
async fn mint_own(
    State(st): State<AuthState>,
    RequireAuth(p): RequireAuth,
    uri: Uri,
    headers: HeaderMap,
) -> Result<Response> {
    let s = &p.session;
    let fallback = p.device.is_none().then_some(s.username.as_str());
    let Some(h) = holder(&st, &s.sub, fallback).await? else {
        return Ok(not_found());
    };
    issue(&st, &h, &s.sub, &uri, &headers).await
}

fn not_found() -> Response {
    error(StatusCode::NOT_FOUND, json!({ "error": "not_found" }))
}

/// A link for an active member, minted by an admin. Another admin's
/// identity is never handed out: they mint their own.
async fn mint_for_member(
    State(st): State<AuthState>,
    RequireAdmin(p): RequireAdmin,
    Path(sub): Path<String>,
    uri: Uri,
    headers: HeaderMap,
) -> Result<Response> {
    let admin_subs = &st.config.admin_subs;
    if members::member_status(&st.pool, admin_subs, &sub).await? != MemberStatus::Allowed {
        return Ok(not_found());
    }
    if sub != p.session.sub
        && members::effective_role(&st.pool, admin_subs, &sub).await? == Role::Admin
    {
        return Ok(error(
            StatusCode::FORBIDDEN,
            json!({ "error": "cannot_mint_for_admin" }),
        ));
    }
    let Some(h) = holder(&st, &sub, None).await? else {
        return Ok(not_found());
    };
    issue(&st, &h, &p.session.sub, &uri, &headers).await
}

#[derive(sqlx::FromRow)]
pub(crate) struct Row {
    sub: String,
    issued_by: String,
    username: String,
    auth_mode: String,
    expires_at: i64,
    consumed_at: Option<i64>,
    revoked_at: Option<i64>,
}

async fn redeem(State(st): State<AuthState>, headers: HeaderMap, body: Body) -> Response {
    let outcome = Reporter::new(&headers, Provider::Link, Phase::Check);
    outcome
        .run(redeem_inner(&st, &headers, body, &outcome))
        .await
        .unwrap_or_else(internal)
}

async fn redeem_inner(
    st: &AuthState,
    headers: &HeaderMap,
    body: Body,
    outcome: &Reporter,
) -> Result<Response> {
    if let Err(r) = st.limiter.check(headers, Kind::SigninLink, outcome) {
        return Ok(r);
    }
    let invalid = |r: Response| {
        outcome.record(Outcome::Invalid, Reason::InvalidRequest);
        r
    };
    let body = match json_body(body, MAX_BODY_BYTES).await {
        Ok(b) => b,
        Err(r) => return Ok(invalid(r)),
    };
    let code = normalize_code(body.get("code"));
    let field = |k: &str| text(&body, k).map(js_trim).unwrap_or_default();
    let device_id = field("device_id");
    if !code_shape(&code) || device_id.is_empty() {
        return Ok(invalid(error(
            StatusCode::BAD_REQUEST,
            json!({ "error": "invalid_request" }),
        )));
    }
    let device_platform = match field("device_platform") {
        "" => "unknown",
        p => p,
    };
    let device_name = match field("device_name") {
        "" => "Emerald app",
        n => n,
    };
    let denied = |reason| {
        outcome.record(Outcome::Denied, Reason::SigninLink);
        Json(Denied {
            status: "denied",
            reason,
        })
        .into_response()
    };
    let now = st.now();
    // The attacker-supplied code is hashed before the lookup: no plaintext
    // timing oracle, and the plaintext never reaches the database.
    let code_hash = hash_code(&code);
    let row: Option<Row> = sqlx::query_as(
        "SELECT sub, issued_by, username, auth_mode, expires_at, consumed_at, revoked_at \
         FROM signin_links WHERE code_hash = ?",
    )
    .bind(&code_hash)
    .fetch_optional(&st.pool)
    .await?;
    let Some(row) = row.filter(|r| r.revoked_at.is_none()) else {
        return Ok(denied("unknown_code"));
    };
    if row.consumed_at.is_some() {
        return Ok(denied("used"));
    }
    if row.expires_at < now {
        return Ok(denied("expired"));
    }
    let Some(auth_mode) = AuthMode::parse(&row.auth_mode) else {
        return Ok(denied("unknown_code"));
    };
    let keys = st.device_keys.as_deref().ok_or(Error::NoDeviceSecret)?;
    let device = Device {
        id: device_id,
        name: device_name,
        platform: device_platform,
    };
    let (token, server_id, role) =
        match issue_token(st, keys, &code_hash, &row, auth_mode, &device, now).await? {
            Issued::Token {
                token,
                server_id,
                role,
            } => (token, server_id, role),
            Issued::Used => return Ok(denied("used")),
            Issued::NotAllowed => return Ok(denied("unknown_code")),
        };
    outcome.record(Outcome::Authorized, Reason::SigninLink);
    Ok(Json(Authorized {
        status: "authorized",
        token,
        server_id,
        user: LinkedUser {
            sub: &row.sub,
            username: &row.username,
            role,
        },
    })
    .into_response())
}

/// The device a redeem signs in.
pub(crate) struct Device<'a> {
    pub(crate) id: &'a str,
    pub(crate) name: &'a str,
    pub(crate) platform: &'a str,
}

pub(crate) enum Issued {
    Token {
        token: String,
        server_id: String,
        role: Role,
    },
    /// Another redeem consumed the row first.
    Used,
    /// The member (or a delegating issuer) is no longer allowed.
    NotAllowed,
}

/// Consume the link, re-check the member (and a delegating issuer) and mint
/// the device token, in one BEGIN IMMEDIATE write transaction. A revocation
/// either commits before this takes the lock, so the read below sees it and
/// the transaction rolls back (the link stays unconsumed), or it waits for this
/// commit, and the device-token cascade that follows the revocation then
/// revokes the token row inserted here. No token row lands after a cascade.
///
/// The membership verdict is the one every sign-in uses, read live; so is the
/// role. A link an admin minted for someone else is a delegation: it never
/// yields an admin session (the member may have been promoted since), and it
/// lives only while its issuer is still an allowed admin.
pub(crate) async fn issue_token(
    st: &AuthState,
    keys: &device_tokens::Keys,
    code_hash: &str,
    row: &Row,
    auth_mode: AuthMode,
    device: &Device<'_>,
    now: i64,
) -> Result<Issued> {
    let admin_subs = &st.config.admin_subs;
    // Before the lock: it writes once, on a connection of its own.
    let server_id = crate::ensure_server_id(&st.pool).await?;
    let mut tx = st.pool.begin_with("BEGIN IMMEDIATE").await?;
    // Consume before minting, guarded, so two racing redeems mint one token.
    let won = sqlx::query(
        "UPDATE signin_links SET consumed_at = ?, consumed_device_id = ? \
         WHERE code_hash = ? AND consumed_at IS NULL AND revoked_at IS NULL AND expires_at >= ?",
    )
    .bind(now)
    .bind(device.id)
    .bind(code_hash)
    .bind(now)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if won == 0 {
        tx.rollback().await?;
        return Ok(Issued::Used);
    }
    let role = members::live_role(&mut tx, admin_subs, &row.sub).await?;
    let allowed = match role {
        None => false,
        Some(_) if row.issued_by == row.sub => true,
        Some(Role::Admin) => false,
        Some(Role::User) => {
            members::live_role(&mut tx, admin_subs, &row.issued_by).await? == Some(Role::Admin)
        }
    };
    let (Some(role), true) = (role, allowed) else {
        tx.rollback().await?;
        return Ok(Issued::NotAllowed);
    };
    let token = device_tokens::mint_on(
        &mut *tx,
        keys,
        &MintInput {
            sub: &row.sub,
            role,
            auth_mode,
            device_id: device.id,
            device_platform: device.platform,
            device_name: device.name,
            username: Some(&row.username),
            server_id: &server_id,
        },
    )
    .await?;
    tx.commit().await?;
    Ok(Issued::Token {
        token,
        server_id,
        role,
    })
}

/// A revoked member's unredeemed links die with them, both the links that
/// sign in as them and the links they issued for others (inside the revoke's
/// transaction, so no window leaves one usable).
pub(crate) async fn revoke_for_sub(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    sub: &str,
) -> Result<()> {
    sqlx::query(
        "UPDATE signin_links SET revoked_at = ? \
         WHERE (sub = ? OR issued_by = ?) AND consumed_at IS NULL AND revoked_at IS NULL",
    )
    .bind(chrono::Utc::now().timestamp())
    .bind(sub)
    .bind(sub)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests;
