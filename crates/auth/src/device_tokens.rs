//! Device tokens: the bearer JWEs paired Apple devices send. The wire format is
//! emerald-contracts' (`device_token`); this module owns the server.db side:
//! every minted jti gets a `device_tokens` row, and a token verifies only while
//! that row is live and its jti is not in `device_token_revocations`.
//!
//! The row's `expires_at` is the expiry. It starts 180 days out and slides
//! forward each time the device is used ([`Renewal`]), so a device is signed
//! out by 180 days of silence or by a revoke, never in the middle of use. The
//! JWE's own `exp` is only the first deadline: shipped apps cannot swap the
//! token they hold, so enforcing it would sign out a TV that is used every day.

use std::collections::HashMap;

use emerald_contracts::device_token::{self, DEFAULT_KID, DEFAULT_TTL_SECS, DeviceTokenError};
use emerald_contracts::{DeviceClaims, INFO_DEVICE_TOKEN, derive_key};
use sqlx::SqlitePool;

use crate::{AuthMode, Error, Result, Role, iso, valid_sub};

/// Verify keys by kid. Today one kid (`device-v1`); a rotation adds the new
/// kid here and mints with it while the old one stays for the grace window.
#[derive(Clone)]
pub struct Keys {
    keys: HashMap<String, [u8; 32]>,
}

impl Keys {
    /// HKDF(DEVICE_TOKEN_SECRET, 'eex/device-token/v1') under `device-v1`.
    pub fn from_secret(secret: &str) -> Keys {
        Keys {
            keys: HashMap::from([(
                DEFAULT_KID.to_string(),
                derive_key(secret.as_bytes(), INFO_DEVICE_TOKEN),
            )]),
        }
    }
}

pub struct MintInput<'a> {
    pub sub: &'a str,
    pub role: Role,
    /// False: the device is a plain member whatever the member's role is.
    pub admin_allowed: bool,
    pub auth_mode: AuthMode,
    /// Client-generated ULID kept in the device keychain.
    pub device_id: &'a str,
    /// Advisory ('tvos' | 'ios' | 'ipados' | 'macos'), never rejected.
    pub device_platform: &'a str,
    /// UI label, stored in the row (mutable), not in the token.
    pub device_name: &'a str,
    /// The identity's display name at pairing, stored in the row.
    pub username: Option<&'a str>,
    pub server_id: &'a str,
}

/// The sliding expiry written when a device is used: rows due before `due`
/// move to `until`. The day of slack keeps a busy device from rewriting the
/// expiry index on every request.
pub(crate) struct Renewal {
    pub(crate) due: String,
    pub(crate) until: String,
}

impl Renewal {
    const SLACK_SECS: i64 = 24 * 60 * 60;

    pub(crate) fn at(now: i64) -> Renewal {
        let until = now + DEFAULT_TTL_SECS;
        Renewal {
            due: iso_secs(until - Self::SLACK_SECS),
            until: iso_secs(until),
        }
    }
}

fn iso_secs(secs: i64) -> String {
    iso(chrono::DateTime::from_timestamp(secs, 0).unwrap_or_default())
}

/// Mint a token and insert its row.
pub async fn mint(pool: &SqlitePool, keys: &Keys, input: &MintInput<'_>) -> Result<String> {
    if !valid_sub(input.sub) {
        return Err(Error::InvalidSub);
    }
    let now = chrono::Utc::now().timestamp();
    let exp = now + DEFAULT_TTL_SECS;
    let jti = ulid::Ulid::generate().to_string();
    let claims = DeviceClaims {
        aud: "device".into(),
        iss: "eex".into(),
        sub: input.sub.into(),
        role: input.role.as_str().into(),
        auth_mode: input.auth_mode.as_str().into(),
        device_id: input.device_id.into(),
        device_platform: input.device_platform.into(),
        server_id: input.server_id.into(),
        jti: jti.clone(),
        iat: now,
        nbf: now,
        exp,
    };
    let token = device_token::encrypt(&keys.keys[DEFAULT_KID], DEFAULT_KID, &claims);
    sqlx::query(
        "INSERT INTO device_tokens \
         (jti, sub, device_id, device_name, username, platform, server_id, kid, issued_at, expires_at, admin_allowed) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&jti)
    .bind(input.sub)
    .bind(input.device_id)
    .bind(input.device_name)
    .bind(input.username)
    .bind(input.device_platform)
    .bind(input.server_id)
    .bind(DEFAULT_KID)
    .bind(iso_secs(now))
    .bind(iso_secs(exp))
    .bind(input.admin_allowed)
    .execute(pool)
    .await?;
    Ok(token)
}

/// Verify `token` at unix time `now`: a known kid decrypts it, aud/iss/role/
/// auth_mode are valid, nbf holds (30 s skew), its row exists and has not
/// expired, and its jti is not revoked. None on any failure. An `exp` in the
/// past is not a failure: the row holds the renewed expiry.
pub async fn verify(
    pool: &SqlitePool,
    keys: &Keys,
    token: &str,
    now: i64,
) -> Result<Option<DeviceClaims>> {
    let Ok(claims) = device_token::decrypt(&keys.keys, token) else {
        return Ok(None);
    };
    if Role::parse(&claims.role).is_none() || AuthMode::parse(&claims.auth_mode).is_none() {
        return Ok(None);
    }
    match device_token::enforce_time_window(&claims, now) {
        Ok(()) | Err(DeviceTokenError::Expired) => {}
        Err(e) => {
            tracing::warn!(jti = %claims.jti, "device token outside its time window: {e:?}");
            return Ok(None);
        }
    }
    let live: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM device_tokens WHERE jti = ? AND expires_at > ? \
         AND NOT EXISTS (SELECT 1 FROM device_token_revocations r WHERE r.jti = device_tokens.jti)",
    )
    .bind(&claims.jti)
    .bind(iso_secs(now))
    .fetch_optional(pool)
    .await?;
    if live.is_none() {
        tracing::warn!(jti = %claims.jti, "device token row missing, expired or revoked");
        return Ok(None);
    }
    Ok(Some(claims))
}

