//! First-run owner claim: how a fresh install gets its owner without anyone
//! editing `ADMIN_SUBS` or configuring a sign-in provider.
//!
//!   GET  /api/setup/status   { claimed, local }
//!   POST /api/setup/claim    { code, username, password } -> the owner
//!
//! A server is *claimed* when `ADMIN_SUBS` is non-empty, when the one-way
//! `owner_claimed_by` marker is in server_state (left by a claim, and by any
//! boot with `ADMIN_SUBS` set), or when anyone was ever let in: a member, an
//! invite or a linked device, revoked or not. A household whose `ADMIN_SUBS`
//! goes missing is a misconfigured server, never one up for grabs. Otherwise it is unclaimed, the gateway serves nothing but health,
//! the SPA shell and these two routes, and the first person to present the
//! claim code becomes the owner, with a local account ([`crate::local`]).
//!
//! The claim code is the proof of ownership: only someone who can read the
//! server's console or its data directory has it. It is 8 Crockford base32
//! characters (40 bits), printed to stdout and written 0600 to `claim-code`
//! beside server.db; only its sha256 is stored. It is replaced on every boot
//! and when it expires, and after [`MAX_FAILURES`] wrong guesses it is
//! replaced and claiming is locked for [`LOCKOUT_SECS`], so a guesser on the
//! LAN gets 5 tries in 10 minutes against 2^40 and never the same code twice.
//! That lockout is also the one thing a LAN attacker can do: keep the owner
//! out (never get in). A restart clears it and prints a fresh code.
//!
//! There is deliberately no loopback or private-address shortcut. The gateway
//! sits behind docker's bridge or a loopback tunnel (cloudflared, tailscale
//! serve), so the socket peer is never the visitor, and the only client
//! address this crate reads ([`crate::client_address`]) is a proxy header.
//! The removed setup-token flow needed `SETUP_ALLOW_REMOTE` to paper over
//! exactly that; the code alone is the gate here, from any address.
//!
//! What the removed flow got wrong and this one does not repeat: it bound the
//! owner to a WebAuthn passkey, which a browser refuses on plain
//! `http://<lan-ip>`, so claiming needed an SSH tunnel or Tailscale; and a
//! lost passkey orphaned the `local:` sub for good.

use std::path::PathBuf;
use std::sync::atomic::Ordering;

use axum::body::Body;
use axum::extract::State;
use axum::http::{StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::json;
use sha2::{Digest, Sha256};
use sqlx::{SqliteConnection, SqlitePool};
use subtle::ConstantTimeEq;

use crate::config::Config;
use crate::signin::{error, json_body, text};
use crate::{AuthMode, AuthState, Result, Role, local, now_iso};

/// How long a printed code stays good. The file always holds the current one.
pub const CODE_TTL_SECS: i64 = 60 * 60;
/// Wrong guesses before the code is replaced and claiming locks.
pub const MAX_FAILURES: i64 = 5;
pub const LOCKOUT_SECS: i64 = 10 * 60;
/// The file beside server.db that holds the current code (mode 0600).
pub const CODE_FILE: &str = "claim-code";

pub(crate) const MARKER: &str = "owner_claimed_by";
const K_HASH: &str = "claim_code_hash";
const K_EXPIRES: &str = "claim_code_expires_at";
const K_FAILURES: &str = "claim_failures";
const K_LOCKED: &str = "claim_locked_until";
/// Crockford base32: no I, L, O or U.
const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
const CODE_LEN: usize = 8;
const MAX_BODY_BYTES: usize = 4096;

pub(crate) fn routes() -> Router<AuthState> {
    Router::new()
        .route("/api/setup/status", get(status))
        .route("/api/setup/claim", post(claim))
}

async fn get_state(conn: &mut SqliteConnection, key: &str) -> Result<Option<String>> {
    Ok(
        sqlx::query_scalar("SELECT value FROM server_state WHERE key = ?")
            .bind(key)
            .fetch_optional(conn)
            .await?,
    )
}

async fn set_state(conn: &mut SqliteConnection, key: &str, value: &str) -> Result<()> {
    sqlx::query(
        "INSERT INTO server_state (key, value, ts) VALUES (?, ?, ?) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, ts = excluded.ts",
    )
    .bind(key)
    .bind(value)
    .bind(now_iso())
    .execute(conn)
    .await?;
    Ok(())
}

async fn get_secs(conn: &mut SqliteConnection, key: &str) -> Result<Option<i64>> {
    Ok(get_state(conn, key).await?.and_then(|v| v.parse().ok()))
}

/// The claimed verdict, read on `conn` (inside the claim transactions).
async fn claimed_on(conn: &mut SqliteConnection, admin_subs: &[String]) -> Result<bool> {
    if !admin_subs.is_empty() {
        return Ok(true);
    }
    let owned: i64 = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM server_state WHERE key = ?) \
             OR EXISTS(SELECT 1 FROM members) \
             OR EXISTS(SELECT 1 FROM invites) \
             OR EXISTS(SELECT 1 FROM device_tokens)",
    )
    .bind(MARKER)
    .fetch_one(conn)
    .await?;
    Ok(owned != 0)
}

