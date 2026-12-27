//! Gateway recovery sets. Every generation includes server.db plus the four
//! JSON stores, media.db and exchange.db where visible. IPTV schedules its
//! own snapshots. Protect secrets separately, as described in DEPLOY.md.

use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode};
use sqlx::{ConnectOptions, Connection, SqliteConnection};
use tokio::task::JoinHandle;

use crate::AppState;
use crate::stores::write_private;

mod generation;
mod recovery;

use generation::{MANIFEST, Staging};
pub(crate) use recovery::prepare;
use recovery::{Inventory, checksums, inventory, record};

pub const DEFAULT_DB_BACKUP_CRON: &str = "30 3 * * *";

/// Use the same checked SQLite snapshot (including omission of rebuildable
/// audio fingerprints). Only our private directory is visible to its pruner.
async fn database(
    conn: &mut SqliteConnection,
    dir: &Path,
    prefix: &str,
    now: DateTime<Utc>,
) -> Result<PathBuf, String> {
    let copy = media_core::backup::snapshot(conn, dir, prefix, 1, now).await?;
    let path = dir.join(format!("{prefix}.db"));
    tokio::fs::rename(copy, &path)
        .await
        .map_err(|e| format!("rename {prefix} snapshot: {e}"))?;
    Ok(path)
}

async fn sidecar(
    dir: &Path,
    prefix: &str,
    path: &str,
    required: bool,
    generation: &str,
    now: DateTime<Utc>,
) -> Result<bool, String> {
    if !tokio::fs::try_exists(path)
        .await
        .map_err(|e| format!("inspect {path}: {e}"))?
    {
        if required {
            return Err(format!(
                "previously backed up {prefix}.db is missing at {path}"
            ));
        }
        // Some gateways never have a local mount for this service.
        return Ok(false);
    }
    let mut conn = SqliteConnectOptions::new()
        .filename(path)
        .read_only(true)
        .busy_timeout(std::time::Duration::from_secs(5))
        .connect()
        .await
        .map_err(|e| format!("open {prefix}.db: {e}"))?;
    let copy = database(&mut conn, dir, prefix, now).await?;
    recovery::mark_sidecar(&copy, prefix, generation).await?;
    Ok(true)
}

async fn stage(st: &AppState, dir: &Path, now: DateTime<Utc>) -> Result<Inventory, String> {
    let pool = &st.auth.pool;
    let mut state = inventory(pool)
        .await?
        .ok_or("gateway stores have not been initialized")?;
    if state.json_sha256.is_some() {
        return Err("pending recovery has not been verified".into());
    }
    let (server, images) = {
        let mut conn = pool
            .acquire()
            .await
            .map_err(|e| format!("acquire server.db: {e}"))?;
        st.stores
            .snapshot(false, database(&mut conn, dir, "server", now))
            .await?
    };
    for (name, bytes) in &images {
        write_private(&dir.join(name), bytes)
            .await
            .map_err(|e| format!("snapshot {name}: {e}"))?;
    }
    let generation = uuid::Uuid::new_v4().to_string();
    state.media = sidecar(
        dir,
        "media",
        &st.config.media_db_path,
        state.media,
        &generation,
        now,
    )
    .await?;
    state.exchange = sidecar(
        dir,
        "exchange",
        &st.config.recommender_db_path,
        state.exchange,
        &generation,
        now,
    )
    .await?;
    state.generation = Some(generation);
    state.json_sha256 = Some(checksums(&images));
    let manifest = serde_json::to_vec_pretty(&state).map_err(|e| e.to_string())?;
    write_private(&dir.join(MANIFEST), &manifest)
        .await
        .map_err(|e| format!("write manifest: {e}"))?;

    // The restore check travels with this server.db even if the operator
    // copies that file alone. Keep the copy self-contained, without a WAL.
    let mut copy = SqliteConnectOptions::new()
        .filename(&server)
        .journal_mode(SqliteJournalMode::Delete)
        .connect()
        .await
        .map_err(|e| format!("open server snapshot: {e}"))?;
    record(&mut copy, &state).await?;
    copy.close()
        .await
        .map_err(|e| format!("close server snapshot: {e}"))?;
    media_core::backup::verify(&server).await?;
    state.generation = None;
    state.json_sha256 = None;
    Ok(state)
}

/// A pass is fresh only after publication. Failure leaves older recovery sets
/// and the previous last_backup_at in place.
pub async fn run(st: &AppState, now: DateTime<Utc>) -> Result<(PathBuf, String), String> {
    let root = PathBuf::from(&st.config.db_backup_dir);
    let dir = root.join(generation::name(now));
    let temp =
        Staging::create(&root).map_err(|e| format!("create private staging directory: {e}"))?;
    let state = stage(st, &temp.0, now).await?;
    let dest = dir.clone();
    tokio::task::spawn_blocking(move || temp.publish(&dest))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("publish recovery set: {e}"))?;

    let stamped_at = now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let mut tx = st.auth.pool.begin().await.map_err(|e| e.to_string())?;
    record(&mut tx, &state).await?;
    sqlx::query(
        "INSERT INTO server_state (key, value, ts) VALUES ('last_backup_at', ?, ?) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, ts = excluded.ts",
    )
    .bind(&stamped_at)
    .bind(&stamped_at)
    .execute(&mut *tx)
    .await
    .map_err(|e| format!("stamp last_backup_at: {e}"))?;
    tx.commit()
        .await
        .map_err(|e| format!("commit backup stamp: {e}"))?;

    let keep = st.config.db_backup_keep as usize;
    if let Err(e) = tokio::task::spawn_blocking(move || generation::prune(&root, keep, now))
        .await
        .map_err(|e| e.to_string())?
    {
        tracing::warn!(event = "backup", error = %e, "could not prune old gateway recovery sets");
    }
    Ok((dir, stamped_at))
}

pub fn spawn(st: AppState) -> JoinHandle<()> {
    let cron = media_core::cron::cron_or_default(
        "DB_BACKUP_CRON",
        &st.config.db_backup_cron,
        DEFAULT_DB_BACKUP_CRON,
    );
    tokio::spawn(media_core::cron::every(cron, move || {
        let st = st.clone();
        async move {
            match run(&st, Utc::now()).await {
                Ok((dir, at)) => tracing::info!(
                    event = "backup",
                    "gateway recovery set written to {}, stamped {at}",
                    dir.display()
                ),
                Err(message) => {
                    tracing::error!(event = "backup", message, "scheduled gateway backup failed")
                }
            }
        }
    }))
}

#[cfg(test)]
mod tests;
