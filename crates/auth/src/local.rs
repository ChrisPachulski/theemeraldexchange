//! Local accounts: a username and an argon2id password behind a
//! `local:<ulid>` sub, for an install with no external sign-in provider.
//!
//!   POST /api/auth/local/login    username + password -> session cookie
//!   POST /api/auth/local/signup   invite code + username + password
//!
//! The password proves identity only; access is still the members allowlist,
//! so a revoked member with the right password is refused. An account is
//! created in exactly two places: the first-run owner claim ([`crate::claim`])
//! and a sign-up that redeems an owner-issued invite. Both routes answer 404
//! until local accounts are on ([`enabled`]): an install with a provider
//! configured and no local account keeps its sign-in surface unchanged.
//!
//! A forgotten password is replaced from the server machine only
//! ([`reset_password`]): there is no HTTP route for it.
//!
//! Passwords work over plain http on a LAN address, which WebAuthn does not
//! (the reason the passkey claim was removed). The cost is that the password
//! crosses the LAN in the clear unless the server is behind TLS.

use std::sync::OnceLock;

use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::{Algorithm, Argon2, Params, Version};
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::json;

use crate::invites::{self, Redeem};
use crate::members::{self, MemberStatus};
use crate::outcome::{Outcome, Phase, Provider, Reason, Reporter};
use crate::ratelimit::Kind;
use crate::session::{self, Session};
use crate::signin::{denied, error, internal, read_body, text};
use crate::{AuthMode, AuthState, Error, Result, Role, now_iso};

pub const USERNAME_MIN: usize = 3;
pub const USERNAME_MAX: usize = 32;
pub const PASSWORD_MIN: usize = 10;
/// Bounds the argon2 input; a passphrase is far shorter.
pub const PASSWORD_MAX: usize = 256;

pub(crate) fn routes() -> Router<AuthState> {
    Router::new()
        .route("/api/auth/local/login", post(login))
        .route("/api/auth/local/signup", post(signup))
}

/// The sign-in key for a typed name: trimmed and lowercased, 3 to 32 of
/// `a-z 0-9 . _ -`. None for anything else.
pub fn normalize_username(raw: &str) -> Option<String> {
    let name = raw.trim().to_ascii_lowercase();
    let ok = (USERNAME_MIN..=USERNAME_MAX).contains(&name.len())
        && name.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
        });
    ok.then_some(name)
}

pub fn valid_password(password: &str) -> bool {
    (PASSWORD_MIN..=PASSWORD_MAX).contains(&password.chars().count())
}

/// argon2id, 19 MiB, 2 passes, 1 lane (the OWASP minimum): about the most a
/// small NAS can spend per sign-in without the limiter becoming the product.
fn argon2() -> Argon2<'static> {
    let params = Params::new(19 * 1024, 2, 1, None).expect("static argon2 params");
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
}

/// The PHC string for `password`, hashed off the async workers.
pub(crate) async fn hash_password(password: String) -> Result<String> {
    tokio::task::spawn_blocking(move || {
        let salt = SaltString::encode_b64(&rand::random::<[u8; 16]>()).ok()?;
        argon2()
            .hash_password(password.as_bytes(), &salt)
            .map(|h| h.to_string())
            .ok()
    })
    .await
    .ok()
    .flatten()
    .ok_or(Error::PasswordHash)
}

/// True when `password` matches the stored PHC string (compared in constant
/// time by the verifier). A malformed stored hash is false.
async fn verify_password(hash: String, password: String) -> bool {
    tokio::task::spawn_blocking(move || {
        PasswordHash::new(&hash).is_ok_and(|parsed| {
            argon2()
                .verify_password(password.as_bytes(), &parsed)
                .is_ok()
        })
    })
    .await
    .unwrap_or(false)
}

/// A real hash of a random password: an unknown username is verified against
/// it, so a miss costs the same argon2 pass as a wrong password.
async fn decoy_hash() -> Result<String> {
    static DECOY: OnceLock<String> = OnceLock::new();
    if let Some(h) = DECOY.get() {
        return Ok(h.clone());
    }
    let random: [u8; 32] = rand::random();
    let hash = hash_password(random.iter().map(|b| format!("{b:02x}")).collect()).await?;
    Ok(DECOY.get_or_init(|| hash).clone())
}