/// Does this server have an owner? `ADMIN_SUBS` answers before any DB read.
pub async fn claimed(pool: &SqlitePool, admin_subs: &[String]) -> Result<bool> {
    if !admin_subs.is_empty() {
        return Ok(true);
    }
    claimed_on(&mut *pool.acquire().await?, admin_subs).await
}

/// [`claimed`], remembered once true: a claim is one-way, so a claimed
/// server pays one atomic load per request and an unclaimed one a query.
pub async fn is_claimed(st: &AuthState) -> Result<bool> {
    if st.claimed.load(Ordering::Relaxed) {
        return Ok(true);
    }
    let claimed = claimed(&st.pool, &st.config.admin_subs).await?;
    if claimed {
        st.claimed.store(true, Ordering::Relaxed);
    }
    Ok(claimed)
}

fn hash_code(code: &str) -> [u8; 32] {
    Sha256::digest(code.as_bytes()).into()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A typed code as stored: separators dropped, uppercased, and the Crockford
/// look-alikes folded (I and L read as 1, O as 0).
fn normalize_code(raw: &str) -> String {
    raw.chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| match c.to_ascii_uppercase() {
            'I' | 'L' => '1',
            'O' => '0',
            c => c,
        })
        .collect()
}

/// `XXXX-XXXX` for the console and the file.
fn display_code(code: &str) -> String {
    format!("{}-{}", &code[..CODE_LEN / 2], &code[CODE_LEN / 2..])
}

/// `N` random characters of the code alphabet, 5 bits each.
pub(crate) fn random_code<const N: usize>() -> String {
    rand::random::<[u8; N]>()
        .iter()
        .map(|b| ALPHABET[(b & 31) as usize] as char)
        .collect()
}

/// Replace the code on `conn` and reset the failure count. The caller
/// publishes the returned plaintext after its transaction commits.
async fn mint(conn: &mut SqliteConnection, now: i64) -> Result<String> {
    let code = random_code::<CODE_LEN>();
    set_state(conn, K_HASH, &hex(&hash_code(&code))).await?;
    set_state(conn, K_EXPIRES, &(now + CODE_TTL_SECS).to_string()).await?;
    set_state(conn, K_FAILURES, "0").await?;
    Ok(code)
}

pub fn code_path(config: &Config) -> PathBuf {
    std::path::Path::new(&config.server_db_path)
        .parent()
        .unwrap_or_else(|| std::path::Path::new(""))
        .join(CODE_FILE)
}

/// Hand the code to the operator: the 0600 file and stdout. Deliberately
/// `println!`, not tracing: tracing events also become telemetry breadcrumbs,
/// and the code must reach nothing but this machine's console.
fn publish(config: &Config, code: &str) {
    let path = code_path(config);
    let shown = display_code(code);
    let written = write_private(&path, &format!("{shown}\n"));
    if let Err(e) = &written {
        tracing::warn!(event = "claim_code_file", error = %e, "could not write the claim code file");
    }
    let file = match written {
        Ok(()) => format!("(also in {})", path.display()),
        Err(_) => "(the claim code file could not be written)".to_string(),
    };
    println!(
        "\n[setup] ================================================================\n\
         [setup] This server has no owner yet. Open it in a browser and enter\n\
         [setup] this one-time claim code to become the owner:\n\
         [setup]\n\
         [setup]     {shown}\n\
         [setup]\n\
         [setup] {file}\n\
         [setup] It is replaced after {} minutes, after {MAX_FAILURES} wrong guesses and on restart.\n\
         [setup] ================================================================\n",
        CODE_TTL_SECS / 60
    );
}

fn write_private(path: &std::path::Path, contents: &str) -> std::io::Result<()> {
    use std::io::Write;
    // Removed first: an existing file would keep whatever mode it had.
    let _ = std::fs::remove_file(path);
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)?.write_all(contents.as_bytes())
}

