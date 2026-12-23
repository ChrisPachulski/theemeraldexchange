//! The database, and the ONE place tenant isolation is enforced.
//!
//! The connection pool is private to this module. The rest of the crate can
//! reach data only through two handles:
//!
//! * [`TenantDb`]: bound to one [`TenantId`] at construction. Every statement
//!   it runs goes through `TenantDb::q*`, which refuses SQL that does not
//!   filter on `tenant_id = ?1` and binds the handle's tenant as `?1` itself.
//!   A caller cannot pass a different tenant and cannot leave the filter out.
//! * [`PlatformDb`]: the platform operator's view (the `tenants` table, the
//!   job queue claim, cross-tenant usage totals). It is a different type, so
//!   using it is always a visible, deliberate choice.
//!
//! `sqlx` is not used anywhere outside `src/db/` (a test enforces that), so a
//! query without a tenant cannot be written by accident in a route.
//!
//! Postgres later: the SQL here is plain (`?N` placeholders, `ON CONFLICT`,
//! integer timestamps). Moving means swapping the pool type, `?N` for `$N`,
//! `INSERT OR IGNORE` for `ON CONFLICT DO NOTHING`, and optionally adding
//! row-level security keyed on a per-transaction `app.tenant_id` setting as a
//! second fence behind this module.

mod billing;
mod moves;
mod platform;
mod tenant;
mod tenant_id;

pub use billing::{
    BillingShared, Link, MemberBilling, Offer, OfferSpec, PendingOp, PlanSpec, SELF, Want, Work,
    engine_video, plan_spec, webhook_refs,
};
pub use moves::*;
pub use platform::{ClaimedJob, PlatformDb, TenantRecord, UsageTotals};
pub use tenant::*;
pub use tenant_id::TenantId;

use std::sync::Arc;

use sqlx::sqlite::{
    SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions, SqliteSynchronous,
};

#[derive(Debug, thiserror::Error)]
pub enum DbError {
    #[error("database error: {0}")]
    Sqlx(#[from] sqlx::Error),
    #[error("conflict")]
    Conflict,
    #[error("invalid: {0}")]
    Invalid(&'static str),
    #[error("not found")]
    NotFound,
    /// A billing command was interrupted and has to be finished first.
    #[error("billing is busy")]
    Busy,
    #[error("billing state: {0}")]
    Billing(String),
}

pub type DbResult<T> = Result<T, DbError>;

pub(in crate::db) fn is_unique_violation(e: &sqlx::Error) -> bool {
    match e {
        sqlx::Error::Database(d) => d.is_unique_violation(),
        _ => false,
    }
}

const MIGRATIONS: &[(i64, &str, &str)] = &[
    (
        1,
        "0001_init",
        include_str!("../../migrations/0001_init.sql"),
    ),
    (
        2,
        "0002_billing",
        include_str!("../../migrations/0002_billing.sql"),
    ),
    (
        3,
        "0003_moves",
        include_str!("../../migrations/0003_moves.sql"),
    ),
];

#[derive(Clone)]
pub struct Db {
    pool: SqlitePool,
    /// The same file with `synchronous = FULL`. In WAL mode the other pool
    /// can lose its last commits in a power cut, which billing cannot afford:
    /// it must never forget that it was about to charge somebody.
    durable: SqlitePool,
    billing: Arc<BillingShared>,
}

impl Db {
    /// Open (creating if needed) and migrate. WAL, foreign keys on.
    pub async fn open(path: &std::path::Path) -> DbResult<Db> {
        Self::open_with(path, BillingShared::default()).await
    }

    pub async fn open_with(path: &std::path::Path, billing: BillingShared) -> DbResult<Db> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|e| DbError::Sqlx(sqlx::Error::Io(e)))?;
        }
        let opts = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            // Moving 50,000 members over holds the database for some seconds.
            .busy_timeout(std::time::Duration::from_secs(30))
            .synchronous(SqliteSynchronous::Normal)
            .foreign_keys(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(8)
            .connect_with(opts.clone())
            .await?;
        let durable = SqlitePoolOptions::new()
            .max_connections(4)
            .connect_with(opts.synchronous(SqliteSynchronous::Full))
            .await?;
        let db = Db {
            pool,
            durable,
            billing: Arc::new(billing),
        };
        db.migrate().await?;
        Ok(db)
    }