/// Revoke one jti. Idempotent.
pub async fn revoke(pool: &SqlitePool, jti: &str, reason: &str) -> Result<()> {
    sqlx::query(
        "INSERT OR IGNORE INTO device_token_revocations (jti, revoked_at, reason) \
         VALUES (?, datetime('now'), ?)",
    )
    .bind(jti)
    .bind(reason)
    .execute(pool)
    .await?;
    Ok(())
}

/// Revoke every token of `sub` (membership revoked or never granted).
/// Idempotent; returns how many tokens the sub holds.
pub async fn cascade_revoke_for_sub(pool: &SqlitePool, sub: &str, reason: &str) -> Result<u64> {
    let mut tx = pool.begin().await?;
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM device_tokens WHERE sub = ?")
        .bind(sub)
        .fetch_one(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT OR IGNORE INTO device_token_revocations (jti, revoked_at, reason) \
         SELECT jti, datetime('now'), ? FROM device_tokens WHERE sub = ?",
    )
    .bind(reason)
    .bind(sub)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(n as u64)
}

/// Delete rows past `expires_at` (they can no longer verify). Returns the count.
pub async fn sweep_expired(pool: &SqlitePool, now_iso: &str) -> Result<u64> {
    Ok(
        sqlx::query("DELETE FROM device_tokens WHERE expires_at < ?")
            .bind(now_iso)
            .execute(pool)
            .await?
            .rows_affected(),
    )
}

pub const DEFAULT_TOKEN_SWEEP_CRON: &str = "15 3 * * *";

/// node-cron syntax: five fields, or six with leading seconds.
fn parse_cron(expr: &str) -> Option<croner::Cron> {
    croner::parser::CronParser::builder()
        .seconds(croner::parser::Seconds::Optional)
        .build()
        .parse(expr)
        .ok()
}

/// TOKEN_SWEEP_CRON, or 03:15 with an error log when it does not parse.
fn sweep_cron(expr: &str) -> croner::Cron {
    parse_cron(expr).unwrap_or_else(|| {
        tracing::error!("invalid TOKEN_SWEEP_CRON {expr:?}; using {DEFAULT_TOKEN_SWEEP_CRON}");
        parse_cron(DEFAULT_TOKEN_SWEEP_CRON).expect("default cron parses")
    })
}

/// Run [`sweep_expired`] at every occurrence of `cron_expr` (local time, as
/// node-cron's was). Failures are `tracing::error!` (Glitchtip). The handle
/// lets shutdown abort it.
pub fn spawn_sweep(pool: SqlitePool, cron_expr: &str) -> tokio::task::JoinHandle<()> {
    let cron = sweep_cron(cron_expr);
    tokio::spawn(async move {
        let mut last = chrono::Local::now();
        loop {
            // From the later of now and the last fire, so a wake a hair early
            // never fires the same occurrence twice.
            let from = chrono::Local::now().max(last);
            let Ok(next) = cron.find_next_occurrence(&from, false) else {
                return tracing::error!("TOKEN_SWEEP_CRON has no next occurrence; sweep stopped");
            };
            let wait = (next - chrono::Local::now()).to_std().unwrap_or_default();
            tokio::time::sleep(wait).await;
            last = next;
            match sweep_expired(&pool, &crate::now_iso()).await {
                Ok(0) => {}
                Ok(n) => tracing::info!(device_tokens = n, "removed expired device tokens"),
                Err(e) => tracing::error!(error = %e, "expired-auth-row sweep failed"),
            }
        }
    })
}

#[cfg(test)]
mod tests;