pub(crate) fn new_sub() -> String {
    format!("local:{}", ulid::Ulid::generate())
}

/// Write the credential row inside the caller's transaction. A taken
/// username is a UNIQUE violation ([`is_unique_violation`]).
pub(crate) async fn insert_account(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    sub: &str,
    username: &str,
    password_hash: &str,
) -> std::result::Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO local_accounts (sub, username, password_hash, created_at) VALUES (?, ?, ?, ?)",
    )
    .bind(sub)
    .bind(username)
    .bind(password_hash)
    .bind(now_iso())
    .execute(&mut **tx)
    .await
    .map(|_| ())
}

pub(crate) fn is_unique_violation(e: &sqlx::Error) -> bool {
    e.as_database_error()
        .is_some_and(|d| d.is_unique_violation())
}

/// Recovery for a forgotten password: give `username` (or, without one, the
/// owner who claimed the server) a fresh random password and return
/// `(username, password)`. None when there is no such account. Reached only
/// by the `reset-password` command, so the proof is the same as the claim's:
/// access to the server's own console. It never creates an account or changes
/// a role, and existing sessions stay signed in.
pub async fn reset_password(
    pool: &sqlx::SqlitePool,
    username: Option<&str>,
) -> Result<Option<(String, String)>> {
    let row: Option<(String, String)> = match username {
        Some(raw) => {
            let Some(name) = normalize_username(raw) else {
                return Ok(None);
            };
            sqlx::query_as("SELECT sub, username FROM local_accounts WHERE username = ?")
                .bind(name)
                .fetch_optional(pool)
                .await?
        }
        None => {
            sqlx::query_as(
                "SELECT a.sub, a.username FROM local_accounts a \
                 JOIN server_state s ON s.key = ? AND s.value = a.sub",
            )
            .bind(crate::claim::MARKER)
            .fetch_optional(pool)
            .await?
        }
    };
    let Some((sub, username)) = row else {
        return Ok(None);
    };
    let password = random_password();
    let hash = hash_password(password.clone()).await?;
    sqlx::query("UPDATE local_accounts SET password_hash = ? WHERE sub = ?")
        .bind(hash)
        .bind(sub)
        .execute(pool)
        .await?;
    Ok(Some((username, password)))
}

/// 80 bits, in the claim code's alphabet and grouping.
fn random_password() -> String {
    crate::claim::random_code::<16>()
        .as_bytes()
        .chunks(4)
        .map(|c| String::from_utf8_lossy(c).into_owned())
        .collect::<Vec<_>>()
        .join("-")
}

/// A sign-in name made from a free-form display name: "Zoe Lee" is `zoe-lee`.
fn sign_in_name(display: &str) -> String {
    let name: String = display
        .to_lowercase()
        .chars()
        .map(|c| if c.is_whitespace() { '-' } else { c })
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        .take(USERNAME_MAX - 3) // room for a number
        .collect();
    normalize_username(name.trim_matches('-')).unwrap_or_else(|| "member".into())
}

/// Version 0.9 signed `local:` members in with passkeys, which are gone: they
/// are still members, but nothing lets them in once their browser session ends.
/// Give each a password on the same sub, so their history stays theirs, and
/// return `(display name, sign-in name, password)`. Members who have a password,
/// use a provider or were removed are left alone, so a second run finds nobody.
/// Reached only by a command on the server, like [`reset_password`].
pub async fn passwords_for_passkey_members(
    pool: &sqlx::SqlitePool,
) -> Result<Vec<(String, String, String)>> {
    let members: Vec<(String, String)> = sqlx::query_as(
        "SELECT sub, COALESCE(display_name, '') FROM members m \
         WHERE sub LIKE 'local:%' AND revoked_at IS NULL \
           AND NOT EXISTS (SELECT 1 FROM local_accounts a WHERE a.sub = m.sub) \
         ORDER BY joined_at, sub",
    )
    .fetch_all(pool)
    .await?;
    let mut given = Vec::new();
    for (sub, display) in members {
        let base = sign_in_name(&display);
        let password = random_password();
        let hash = hash_password(password.clone()).await?;
        // Display names repeat; a sign-in name does not.
        let mut name = base.clone();
        let mut n = 1;
        loop {
            let mut tx = pool.begin().await?;
            match insert_account(&mut tx, &sub, &name, &hash).await {
                Ok(()) => {
                    tx.commit().await?;
                    break;
                }
                Err(e) if is_unique_violation(&e) && n < 100 => {
                    n += 1;
                    name = format!("{base}{n}");
                }
                Err(e) => return Err(e.into()),
            }
        }
        given.push((display, name, password));
    }
    Ok(given)
}

