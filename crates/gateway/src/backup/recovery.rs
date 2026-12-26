//! Keep the restore check inside the server.db copy. A companion manifest
//! alone would disappear in exactly the DB-only restore we need to catch.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{SqliteConnection, SqlitePool};

use crate::AppState;
use crate::stores::StoreImages;

#[derive(Default, Serialize, Deserialize)]
pub(super) struct Inventory {
    pub media: bool,
    pub exchange: bool,
    // Present only on a recovery copy. The live gateway may change its
    // stores after a successful restore, but must never lose a file.
    pub json_sha256: Option<BTreeMap<String, String>>,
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
        for (needed, path) in [
            (state.media, &st.config.media_db_path),
            (state.exchange, &st.config.recommender_db_path),
        ] {
            if needed && !std::path::Path::new(path).is_file() {
                return Err(format!("incomplete restore: missing database {path}"));
            }
        }
    } else if !first {
        return Ok(());
    }
    let mut conn = pool.acquire().await.map_err(|e| e.to_string())?;
    record(&mut conn, &state).await
}
