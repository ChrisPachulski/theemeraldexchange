//! Passwords, sessions, CSRF, rate limiting, and the request extractors that
//! decide who is calling. A session lives in one tenant's rows and is looked
//! up through that tenant's handle, so a cookie from tenant A presented on
//! tenant B's host simply is not found.

use crate::db::{Role, TenantDb, User};
use crate::error::ApiError;
use crate::ids::{TenantId, new_secret_token};
use crate::media::token::hash_token;
use crate::state::AppState;
use crate::tenancy::HostCtx;
use argon2::password_hash::{PasswordHash, PasswordVerifier, SaltString};
use argon2::{Algorithm, Argon2, Params, Version};
use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use axum::http::{HeaderMap, Method, header};
use base64::Engine;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use subtle::ConstantTimeEq;

pub const MIN_PASSWORD_LEN: usize = 10;
pub const MAX_PASSWORD_LEN: usize = 200;

// ---------------------------------------------------------------- passwords

/// Argon2id. Verification of an unknown account runs against a dummy hash so
/// "no such user" and "wrong password" cost the same.
#[derive(Clone)]
pub struct PasswordHasher {
    params: Params,
    dummy: String,
}

impl PasswordHasher {
    pub fn new(m_kib: u32, t: u32) -> Self {
        let params = Params::new(m_kib.max(8), t.max(1), 1, None).expect("argon2 params");
        let mut h = PasswordHasher {
            params,
            dummy: String::new(),
        };
        h.dummy = h.hash_blocking(&new_secret_token());
        h
    }

    fn argon(&self) -> Argon2<'static> {
        Argon2::new(Algorithm::Argon2id, Version::V0x13, self.params.clone())
    }

    pub fn hash_blocking(&self, password: &str) -> String {
        use argon2::password_hash::PasswordHasher as _;
        let salt = SaltString::encode_b64(&rand::random::<[u8; 16]>()).expect("salt");
        self.argon()
            .hash_password(password.as_bytes(), &salt)
            .expect("argon2 hash")
            .to_string()
    }

    fn verify_blocking(&self, password: &str, hash: Option<&str>) -> bool {
        let (hash, real) = match hash {
            Some(h) => (h, true),
            None => (self.dummy.as_str(), false),
        };
        let ok = PasswordHash::new(hash)
            .map(|parsed| {
                self.argon()
                    .verify_password(password.as_bytes(), &parsed)
                    .is_ok()
            })
            .unwrap_or(false);
        ok && real
    }

    pub async fn hash(&self, password: &str) -> String {
        let (me, pw) = (self.clone(), password.to_string());
        tokio::task::spawn_blocking(move || me.hash_blocking(&pw))
            .await
            .expect("hash task")
    }

    /// `false` for a wrong password AND for `hash == None`, in the same time.
    pub async fn verify(&self, password: &str, hash: Option<String>) -> bool {
        let (me, pw) = (self.clone(), password.to_string());
        tokio::task::spawn_blocking(move || me.verify_blocking(&pw, hash.as_deref()))
            .await
            .unwrap_or(false)
    }
}

pub fn password_ok(pw: &str) -> bool {
    (MIN_PASSWORD_LEN..=MAX_PASSWORD_LEN).contains(&pw.chars().count())
}

// ------------------------------------------------------------- rate limiting

/// Fixed-window attempt counter, in memory.
pub struct RateLimiter {
    max: u32,
    window: Duration,
    hits: Mutex<HashMap<String, (u32, Instant)>>,
}

impl RateLimiter {
    pub fn new(max: u32, window_secs: u64) -> Self {
        RateLimiter {
            max,
            window: Duration::from_secs(window_secs),
            hits: Mutex::new(HashMap::new()),
        }
    }

    /// Count one attempt for `key`. `Err(seconds to wait)` once over the limit.
    pub fn hit(&self, key: &str) -> Result<(), u64> {
        let now = Instant::now();
        let mut m = self.hits.lock().unwrap_or_else(|e| e.into_inner());
        if m.len() > 50_000 {
            let window = self.window;
            m.retain(|_, (_, start)| now.duration_since(*start) < window);
        }
        let e = m.entry(key.to_string()).or_insert((0, now));
        if now.duration_since(e.1) >= self.window {
            *e = (0, now);
        }
        e.0 += 1;
        if e.0 > self.max {
            Err(self
                .window
                .saturating_sub(now.duration_since(e.1))
                .as_secs()
                .max(1))
        } else {
            Ok(())
        }
    }
}