/// Local sign-in is offered when an account exists, or when no external
/// provider is configured (invites would otherwise have nowhere to land).
pub async fn enabled(st: &AuthState) -> Result<bool> {
    let c = &st.config;
    if !(c.plex_configured()
        || c.apple_configured()
        || c.google_configured()
        || c.workos_configured())
    {
        return Ok(true);
    }
    Ok(
        sqlx::query_scalar::<_, i64>("SELECT EXISTS(SELECT 1 FROM local_accounts)")
            .fetch_one(&st.pool)
            .await?
            != 0,
    )
}

fn not_found() -> Response {
    error(StatusCode::NOT_FOUND, json!({ "error": "not_found" }))
}

fn invalid(outcome: &Reporter, code: &str) -> Response {
    outcome.record(Outcome::Invalid, Reason::InvalidRequest);
    error(StatusCode::BAD_REQUEST, json!({ "error": code }))
}

/// The session cookie and the `authorized` body every sign-in answers with.
pub(crate) fn authorized(
    st: &AuthState,
    uri: &Uri,
    sub: &str,
    username: &str,
    role: Role,
) -> Response {
    let cookie = session::mint(
        &st.session_key,
        &Session {
            sub: sub.to_string(),
            username: username.to_string(),
            role,
            auth_mode: AuthMode::Local,
            plex_auth_token: None,
        },
        st.now(),
    );
    let https = uri.scheme_str() == Some("https");
    (
        [(
            header::SET_COOKIE,
            session::set_cookie(&st.config, &cookie, https),
        )],
        Json(json!({
            "status": "authorized",
            "user": { "sub": sub, "username": username, "role": role },
        })),
    )
        .into_response()
}

/// POST /api/auth/local/login.
async fn login(State(st): State<AuthState>, uri: Uri, headers: HeaderMap, body: Body) -> Response {
    let outcome = Reporter::new(&headers, Provider::Local, Phase::IdentityVerify);
    outcome
        .run(login_inner(&st, &uri, &headers, body, &outcome))
        .await
        .unwrap_or_else(internal)
}

async fn login_inner(
    st: &AuthState,
    uri: &Uri,
    headers: &HeaderMap,
    body: Body,
    outcome: &Reporter,
) -> Result<Response> {
    if !enabled(st).await? {
        return Ok(not_found());
    }
    if let Err(r) = st.limiter.check(headers, Kind::Local, outcome) {
        return Ok(r);
    }
    let body = match read_body(body, outcome).await {
        Ok(b) => b,
        Err(r) => return Ok(r),
    };
    let (Some(username), Some(password)) = (text(&body, "username"), text(&body, "password"))
    else {
        return Ok(invalid(outcome, "invalid_request"));
    };
    let bad_credentials = || {
        outcome.record(Outcome::Invalid, Reason::IdentityTokenInvalid);
        error(
            StatusCode::UNAUTHORIZED,
            json!({ "error": "invalid_credentials" }),
        )
    };
    // An over-long password never reaches argon2 (it cannot match anyway).
    let (Some(username), true) = (
        normalize_username(username),
        password.chars().count() <= PASSWORD_MAX,
    ) else {
        return Ok(bad_credentials());
    };
    // Five tries a minute per name, on top of the route's global bucket.
    if let Err(r) = st
        .limiter
        .check_identity(Kind::Local, Some(&username), outcome)
    {
        return Ok(r);
    }

    let row: Option<(String, String)> =
        sqlx::query_as("SELECT sub, password_hash FROM local_accounts WHERE username = ?")
            .bind(&username)
            .fetch_optional(&st.pool)
            .await?;
    let known = row.is_some();
    let (sub, hash) = match row {
        Some(r) => r,
        None => (String::new(), decoy_hash().await?),
    };
    if !verify_password(hash, password.to_string()).await || !known {
        return Ok(bad_credentials());
    }
    if members::member_status(&st.pool, &st.config.admin_subs, &sub).await? != MemberStatus::Allowed
    {
        return Ok(denied(outcome));
    }
    let role = members::effective_role(&st.pool, &st.config.admin_subs, &sub).await?;
    let display_name = members::is_member(&st.pool, &sub)
        .await?
        .and_then(|m| m.display_name)
        .unwrap_or(username);
    outcome.record(Outcome::Authorized, Reason::Cookie);
    Ok(authorized(st, uri, &sub, &display_name, role))
}