    async fn migrate(&self) -> DbResult<()> {
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS _migrations (version INTEGER PRIMARY KEY, name TEXT NOT NULL, applied_at INTEGER NOT NULL)",
        )
        .execute(&self.pool)
        .await?;
        for (version, name, sql) in MIGRATIONS {
            let done: Option<i64> =
                sqlx::query_scalar("SELECT version FROM _migrations WHERE version = ?1")
                    .bind(version)
                    .fetch_optional(&self.pool)
                    .await?;
            if done.is_some() {
                continue;
            }
            let mut tx = self.pool.begin().await?;
            sqlx::raw_sql(*sql).execute(&mut *tx).await?;
            sqlx::query("INSERT INTO _migrations (version, name, applied_at) VALUES (?1, ?2, ?3)")
                .bind(version)
                .bind(name)
                .bind(crate::ids::now())
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
        }
        Ok(())
    }

    /// The platform operator's handle. Not tenant-scoped, on purpose.
    pub fn platform(&self) -> PlatformDb {
        PlatformDb::new(self.pool.clone())
    }

    /// The handle for one tenant's data.
    pub fn tenant(&self, tenant: &TenantId) -> TenantDb {
        TenantDb::new(
            self.pool.clone(),
            self.durable.clone(),
            self.billing.clone(),
            tenant.clone(),
        )
    }

    pub fn billing(&self) -> &BillingShared {
        &self.billing
    }

    /// Close every connection (a restart, in tests).
    pub async fn close(&self) {
        self.durable.close().await;
        self.pool.close().await;
    }
}

#[cfg(test)]
mod tests {
    /// The choke point is only real if nothing else can run SQL. Fail the
    /// build's tests if `sqlx` shows up outside `src/db/`, or if a statement
    /// in `tenant.rs` bypasses the scoped helpers.
    #[test]
    fn sqlx_is_confined_to_the_db_module() {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut stack = vec![src.clone()];
        let mut offenders = Vec::new();
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                if path.extension().and_then(|e| e.to_str()) != Some("rs") {
                    continue;
                }
                let rel = path
                    .strip_prefix(&src)
                    .unwrap()
                    .to_string_lossy()
                    .to_string();
                if rel.starts_with("db/") || rel.starts_with("db\\") {
                    continue;
                }
                let text = std::fs::read_to_string(&path).unwrap();
                if text.contains("sqlx") {
                    offenders.push(rel);
                }
            }
        }
        assert!(
            offenders.is_empty(),
            "sqlx used outside src/db: {offenders:?}"
        );
    }

    #[test]
    fn tenant_module_only_queries_through_the_scoped_helpers() {
        let text = include_str!("tenant.rs");
        // Everything above the marker is the helper block; nothing below it
        // may call sqlx's query constructors directly.
        let (_, body) = text
            .split_once("// ---- END OF SCOPED HELPERS ----")
            .expect("marker present");
        for needle in ["sqlx::query", "query_as(", "query_scalar(", "raw_sql"] {
            assert!(
                !body.contains(needle),
                "tenant.rs runs `{needle}` outside the tenant-scoped helpers"
            );
            assert!(
                !include_str!("billing.rs").contains(needle),
                "billing.rs runs `{needle}` outside the tenant-scoped helpers"
            );
            assert!(
                !include_str!("moves.rs").contains(needle),
                "moves.rs runs `{needle}` outside the tenant-scoped helpers"
            );
        }
    }

    /// A billing command costs the same whatever the studio's size only if
    /// none of its loading statements reads through the whole tenant.
    #[tokio::test]
    async fn billing_loads_use_indexes() {
        use super::billing::{DROP_JOBS, INDEX, JOBS, LINKS, NAMED, RECORDS};
        use sqlx::Row;
        let dir = tempfile::tempdir().unwrap();
        let db = super::Db::open(&dir.path().join("t.db")).await.unwrap();
        for sql in [DROP_JOBS, INDEX, JOBS, LINKS, NAMED, RECORDS] {
            let rows = sqlx::query(sqlx::AssertSqlSafe(format!("EXPLAIN QUERY PLAN {sql}")))
                .fetch_all(&db.pool)
                .await
                .unwrap();
            let steps: Vec<String> = rows.iter().map(|r| r.get("detail")).collect();
            let on_billing: Vec<_> = steps
                .iter()
                .filter(|s| s.contains("billing_") || s.contains(" i "))
                .collect();
            assert!(!on_billing.is_empty());
            for s in on_billing {
                let narrow = ["member=?", "kind=?", "due_at=?"]
                    .iter()
                    .any(|k| s.contains(k));
                assert!(s.starts_with("SEARCH") && narrow, "{s}\n{sql}");
            }
        }
    }
}
