//! Keep the restore check inside the server.db copy. A companion manifest
//! alone would disappear in exactly the DB-only restore we need to catch.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode};
use sqlx::{ConnectOptions, Connection, SqliteConnection, SqlitePool};

use crate::AppState;
use crate::stores::StoreImages;

#[derive(Default, Serialize, Deserialize)]
pub(super) struct Inventory {
    pub media: bool,
    pub exchange: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<String>,
    // Present only on a recovery copy. The live gateway may change its
    // stores after a successful restore, but must never lose a file.
    pub json_sha256: Option<BTreeMap<String, String>>,
}

/// A service can create its DB before the gateway checks a restore. A path
/// alone cannot distinguish that empty file from the intended backup. Mark
/// the private copy, never the live database. A startup migration or scan
/// may legitimately change the database bytes before this check runs.
pub(super) async fn mark_sidecar(
    path: &std::path::Path,
    service: &str,
    generation: &str,
) -> Result<(), String> {
    let mut conn = SqliteConnectOptions::new()
        .filename(path)
        .journal_mode(SqliteJournalMode::Delete)
        .connect()
        .await
        .map_err(|e| format!("open {service} snapshot: {e}"))?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS eex_gateway_snapshot \
         (id INTEGER PRIMARY KEY CHECK(id=1), service TEXT NOT NULL, generation TEXT NOT NULL)",
    )
    .execute(&mut conn)
    .await
    .map_err(|e| format!("create {service} snapshot marker: {e}"))?;
    sqlx::query(
        "INSERT INTO eex_gateway_snapshot(id,service,generation) VALUES(1,?,?) \
         ON CONFLICT(id) DO UPDATE SET service=excluded.service, generation=excluded.generation",
    )
    .bind(service)
    .bind(generation)
    .execute(&mut conn)
    .await
    .map_err(|e| format!("write {service} snapshot marker: {e}"))?;
    conn.close()
        .await
        .map_err(|e| format!("close {service} snapshot: {e}"))?;
    media_core::backup::verify(path).await
}

async fn check_sidecar(path: &str, service: &str, generation: &str) -> Result<(), String> {
    let mut conn = SqliteConnectOptions::new()
        .filename(path)
        .read_only(true)
        .connect()
        .await
        .map_err(|e| format!("open restored {service} database: {e}"))?;
    let matches: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM eex_gateway_snapshot WHERE id=1 AND service=? AND generation=?)"
    ).bind(service).bind(generation).fetch_one(&mut conn)
        .await.map_err(|e| format!("read {service} snapshot marker: {e}"))?;
    if !matches {
        return Err(format!(
            "restore {service}.db from the same generation as server.db"
        ));
    }
    Ok(())
}

pub(super) fn checksums(images: &StoreImages) -> BTreeMap<String, String> {
    images
        .iter()
        .map(|(name, bytes)| ((*name).to_owned(), format!("{:x}", Sha256::digest(bytes))))
        .collect()
}

pub(super) async fn inventory(pool: &SqlitePool) -> Result<Option<Inventory>, String> {
    let value: Option<String> =
        sqlx::query_scalar("SELECT value FROM server_state WHERE key = 'gateway_recovery_v1'")
            .fetch_optional(pool)
            .await
            .map_err(|e| format!("read recovery state: {e}"))?;
    value
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(|e| format!("invalid recovery state: {e}"))
}

pub(super) async fn record(conn: &mut SqliteConnection, state: &Inventory) -> Result<(), String> {
    sqlx::query(
        "INSERT INTO server_state (key, value, ts) VALUES ('gateway_recovery_v1', ?, datetime('now')) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, ts = excluded.ts",
    )
    .bind(serde_json::to_string(state).map_err(|e| e.to_string())?)
    .execute(conn)
    .await
    .map_err(|e| format!("save recovery state: {e}"))?;
    Ok(())
}

/// Before claiming, scheduling work or admitting requests. An old install
/// may never have written a policy. Only an unmarked database may initialize
/// empty stores, once. New snapshots require all four exact files on restore.
pub(crate) async fn prepare(st: &AppState) -> Result<(), String> {
    let pool = &st.auth.pool;
    let prior = inventory(pool).await?;
    let first = prior.is_none();
    if first
        && !tokio::fs::try_exists(&st.config.user_policies_path)
            .await
            .map_err(|e| e.to_string())?
    {
        let members: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM members)")
            .fetch_one(pool)
            .await
            .map_err(|e| e.to_string())?;
        if members {
            tracing::error!(
                event = "recovery",
                "legacy server.db has members but no policy file. No previous restrictions can be inferred. Verify family controls and recover the original user-policies.json if applicable"
            );
        }
    }

    let ((), images) = st
        .stores
        .snapshot(first, std::future::ready(Ok(())))
        .await?;
    let mut state = prior.unwrap_or_default();
    if let Some(expected) = state.json_sha256.take() {
        if expected != checksums(&images) {
            return Err("JSON stores do not match this server.db snapshot. Restore all four files from the same gateway directory".into());
        }
        let generation = state
            .generation
            .take()
            .ok_or("missing recovery generation")?;
        for (needed, service, path) in [
            (state.media, "media", &st.config.media_db_path),
            (state.exchange, "exchange", &st.config.recommender_db_path),
        ] {
            if needed {
                check_sidecar(path, service, &generation).await?;
            }
        }
    } else if !first {
        return Ok(());
    }
    let mut conn = pool.acquire().await.map_err(|e| e.to_string())?;
    record(&mut conn, &state).await
}