/// Boot hook. Unclaimed: mint a fresh code (dropping any lockout: only the
/// operator can restart the server) and publish it. Claimed: remove a stale
/// code file. Returns whether the server is claimed.
pub async fn boot(pool: &SqlitePool, config: &Config) -> Result<bool> {
    if let Some(owner) = config.admin_subs.first() {
        // An owner named only in the environment leaves no row, so losing the
        // variable later would put the server up for grabs. Not worth failing
        // the boot over.
        let kept =
            sqlx::query("INSERT OR IGNORE INTO server_state (key, value, ts) VALUES (?, ?, ?)")
                .bind(MARKER)
                .bind(owner)
                .bind(now_iso())
                .execute(pool)
                .await;
        if let Err(e) = kept {
            tracing::warn!(event = "claim_marker", error = %e, "could not record that this server has an owner");
        }
        let _ = std::fs::remove_file(code_path(config));
        return Ok(true);
    }
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    if claimed_on(&mut tx, &config.admin_subs).await? {
        drop(tx);
        let _ = std::fs::remove_file(code_path(config));
        return Ok(true);
    }
    let code = mint(&mut tx, chrono::Utc::now().timestamp()).await?;
    sqlx::query("DELETE FROM server_state WHERE key = ?")
        .bind(K_LOCKED)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    publish(config, &code);
    Ok(false)
}

/// Replace an expired (or never minted) code so the file is current by the
/// time the operator reads it. No-op on a claimed server.
async fn refresh_code(st: &AuthState) -> Result<()> {
    let now = st.now();
    let mut tx = st.pool.begin_with("BEGIN IMMEDIATE").await?;
    if claimed_on(&mut tx, &st.config.admin_subs).await? {
        return Ok(());
    }
    if get_secs(&mut tx, K_EXPIRES).await?.is_some_and(|e| e > now) {
        return Ok(());
    }
    let code = mint(&mut tx, now).await?;
    tx.commit().await?;
    publish(&st.config, &code);
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Ok,
    Wrong,
    /// The code on file had expired; a new one was published.
    Expired,
    /// Seconds until claiming unlocks.
    Locked(i64),
    Claimed,
}

/// Is `code` the live claim code right now? Read-only on `conn`.
async fn judge(
    conn: &mut SqliteConnection,
    admin_subs: &[String],
    code: &str,
    now: i64,
) -> Result<Verdict> {
    if claimed_on(conn, admin_subs).await? {
        return Ok(Verdict::Claimed);
    }
    if let Some(until) = get_secs(conn, K_LOCKED).await?
        && until > now
    {
        return Ok(Verdict::Locked(until - now));
    }
    let stored = get_state(conn, K_HASH).await?;
    let expires = get_secs(conn, K_EXPIRES).await?;
    let (Some(stored), Some(expires)) = (stored, expires) else {
        return Ok(Verdict::Expired);
    };
    if expires <= now {
        return Ok(Verdict::Expired);
    }
    // Both sides are sha256 hex of equal length, compared in constant time.
    let presented = hex(&hash_code(&normalize_code(code)));
    Ok(
        if bool::from(presented.as_bytes().ct_eq(stored.as_bytes())) {
            Verdict::Ok
        } else {
            Verdict::Wrong
        },
    )
}

/// [`judge`], counting a wrong guess: the fifth replaces the code and locks
/// claiming. An expired code is replaced here too.
async fn attempt(st: &AuthState, code: &str) -> Result<Verdict> {
    let now = st.now();
    let mut tx = st.pool.begin_with("BEGIN IMMEDIATE").await?;
    let verdict = judge(&mut tx, &st.config.admin_subs, code, now).await?;
    let fresh = match verdict {
        Verdict::Ok | Verdict::Claimed | Verdict::Locked(_) => return Ok(verdict),
        Verdict::Expired => Some(mint(&mut tx, now).await?),
        Verdict::Wrong => {
            let failures = get_secs(&mut tx, K_FAILURES).await?.unwrap_or(0) + 1;
            if failures >= MAX_FAILURES {
                set_state(&mut tx, K_LOCKED, &(now + LOCKOUT_SECS).to_string()).await?;
                Some(mint(&mut tx, now).await?)
            } else {
                set_state(&mut tx, K_FAILURES, &failures.to_string()).await?;
                None
            }
        }
    };
    tx.commit().await?;
    if let Some(code) = fresh {
        if verdict == Verdict::Wrong {
            tracing::warn!(
                event = "claim_lockout",
                lockout_secs = LOCKOUT_SECS,
                "too many wrong claim codes; claiming is locked and the code was replaced"
            );
        }
        publish(&st.config, &code);
    }
    Ok(verdict)
}

