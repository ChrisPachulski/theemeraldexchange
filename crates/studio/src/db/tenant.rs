//! One tenant's data. See the module doc in `mod.rs` for the isolation rule.

use super::billing::{BillingShared, ImportItem};
use super::{DbError, DbResult, is_unique_violation};
use crate::ids::{TenantId, new_id, now, utc_day};
use serde::{Deserialize, Serialize};
use sqlx::sqlite::{SqliteArguments, SqlitePool, SqliteRow};
use sqlx::{FromRow, Row, Sqlite};
use std::collections::BTreeMap;
use std::sync::Arc;

/// A database handle that can only see and change ONE tenant's rows.
#[derive(Clone)]
pub struct TenantDb {
    pub(super) pool: SqlitePool,
    /// The same database, but every commit is on disk before it returns.
    /// For billing (see `billing.rs`).
    pub(super) durable: SqlitePool,
    pub(super) billing: Arc<BillingShared>,
    tenant: TenantId,
}

/// The single gate every tenant statement passes. A SELECT/UPDATE/DELETE must
/// filter on `tenant_id = ?1`; an INSERT must write `tenant_id` from `?1`.
/// This is a hard assert, not a debug one: a statement that fails it never
/// reaches the database in any build.
fn scoped(sql: &'static str) -> &'static str {
    let ok = if sql.trim_start().starts_with("INSERT") {
        sql.contains("(tenant_id") && (sql.contains("VALUES (?1") || sql.contains(" SELECT ?1,"))
    } else {
        sql.contains("tenant_id = ?1")
    };
    assert!(
        ok,
        "tenant statement is not scoped to tenant_id = ?1: {sql}"
    );
    sql
}

impl TenantDb {
    pub(super) fn new(
        pool: SqlitePool,
        durable: SqlitePool,
        billing: Arc<BillingShared>,
        tenant: TenantId,
    ) -> Self {
        TenantDb {
            pool,
            durable,
            billing,
            tenant,
        }
    }

    pub fn tenant_id(&self) -> &TenantId {
        &self.tenant
    }

    /// A statement with `?1` already bound to this handle's tenant.
    pub(super) fn q<'q>(
        &self,
        sql: &'static str,
    ) -> sqlx::query::Query<'q, Sqlite, SqliteArguments> {
        sqlx::query(scoped(sql)).bind(self.tenant.as_str().to_owned())
    }

    pub(super) fn qa<'q, T>(
        &self,
        sql: &'static str,
    ) -> sqlx::query::QueryAs<'q, Sqlite, T, SqliteArguments>
    where
        T: for<'r> FromRow<'r, SqliteRow>,
    {
        sqlx::query_as(scoped(sql)).bind(self.tenant.as_str().to_owned())
    }

    pub(super) fn qs<'q, T>(
        &self,
        sql: &'static str,
    ) -> sqlx::query::QueryScalar<'q, Sqlite, T, SqliteArguments>
    where
        (T,): for<'r> FromRow<'r, SqliteRow>,
    {
        sqlx::query_scalar(scoped(sql)).bind(self.tenant.as_str().to_owned())
    }
}
// ---- END OF SCOPED HELPERS ----

fn like_pattern(q: &str) -> String {
    let mut out = String::from("%");
    for c in q.chars() {
        if matches!(c, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('%');
    out
}

pub fn normalize_email(raw: &str) -> Option<String> {
    let e = raw.trim().to_lowercase();
    let (local, domain) = e.split_once('@')?;
    let ok = e.len() <= 254
        && !local.is_empty()
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
        && e.chars()
            .all(|c| !c.is_whitespace() && !c.is_control() && c != '<' && c != '>')
        && !domain.contains('@');
    ok.then_some(e)
}

fn clean_text(s: &str, max: usize) -> String {
    s.chars()
        .filter(|c| !c.is_control() || *c == '\n')
        .take(max)
        .collect::<String>()
        .trim()
        .to_string()
}

pub(super) fn clean_tag(s: &str) -> Option<String> {
    let t: String = s
        .trim()
        .to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '-' || *c == ' ')
        .take(40)
        .collect();
    let t = t.trim().to_string();
    (!t.is_empty()).then_some(t)
}

// ---------------------------------------------------------------- models

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Owner,
    Staff,
    Member,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Owner => "owner",
            Role::Staff => "staff",
            Role::Member => "member",
        }
    }
    fn parse(s: &str) -> Role {
        match s {
            "owner" => Role::Owner,
            "staff" => Role::Staff,
            _ => Role::Member,
        }
    }
    pub fn is_staff(self) -> bool {
        matches!(self, Role::Owner | Role::Staff)
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct User {
    pub id: String,
    pub email: String,
    pub name: String,
    pub role: Role,
    pub active: bool,
    pub has_password: bool,
    pub created_at: i64,
    #[serde(skip)]
    pub password_hash: Option<String>,
}

fn user_from(row: &SqliteRow) -> User {
    let hash: Option<String> = row.get("password_hash");
    User {
        id: row.get("id"),
        email: row.get("email"),
        name: row.get("name"),
        role: Role::parse(&row.get::<String, _>("role")),
        active: row.get::<String, _>("status") == "active",
        has_password: hash.is_some(),
        created_at: row.get("created_at"),
        password_hash: hash,
    }
}

#[derive(Clone, Debug)]
pub struct SessionRow {
    pub user: User,
    pub csrf_token: String,
}

#[derive(Clone, Debug, Serialize, FromRow)]
pub struct Branding {
    pub display_name: String,
    pub tagline: String,
    pub color_primary: String,
    pub color_accent: String,
    pub color_bg: String,
    pub color_text: String,
    pub font: String,
    #[serde(skip)]
    pub logo_mime: Option<String>,
    pub terms_url: Option<String>,
    pub privacy_url: Option<String>,
    pub support_email: Option<String>,
    pub catalogue_visibility: String,
    pub signup_mode: String,
}

#[derive(Clone, Debug, Serialize, FromRow)]
pub struct Video {
    pub id: String,
    pub title: String,
    pub description: String,
    pub access: String,
    pub state: String,
    pub publish_at: Option<i64>,
    pub media_status: String,
    pub duration_secs: i64,
    pub storage_bytes: i64,
    pub has_thumb: bool,
    pub renditions: String,
    pub created_at: i64,
    #[sqlx(skip)]
    pub tags: Vec<String>,
}

impl Video {
    pub fn is_free(&self) -> bool {
        self.access == "free"
    }
    /// Published, past its schedule, and packaged.
    pub fn is_live(&self, at: i64) -> bool {
        self.state == "published"
            && self.media_status == "ready"
            && self.publish_at.is_none_or(|t| t <= at)
    }
}

const VIDEO_COLS: &str = "id, title, description, access, state, publish_at, media_status, duration_secs, storage_bytes, has_thumb, renditions, created_at";

#[derive(Clone, Debug, Default, Deserialize)]
pub struct VideoPatch {
    pub title: Option<String>,
    pub description: Option<String>,
    pub access: Option<String>,
    pub state: Option<String>,
    /// `Some(None)` clears the schedule.
    #[serde(default, deserialize_with = "double_option")]
    pub publish_at: Option<Option<i64>>,
    pub tags: Option<Vec<String>>,
}

fn double_option<'de, D, T>(d: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(d).map(Some)
}