/// The caller's address for rate limiting: the socket peer, or the last
/// `X-Forwarded-For` hop when the deployment says a trusted proxy sets it.
pub fn client_addr(state: &AppState, parts: &Parts) -> String {
    if state.cfg.trust_proxy
        && let Some(v) = parts
            .headers
            .get("x-forwarded-for")
            .and_then(|v| v.to_str().ok())
        && let Some(last) = v.rsplit(',').next()
    {
        return last.trim().chars().take(64).collect();
    }
    parts
        .extensions
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|c| c.0.ip().to_string())
        .unwrap_or_else(|| "local".into())
}

/// Count an auth attempt against both the caller's address and the account.
pub fn limit_auth(
    state: &AppState,
    tenant: &TenantId,
    addr: &str,
    email: &str,
) -> Result<(), ApiError> {
    let by_addr = state.limiter.hit(&format!("{tenant}|a|{addr}"));
    let by_email = if email.is_empty() {
        Ok(())
    } else {
        state
            .limiter
            .hit(&format!("{tenant}|e|{}", email.to_lowercase()))
    };
    by_addr.and(by_email).map_err(ApiError::TooMany)
}

// ------------------------------------------------------------------ cookies

pub fn cookie_name(state: &AppState) -> &'static str {
    // `__Host-` forces Secure, Path=/ and no Domain: the cookie can never be
    // widened to a parent domain shared by other tenants.
    if state.cfg.secure_cookies {
        "__Host-studio_session"
    } else {
        "studio_session"
    }
}

pub fn session_cookie(state: &AppState, token: &str, max_age: i64) -> String {
    format!(
        "{}={}; Path=/; HttpOnly; SameSite=Lax; Max-Age={}{}",
        cookie_name(state),
        token,
        max_age,
        if state.cfg.secure_cookies {
            "; Secure"
        } else {
            ""
        }
    )
}

fn read_cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|kv| kv.trim().split_once('='))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v.to_string())
        .filter(|v| v.len() <= 128 && !v.is_empty())
}

// --------------------------------------------------------------- extractors

/// The tenant this request's host resolves to, with its scoped database handle.
#[derive(Clone)]
pub struct TenantScope {
    pub id: TenantId,
    pub slug: String,
    pub db: TenantDb,
}

impl FromRequestParts<AppState> for TenantScope {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        match parts.extensions.get::<HostCtx>() {
            Some(HostCtx::Tenant(t)) => Ok(TenantScope {
                id: t.id.clone(),
                slug: t.slug.clone(),
                db: state.db.tenant(&t.id),
            }),
            Some(HostCtx::Suspended) => Err(ApiError::Unavailable),
            _ => Err(ApiError::NotFound),
        }
    }
}

#[derive(Clone)]
pub struct Authed {
    pub user: User,
    pub csrf_token: String,
    pub token_hash: String,
}

async fn authenticate(
    state: &AppState,
    tenant: &TenantScope,
    parts: &Parts,
) -> Result<Option<Authed>, ApiError> {
    let Some(token) = read_cookie(&parts.headers, cookie_name(state)) else {
        return Ok(None);
    };
    let token_hash = hash_token(&tenant.id, &token);
    let Some(row) = tenant.db.session(&token_hash).await? else {
        return Ok(None);
    };
    // Cookie-authenticated writes must carry the session's CSRF token, which
    // only same-origin script can read (from GET /api/session).
    if !matches!(parts.method, Method::GET | Method::HEAD | Method::OPTIONS) {
        let sent = parts
            .headers
            .get("x-csrf-token")
            .map(|v| v.as_bytes())
            .unwrap_or(b"");
        if !bool::from(sent.ct_eq(row.csrf_token.as_bytes())) {
            return Err(ApiError::Csrf);
        }
    }
    Ok(Some(Authed {
        user: row.user,
        csrf_token: row.csrf_token,
        token_hash,
    }))
}

/// Anyone on a tenant host; signed in or not.
pub struct Viewer {
    pub tenant: TenantScope,
    pub auth: Option<Authed>,
}

impl Viewer {
    pub fn user(&self) -> Option<&User> {
        self.auth.as_ref().map(|a| &a.user)
    }
}

impl FromRequestParts<AppState> for Viewer {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        let tenant = TenantScope::from_request_parts(parts, state).await?;
        let auth = authenticate(state, &tenant, parts).await?;
        Ok(Viewer { tenant, auth })
    }
}

