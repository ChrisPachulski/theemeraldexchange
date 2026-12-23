//! The platform operator's database handle: the only code allowed to look
//! across tenants. Kept small on purpose.

use super::{DbError, DbResult, is_unique_violation};
use crate::ids::{TenantId, new_id, now};
use sqlx::Row;
use sqlx::sqlite::SqlitePool;

#[derive(Clone)]
pub struct PlatformDb {
    pool: SqlitePool,
}

#[derive(Clone, Debug)]
pub struct TenantRecord {
    pub id: TenantId,
    pub slug: String,
    pub custom_domain: Option<String>,
    pub suspended: bool,
    pub display_name: String,
    pub created_at: i64,
}

#[derive(Clone, Debug)]
pub struct ClaimedJob {
    pub tenant: TenantId,
    pub job_id: String,
    pub video_id: String,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct UsageTotals {
    pub storage_bytes: i64,
    pub bandwidth_bytes: i64,
    pub watched_seconds: i64,
    pub plays: i64,
}

const RESERVED_SLUGS: &[&str] = &[
    "www",
    "admin",
    "api",
    "operator",
    "platform",
    "static",
    "media",
    "assets",
    "app",
    "mail",
    "localhost",
];

pub fn valid_slug(slug: &str) -> bool {
    (2..=40).contains(&slug.len())
        && slug
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !slug.starts_with('-')
        && !slug.ends_with('-')
        && !RESERVED_SLUGS.contains(&slug)
}

/// A bare DNS name: lowercase labels, at least one dot, no port, no path.
pub fn valid_domain(d: &str) -> bool {
    d.len() <= 253
        && d.contains('.')
        && d.split('.').all(|l| {
            (1..=63).contains(&l.len())
                && l.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                && !l.starts_with('-')
                && !l.ends_with('-')
        })
}

const TENANT_COLS: &str = "SELECT t.id, t.slug, t.custom_domain, t.status, t.created_at, \
     COALESCE(b.display_name, t.slug) AS display_name \
     FROM tenants t LEFT JOIN branding b ON b.tenant_id = t.id";

fn record(row: sqlx::sqlite::SqliteRow) -> TenantRecord {
    TenantRecord {
        id: TenantId::from_db(row.get("id")),
        slug: row.get("slug"),
        custom_domain: row.get("custom_domain"),
        suspended: row.get::<String, _>("status") == "suspended",
        display_name: row.get("display_name"),
        created_at: row.get("created_at"),
    }
}

impl PlatformDb {
    pub(super) fn new(pool: SqlitePool) -> Self {
        PlatformDb { pool }
    }

    pub async fn ping(&self) -> bool {
        sqlx::query_scalar::<_, i64>("SELECT 1")
            .fetch_one(&self.pool)
            .await
            .is_ok()
    }

    pub async fn create_tenant(&self, slug: &str, display_name: &str) -> DbResult<TenantRecord> {
        let slug = slug.trim().to_ascii_lowercase();
        if !valid_slug(&slug) {
            return Err(DbError::Invalid("slug"));
        }
        let name = display_name.trim();
        if name.is_empty() || name.chars().count() > 80 {
            return Err(DbError::Invalid("display_name"));
        }
        let id = new_id("t");
        let mut tx = self.pool.begin().await?;
        let res = sqlx::query("INSERT INTO tenants (id, slug, created_at) VALUES (?1, ?2, ?3)")
            .bind(&id)
            .bind(&slug)
            .bind(now())
            .execute(&mut *tx)
            .await;
        match res {
            Ok(_) => {}
            Err(e) if is_unique_violation(&e) => return Err(DbError::Conflict),
            Err(e) => return Err(e.into()),
        }
        sqlx::query(
            "INSERT INTO branding (tenant_id, display_name, updated_at) VALUES (?1, ?2, ?3)",
        )
        .bind(&id)
        .bind(name)
        .bind(now())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        self.tenant_by_id(&id).await?.ok_or(DbError::NotFound)
    }

