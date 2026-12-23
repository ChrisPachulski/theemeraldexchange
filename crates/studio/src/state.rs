//! Shared application state.

use crate::auth::{PasswordHasher, RateLimiter};
use crate::billing::Billing;
use crate::config::Config;
use crate::db::{BillingShared, Db};
use crate::entitlements::{BilledEntitlements, Entitlements};
use crate::ids::TenantId;
use crate::media::store::{LocalStore, MediaStore};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

pub struct Inner {
    pub cfg: Config,
    pub db: Db,
    pub store: Arc<dyn MediaStore>,
    pub entitlements: Arc<dyn Entitlements>,
    pub billing: Arc<Billing>,
    /// Server secret the per-tenant playback signing keys are derived from.
    pub secret: [u8; 32],
    pub limiter: RateLimiter,
    pub hasher: PasswordHasher,
    pub usage: UsageMeter,
    pub job_wake: tokio::sync::Notify,
    pub work_dir: PathBuf,
    /// Uploaded exports, by tenant.
    pub moves_dir: PathBuf,
    /// Reading an export takes memory: one at a time for the whole server.
    pub moving: tokio::sync::Semaphore,
}

#[derive(Clone)]
pub struct AppState(Arc<Inner>);

impl std::ops::Deref for AppState {
    type Target = Inner;
    fn deref(&self) -> &Inner {
        &self.0
    }
}

/// Bandwidth is counted in memory per response and written out in batches, so
/// serving a segment does not cost a database write.
#[derive(Default)]
pub struct UsageMeter {
    pending: Mutex<HashMap<TenantId, i64>>,
}

impl UsageMeter {
    pub fn add_bandwidth(&self, tenant: &TenantId, bytes: u64) {
        let mut m = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        *m.entry(tenant.clone()).or_insert(0) += bytes as i64;
    }

    fn take(&self) -> Vec<(TenantId, i64)> {
        let mut m = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        m.drain().collect()
    }
}

fn load_or_create_secret(data_dir: &std::path::Path) -> std::io::Result<[u8; 32]> {
    let path = data_dir.join("secret.key");
    if let Ok(bytes) = std::fs::read(&path)
        && let Ok(arr) = <[u8; 32]>::try_from(bytes.as_slice())
    {
        return Ok(arr);
    }
    let secret: [u8; 32] = rand::random();
    std::fs::write(&path, secret)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(secret)
}

impl AppState {
    /// Open the database and media store under `cfg.data_dir`.
    pub async fn open(cfg: Config) -> Result<AppState, Box<dyn std::error::Error + Send + Sync>> {
        std::fs::create_dir_all(&cfg.data_dir)?;
        let terms = BillingShared::new(cfg.platform_fee.clone(), cfg.dunning.clone());
        let db = Db::open_with(&cfg.data_dir.join("studio.db"), terms).await?;
        let billing = Billing::new(cfg.payments, cfg.billing_clock_control, &cfg.data_dir)?;
        let store: Arc<dyn MediaStore> = Arc::new(LocalStore::new(cfg.data_dir.join("media"))?);
        let work_dir = cfg.data_dir.join("work");
        let _ = std::fs::remove_dir_all(&work_dir);
        std::fs::create_dir_all(&work_dir)?;
        let moves_dir = cfg.data_dir.join("moves");
        std::fs::create_dir_all(&moves_dir)?;
        let secret = load_or_create_secret(&cfg.data_dir)?;
        db.platform().requeue_interrupted_jobs().await?;
        Ok(AppState(Arc::new(Inner {
            limiter: RateLimiter::new(cfg.auth_rate_max, cfg.auth_rate_window_secs),
            hasher: PasswordHasher::new(cfg.argon2_m_kib, cfg.argon2_t),
            cfg,
            db,
            store,
            entitlements: Arc::new(BilledEntitlements),
            billing: Arc::new(billing),
            secret,
            usage: UsageMeter::default(),
            job_wake: tokio::sync::Notify::new(),
            work_dir,
            moves_dir,
            moving: tokio::sync::Semaphore::new(1),
        })))
    }

    /// Write the in-memory bandwidth counters to the database.
    pub async fn flush_usage(&self) {
        for (tenant, bytes) in self.usage.take() {
            if let Err(e) = self.db.tenant(&tenant).add_usage(bytes, 0, 0).await {
                tracing::error!(error = %e, "usage flush failed");
            }
        }
    }

    /// Background tasks: packaging workers, the usage flusher and the billing
    /// timer (whose first round, at once, finishes whatever a crash left).
    pub fn spawn_background(&self) {
        crate::media::jobs::spawn_workers(self);
        let state = self.clone();
        tokio::spawn(async move {
            loop {
                if let Err(e) = state.billing.tick(&state.db).await {
                    tracing::error!(error = %e, "billing timer failed");
                }
                tokio::time::sleep(std::time::Duration::from_secs(state.cfg.billing_tick_secs))
                    .await;
            }
        });
        let state = self.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                state.flush_usage().await;
            }
        });
    }
}