/// A signed-in account of this tenant (any role).
pub struct Member {
    pub tenant: TenantScope,
    pub auth: Authed,
}

impl FromRequestParts<AppState> for Member {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        let v = Viewer::from_request_parts(parts, state).await?;
        Ok(Member {
            tenant: v.tenant,
            auth: v.auth.ok_or(ApiError::Unauthorized)?,
        })
    }
}

/// This tenant's owner or staff.
pub struct Staff {
    pub tenant: TenantScope,
    pub auth: Authed,
}

impl FromRequestParts<AppState> for Staff {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        let m = Member::from_request_parts(parts, state).await?;
        if !m.auth.user.role.is_staff() {
            return Err(ApiError::Forbidden);
        }
        Ok(Staff {
            tenant: m.tenant,
            auth: m.auth,
        })
    }
}

/// This tenant's owner.
pub struct Owner {
    pub tenant: TenantScope,
    pub auth: Authed,
}

impl FromRequestParts<AppState> for Owner {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        let m = Member::from_request_parts(parts, state).await?;
        if m.auth.user.role != Role::Owner {
            return Err(ApiError::Forbidden);
        }
        Ok(Owner {
            tenant: m.tenant,
            auth: m.auth,
        })
    }
}

/// The platform operator: the platform host AND the operator bearer token.
/// A tenant session, whatever its role, is never an operator. On a tenant
/// host these routes do not exist (404).
pub struct Operator;

impl FromRequestParts<AppState> for Operator {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        if !matches!(parts.extensions.get::<HostCtx>(), Some(HostCtx::Platform)) {
            return Err(ApiError::NotFound);
        }
        let Some(expected) = state.cfg.operator_token.as_deref() else {
            return Err(ApiError::Unauthorized);
        };
        let addr = client_addr(state, parts);
        let sent = parts
            .headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .unwrap_or("");
        use sha2::Digest;
        let a = sha2::Sha256::digest(sent.as_bytes());
        let b = sha2::Sha256::digest(expected.as_bytes());
        if bool::from(a.ct_eq(&b)) {
            Ok(Operator)
        } else {
            state
                .limiter
                .hit(&format!("op|{addr}"))
                .map_err(ApiError::TooMany)?;
            Err(ApiError::Unauthorized)
        }
    }
}

/// A new session for `user`: returns the `Set-Cookie` value and CSRF token.
pub async fn start_session(
    state: &AppState,
    tenant: &TenantScope,
    user_id: &str,
) -> Result<(String, String), ApiError> {
    let token = new_secret_token();
    let csrf = new_secret_token();
    tenant
        .db
        .create_session(
            user_id,
            &hash_token(&tenant.id, &token),
            &csrf,
            state.cfg.session_ttl_secs,
        )
        .await?;
    Ok((
        session_cookie(state, &token, state.cfg.session_ttl_secs),
        csrf,
    ))
}

/// One-time "set your password" token for a member; only its hash is stored.
pub async fn new_claim_token(
    tenant: &TenantId,
    db: &TenantDb,
    user_id: &str,
) -> Result<String, ApiError> {
    let token = new_secret_token();
    db.create_claim(user_id, &hash_token(tenant, &token), 7 * 86_400)
        .await?;
    Ok(token)
}

pub fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_hash_roundtrip_and_dummy() {
        let h = PasswordHasher::new(8, 1);
        let hash = h.hash_blocking("correct horse battery");
        assert!(hash.starts_with("$argon2id$"));
        assert!(h.verify_blocking("correct horse battery", Some(&hash)));
        assert!(!h.verify_blocking("wrong", Some(&hash)));
        assert!(!h.verify_blocking("anything", None));
    }

    #[test]
    fn rate_limiter_blocks_after_max() {
        let r = RateLimiter::new(3, 60);
        for _ in 0..3 {
            assert!(r.hit("k").is_ok());
        }
        assert!(r.hit("k").is_err());
        assert!(r.hit("other").is_ok());
    }

    #[test]
    fn cookie_parsing() {
        let mut h = HeaderMap::new();
        h.insert(
            header::COOKIE,
            "a=1; studio_session=abc; b=2".parse().unwrap(),
        );
        assert_eq!(read_cookie(&h, "studio_session").as_deref(), Some("abc"));
        assert_eq!(read_cookie(&h, "nope"), None);
    }
}