/// Create the owner: the local account, its admin members row and the one-way
/// marker, in one BEGIN IMMEDIATE transaction that re-judges the code. Two
/// claimers holding the right code serialise here and the second sees
/// `Claimed`.
async fn finalize(
    st: &AuthState,
    code: &str,
    sub: &str,
    username: &str,
    display_name: &str,
    password_hash: &str,
) -> Result<std::result::Result<(), Refusal>> {
    let mut tx = st.pool.begin_with("BEGIN IMMEDIATE").await?;
    match judge(&mut tx, &st.config.admin_subs, code, st.now()).await? {
        Verdict::Ok => {}
        other => return Ok(Err(Refusal::Code(other))),
    }
    if let Err(e) = local::insert_account(&mut tx, sub, username, password_hash).await {
        // A leftover account row from before a restore; never on a fresh db.
        if local::is_unique_violation(&e) {
            return Ok(Err(Refusal::UsernameTaken));
        }
        return Err(e.into());
    }
    let now = now_iso();
    sqlx::query(
        "INSERT INTO members (sub, display_name, role, auth_mode, invited_by, joined_at, revoked_at) \
         VALUES (?, ?, ?, ?, NULL, ?, NULL)",
    )
    .bind(sub)
    .bind(display_name)
    .bind(Role::Admin)
    .bind(AuthMode::Local.as_str())
    .bind(&now)
    .execute(&mut *tx)
    .await?;
    // A plain INSERT: the primary key refuses a second marker.
    sqlx::query("INSERT INTO server_state (key, value, ts) VALUES (?, ?, ?)")
        .bind(MARKER)
        .bind(sub)
        .bind(&now)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM server_state WHERE key IN (?, ?, ?, ?)")
        .bind(K_HASH)
        .bind(K_EXPIRES)
        .bind(K_FAILURES)
        .bind(K_LOCKED)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Ok(()))
}

enum Refusal {
    Code(Verdict),
    UsernameTaken,
}

fn gone() -> Response {
    error(StatusCode::GONE, json!({ "error": "already_claimed" }))
}

fn refuse(verdict: Verdict) -> Response {
    match verdict {
        Verdict::Claimed => gone(),
        Verdict::Locked(secs) => (
            StatusCode::TOO_MANY_REQUESTS,
            [(header::RETRY_AFTER, secs.max(1).to_string())],
            Json(json!({ "error": "claim_locked" })),
        )
            .into_response(),
        Verdict::Expired => error(StatusCode::FORBIDDEN, json!({ "error": "code_expired" })),
        // `Ok` only reaches here when the code changed under the caller.
        Verdict::Wrong | Verdict::Ok => {
            error(StatusCode::FORBIDDEN, json!({ "error": "invalid_code" }))
        }
    }
}

/// GET /api/setup/status. Public: an unclaimed server already says so by
/// refusing everything else. `local` tells the sign-in page whether to offer
/// the username and password form.
async fn status(State(st): State<AuthState>) -> Result<Response> {
    #[derive(serde::Serialize)]
    struct Status {
        claimed: bool,
        local: bool,
    }
    let claimed = is_claimed(&st).await?;
    if !claimed {
        refresh_code(&st).await?;
    }
    Ok(Json(Status {
        claimed,
        local: claimed && local::enabled(&st).await?,
    })
    .into_response())
}

/// POST /api/setup/claim. 410 for good once the server has an owner.
async fn claim(State(st): State<AuthState>, uri: Uri, body: Body) -> Result<Response> {
    if is_claimed(&st).await? {
        return Ok(gone());
    }
    let body = match json_body(body, MAX_BODY_BYTES).await {
        Ok(b) => b,
        Err(r) => return Ok(r),
    };
    // Shape first, so a typo in the name never spends a guess; nothing here
    // depends on the code, so it tells a guesser nothing.
    let invalid = |code: &str| error(StatusCode::BAD_REQUEST, json!({ "error": code }));
    let Some(code) = text(&body, "code").filter(|c| !c.is_empty() && c.len() <= 64) else {
        return Ok(invalid("invalid_request"));
    };
    let display_name = text(&body, "username").unwrap_or_default().trim();
    let Some(username) = local::normalize_username(display_name) else {
        return Ok(invalid("invalid_username"));
    };
    let Some(password) = text(&body, "password").filter(|p| local::valid_password(p)) else {
        return Ok(invalid("weak_password"));
    };

    // The code is judged (and a wrong guess counted) before argon2 runs, so a
    // guesser cannot make the server hash; then judged again with the write.
    match attempt(&st, code).await? {
        Verdict::Ok => {}
        other => return Ok(refuse(other)),
    }
    let hash = local::hash_password(password.to_string()).await?;
    let sub = local::new_sub();
    match finalize(&st, code, &sub, &username, display_name, &hash).await? {
        Ok(()) => {}
        Err(Refusal::Code(verdict)) => return Ok(refuse(verdict)),
        Err(Refusal::UsernameTaken) => {
            return Ok(error(
                StatusCode::CONFLICT,
                json!({ "error": "username_taken" }),
            ));
        }
    }
    st.claimed.store(true, Ordering::Relaxed);
    let _ = std::fs::remove_file(code_path(&st.config));
    tracing::info!(
        event = "server_claimed",
        "the server was claimed by its first owner"
    );
    Ok(local::authorized(
        &st,
        &uri,
        &sub,
        display_name,
        Role::Admin,
    ))
}

#[cfg(test)]
mod tests;