    pub async fn list_tenants(&self) -> DbResult<Vec<TenantRecord>> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "{TENANT_COLS} ORDER BY t.created_at, t.slug"
        )))
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(record).collect())
    }

    async fn one(&self, filter: &'static str, value: &str) -> DbResult<Option<TenantRecord>> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!("{TENANT_COLS} WHERE {filter}")))
            .bind(value)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(record))
    }

    /// Operator lookup by raw id (the operator API path parameter).
    pub async fn tenant_by_id(&self, id: &str) -> DbResult<Option<TenantRecord>> {
        self.one("t.id = ?1", id).await
    }

    pub async fn tenant_by_slug(&self, slug: &str) -> DbResult<Option<TenantRecord>> {
        self.one("t.slug = ?1", slug).await
    }

    pub async fn tenant_by_domain(&self, host: &str) -> DbResult<Option<TenantRecord>> {
        self.one("t.custom_domain = ?1", host).await
    }

    pub async fn set_suspended(&self, tenant: &TenantId, suspended: bool) -> DbResult<()> {
        sqlx::query("UPDATE tenants SET status = ?2 WHERE id = ?1")
            .bind(tenant.as_str())
            .bind(if suspended { "suspended" } else { "active" })
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Custom domains are set by the operator only: a tenant choosing its own
    /// could probe which domains other tenants hold.
    pub async fn set_custom_domain(&self, tenant: &TenantId, domain: Option<&str>) -> DbResult<()> {
        let domain = domain.map(|d| d.trim().trim_end_matches('.').to_ascii_lowercase());
        if let Some(d) = &domain
            && !valid_domain(d)
        {
            return Err(DbError::Invalid("custom_domain"));
        }
        let res = sqlx::query("UPDATE tenants SET custom_domain = ?2 WHERE id = ?1")
            .bind(tenant.as_str())
            .bind(domain)
            .execute(&self.pool)
            .await;
        match res {
            Ok(_) => Ok(()),
            Err(e) if is_unique_violation(&e) => Err(DbError::Conflict),
            Err(e) => Err(e.into()),
        }
    }

    /// Take the oldest queued packaging job, whichever tenant owns it.
    pub async fn claim_next_job(&self) -> DbResult<Option<ClaimedJob>> {
        let row = sqlx::query(
            "UPDATE jobs SET status = 'running', started_at = ?1, attempts = attempts + 1 \
             WHERE rowid = (SELECT rowid FROM jobs WHERE status = 'queued' ORDER BY created_at, rowid LIMIT 1) \
             RETURNING tenant_id, id, video_id",
        )
        .bind(now())
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|r| ClaimedJob {
            tenant: TenantId::from_db(r.get("tenant_id")),
            job_id: r.get("id"),
            video_id: r.get("video_id"),
        }))
    }

    /// Jobs left 'running' by a crash go back in the queue at boot.
    pub async fn requeue_interrupted_jobs(&self) -> DbResult<u64> {
        let r = sqlx::query("UPDATE jobs SET status = 'queued' WHERE status = 'running'")
            .execute(&self.pool)
            .await?;
        Ok(r.rows_affected())
    }

    /// Tenants with billing to do at `at`: something due on their own billing
    /// clock, or a command that was interrupted. Renewals of a suspended
    /// tenant wait; an interrupted command is finished whatever its state.
    pub async fn billing_due(&self, at: i64) -> DbResult<Vec<TenantId>> {
        let rows = sqlx::query(
            "SELECT a.tenant_id FROM billing_accounts a JOIN tenants t ON t.id = a.tenant_id \
             WHERE t.status = 'active' AND EXISTS (SELECT 1 FROM billing_jobs j \
               WHERE j.tenant_id = a.tenant_id AND j.due_at <= ?1 + a.clock_offset) \
             UNION SELECT tenant_id FROM billing_pending",
        )
        .bind(at)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|r| TenantId::from_db(r.get("tenant_id")))
            .collect())
    }

    pub async fn pending_jobs(&self) -> DbResult<i64> {
        Ok(
            sqlx::query_scalar("SELECT COUNT(*) FROM jobs WHERE status IN ('queued', 'running')")
                .fetch_one(&self.pool)
                .await?,
        )
    }

    /// Billable totals for every tenant (operator page).
    pub async fn usage_by_tenant(&self) -> DbResult<Vec<(TenantRecord, UsageTotals)>> {
        let mut out = Vec::new();
        for t in self.list_tenants().await? {
            let storage: i64 = sqlx::query_scalar(
                "SELECT COALESCE(SUM(storage_bytes), 0) FROM videos WHERE tenant_id = ?1",
            )
            .bind(t.id.as_str())
            .fetch_one(&self.pool)
            .await?;
            let row = sqlx::query(
                "SELECT COALESCE(SUM(bandwidth_bytes), 0) AS b, COALESCE(SUM(watched_seconds), 0) AS w, \
                 COALESCE(SUM(plays), 0) AS p FROM usage_daily WHERE tenant_id = ?1",
            )
            .bind(t.id.as_str())
            .fetch_one(&self.pool)
            .await?;
            out.push((
                t,
                UsageTotals {
                    storage_bytes: storage,
                    bandwidth_bytes: row.get("b"),
                    watched_seconds: row.get("w"),
                    plays: row.get("p"),
                },
            ));
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slug_and_domain_rules() {
        assert!(valid_slug("fit-studio"));
        assert!(!valid_slug("a"));
        assert!(!valid_slug("Admin"));
        assert!(!valid_slug("admin"));
        assert!(!valid_slug("a.b"));
        assert!(!valid_slug("-ab"));
        assert!(valid_domain("watch.example.com"));
        assert!(!valid_domain("localhost"));
        assert!(!valid_domain("exa mple.com"));
        assert!(!valid_domain("example.com:80"));
        assert!(!valid_domain("example.com/x"));
    }
}