/// POST /api/auth/local/signup: redeem an invite into a new local account.
async fn signup(State(st): State<AuthState>, uri: Uri, headers: HeaderMap, body: Body) -> Response {
    let outcome = Reporter::new(&headers, Provider::Local, Phase::IdentityVerify);
    outcome
        .run(signup_inner(&st, &uri, &headers, body, &outcome))
        .await
        .unwrap_or_else(internal)
}

async fn signup_inner(
    st: &AuthState,
    uri: &Uri,
    headers: &HeaderMap,
    body: Body,
    outcome: &Reporter,
) -> Result<Response> {
    if !enabled(st).await? {
        return Ok(not_found());
    }
    if let Err(r) = st.limiter.check(headers, Kind::Local, outcome) {
        return Ok(r);
    }
    let body = match read_body(body, outcome).await {
        Ok(b) => b,
        Err(r) => return Ok(r),
    };
    let Some(invite) = text(&body, "inviteCode").filter(|c| !c.is_empty()) else {
        return Ok(denied(outcome));
    };
    let display_name = text(&body, "username").unwrap_or_default().trim();
    let Some(username) = normalize_username(display_name) else {
        return Ok(invalid(outcome, "invalid_username"));
    };
    let Some(password) = text(&body, "password").filter(|p| valid_password(p)) else {
        return Ok(invalid(outcome, "weak_password"));
    };
    // Hashed before the write lock is taken: argon2 must not hold it.
    let hash = hash_password(password.to_string()).await?;
    let sub = new_sub();

    // The invite is judged first, so only a holder of a live invite can learn
    // that a username is taken.
    let mut tx = st.pool.begin_with("BEGIN IMMEDIATE").await?;
    let refusal =
        match invites::redeem_in(&mut tx, invite, &sub, Some(display_name), AuthMode::Local).await?
        {
            Redeem::Created => None,
            // A fresh ulid is never already a member.
            Redeem::AlreadyMember | Redeem::Invalid => Some("invite_invalid"),
            Redeem::Expired => Some("invite_expired"),
            Redeem::Exhausted => Some("invite_used"),
            Redeem::Revoked => Some("invite_revoked"),
        };
    if let Some(reason) = refusal {
        outcome.record(Outcome::Denied, Reason::NoInvite);
        return Ok(error(
            StatusCode::FORBIDDEN,
            json!({ "status": "denied", "reason": reason }),
        ));
    }
    match insert_account(&mut tx, &sub, &username, &hash).await {
        Ok(()) => {}
        // Dropping tx gives the invite its use back.
        Err(e) if is_unique_violation(&e) => {
            outcome.record(Outcome::Invalid, Reason::InvalidRequest);
            return Ok(error(
                StatusCode::CONFLICT,
                json!({ "error": "username_taken" }),
            ));
        }
        Err(e) => return Err(e.into()),
    }
    tx.commit().await?;

    let role = members::effective_role(&st.pool, &st.config.admin_subs, &sub).await?;
    outcome.record(Outcome::Authorized, Reason::Cookie);
    Ok(authorized(st, uri, &sub, display_name, role))
}

#[cfg(test)]
mod tests;