#[derive(Clone, Debug, Serialize, FromRow)]
pub struct Collection {
    pub id: String,
    pub title: String,
    pub description: String,
    pub kind: String,
    pub state: String,
    pub position: i64,
    #[sqlx(skip)]
    pub video_ids: Vec<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct CollectionPatch {
    pub title: Option<String>,
    pub description: Option<String>,
    pub kind: Option<String>,
    pub state: Option<String>,
    pub position: Option<i64>,
}

#[derive(Clone, Debug, Serialize, FromRow)]
pub struct Plan {
    pub id: String,
    pub name: String,
    pub price_cents: i64,
    pub currency: String,
    pub interval: String,
    pub active: bool,
    pub trial_days: i64,
}

#[derive(Clone, Debug, Serialize, FromRow)]
pub struct Subscription {
    pub id: String,
    pub user_id: String,
    pub plan_id: String,
    pub status: String,
    pub next_renewal_at: Option<i64>,
    /// True: the billing engine runs it, this row only records the import.
    pub billed: bool,
}

#[derive(Clone, Debug, Serialize, FromRow)]
pub struct Job {
    pub id: String,
    pub video_id: String,
    pub status: String,
    pub error: Option<String>,
    pub attempts: i64,
    pub created_at: i64,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
}

#[derive(Clone, Debug, Serialize, FromRow)]
pub struct UsageDay {
    pub day: String,
    pub bandwidth_bytes: i64,
    pub watched_seconds: i64,
    pub plays: i64,
}

#[derive(Clone, Debug, Serialize)]
pub struct UsageSummary {
    pub storage_bytes: i64,
    pub bandwidth_bytes: i64,
    pub watched_seconds: i64,
    pub minutes_watched: i64,
    pub plays: i64,
    pub days: Vec<UsageDay>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct BrandingPatch {
    pub display_name: Option<String>,
    pub tagline: Option<String>,
    pub color_primary: Option<String>,
    pub color_accent: Option<String>,
    pub color_bg: Option<String>,
    pub color_text: Option<String>,
    pub font: Option<String>,
    pub terms_url: Option<String>,
    pub privacy_url: Option<String>,
    pub support_email: Option<String>,
    pub catalogue_visibility: Option<String>,
    pub signup_mode: Option<String>,
}

// ------------------------------------------------------ import document

/// The document the mover will produce for one tenant. Every object carries a
/// stable `source_id`; importing the same document twice changes nothing.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct ImportDoc {
    #[serde(default)]
    pub videos: Vec<ImportVideo>,
    #[serde(default)]
    pub plans: Vec<ImportPlan>,
    #[serde(default)]
    pub members: Vec<ImportMember>,
    #[serde(default)]
    pub subscriptions: Vec<ImportSubscription>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ImportVideo {
    pub source_id: String,
    pub title: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub free: bool,
    #[serde(default)]
    pub published: bool,
    #[serde(default)]
    pub publish_at: Option<i64>,
    #[serde(default)]
    pub tags: Vec<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ImportPlan {
    pub source_id: String,
    pub name: String,
    #[serde(default)]
    pub price_cents: i64,
    #[serde(default)]
    pub currency: Option<String>,
    #[serde(default)]
    pub interval: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ImportMember {
    pub source_id: String,
    pub email: String,
    #[serde(default)]
    pub name: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ImportSubscription {
    pub source_id: String,
    pub member_source_id: String,
    pub plan_source_id: String,
    #[serde(default)]
    pub status: Option<String>,
    /// Unix seconds (UTC) of the next renewal.
    #[serde(default)]
    pub next_renewal_at: Option<i64>,
    /// The original billing day (1 to 31), when the next renewal falls on an
    /// earlier day because that month is short.
    #[serde(default)]
    pub anchor_day: Option<u32>,
}

#[derive(Clone, Debug, Default, Serialize, PartialEq, Eq)]
pub struct ImportReport {
    pub videos_created: u32,
    pub videos_updated: u32,
    pub plans_created: u32,
    pub plans_updated: u32,
    pub members_created: u32,
    pub members_updated: u32,
    pub subscriptions_created: u32,
    pub subscriptions_updated: u32,
    pub skipped: Vec<String>,
    /// Imported, but somebody should look: subscriptions that will not renew
    /// here, and why.
    pub attention: Vec<String>,
}

fn valid_source_id(s: &str) -> bool {
    !s.is_empty() && s.len() <= 200 && !s.chars().any(|c| c.is_control())
}

fn one_of(v: &str, allowed: &[&'static str]) -> Option<&'static str> {
    allowed.iter().copied().find(|a| *a == v)
}

// ------------------------------------------------------------- queries

impl TenantDb {
    // ---- branding

    pub async fn branding(&self) -> DbResult<Branding> {
        Ok(self
            .qa("SELECT display_name, tagline, color_primary, color_accent, color_bg, color_text, font, logo_mime, terms_url, privacy_url, support_email, catalogue_visibility, signup_mode FROM branding WHERE tenant_id = ?1")
            .fetch_one(&self.pool)
            .await?)
    }

    /// Stores an already-validated patch (see `branding::validate`).
    pub async fn update_branding(&self, b: &Branding) -> DbResult<()> {
        self.q("UPDATE branding SET display_name = ?2, tagline = ?3, color_primary = ?4, color_accent = ?5, color_bg = ?6, color_text = ?7, font = ?8, terms_url = ?9, privacy_url = ?10, support_email = ?11, catalogue_visibility = ?12, signup_mode = ?13, updated_at = ?14 WHERE tenant_id = ?1")
            .bind(&b.display_name)
            .bind(&b.tagline)
            .bind(&b.color_primary)
            .bind(&b.color_accent)
            .bind(&b.color_bg)
            .bind(&b.color_text)
            .bind(&b.font)
            .bind(&b.terms_url)
            .bind(&b.privacy_url)
            .bind(&b.support_email)
            .bind(&b.catalogue_visibility)
            .bind(&b.signup_mode)
            .bind(now())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn set_logo_mime(&self, mime: Option<&str>) -> DbResult<()> {
        self.q("UPDATE branding SET logo_mime = ?2, updated_at = ?3 WHERE tenant_id = ?1")
            .bind(mime)
            .bind(now())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    // ---- users

    pub async fn create_user(
        &self,
        email: &str,
        name: &str,
        role: Role,
        password_hash: Option<&str>,
    ) -> DbResult<User> {
        let email = normalize_email(email).ok_or(DbError::Invalid("email"))?;
        let id = new_id("u");
        let res = self
            .q("INSERT INTO users (tenant_id, id, email, name, role, password_hash, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)")
            .bind(&id)
            .bind(&email)
            .bind(clean_text(name, 80))
            .bind(role.as_str())
            .bind(password_hash)
            .bind(now())
            .execute(&self.pool)
            .await;
        match res {
            Ok(_) => self.user(&id).await?.ok_or(DbError::NotFound),
            Err(e) if is_unique_violation(&e) => Err(DbError::Conflict),
            Err(e) => Err(e.into()),
        }
    }

    pub async fn user(&self, id: &str) -> DbResult<Option<User>> {
        Ok(self
            .q("SELECT id, email, name, role, password_hash, status, created_at FROM users WHERE tenant_id = ?1 AND id = ?2")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?
            .as_ref()
            .map(user_from))
    }

    pub async fn user_by_email(&self, email: &str) -> DbResult<Option<User>> {
        let Some(email) = normalize_email(email) else {
            return Ok(None);
        };
        Ok(self
            .q("SELECT id, email, name, role, password_hash, status, created_at FROM users WHERE tenant_id = ?1 AND email = ?2")
            .bind(email)
            .fetch_optional(&self.pool)
            .await?
            .as_ref()
            .map(user_from))
    }

    pub async fn list_users(&self) -> DbResult<Vec<User>> {
        Ok(self
            .q("SELECT id, email, name, role, password_hash, status, created_at FROM users WHERE tenant_id = ?1 ORDER BY created_at, id LIMIT 5000")
            .fetch_all(&self.pool)
            .await?
            .iter()
            .map(user_from)
            .collect())
    }

    pub async fn set_user_active(&self, id: &str, active: bool) -> DbResult<bool> {
        let r = self
            .q("UPDATE users SET status = ?3 WHERE tenant_id = ?1 AND id = ?2")
            .bind(id)
            .bind(if active { "active" } else { "disabled" })
            .execute(&self.pool)
            .await?;
        if !active {
            self.delete_user_sessions(id).await?;
        }
        Ok(r.rows_affected() > 0)
    }

    pub async fn set_password_hash(&self, id: &str, hash: &str) -> DbResult<()> {
        self.q("UPDATE users SET password_hash = ?3 WHERE tenant_id = ?1 AND id = ?2")
            .bind(id)
            .bind(hash)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    // ---- sessions

    pub async fn create_session(
        &self,
        user_id: &str,
        token_hash: &str,
        csrf: &str,
        ttl_secs: i64,
    ) -> DbResult<()> {
        let t = now();
        self.q("INSERT INTO sessions (tenant_id, token_hash, user_id, csrf_token, created_at, expires_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)")
            .bind(token_hash)
            .bind(user_id)
            .bind(csrf)
            .bind(t)
            .bind(t + ttl_secs)
            .execute(&self.pool)
            .await?;
        self.q("DELETE FROM sessions WHERE tenant_id = ?1 AND expires_at < ?2")
            .bind(t)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// The live session for this token hash IN THIS TENANT, if any.
    pub async fn session(&self, token_hash: &str) -> DbResult<Option<SessionRow>> {
        let row = self
            .q("SELECT u.id, u.email, u.name, u.role, u.password_hash, u.status, u.created_at, s.csrf_token \
                FROM sessions s JOIN users u ON u.tenant_id = s.tenant_id AND u.id = s.user_id \
                WHERE s.tenant_id = ?1 AND s.token_hash = ?2 AND s.expires_at > ?3 AND u.status = 'active'")
            .bind(token_hash)
            .bind(now())
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(|r| SessionRow {
            user: user_from(&r),
            csrf_token: r.get("csrf_token"),
        }))
    }

    pub async fn delete_session(&self, token_hash: &str) -> DbResult<()> {
        self.q("DELETE FROM sessions WHERE tenant_id = ?1 AND token_hash = ?2")
            .bind(token_hash)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn delete_user_sessions(&self, user_id: &str) -> DbResult<()> {
        self.q("DELETE FROM sessions WHERE tenant_id = ?1 AND user_id = ?2")
            .bind(user_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    // ---- claim links

    pub async fn create_claim(
        &self,
        user_id: &str,
        token_hash: &str,
        ttl_secs: i64,
    ) -> DbResult<()> {
        self.q("DELETE FROM claim_tokens WHERE tenant_id = ?1 AND user_id = ?2")
            .bind(user_id)
            .execute(&self.pool)
            .await?;
        self.q("INSERT INTO claim_tokens (tenant_id, token_hash, user_id, expires_at) VALUES (?1, ?2, ?3, ?4)")
            .bind(token_hash)
            .bind(user_id)
            .bind(now() + ttl_secs)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Marks the claim used and returns its user. One use only.
    pub async fn consume_claim(&self, token_hash: &str) -> DbResult<Option<String>> {
        let t = now();
        let row = self
            .q("UPDATE claim_tokens SET used_at = ?3 WHERE tenant_id = ?1 AND token_hash = ?2 AND used_at IS NULL AND expires_at > ?3 RETURNING user_id")
            .bind(token_hash)
            .bind(t)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(|r| r.get("user_id")))
    }

    // ---- videos

    async fn attach_tags(&self, mut videos: Vec<Video>) -> DbResult<Vec<Video>> {
        if videos.is_empty() {
            return Ok(videos);
        }
        let rows = self
            .q("SELECT video_id, tag FROM video_tags WHERE tenant_id = ?1 ORDER BY tag")
            .fetch_all(&self.pool)
            .await?;
        let mut by: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for r in rows {
            by.entry(r.get("video_id")).or_default().push(r.get("tag"));
        }
        for v in &mut videos {
            v.tags = by.remove(&v.id).unwrap_or_default();
        }
        Ok(videos)
    }

    pub async fn create_video(
        &self,
        title: &str,
        description: &str,
        free: bool,
    ) -> DbResult<Video> {
        let title = clean_text(title, 200);
        if title.is_empty() {
            return Err(DbError::Invalid("title"));
        }
        let id = new_id("v");
        let t = now();
        self.q("INSERT INTO videos (tenant_id, id, title, description, access, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)")
            .bind(&id)
            .bind(title)
            .bind(clean_text(description, 5000))
            .bind(if free { "free" } else { "paid" })
            .bind(t)
            .execute(&self.pool)
            .await?;
        self.video(&id).await?.ok_or(DbError::NotFound)
    }

    /// Any video of this tenant, whatever its state (staff view).
    pub async fn video(&self, id: &str) -> DbResult<Option<Video>> {
        let v: Option<Video> = self
            .qa("SELECT id, title, description, access, state, publish_at, media_status, duration_secs, storage_bytes, has_thumb, renditions, created_at FROM videos WHERE tenant_id = ?1 AND id = ?2")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        match v {
            Some(v) => Ok(self.attach_tags(vec![v]).await?.pop()),
            None => Ok(None),
        }
    }

    /// A video a viewer may see listed: published, scheduled time passed, packaged.
    pub async fn live_video(&self, id: &str, at: i64) -> DbResult<Option<Video>> {
        Ok(self.video(id).await?.filter(|v| v.is_live(at)))
    }

    pub async fn list_videos(&self) -> DbResult<Vec<Video>> {
        let _ = VIDEO_COLS;
        let v = self
            .qa("SELECT id, title, description, access, state, publish_at, media_status, duration_secs, storage_bytes, has_thumb, renditions, created_at FROM videos WHERE tenant_id = ?1 ORDER BY created_at DESC, id LIMIT 2000")
            .fetch_all(&self.pool)
            .await?;
        self.attach_tags(v).await
    }

    /// The viewer-facing catalogue, optionally filtered by a search string
    /// (title, description, tag) and/or an exact tag.
    pub async fn list_live_videos(&self, at: i64, search: &str, tag: &str) -> DbResult<Vec<Video>> {
        let search = clean_text(search, 100);
        let tag = clean_tag(tag).unwrap_or_default();
        let v = self
            .qa("SELECT id, title, description, access, state, publish_at, media_status, duration_secs, storage_bytes, has_thumb, renditions, created_at \
                 FROM videos v WHERE v.tenant_id = ?1 AND v.state = 'published' AND v.media_status = 'ready' \
                 AND (v.publish_at IS NULL OR v.publish_at <= ?2) \
                 AND (?3 = '' OR v.title LIKE ?4 ESCAPE '\\' OR v.description LIKE ?4 ESCAPE '\\' \
                      OR EXISTS (SELECT 1 FROM video_tags t WHERE t.tenant_id = ?1 AND t.video_id = v.id AND t.tag LIKE ?4 ESCAPE '\\')) \
                 AND (?5 = '' OR EXISTS (SELECT 1 FROM video_tags t WHERE t.tenant_id = ?1 AND t.video_id = v.id AND t.tag = ?5)) \
                 ORDER BY v.created_at DESC, v.id LIMIT 500")
            .bind(at)
            .bind(&search)
            .bind(like_pattern(&search))
            .bind(&tag)
            .fetch_all(&self.pool)
            .await?;
        self.attach_tags(v).await
    }

    pub async fn update_video(&self, id: &str, p: &VideoPatch) -> DbResult<Option<Video>> {
        let Some(cur) = self.video(id).await? else {
            return Ok(None);
        };
        let title = match &p.title {
            Some(t) => {
                let t = clean_text(t, 200);
                if t.is_empty() {
                    return Err(DbError::Invalid("title"));
                }
                t
            }
            None => cur.title,
        };
        let description = p
            .description
            .as_ref()
            .map(|d| clean_text(d, 5000))
            .unwrap_or(cur.description);
        let access = match &p.access {
            Some(a) => one_of(a, &["free", "paid"])
                .ok_or(DbError::Invalid("access"))?
                .to_string(),
            None => cur.access,
        };
        let state = match &p.state {
            Some(s) => one_of(s, &["draft", "published"])
                .ok_or(DbError::Invalid("state"))?
                .to_string(),
            None => cur.state,
        };
        let publish_at = p.publish_at.unwrap_or(cur.publish_at);
        self.q("UPDATE videos SET title = ?3, description = ?4, access = ?5, state = ?6, publish_at = ?7, updated_at = ?8 WHERE tenant_id = ?1 AND id = ?2")
            .bind(id)
            .bind(title)
            .bind(description)
            .bind(access)
            .bind(state)
            .bind(publish_at)
            .bind(now())
            .execute(&self.pool)
            .await?;
        if let Some(tags) = &p.tags {
            self.set_tags(id, tags).await?;
        }
        self.video(id).await
    }

    pub async fn set_tags(&self, video_id: &str, tags: &[String]) -> DbResult<()> {
        self.q("DELETE FROM video_tags WHERE tenant_id = ?1 AND video_id = ?2")
            .bind(video_id)
            .execute(&self.pool)
            .await?;
        for tag in tags.iter().filter_map(|t| clean_tag(t)).take(20) {
            self.q(
                "INSERT OR IGNORE INTO video_tags (tenant_id, video_id, tag) VALUES (?1, ?2, ?3)",
            )
            .bind(video_id)
            .bind(tag)
            .execute(&self.pool)
            .await?;
        }
        Ok(())
    }

    pub async fn delete_video(&self, id: &str) -> DbResult<bool> {
        let r = self
            .q("DELETE FROM videos WHERE tenant_id = ?1 AND id = ?2")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(r.rows_affected() > 0)
    }

    pub async fn set_media_status(&self, id: &str, status: &'static str) -> DbResult<()> {
        self.q(
            "UPDATE videos SET media_status = ?3, updated_at = ?4 WHERE tenant_id = ?1 AND id = ?2",
        )
        .bind(id)
        .bind(status)
        .bind(now())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Records a finished packaging run.
    pub async fn mark_packaged(
        &self,
        id: &str,
        duration_secs: i64,
        storage_bytes: i64,
        renditions: &str,
        has_thumb: bool,
    ) -> DbResult<()> {
        self.q("UPDATE videos SET media_status = 'ready', duration_secs = ?3, storage_bytes = ?4, renditions = ?5, has_thumb = MAX(has_thumb, ?6), updated_at = ?7 WHERE tenant_id = ?1 AND id = ?2")
            .bind(id)
            .bind(duration_secs)
            .bind(storage_bytes)
            .bind(renditions)
            .bind(has_thumb)
            .bind(now())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn set_has_thumb(&self, id: &str) -> DbResult<()> {
        self.q("UPDATE videos SET has_thumb = 1 WHERE tenant_id = ?1 AND id = ?2")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn add_storage_bytes(&self, id: &str, bytes: i64) -> DbResult<()> {
        self.q("UPDATE videos SET storage_bytes = ?3 WHERE tenant_id = ?1 AND id = ?2")
            .bind(id)
            .bind(bytes)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    // ---- collections

    async fn attach_items(&self, mut cols: Vec<Collection>) -> DbResult<Vec<Collection>> {
        let rows = self
            .q("SELECT collection_id, video_id FROM collection_items WHERE tenant_id = ?1 ORDER BY position, video_id")
            .fetch_all(&self.pool)
            .await?;
        let mut by: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for r in rows {
            by.entry(r.get("collection_id"))
                .or_default()
                .push(r.get("video_id"));
        }
        for c in &mut cols {
            c.video_ids = by.remove(&c.id).unwrap_or_default();
        }
        Ok(cols)
    }

    pub async fn create_collection(
        &self,
        title: &str,
        description: &str,
        kind: &str,
    ) -> DbResult<Collection> {
        let title = clean_text(title, 200);
        if title.is_empty() {
            return Err(DbError::Invalid("title"));
        }
        let kind = one_of(kind, &["collection", "series"]).ok_or(DbError::Invalid("kind"))?;
        let id = new_id("c");
        self.q("INSERT INTO collections (tenant_id, id, title, description, kind, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)")
            .bind(&id)
            .bind(title)
            .bind(clean_text(description, 5000))
            .bind(kind)
            .bind(now())
            .execute(&self.pool)
            .await?;
        self.collection(&id).await?.ok_or(DbError::NotFound)
    }

    pub async fn collection(&self, id: &str) -> DbResult<Option<Collection>> {
        let c: Option<Collection> = self
            .qa("SELECT id, title, description, kind, state, position FROM collections WHERE tenant_id = ?1 AND id = ?2")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        match c {
            Some(c) => Ok(self.attach_items(vec![c]).await?.pop()),
            None => Ok(None),
        }
    }

    pub async fn list_collections(&self, published_only: bool) -> DbResult<Vec<Collection>> {
        let c = self
            .qa("SELECT id, title, description, kind, state, position FROM collections WHERE tenant_id = ?1 AND (?2 = 0 OR state = 'published') ORDER BY position, created_at, id LIMIT 1000")
            .bind(published_only)
            .fetch_all(&self.pool)
            .await?;
        self.attach_items(c).await
    }

    pub async fn update_collection(
        &self,
        id: &str,
        p: &CollectionPatch,
    ) -> DbResult<Option<Collection>> {
        let Some(cur) = self.collection(id).await? else {
            return Ok(None);
        };
        let title = match &p.title {
            Some(t) => {
                let t = clean_text(t, 200);
                if t.is_empty() {
                    return Err(DbError::Invalid("title"));
                }
                t
            }
            None => cur.title,
        };
        let kind = match &p.kind {
            Some(k) => one_of(k, &["collection", "series"])
                .ok_or(DbError::Invalid("kind"))?
                .to_string(),
            None => cur.kind,
        };
        let state = match &p.state {
            Some(s) => one_of(s, &["draft", "published"])
                .ok_or(DbError::Invalid("state"))?
                .to_string(),
            None => cur.state,
        };
        self.q("UPDATE collections SET title = ?3, description = ?4, kind = ?5, state = ?6, position = ?7 WHERE tenant_id = ?1 AND id = ?2")
            .bind(id)
            .bind(title)
            .bind(p.description.as_ref().map(|d| clean_text(d, 5000)).unwrap_or(cur.description))
            .bind(kind)
            .bind(state)
            .bind(p.position.unwrap_or(cur.position))
            .execute(&self.pool)
            .await?;
        self.collection(id).await
    }

    pub async fn delete_collection(&self, id: &str) -> DbResult<bool> {
        let r = self
            .q("DELETE FROM collections WHERE tenant_id = ?1 AND id = ?2")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(r.rows_affected() > 0)
    }

    /// Replaces the ordered list of videos. Ids that are not this tenant's
    /// videos are dropped (the composite foreign key would refuse them anyway).
    pub async fn set_collection_items(
        &self,
        id: &str,
        video_ids: &[String],
    ) -> DbResult<Option<Collection>> {
        if self.collection(id).await?.is_none() {
            return Ok(None);
        }
        let mut tx = self.pool.begin().await?;
        self.q("DELETE FROM collection_items WHERE tenant_id = ?1 AND collection_id = ?2")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        let mut pos = 0i64;
        for vid in video_ids.iter().take(1000) {
            let own: Option<String> = self
                .qs("SELECT id FROM videos WHERE tenant_id = ?1 AND id = ?2")
                .bind(vid)
                .fetch_optional(&mut *tx)
                .await?;
            if own.is_none() {
                continue;
            }
            self.q("INSERT OR IGNORE INTO collection_items (tenant_id, collection_id, video_id, position) VALUES (?1, ?2, ?3, ?4)")
                .bind(id)
                .bind(vid)
                .bind(pos)
                .execute(&mut *tx)
                .await?;
            pos += 1;
        }
        tx.commit().await?;
        self.collection(id).await
    }

    // ---- plans, subscriptions, rentals

    pub async fn create_plan(
        &self,
        name: &str,
        price_cents: i64,
        currency: &str,
        interval: &str,
    ) -> DbResult<Plan> {
        let name = clean_text(name, 80);
        if name.is_empty() {
            return Err(DbError::Invalid("name"));
        }
        let interval =
            one_of(interval, &["month", "year", "once"]).ok_or(DbError::Invalid("interval"))?;
        let currency = currency.trim().to_ascii_uppercase();
        if currency.len() != 3 || !currency.bytes().all(|b| b.is_ascii_uppercase()) {
            return Err(DbError::Invalid("currency"));
        }
        if !(0..=100_000_000).contains(&price_cents) {
            return Err(DbError::Invalid("price_cents"));
        }
        let id = new_id("p");
        self.q("INSERT INTO plans (tenant_id, id, name, price_cents, currency, interval, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)")
            .bind(&id)
            .bind(name)
            .bind(price_cents)
            .bind(currency)
            .bind(interval)
            .bind(now())
            .execute(&self.pool)
            .await?;
        self.plan(&id).await?.ok_or(DbError::NotFound)
    }

    pub async fn plan(&self, id: &str) -> DbResult<Option<Plan>> {
        Ok(self
            .qa("SELECT id, name, price_cents, currency, interval, active, trial_days FROM plans WHERE tenant_id = ?1 AND id = ?2")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?)
    }

    pub async fn list_plans(&self, active_only: bool) -> DbResult<Vec<Plan>> {
        Ok(self
            .qa("SELECT id, name, price_cents, currency, interval, active, trial_days FROM plans WHERE tenant_id = ?1 AND (?2 = 0 OR active = 1) ORDER BY price_cents, id")
            .bind(active_only)
            .fetch_all(&self.pool)
            .await?)
    }

    pub async fn set_plan_active(&self, id: &str, active: bool) -> DbResult<bool> {
        let r = self
            .q("UPDATE plans SET active = ?3 WHERE tenant_id = ?1 AND id = ?2")
            .bind(id)
            .bind(active)
            .execute(&self.pool)
            .await?;
        Ok(r.rows_affected() > 0)
    }

    /// Gives (or replaces) a member's subscription. `None` if the member or
    /// plan is not this tenant's.
    pub async fn set_subscription(
        &self,
        user_id: &str,
        plan_id: &str,
        status: &str,
        next_renewal_at: Option<i64>,
    ) -> DbResult<Option<Subscription>> {
        let status = one_of(status, &["active", "past_due", "canceled"])
            .ok_or(DbError::Invalid("status"))?;
        if self.user(user_id).await?.is_none() || self.plan(plan_id).await?.is_none() {
            return Ok(None);
        }
        self.q(
            "DELETE FROM subscriptions WHERE tenant_id = ?1 AND user_id = ?2 AND source_id IS NULL",
        )
        .bind(user_id)
        .execute(&self.pool)
        .await?;
        let id = new_id("s");
        self.q("INSERT INTO subscriptions (tenant_id, id, user_id, plan_id, status, next_renewal_at, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)")
            .bind(&id)
            .bind(user_id)
            .bind(plan_id)
            .bind(status)
            .bind(next_renewal_at)
            .bind(now())
            .execute(&self.pool)
            .await?;
        Ok(self
            .qa("SELECT id, user_id, plan_id, status, next_renewal_at, billed FROM subscriptions WHERE tenant_id = ?1 AND id = ?2")
            .bind(&id)
            .fetch_optional(&self.pool)
            .await?)
    }

    pub async fn subscriptions_for(&self, user_id: &str) -> DbResult<Vec<Subscription>> {
        Ok(self
            .qa("SELECT id, user_id, plan_id, status, next_renewal_at, billed FROM subscriptions WHERE tenant_id = ?1 AND user_id = ?2 ORDER BY created_at, id")
            .bind(user_id)
            .fetch_all(&self.pool)
            .await?)
    }

    pub async fn list_subscriptions(&self) -> DbResult<Vec<Subscription>> {
        Ok(self
            .qa("SELECT id, user_id, plan_id, status, next_renewal_at, billed FROM subscriptions WHERE tenant_id = ?1 ORDER BY created_at, id LIMIT 10000")
            .fetch_all(&self.pool)
            .await?)
    }

    /// Access given by staff (or an import that is not billed here): active,
    /// and its end (if it has one) is still ahead.
    pub async fn has_granted_subscription(&self, user_id: &str, at: i64) -> DbResult<bool> {
        let n: i64 = self
            .qs("SELECT COUNT(*) FROM subscriptions WHERE tenant_id = ?1 AND user_id = ?2 AND billed = 0 AND status = 'active' AND (next_renewal_at IS NULL OR next_renewal_at > ?3)")
            .bind(user_id)
            .bind(at)
            .fetch_one(&self.pool)
            .await?;
        Ok(n > 0)
    }

    /// Active, and its renewal instant (if it has one) is still ahead.
    pub async fn has_active_subscription(&self, user_id: &str, at: i64) -> DbResult<bool> {
        let n: i64 = self
            .qs("SELECT COUNT(*) FROM subscriptions WHERE tenant_id = ?1 AND user_id = ?2 AND status = 'active' AND (next_renewal_at IS NULL OR next_renewal_at > ?3)")
            .bind(user_id)
            .bind(at)
            .fetch_one(&self.pool)
            .await?;
        Ok(n > 0)
    }

    pub async fn grant_rental(&self, user_id: &str, video_id: &str, until: i64) -> DbResult<bool> {
        if self.user(user_id).await?.is_none() || self.video(video_id).await?.is_none() {
            return Ok(false);
        }
        self.q("INSERT INTO rentals (tenant_id, user_id, video_id, until) VALUES (?1, ?2, ?3, ?4) ON CONFLICT (tenant_id, user_id, video_id) DO UPDATE SET until = excluded.until")
            .bind(user_id)
            .bind(video_id)
            .bind(until)
            .execute(&self.pool)
            .await?;
        Ok(true)
    }

    pub async fn has_rental(&self, user_id: &str, video_id: &str, at: i64) -> DbResult<bool> {
        let n: i64 = self
            .qs("SELECT COUNT(*) FROM rentals WHERE tenant_id = ?1 AND user_id = ?2 AND video_id = ?3 AND until > ?4")
            .bind(user_id)
            .bind(video_id)
            .bind(at)
            .fetch_one(&self.pool)
            .await?;
        Ok(n > 0)
    }

    pub async fn rentals_for(&self, user_id: &str, at: i64) -> DbResult<Vec<(String, i64)>> {
        Ok(self
            .q("SELECT video_id, until FROM rentals WHERE tenant_id = ?1 AND user_id = ?2 AND until > ?3 ORDER BY until")
            .bind(user_id)
            .bind(at)
            .fetch_all(&self.pool)
            .await?
            .into_iter()
            .map(|r| (r.get("video_id"), r.get("until")))
            .collect())
    }

    // ---- jobs

    /// Queues a packaging job for a video of this tenant.
    pub async fn enqueue_package(&self, video_id: &str) -> DbResult<String> {
        let id = new_id("j");
        self.q("INSERT INTO jobs (tenant_id, id, video_id, created_at) VALUES (?1, ?2, ?3, ?4)")
            .bind(&id)
            .bind(video_id)
            .bind(now())
            .execute(&self.pool)
            .await?;
        self.set_media_status(video_id, "queued").await?;
        Ok(id)
    }

    pub async fn finish_job(&self, job_id: &str, error: Option<&str>) -> DbResult<()> {
        self.q("UPDATE jobs SET status = ?3, error = ?4, finished_at = ?5 WHERE tenant_id = ?1 AND id = ?2")
            .bind(job_id)
            .bind(if error.is_some() { "failed" } else { "done" })
            .bind(error.map(|e| e.chars().take(500).collect::<String>()))
            .bind(now())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn list_jobs(&self) -> DbResult<Vec<Job>> {
        Ok(self
            .qa("SELECT id, video_id, status, error, attempts, created_at, started_at, finished_at FROM jobs WHERE tenant_id = ?1 ORDER BY created_at DESC, id LIMIT 200")
            .fetch_all(&self.pool)
            .await?)
    }

    // ---- progress and usage

    /// Saves the viewer's position and returns the seconds since their last
    /// report for this video (0 for the first), for honest watch-time metering.
    pub async fn save_progress(
        &self,
        user_id: &str,
        video_id: &str,
        position_secs: i64,
    ) -> DbResult<i64> {
        let t = now();
        let prev: Option<i64> = self
            .qs("SELECT updated_at FROM watch_progress WHERE tenant_id = ?1 AND user_id = ?2 AND video_id = ?3")
            .bind(user_id)
            .bind(video_id)
            .fetch_optional(&self.pool)
            .await?;
        self.q("INSERT INTO watch_progress (tenant_id, user_id, video_id, position_secs, updated_at) VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT (tenant_id, user_id, video_id) DO UPDATE SET position_secs = excluded.position_secs, updated_at = excluded.updated_at")
            .bind(user_id)
            .bind(video_id)
            .bind(position_secs.max(0))
            .bind(t)
            .execute(&self.pool)
            .await?;
        Ok(prev.map(|p| (t - p).max(0)).unwrap_or(0))
    }

    pub async fn progress(&self, user_id: &str, video_id: &str) -> DbResult<i64> {
        Ok(self
            .qs("SELECT position_secs FROM watch_progress WHERE tenant_id = ?1 AND user_id = ?2 AND video_id = ?3")
            .bind(user_id)
            .bind(video_id)
            .fetch_optional(&self.pool)
            .await?
            .unwrap_or(0))
    }

    pub async fn add_usage(
        &self,
        bandwidth_bytes: i64,
        watched_seconds: i64,
        plays: i64,
    ) -> DbResult<()> {
        self.q("INSERT INTO usage_daily (tenant_id, day, bandwidth_bytes, watched_seconds, plays) VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT (tenant_id, day) DO UPDATE SET bandwidth_bytes = bandwidth_bytes + excluded.bandwidth_bytes, watched_seconds = watched_seconds + excluded.watched_seconds, plays = plays + excluded.plays")
            .bind(utc_day(now()))
            .bind(bandwidth_bytes)
            .bind(watched_seconds)
            .bind(plays)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn usage(&self) -> DbResult<UsageSummary> {
        let storage: i64 = self
            .qs("SELECT COALESCE(SUM(storage_bytes), 0) FROM videos WHERE tenant_id = ?1")
            .fetch_one(&self.pool)
            .await?;
        let days: Vec<UsageDay> = self
            .qa("SELECT day, bandwidth_bytes, watched_seconds, plays FROM usage_daily WHERE tenant_id = ?1 ORDER BY day DESC LIMIT 400")
            .fetch_all(&self.pool)
            .await?;
        let watched: i64 = days.iter().map(|d| d.watched_seconds).sum();
        Ok(UsageSummary {
            storage_bytes: storage,
            bandwidth_bytes: days.iter().map(|d| d.bandwidth_bytes).sum(),
            watched_seconds: watched,
            minutes_watched: watched / 60,
            plays: days.iter().map(|d| d.plays).sum(),
            days,
        })
    }

    // ---- import

    /// Upserts a mover document into this tenant, keyed on `source_id`.
    /// Running it again with the same document changes nothing. All or nothing.
    ///
    /// Active subscriptions on a plan with a price become subscriptions of the
    /// billing engine whose first charge falls on `next_renewal_at`; importing
    /// again corrects them until then. Nobody is ever charged by an import.
    /// `Busy` if a billing command was interrupted and must be finished first.
    pub async fn import(&self, doc: &ImportDoc) -> DbResult<ImportReport> {
        let _billing = self.billing_lock().await;
        let mut rep = ImportReport::default();
        let mut billing: Vec<ImportItem> = Vec::new();
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let t = now();

        for v in &doc.videos {
            let title = clean_text(&v.title, 200);
            if !valid_source_id(&v.source_id) || title.is_empty() {
                rep.skipped
                    .push(format!("video {}", clean_text(&v.source_id, 60)));
                continue;
            }
            let existing: Option<String> = self
                .qs("SELECT id FROM videos WHERE tenant_id = ?1 AND source_id = ?2")
                .bind(&v.source_id)
                .fetch_optional(&mut *tx)
                .await?;
            let access = if v.free { "free" } else { "paid" };
            let state = if v.published { "published" } else { "draft" };
            let id = match existing {
                Some(id) => {
                    self.q("UPDATE videos SET title = ?3, description = ?4, access = ?5, state = ?6, publish_at = ?7, updated_at = ?8 WHERE tenant_id = ?1 AND id = ?2")
                        .bind(&id)
                        .bind(&title)
                        .bind(clean_text(&v.description, 5000))
                        .bind(access)
                        .bind(state)
                        .bind(v.publish_at)
                        .bind(t)
                        .execute(&mut *tx)
                        .await?;
                    rep.videos_updated += 1;
                    id
                }
                None => {
                    let id = new_id("v");
                    self.q("INSERT INTO videos (tenant_id, id, source_id, title, description, access, state, publish_at, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9)")
                        .bind(&id)
                        .bind(&v.source_id)
                        .bind(&title)
                        .bind(clean_text(&v.description, 5000))
                        .bind(access)
                        .bind(state)
                        .bind(v.publish_at)
                        .bind(t)
                        .execute(&mut *tx)
                        .await?;
                    rep.videos_created += 1;
                    id
                }
            };
            self.q("DELETE FROM video_tags WHERE tenant_id = ?1 AND video_id = ?2")
                .bind(&id)
                .execute(&mut *tx)
                .await?;
            for tag in v.tags.iter().filter_map(|t| clean_tag(t)).take(20) {
                self.q("INSERT OR IGNORE INTO video_tags (tenant_id, video_id, tag) VALUES (?1, ?2, ?3)")
                    .bind(&id)
                    .bind(tag)
                    .execute(&mut *tx)
                    .await?;
            }
        }

        for p in &doc.plans {
            let name = clean_text(&p.name, 80);
            let interval = one_of(
                p.interval.as_deref().unwrap_or("month"),
                &["month", "year", "once"],
            );
            let currency = p
                .currency
                .as_deref()
                .unwrap_or("USD")
                .trim()
                .to_ascii_uppercase();
            let (Some(interval), true) = (
                interval,
                valid_source_id(&p.source_id)
                    && !name.is_empty()
                    && currency.len() == 3
                    && currency.bytes().all(|b| b.is_ascii_uppercase())
                    && (0..=100_000_000).contains(&p.price_cents),
            ) else {
                rep.skipped
                    .push(format!("plan {}", clean_text(&p.source_id, 60)));
                continue;
            };
            let existing: Option<String> = self
                .qs("SELECT id FROM plans WHERE tenant_id = ?1 AND source_id = ?2")
                .bind(&p.source_id)
                .fetch_optional(&mut *tx)
                .await?;
            match existing {
                Some(id) => {
                    self.q("UPDATE plans SET name = ?3, price_cents = ?4, currency = ?5, interval = ?6 WHERE tenant_id = ?1 AND id = ?2")
                        .bind(id)
                        .bind(name)
                        .bind(p.price_cents)
                        .bind(currency)
                        .bind(interval)
                        .execute(&mut *tx)
                        .await?;
                    rep.plans_updated += 1;
                }
                None => {
                    self.q("INSERT INTO plans (tenant_id, id, source_id, name, price_cents, currency, interval, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)")
                        .bind(new_id("p"))
                        .bind(&p.source_id)
                        .bind(name)
                        .bind(p.price_cents)
                        .bind(currency)
                        .bind(interval)
                        .bind(t)
                        .execute(&mut *tx)
                        .await?;
                    rep.plans_created += 1;
                }
            }
        }

        for m in &doc.members {
            let (Some(email), true) = (normalize_email(&m.email), valid_source_id(&m.source_id))
            else {
                rep.skipped
                    .push(format!("member {}", clean_text(&m.source_id, 60)));
                continue;
            };
            let by_source: Option<String> = self
                .qs("SELECT id FROM users WHERE tenant_id = ?1 AND source_id = ?2")
                .bind(&m.source_id)
                .fetch_optional(&mut *tx)
                .await?;
            let by_email: Option<String> = self
                .qs("SELECT id FROM users WHERE tenant_id = ?1 AND email = ?2")
                .bind(&email)
                .fetch_optional(&mut *tx)
                .await?;
            match (by_source, by_email) {
                (Some(id), other) => {
                    // Same source row again. Only move the email if nobody else holds it.
                    // An empty imported name never erases a name.
                    if other.as_ref().is_none_or(|o| *o == id) {
                        self.q("UPDATE users SET email = ?3, name = CASE WHEN ?4 = '' THEN name ELSE ?4 END WHERE tenant_id = ?1 AND id = ?2")
                            .bind(id)
                            .bind(&email)
                            .bind(clean_text(&m.name, 80))
                            .execute(&mut *tx)
                            .await?;
                    }
                    rep.members_updated += 1;
                }
                (None, Some(id)) => {
                    // An account with this email already exists here: link it,
                    // never change its role or password.
                    self.q("UPDATE users SET source_id = ?3, name = CASE WHEN ?4 = '' THEN name ELSE ?4 END WHERE tenant_id = ?1 AND id = ?2 AND source_id IS NULL")
                        .bind(id)
                        .bind(&m.source_id)
                        .bind(clean_text(&m.name, 80))
                        .execute(&mut *tx)
                        .await?;
                    rep.members_updated += 1;
                }
                (None, None) => {
                    self.q("INSERT INTO users (tenant_id, id, source_id, email, name, role, created_at) VALUES (?1, ?2, ?3, ?4, ?5, 'member', ?6)")
                        .bind(new_id("u"))
                        .bind(&m.source_id)
                        .bind(&email)
                        .bind(clean_text(&m.name, 80))
                        .bind(t)
                        .execute(&mut *tx)
                        .await?;
                    rep.members_created += 1;
                }
            }
        }

        for (position, s) in doc.subscriptions.iter().enumerate() {
            let status = one_of(
                s.status.as_deref().unwrap_or("active"),
                &["active", "past_due", "canceled"],
            );
            let user: Option<String> = self
                .qs("SELECT id FROM users WHERE tenant_id = ?1 AND source_id = ?2")
                .bind(&s.member_source_id)
                .fetch_optional(&mut *tx)
                .await?;
            let plan: Option<String> = self
                .qs("SELECT id FROM plans WHERE tenant_id = ?1 AND source_id = ?2")
                .bind(&s.plan_source_id)
                .fetch_optional(&mut *tx)
                .await?;
            let (Some(status), Some(user), Some(plan), true) =
                (status, user, plan, valid_source_id(&s.source_id))
            else {
                rep.skipped
                    .push(format!("subscription {}", clean_text(&s.source_id, 60)));
                continue;
            };
            let existing: Option<String> = self
                .qs("SELECT id FROM subscriptions WHERE tenant_id = ?1 AND source_id = ?2")
                .bind(&s.source_id)
                .fetch_optional(&mut *tx)
                .await?;
            let row_id = existing.clone().unwrap_or_else(|| new_id("s"));
            let plan_row: Plan = self
                .qa("SELECT id, name, price_cents, currency, interval, active, trial_days FROM plans WHERE tenant_id = ?1 AND id = ?2")
                .bind(&plan)
                .fetch_one(&mut *tx)
                .await?;
            billing.push(ImportItem {
                row_id: row_id.clone(),
                position,
                user_id: user.clone(),
                plan: plan_row,
                status,
                next_renewal_at: s.next_renewal_at,
                anchor_day: s.anchor_day,
            });
            match existing {
                Some(id) => {
                    self.q("UPDATE subscriptions SET user_id = ?3, plan_id = ?4, status = ?5, next_renewal_at = ?6 WHERE tenant_id = ?1 AND id = ?2")
                        .bind(id)
                        .bind(user)
                        .bind(plan)
                        .bind(status)
                        .bind(s.next_renewal_at)
                        .execute(&mut *tx)
                        .await?;
                    rep.subscriptions_updated += 1;
                }
                None => {
                    self.q("INSERT INTO subscriptions (tenant_id, id, source_id, user_id, plan_id, status, next_renewal_at, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)")
                        .bind(row_id)
                        .bind(&s.source_id)
                        .bind(user)
                        .bind(plan)
                        .bind(status)
                        .bind(s.next_renewal_at)
                        .bind(t)
                        .execute(&mut *tx)
                        .await?;
                    rep.subscriptions_created += 1;
                }
            }
        }

        self.billing_import(&mut tx, &billing, &mut rep).await?;
        tx.commit().await?;
        Ok(rep)
    }

    // ---- test support

    /// Every row this tenant owns, as text, for before/after comparisons in
    /// the isolation tests. `volatile` tables (sessions) can be left out.
    pub async fn debug_dump(&self) -> DbResult<BTreeMap<&'static str, Vec<String>>> {
        const TABLES: &[(&str, &str)] = &[
            (
                "tenant",
                "SELECT id, slug, custom_domain, status FROM tenants WHERE id = (SELECT id FROM tenants WHERE tenants.id = ?1 AND ?1 IN (SELECT tenant_id FROM branding WHERE tenant_id = ?1))",
            ),
            ("branding", "SELECT * FROM branding WHERE tenant_id = ?1"),
            ("users", "SELECT * FROM users WHERE tenant_id = ?1"),
            ("sessions", "SELECT * FROM sessions WHERE tenant_id = ?1"),
            (
                "claim_tokens",
                "SELECT * FROM claim_tokens WHERE tenant_id = ?1",
            ),
            ("videos", "SELECT * FROM videos WHERE tenant_id = ?1"),
            (
                "video_tags",
                "SELECT * FROM video_tags WHERE tenant_id = ?1",
            ),
            (
                "collections",
                "SELECT * FROM collections WHERE tenant_id = ?1",
            ),
            (
                "collection_items",
                "SELECT * FROM collection_items WHERE tenant_id = ?1",
            ),
            ("plans", "SELECT * FROM plans WHERE tenant_id = ?1"),
            (
                "subscriptions",
                "SELECT * FROM subscriptions WHERE tenant_id = ?1",
            ),
            ("rentals", "SELECT * FROM rentals WHERE tenant_id = ?1"),
            ("offers", "SELECT * FROM offers WHERE tenant_id = ?1"),
            (
                "billing_accounts",
                "SELECT * FROM billing_accounts WHERE tenant_id = ?1",
            ),
            (
                "billing_records",
                "SELECT * FROM billing_records WHERE tenant_id = ?1",
            ),
            (
                "billing_index",
                "SELECT * FROM billing_index WHERE tenant_id = ?1",
            ),
            (
                "billing_jobs",
                "SELECT * FROM billing_jobs WHERE tenant_id = ?1",
            ),
            (
                "billing_links",
                "SELECT * FROM billing_links WHERE tenant_id = ?1",
            ),
            (
                "billing_pending",
                "SELECT * FROM billing_pending WHERE tenant_id = ?1",
            ),
            ("jobs", "SELECT * FROM jobs WHERE tenant_id = ?1"),
            ("moves", "SELECT * FROM moves WHERE tenant_id = ?1"),
            (
                "move_files",
                "SELECT * FROM move_files WHERE tenant_id = ?1",
            ),
            (
                "move_settings",
                "SELECT * FROM move_settings WHERE tenant_id = ?1",
            ),
            (
                "move_items",
                "SELECT * FROM move_items WHERE tenant_id = ?1",
            ),
            (
                "watch_progress",
                "SELECT * FROM watch_progress WHERE tenant_id = ?1",
            ),
            (
                "usage_daily",
                "SELECT * FROM usage_daily WHERE tenant_id = ?1",
            ),
        ];
        let mut out = BTreeMap::new();
        for (name, sql) in TABLES {
            let rows = self.q(sql).fetch_all(&self.pool).await?;
            let mut lines: Vec<String> = rows
                .iter()
                .map(|r| {
                    (0..r.len())
                        .map(|i| {
                            if let Ok(v) = r.try_get::<Option<i64>, _>(i) {
                                v.map(|n| n.to_string()).unwrap_or_else(|| "NULL".into())
                            } else {
                                r.try_get::<Option<String>, _>(i)
                                    .ok()
                                    .flatten()
                                    .unwrap_or_else(|| "NULL".into())
                            }
                        })
                        .collect::<Vec<_>>()
                        .join("|")
                })
                .collect();
            lines.sort();
            out.insert(*name, lines);
        }
        Ok(out)
    }
}
