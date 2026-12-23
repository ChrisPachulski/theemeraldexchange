//! Storage of one tenant's billing: the engine's state as rows, the command
//! journal, prices, and the billing half of the import. Reached only through
//! [`TenantDb`], so every statement passes the same tenant gate as the rest.
//!
//! What makes a crash harmless is the order of writes, driven by
//! `crate::billing`:
//!
//! 1. [`TenantDb::billing_begin`] saves the command about to run.
//! 2. The engine runs it and calls the payment provider, whose keys are fully
//!    determined by the command and the stored state.
//! 3. [`TenantDb::billing_save`] writes what changed and removes the command,
//!    in one transaction.
//!
//! These commits are fsynced (the `durable` pool): if the machine loses power
//! after a charge, the command that made it is still on disk.

use super::tenant::{ImportReport, TenantDb};
use super::{DbError, DbResult};
use crate::ids::now;
use serde::{Deserialize, Serialize};
use sqlx::{Row, SqliteConnection};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use studio_billing::provider::{
    ChargeOutcome, ChargeRequest, CreateCustomer, CustomerRef, PaymentMethodInput,
    PaymentMethodRef, PayoutRequest, ProviderError, RefundRequest,
};
use studio_billing::store::{Changes, IndexEntry, IndexKind, JobRow, Parts, Record, RecordKind};
use studio_billing::{
    Access, BillingError, BillingState, CancelMode, Currency, DunningPolicy, Engine, ImportOptions,
    Interval, MemberId, Money, NewPlan, NewProduct, PaymentProvider, PlanId, PlatformFee,
    ProductId, ProductKind, Rounding, SubscriptionId, TenantConfig, TenantId as EngineTenant,
    Timestamp, VideoId,
};

/// A tenant's engine state holds exactly one engine tenant.
pub const SELF: EngineTenant = EngineTenant(0);

const NO_FROZEN_CLOCK: i64 = i64::MIN;

/// Shared by every tenant handle: per-tenant locks, the platform's terms, and
/// a clock tests can hold still.
pub struct BillingShared {
    pub fee: PlatformFee,
    pub dunning: DunningPolicy,
    frozen: AtomicI64,
    locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl BillingShared {
    pub fn new(fee: PlatformFee, dunning: DunningPolicy) -> Self {
        BillingShared {
            fee,
            dunning,
            frozen: AtomicI64::new(NO_FROZEN_CLOCK),
            locks: Mutex::new(HashMap::new()),
        }
    }

    /// Test support: every billing clock reads `at` (plus the tenant's own
    /// offset) until changed; `None` returns to the real time.
    pub fn freeze_clock(&self, at: Option<i64>) {
        self.frozen
            .store(at.unwrap_or(NO_FROZEN_CLOCK), Ordering::SeqCst);
    }

    pub fn clock(&self) -> i64 {
        self.at(now())
    }

    /// The billing clock when real time is `real`.
    pub fn at(&self, real: i64) -> i64 {
        match self.frozen.load(Ordering::SeqCst) {
            NO_FROZEN_CLOCK => real,
            t => t,
        }
    }
}

impl Default for BillingShared {
    fn default() -> Self {
        BillingShared::new(
            PlatformFee {
                monthly_fixed: 0,
                percent_bps: 0,
                rounding: Rounding::HalfUp,
                refund_on_refund: true,
            },
            DunningPolicy::default(),
        )
    }
}

/// A video's number inside the engine: the first 8 bytes of a hash of its id.
pub fn engine_video(video_id: &str) -> VideoId {
    use sha2::Digest;
    let h = sha2::Sha256::digest(video_id.as_bytes());
    let mut b = [0u8; 8];
    b.copy_from_slice(&h[..8]);
    VideoId(u64::from_be_bytes(b))
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Link {
    User,
    Plan,
    Offer,
    /// An imported subscription row to the engine subscription it became.
    Import,
    /// A coupon code of an imported member, with its terms.
    Coupon,
}

impl Link {
    fn as_str(self) -> &'static str {
        match self {
            Link::User => "user",
            Link::Plan => "plan",
            Link::Offer => "offer",
            Link::Import => "import",
            Link::Coupon => "coupon",
        }
    }
    fn parse(s: &str) -> Option<Link> {
        [
            Link::User,
            Link::Plan,
            Link::Offer,
            Link::Import,
            Link::Coupon,
        ]
        .into_iter()
        .find(|l| l.as_str() == s)
    }
}

/// A subscription plan as the engine needs it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanSpec {
    pub id: String,
    pub name: String,
    pub price: i64,
    pub currency: Currency,
    pub yearly: bool,
    pub trial_days: u32,
}

/// Something for sale once: a rental or a purchase of one title.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OfferSpec {
    pub video_id: String,
    /// `None`: a purchase.
    pub rental_secs: Option<i64>,
    pub price: i64,
    pub currency: Currency,
}

impl OfferSpec {
    /// A changed rental length is a different product; a changed price is not.
    pub fn key(&self) -> String {
        match self.rental_secs {
            Some(s) => format!("{}:rent:{s}", self.video_id),
            None => format!("{}:buy", self.video_id),
        }
    }
}

/// The plans the engine can bill: a positive monthly or yearly price in a
/// currency it knows. Others can only be given out by staff.
pub fn plan_spec(p: &super::Plan) -> Result<PlanSpec, &'static str> {
    if p.price_cents <= 0 {
        return Err("the plan has no price");
    }
    let yearly = match p.interval.as_str() {
        "month" => false,
        "year" => true,
        _ => return Err("the plan does not renew monthly or yearly"),
    };
    let currency = Currency::from_code(&p.currency).ok_or("the plan's currency is not billed")?;
    Ok(PlanSpec {
        id: p.id.clone(),
        name: p.name.clone(),
        price: p.price_cents,
        currency,
        yearly,
        trial_days: u32::try_from(p.trial_days).unwrap_or(0),
    })
}

#[derive(Clone, Debug, Serialize, sqlx::FromRow)]
pub struct Offer {
    pub video_id: String,
    pub kind: String,
    pub price_cents: i64,
    pub currency: String,
    pub rental_secs: Option<i64>,
}

impl Offer {
    pub fn spec(&self) -> Option<OfferSpec> {
        Some(OfferSpec {
            video_id: self.video_id.clone(),
            rental_secs: self.rental_secs,
            price: self.price_cents,
            currency: Currency::from_code(&self.currency)?,
        })
    }
}

/// What to load for a command or a question. The catalogue's plans, the head
/// and every link to a plan always come along.
#[derive(Clone, Debug, Default)]
pub struct Want {
    pub users: Vec<String>,
    /// Idempotency keys.
    pub keys: Vec<String>,
    /// Offer link keys (see [`OfferSpec::key`]).
    pub offers: Vec<String>,
    /// Imported subscription row ids.
    pub imports: Vec<String>,
    /// Members with a job due, oldest first, at most this many jobs.
    pub due: Option<i64>,
    /// Index entries, with the members they belong to.
    pub index: Vec<(IndexKind, String)>,
    /// Also what waits in the engine for a webhook that has not arrived.
    pub parked: bool,
    /// All of it (tests, export).
    pub everything: bool,
}

/// A tenant's engine, or the part of it a command needs.
pub struct Work {
    pub engine: Engine,
    before: BillingState,
    links: BTreeMap<(Link, String), u64>,
    new_links: Vec<(Link, String, u64)>,
    version: i64,
    /// The billing clock when this was loaded, never earlier than the engine's.
    pub at: Timestamp,
    /// False if this tenant has never used billing: `engine` is empty.
    pub open: bool,
    pub due_jobs: usize,
}

type Bill<T> = Result<T, BillingError>;

impl Work {
    pub fn link(&self, kind: Link, key: &str) -> Option<u64> {
        self.links.get(&(kind, key.to_string())).copied()
    }

    /// The server id behind an engine number.
    pub fn key_of(&self, kind: Link, engine_id: u64) -> Option<&str> {
        self.links
            .range((kind, String::new())..)
            .take_while(|((k, _), _)| *k == kind)
            .find(|(_, id)| **id == engine_id)
            .map(|((_, key), _)| key.as_str())
    }

    pub fn add_link(&mut self, kind: Link, key: &str, engine_id: u64) {
        self.links.insert((kind, key.to_string()), engine_id);
        self.new_links.push((kind, key.to_string(), engine_id));
    }

    pub fn member(&self, user_id: &str) -> Option<MemberId> {
        self.link(Link::User, user_id).map(MemberId)
    }

    /// Start this tenant's billing account if it has none.
    pub fn open(&mut self, config: &TenantConfig) -> Bill<()> {
        if !self.open {
            self.engine = Engine::new(self.at);
            self.engine.create_tenant(config.clone(), self.at)?;
            self.open = true;
        }
        Ok(())
    }

    pub fn ensure_member(&mut self, user_id: &str) -> Bill<MemberId> {
        if let Some(m) = self.member(user_id) {
            return Ok(m);
        }
        let m = self.engine.add_member(SELF, user_id)?;
        self.add_link(Link::User, user_id, m.0);
        Ok(m)
    }

    /// The engine's plan for a plan row, created at its current price the
    /// first time it is used.
    pub fn ensure_plan(&mut self, p: &PlanSpec) -> Bill<PlanId> {
        if let Some(id) = self.link(Link::Plan, &p.id) {
            return Ok(PlanId(id));
        }
        let id = self.engine.create_plan(
            SELF,
            NewPlan {
                name: p.name.clone(),
                interval: if p.yearly {
                    Interval::Year
                } else {
                    Interval::Month
                },
                amount: Money::new(p.price, p.currency),
                trial_days: p.trial_days,
                access: Access::All,
            },
            self.at,
        )?;
        self.add_link(Link::Plan, &p.id, id.0);
        Ok(id)
    }

    /// Bring the engine's price in line with the plan row. `existing`: members
    /// already on the plan pay the new price from their next renewal.
    pub fn price_plan(&mut self, p: &PlanSpec, existing: bool) -> Bill<PlanId> {
        let id = self.ensure_plan(p)?;
        let last = self.engine.plan(id)?.prices.last().copied();
        if let Some(last) = last
            && (last.amount != p.price || (existing && !last.applies_to_existing))
        {
            // The same price again, now for everybody, is a change too.
            // Versions must be a second apart.
            let from = self.at.max(last.effective_at.plus_secs(1));
            self.engine
                .set_plan_price(id, Money::new(p.price, p.currency), from, existing)?;
        }
        Ok(id)
    }

    pub fn ensure_offer(&mut self, o: &OfferSpec) -> Bill<ProductId> {
        let key = o.key();
        let amount = Money::new(o.price, o.currency);
        if let Some(id) = self.link(Link::Offer, &key) {
            let id = ProductId(id);
            let last = self.engine.product(id)?.prices.last().copied();
            if let Some(last) = last
                && last.amount != o.price
            {
                let from = self.at.max(last.effective_at.plus_secs(1));
                self.engine.set_product_price(id, amount, from)?;
            }
            return Ok(id);
        }
        let id = self.engine.create_product(
            SELF,
            NewProduct {
                name: key.clone(),
                kind: match o.rental_secs {
                    Some(duration_secs) => ProductKind::Rental { duration_secs },
                    None => ProductKind::Purchase,
                },
                video: engine_video(&o.video_id),
                amount,
            },
            self.at,
        )?;
        self.add_link(Link::Offer, &key, id.0);
        Ok(id)
    }
}

/// The interrupted command of a tenant.
#[derive(Clone, Debug)]
pub struct PendingOp {
    pub op: String,
    pub started_at: i64,
}

#[derive(Clone, Debug, Default, Serialize, sqlx::FromRow)]
pub struct MemberBilling {
    pub user_id: String,
    pub email: String,
    pub status: Option<String>,
    pub cancel_at_period_end: bool,
    pub current_end: Option<i64>,
    pub has_card: bool,
    /// Its last invoice was given up on.
    pub written_off: bool,
}

// What every command loads with. These must go straight to their rows through
// an index: a studio has as many rows as it has had payments. Hence separate
// statements for "everything" rather than "?n OR ...", which reads it all
// (`db::tests::billing_loads_use_indexes` checks the query plans). The member
// indexes are named because the planner, without statistics, prefers the
// primary key and reads the tenant through.
pub(super) const LINKS: &str = "SELECT kind, key, engine_id FROM billing_links WHERE tenant_id = ?1 AND kind = 'plan' \
     UNION ALL SELECT kind, key, engine_id FROM billing_links WHERE tenant_id = ?1 AND kind = 'coupon' \
     UNION ALL SELECT kind, key, engine_id FROM billing_links WHERE tenant_id = ?1 AND kind = 'user' AND key IN (SELECT value FROM json_each(?2)) \
     UNION ALL SELECT kind, key, engine_id FROM billing_links WHERE tenant_id = ?1 AND kind = 'offer' AND key IN (SELECT value FROM json_each(?3)) \
     UNION ALL SELECT kind, key, engine_id FROM billing_links WHERE tenant_id = ?1 AND kind = 'import' AND key IN (SELECT value FROM json_each(?4))";
const LINKS_ALL: &str = "SELECT kind, key, engine_id FROM billing_links WHERE tenant_id = ?1 AND ?2 = ?2 AND ?3 = ?3 AND ?4 = ?4";
/// CROSS JOIN: the names first, then one row for each.
pub(super) const NAMED: &str = "SELECT i.kind, i.key, i.member, i.doc FROM json_each(?2) j CROSS JOIN billing_index i \
     WHERE i.tenant_id = ?1 AND i.kind = json_extract(j.value, '$[0]') AND i.key = json_extract(j.value, '$[1]')";
pub(super) const DROP_JOBS: &str = "DELETE FROM billing_jobs WHERE tenant_id = ?1 AND (due_at, job) IN \
     (SELECT json_extract(value, '$[0]'), json_extract(value, '$[1]') FROM json_each(?2))";
pub(super) const JOBS: &str = "SELECT due_at, job, member FROM billing_jobs INDEXED BY billing_jobs_member WHERE tenant_id = ?1 AND member IS NOT NULL AND member IN (SELECT value FROM json_each(?2))";
const JOBS_ALL: &str =
    "SELECT due_at, job, member FROM billing_jobs WHERE tenant_id = ?1 AND ?2 = ?2";
pub(super) const INDEX: &str = "SELECT kind, key, member, doc FROM billing_index INDEXED BY billing_index_member WHERE tenant_id = ?1 AND member IS NOT NULL AND member IN (SELECT value FROM json_each(?2))";
const INDEX_ALL: &str =
    "SELECT kind, key, member, doc FROM billing_index WHERE tenant_id = ?1 AND ?2 = ?2";
pub(super) const RECORDS: &str = "SELECT kind, id, member, doc FROM billing_records INDEXED BY billing_records_member WHERE tenant_id = ?1 AND member IS NOT NULL AND member IN (SELECT value FROM json_each(?2)) \
     UNION ALL SELECT kind, id, member, doc FROM billing_records WHERE tenant_id = ?1 AND kind IN ('plan', 'coupon') \
     UNION ALL SELECT kind, id, member, doc FROM billing_records WHERE tenant_id = ?1 AND kind = 'product' AND id IN (SELECT value FROM json_each(?3))";
const RECORDS_ALL: &str = "SELECT kind, id, member, doc FROM billing_records WHERE tenant_id = ?1 AND ?2 = ?2 AND ?3 = ?3";

pub(super) fn json(v: &impl Serialize) -> DbResult<String> {
    serde_json::to_string(v).map_err(|_| DbError::Invalid("billing json"))
}

fn engine_failed(e: impl std::fmt::Display) -> DbError {
    DbError::Billing(e.to_string())
}

impl TenantDb {
    pub fn billing_clock(&self) -> &BillingShared {
        &self.billing
    }

    /// Billing commands of one tenant run one at a time. The version check in
    /// [`TenantDb::billing_save`] is what keeps two processes apart; this only
    /// keeps one process from racing itself.
    pub async fn billing_lock(&self) -> tokio::sync::OwnedMutexGuard<()> {
        let lock = {
            let mut m = self.billing.locks.lock().unwrap_or_else(|e| e.into_inner());
            m.entry(self.tenant_id().as_str().to_string())
                .or_default()
                .clone()
        };
        lock.lock_owned().await
    }

    pub fn billing_config(&self, currency: Currency) -> TenantConfig {
        TenantConfig {
            name: String::new(),
            currency,
            platform_fee: self.billing.fee.clone(),
            dunning: self.billing.dunning.clone(),
        }
    }

    // ---- loading

    /// For looking, not for changing.
    pub async fn billing_read(&self, want: &Want) -> DbResult<Work> {
        let mut tx = self.pool.begin().await?;
        let w = self.billing_load_in(&mut tx, want, None).await?;
        tx.rollback().await?;
        Ok(w)
    }

    /// `at`: the instant to work at, for a command that is being run again.
    pub async fn billing_load(&self, want: &Want, at: Option<i64>) -> DbResult<Work> {
        let mut tx = self.durable.begin().await?;
        let w = self.billing_load_in(&mut tx, want, at).await?;
        tx.rollback().await?;
        Ok(w)
    }

    pub(super) async fn billing_load_in(
        &self,
        c: &mut SqliteConnection,
        want: &Want,
        at: Option<i64>,
    ) -> DbResult<Work> {
        let account = self
            .q("SELECT version, head, clock_offset FROM billing_accounts WHERE tenant_id = ?1")
            .fetch_optional(&mut *c)
            .await?;
        let (version, head, offset) = match &account {
            Some(r) => (
                r.get::<i64, _>("version"),
                r.get::<String, _>("head"),
                r.get::<i64, _>("clock_offset"),
            ),
            None => (0, String::new(), 0),
        };
        let at = at.unwrap_or_else(|| self.billing.clock() + offset);
        if head.is_empty() {
            return Ok(Work {
                engine: Engine::new(Timestamp(at)),
                before: Engine::new(Timestamp(at)).into_state(),
                links: BTreeMap::new(),
                new_links: Vec::new(),
                version,
                at: Timestamp(at),
                open: false,
                due_jobs: 0,
            });
        }
        let mut parts = Parts {
            head,
            ..Parts::default()
        };
        let mut links = BTreeMap::new();
        let mut members: BTreeSet<i64> = BTreeSet::new();

        // Links: every plan, and the users, offers and imports asked for.
        let rows = self
            .q(if want.everything { LINKS_ALL } else { LINKS })
            .bind(json(&want.users)?)
            .bind(json(&want.offers)?)
            .bind(json(&want.imports)?)
            .fetch_all(&mut *c)
            .await?;
        for r in rows {
            let (kind, id): (String, i64) = (r.get("kind"), r.get("engine_id"));
            if let Some(kind) = Link::parse(&kind) {
                if kind == Link::User {
                    members.insert(id);
                }
                links.insert((kind, r.get::<String, _>("key")), id as u64);
            }
        }

        // Whether an import stopped a subscription is an answered request.
        let stops: Vec<String> = links
            .iter()
            .filter(|((k, _), _)| *k == Link::Import)
            .map(|((_, row), id)| import_stop_key(row, *id))
            .collect();

        // Index entries asked for by name lead to more members.
        let mut names: Vec<(&str, String)> = want
            .index
            .iter()
            .map(|(k, key)| (k.as_str(), key.clone()))
            .chain(want.keys.iter().map(|k| ("key", k.clone())))
            .chain(stops.into_iter().map(|k| ("key", k)))
            .collect();
        if want.parked {
            let head: serde_json::Value =
                serde_json::from_str(&parts.head).map_err(engine_failed)?;
            let parked: Vec<studio_billing::WebhookEvent> =
                serde_json::from_value(head["parked"].clone()).map_err(engine_failed)?;
            for ev in &parked {
                names.extend(
                    webhook_refs(ev)
                        .into_iter()
                        .map(|(k, key)| (k.as_str(), key)),
                );
            }
        }
        let mut index: BTreeMap<(String, String), IndexEntry> = BTreeMap::new();
        let mut entry = |r: &sqlx::sqlite::SqliteRow| {
            let (kind, key): (String, String) = (r.get("kind"), r.get("key"));
            if let Some(k) = IndexKind::parse(&kind) {
                index.insert(
                    (kind, key.clone()),
                    IndexEntry {
                        kind: k,
                        key,
                        member: r.get::<Option<i64>, _>("member").map(|m| m as u64),
                        doc: r.get("doc"),
                    },
                );
            }
        };
        if !names.is_empty() {
            let rows = self.q(NAMED).bind(json(&names)?).fetch_all(&mut *c).await?;
            for r in &rows {
                members.extend(r.get::<Option<i64>, _>("member"));
                entry(r);
            }
        }

        // Jobs that are due, and every job of the members involved.
        let mut jobs: BTreeSet<JobRow> = BTreeSet::new();
        let job = |r: &sqlx::sqlite::SqliteRow| JobRow {
            due_at: r.get("due_at"),
            job: r.get("job"),
            member: r.get::<Option<i64>, _>("member").map(|m| m as u64),
        };
        let mut due_jobs = 0;
        if let Some(limit) = want.due {
            let rows = self
                .q("SELECT due_at, job, member FROM billing_jobs WHERE tenant_id = ?1 AND due_at <= ?2 ORDER BY due_at, job LIMIT ?3")
                .bind(at)
                .bind(limit)
                .fetch_all(&mut *c)
                .await?;
            due_jobs = rows.len();
            for r in &rows {
                members.extend(r.get::<Option<i64>, _>("member"));
                jobs.insert(job(r));
            }
        }
        let list = json(&members)?;
        let rows = self
            .q(if want.everything { JOBS_ALL } else { JOBS })
            .bind(&list)
            .fetch_all(&mut *c)
            .await?;
        jobs.extend(rows.iter().map(job));

        // Everything those members have, the plans, and the offers asked for.
        let offers: Vec<u64> = links
            .iter()
            .filter(|((k, _), _)| *k == Link::Offer)
            .map(|(_, id)| *id)
            .collect();
        let rows = self
            .q(if want.everything {
                RECORDS_ALL
            } else {
                RECORDS
            })
            .bind(&list)
            .bind(json(&offers)?)
            .fetch_all(&mut *c)
            .await?;
        for r in &rows {
            let kind: String = r.get("kind");
            let kind = RecordKind::parse(&kind).ok_or_else(|| engine_failed("unknown record"))?;
            parts.records.push(Record {
                kind,
                id: r.get::<i64, _>("id") as u64,
                member: r.get::<Option<i64>, _>("member").map(|m| m as u64),
                doc: r.get("doc"),
            });
        }
        let rows = self
            .q(if want.everything { INDEX_ALL } else { INDEX })
            .bind(&list)
            .fetch_all(&mut *c)
            .await?;
        for r in &rows {
            entry(r);
        }
        // Links back from the members' subscriptions and purchases to what
        // they are called here.
        if !want.everything && !members.is_empty() {
            let rows = self
                .q("SELECT l.kind, l.key, l.engine_id FROM billing_links l WHERE l.tenant_id = ?1 AND l.kind = 'offer' AND l.engine_id IN ( \
                      SELECT json_extract(p.doc, '$.product') FROM billing_records p INDEXED BY billing_records_member WHERE p.tenant_id = ?1 \
                        AND p.member IS NOT NULL AND p.member IN (SELECT value FROM json_each(?2)) AND p.kind = 'purchase')")
                .bind(&list)
                .fetch_all(&mut *c)
                .await?;
            for r in rows {
                links.insert(
                    (Link::Offer, r.get::<String, _>("key")),
                    r.get::<i64, _>("engine_id") as u64,
                );
            }
        }
        parts.index = index.into_values().collect();
        parts.jobs = jobs.into_iter().collect();
        let before = BillingState::from_parts(&parts).map_err(engine_failed)?;
        let engine = Engine::from_state(before.clone());
        Ok(Work {
            // Another command may already have run at a later second (the
            // clock was set back, or a test moved it).
            at: Timestamp(at).max(engine.now()),
            engine,
            before,
            links,
            new_links: Vec::new(),
            version,
            open: true,
            due_jobs,
        })
    }

    // ---- the journal and saving

    pub async fn billing_pending(&self) -> DbResult<Option<PendingOp>> {
        Ok(self
            .q("SELECT op, started_at FROM billing_pending WHERE tenant_id = ?1")
            .fetch_optional(&self.durable)
            .await?
            .map(|r| PendingOp {
                op: r.get("op"),
                started_at: r.get("started_at"),
            }))
    }

    /// Record the command about to run. `Conflict` if another command is
    /// recorded, or the state is no longer the one it was planned on.
    pub async fn billing_begin(&self, op: &str, w: &Work) -> DbResult<()> {
        let mut tx = self.durable.begin_with("BEGIN IMMEDIATE").await?;
        let version: i64 = self
            .qs("SELECT version FROM billing_accounts WHERE tenant_id = ?1")
            .fetch_optional(&mut *tx)
            .await?
            .unwrap_or(0);
        if version != w.version {
            return Err(DbError::Conflict);
        }
        let r = self
            .q("INSERT OR IGNORE INTO billing_pending (tenant_id, op, started_at) VALUES (?1, ?2, ?3)")
            .bind(op)
            .bind(now())
            .execute(&mut *tx)
            .await?;
        if r.rows_affected() == 0 {
            return Err(DbError::Conflict);
        }
        tx.commit().await?;
        Ok(())
    }

    /// Write everything `w` changed, and forget the recorded command `op`, in
    /// one transaction. `Conflict` (and nothing written) if the stored state
    /// is no longer the one `w` was loaded from.
    pub async fn billing_save(&self, w: &Work, op: Option<&str>) -> DbResult<()> {
        let mut tx = self.durable.begin_with("BEGIN IMMEDIATE").await?;
        if let Some(op) = op {
            let r = self
                .q("DELETE FROM billing_pending WHERE tenant_id = ?1 AND op = ?2")
                .bind(op)
                .execute(&mut *tx)
                .await?;
            if r.rows_affected() == 0 {
                return Err(DbError::Conflict);
            }
        } else if self
            .q("SELECT 1 FROM billing_pending WHERE tenant_id = ?1")
            .fetch_optional(&mut *tx)
            .await?
            .is_some()
        {
            // An interrupted command must be finished on the state it saw.
            return Err(DbError::Conflict);
        }
        self.billing_write(&mut tx, w).await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn billing_write(&self, c: &mut SqliteConnection, w: &Work) -> DbResult<()> {
        if !w.open {
            return Ok(());
        }
        let empty = Engine::new(Timestamp(0)).into_state();
        let before = if w.before.is_open() {
            &w.before
        } else {
            &empty
        };
        let Changes {
            head,
            records,
            index,
            jobs_added,
            jobs_removed,
        } = w
            .engine
            .state()
            .changes_since(before)
            .map_err(engine_failed)?;
        let r = self
            .q("INSERT INTO billing_accounts (tenant_id, version, head) VALUES (?1, 1, ?2) \
                ON CONFLICT (tenant_id) DO UPDATE SET version = version + 1, head = excluded.head WHERE version = ?3")
            .bind(head)
            .bind(w.version)
            .execute(&mut *c)
            .await?;
        if r.rows_affected() != 1 {
            return Err(DbError::Conflict);
        }
        if !records.is_empty() {
            let rows: Vec<_> = records
                .iter()
                .map(|r| (r.kind.as_str(), r.id, r.member, &r.doc))
                .collect();
            self.q("INSERT INTO billing_records (tenant_id, kind, id, member, doc) \
                    SELECT ?1, json_extract(value, '$[0]'), json_extract(value, '$[1]'), json_extract(value, '$[2]'), json_extract(value, '$[3]') \
                    FROM json_each(?2) WHERE true \
                    ON CONFLICT (tenant_id, kind, id) DO UPDATE SET doc = excluded.doc")
                .bind(json(&rows)?)
                .execute(&mut *c)
                .await?;
        }
        if !index.is_empty() {
            let rows: Vec<_> = index
                .iter()
                .map(|e| (e.kind.as_str(), &e.key, e.member, &e.doc))
                .collect();
            self.q("INSERT INTO billing_index (tenant_id, kind, key, member, doc) \
                    SELECT ?1, json_extract(value, '$[0]'), json_extract(value, '$[1]'), json_extract(value, '$[2]'), json_extract(value, '$[3]') \
                    FROM json_each(?2) WHERE true \
                    ON CONFLICT (tenant_id, kind, key) DO UPDATE SET doc = excluded.doc")
                .bind(json(&rows)?)
                .execute(&mut *c)
                .await?;
        }
        if !jobs_removed.is_empty() {
            let rows: Vec<_> = jobs_removed.iter().map(|j| (j.due_at, &j.job)).collect();
            self.q(DROP_JOBS)
                .bind(json(&rows)?)
                .execute(&mut *c)
                .await?;
        }
        if !jobs_added.is_empty() {
            let rows: Vec<_> = jobs_added
                .iter()
                .map(|j| (j.due_at, &j.job, j.member))
                .collect();
            self.q("INSERT INTO billing_jobs (tenant_id, due_at, job, member) \
                    SELECT ?1, json_extract(value, '$[0]'), json_extract(value, '$[1]'), json_extract(value, '$[2]') FROM json_each(?2)")
                .bind(json(&rows)?)
                .execute(&mut *c)
                .await?;
        }
        if !w.new_links.is_empty() {
            let rows: Vec<_> = w
                .new_links
                .iter()
                .map(|(k, key, id)| (k.as_str(), key, id))
                .collect();
            self.q("INSERT INTO billing_links (tenant_id, kind, key, engine_id) \
                    SELECT ?1, json_extract(value, '$[0]'), json_extract(value, '$[1]'), json_extract(value, '$[2]') FROM json_each(?2) WHERE true \
                    ON CONFLICT (tenant_id, kind, key) DO UPDATE SET engine_id = excluded.engine_id")
                .bind(json(&rows)?)
                .execute(&mut *c)
                .await?;
        }
        Ok(())
    }

    /// Test payments only: run this tenant's billing clock ahead of real time.
    pub async fn billing_move_clock(&self, secs: i64) -> DbResult<()> {
        self.q("INSERT INTO billing_accounts (tenant_id, version, head, clock_offset) VALUES (?1, 0, '', ?2) \
                ON CONFLICT (tenant_id) DO UPDATE SET clock_offset = clock_offset + excluded.clock_offset")
            .bind(secs)
            .execute(&self.durable)
            .await?;
        Ok(())
    }

    /// Seconds this tenant's billing clock runs ahead (0 outside dev/demo).
    pub async fn billing_clock_offset(&self) -> DbResult<i64> {
        Ok(self
            .qs("SELECT clock_offset FROM billing_accounts WHERE tenant_id = ?1")
            .fetch_optional(&self.pool)
            .await?
            .unwrap_or(0))
    }

    // ---- staff views over all members

    /// Every member with a billing record and where their latest subscription
    /// stands.
    pub async fn billing_members(&self) -> DbResult<Vec<MemberBilling>> {
        Ok(self
            .qa("SELECT u.id AS user_id, u.email, json_extract(s.doc, '$.status') AS status, \
                   COALESCE(json_extract(s.doc, '$.cancel_at_period_end'), 0) AS cancel_at_period_end, \
                   json_extract(s.doc, '$.current_end') AS current_end, \
                   json_extract(m.doc, '$.payment_method') IS NOT NULL AS has_card, \
                   COALESCE(json_extract(i.doc, '$.status') = 'uncollectible', 0) AS written_off \
                 FROM billing_links l \
                 JOIN users u ON u.tenant_id = l.tenant_id AND u.id = l.key \
                 JOIN billing_records m ON m.tenant_id = l.tenant_id AND m.kind = 'member' AND m.id = l.engine_id \
                 LEFT JOIN billing_records s ON s.tenant_id = l.tenant_id AND s.kind = 'subscription' \
                   AND s.id = json_extract(m.doc, '$.subscriptions[#-1]') \
                 LEFT JOIN billing_records i ON i.tenant_id = l.tenant_id AND i.kind = 'invoice' \
                   AND i.id = json_extract(s.doc, '$.invoices[#-1]') \
                 WHERE l.tenant_id = ?1 AND l.kind = 'user' ORDER BY u.created_at, u.id")
            .fetch_all(&self.pool)
            .await?)
    }

    /// The latest payouts, newest first: (when, amount).
    pub async fn billing_payouts(&self) -> DbResult<Vec<(i64, i64)>> {
        Ok(self
            .q("SELECT json_extract(doc, '$.at') AS at, json_extract(doc, '$.postings[0].debit') AS amount \
                FROM billing_records INDEXED BY billing_records_payouts WHERE tenant_id = ?1 AND kind = 'ledger' AND json_extract(doc, '$.kind') = 'payout' \
                ORDER BY id DESC LIMIT 100")
            .fetch_all(&self.pool)
            .await?
            .into_iter()
            .map(|r| (r.get("at"), r.get("amount")))
            .collect())
    }

    // ---- prices

    /// The currency this tenant bills in: the one its account was opened
    /// with, else its first plan's, else US dollars.
    pub async fn billing_currency(&self) -> DbResult<Currency> {
        let code: Option<String> = self
            .qs("SELECT COALESCE( \
                   (SELECT json_extract(head, '$.tenant.config.currency') FROM billing_accounts WHERE tenant_id = ?1 AND head <> ''), \
                   (SELECT currency FROM plans WHERE tenant_id = ?1 AND active = 1 AND price_cents > 0 ORDER BY created_at, id LIMIT 1))")
            .fetch_one(&self.pool)
            .await?;
        Ok(code
            .and_then(|c| Currency::from_code(&c))
            .unwrap_or(Currency::Usd))
    }

    pub async fn offers(&self) -> DbResult<Vec<Offer>> {
        Ok(self
            .qa("SELECT video_id, kind, price_cents, currency, rental_secs FROM offers WHERE tenant_id = ?1 AND active = 1 ORDER BY video_id, kind LIMIT 10000")
            .fetch_all(&self.pool)
            .await?)
    }

    pub async fn offers_for(&self, video_id: &str) -> DbResult<Vec<Offer>> {
        Ok(self
            .qa("SELECT video_id, kind, price_cents, currency, rental_secs FROM offers WHERE tenant_id = ?1 AND video_id = ?2 AND active = 1 ORDER BY kind")
            .bind(video_id)
            .fetch_all(&self.pool)
            .await?)
    }

    /// Set or withdraw (`None`) one price of a title. `false` if the title is
    /// not this tenant's.
    pub async fn set_offer(
        &self,
        video_id: &str,
        rental_secs: Option<i64>,
        rent: bool,
        price: Option<i64>,
        currency: Currency,
    ) -> DbResult<bool> {
        if self.video(video_id).await?.is_none() {
            return Ok(false);
        }
        let kind = if rent { "rent" } else { "buy" };
        match price {
            Some(p) => {
                if !(currency.minimum_charge()..=100_000_000).contains(&p) {
                    return Err(DbError::Invalid(if rent {
                        "rent_cents"
                    } else {
                        "buy_cents"
                    }));
                }
                self.q("INSERT INTO offers (tenant_id, video_id, kind, price_cents, currency, rental_secs, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
                        ON CONFLICT (tenant_id, video_id, kind) DO UPDATE SET price_cents = excluded.price_cents, currency = excluded.currency, rental_secs = excluded.rental_secs, active = 1, updated_at = excluded.updated_at")
                    .bind(video_id)
                    .bind(kind)
                    .bind(p)
                    .bind(currency.code().to_ascii_uppercase())
                    .bind(rental_secs.filter(|_| rent))
                    .bind(now())
                    .execute(&self.pool)
                    .await?;
            }
            None => {
                self.q("UPDATE offers SET active = 0, updated_at = ?4 WHERE tenant_id = ?1 AND video_id = ?2 AND kind = ?3")
                    .bind(video_id)
                    .bind(kind)
                    .bind(now())
                    .execute(&self.pool)
                    .await?;
            }
        }
        Ok(true)
    }

    pub async fn set_plan_terms(
        &self,
        id: &str,
        price_cents: i64,
        trial_days: i64,
    ) -> DbResult<bool> {
        let r = self
            .q("UPDATE plans SET price_cents = ?3, trial_days = ?4 WHERE tenant_id = ?1 AND id = ?2")
            .bind(id)
            .bind(price_cents)
            .bind(trial_days)
            .execute(&self.pool)
            .await?;
        Ok(r.rows_affected() > 0)
    }

    // ---- import

    /// Hand imported subscriptions to the engine, inside the import's own
    /// transaction. Nothing here can charge anyone: the provider it runs with
    /// refuses everything, and nothing that is due is run.
    pub(super) async fn billing_import(
        &self,
        c: &mut SqliteConnection,
        items: &[ImportItem],
        rep: &mut ImportReport,
    ) -> DbResult<()> {
        if items.is_empty() {
            return Ok(());
        }
        if self
            .q("SELECT 1 FROM billing_pending WHERE tenant_id = ?1")
            .fetch_optional(&mut *c)
            .await?
            .is_some()
        {
            return Err(DbError::Busy);
        }
        let want = Want {
            users: items.iter().map(|i| i.user_id.clone()).collect(),
            imports: items.iter().map(|i| i.row_id.clone()).collect(),
            ..Want::default()
        };
        let mut w = self.billing_load_in(c, &want, None).await?;
        let mut billed: Vec<&str> = Vec::new();
        for i in items {
            match import_one(&mut w, i, |cur| self.billing_config(cur)) {
                Ok(linked) => {
                    if linked {
                        billed.push(&i.row_id);
                    }
                }
                Err(why) => {
                    if w.link(Link::Import, &i.row_id).is_some() {
                        billed.push(&i.row_id);
                    }
                    // By position, not by id: an answer never repeats what
                    // the request said.
                    rep.attention
                        .push(format!("subscriptions[{}]: {why}", i.position));
                }
            }
        }
        self.billing_write(c, &w).await?;
        self.q("UPDATE subscriptions SET billed = 1 WHERE tenant_id = ?1 AND billed = 0 AND id IN (SELECT value FROM json_each(?2))")
            .bind(json(&billed)?)
            .execute(&mut *c)
            .await?;
        Ok(())
    }
}

/// The key under which an import ends a subscription it had started.
pub(super) fn import_stop_key(row_id: &str, engine_sub: u64) -> String {
    format!("import-stop-{row_id}-{engine_sub}")
}

/// One subscription row of an import document, with its server ids resolved.
pub(super) struct ImportItem {
    pub row_id: String,
    /// Where it stands in the document's list.
    pub position: usize,
    pub user_id: String,
    pub plan: super::Plan,
    pub status: &'static str,
    pub next_renewal_at: Option<i64>,
    pub anchor_day: Option<u32>,
}

/// `Ok(true)`: the engine bills it. `Ok(false)`: nothing to bill. `Err`: it
/// was left as it is, for the reason given.
fn import_one(
    w: &mut Work,
    i: &ImportItem,
    config: impl Fn(Currency) -> TenantConfig,
) -> Result<bool, String> {
    let at = w.at;
    let refused = |e: BillingError| match e {
        BillingError::Invalid(s) | BillingError::WrongState(s) => format!("not billed: {s}"),
        BillingError::CurrencyMismatch => {
            "not billed: this studio bills in another currency".to_string()
        }
        other => format!("not billed: {other}"),
    };
    let stop_key = |id: SubscriptionId| import_stop_key(&i.row_id, id.0);
    let known = w
        .link(Link::Import, &i.row_id)
        .and_then(|id| w.engine.subscription(SubscriptionId(id)).ok());
    if let Some(s) = known
        && !s.is_live()
        && w.engine.answer(&stop_key(s.id)).is_none()
    {
        // It ended here: the member cancelled, or never paid. The old
        // platform still listing it must not bring it back and charge them.
        return Err("ended here; left as it is".into());
    }
    let current = known
        .filter(|s| s.is_live())
        .map(|s| (s.id, s.imported_pending, s.current_end));
    if let Some((_, pending, end)) = current
        && (!pending || end <= at)
    {
        return Err("already billed here; left as it is".into());
    }
    if i.status != "active" {
        // Not paying on the old platform either: stop it before it starts.
        if let Some((id, _, _)) = current {
            w.engine
                .cancel(&mut Refuse, id, CancelMode::Immediately, at, &stop_key(id))
                .map_err(refused)?;
            return Ok(true);
        }
        return Ok(false);
    }
    let spec = plan_spec(&i.plan).map_err(|why| format!("not billed: {why}"))?;
    let Some(next_renewal_at) = i.next_renewal_at.map(Timestamp).filter(|t| *t > at) else {
        return Err("not billed: it has no renewal date in the future".into());
    };
    let opts = ImportOptions {
        next_renewal_at,
        anchor_day: i.anchor_day,
        coupon: None,
    };
    w.open(&config(spec.currency)).map_err(refused)?;
    let plan = w.price_plan(&spec, false).map_err(refused)?;
    match current {
        Some((id, _, _)) => {
            let s = w.engine.subscription(id).map_err(refused)?;
            let same = s.plan == plan
                && s.current_end == next_renewal_at
                && s.current_price == spec.price
                && i.anchor_day.is_none_or(|d| s.anchor.day == d);
            let mine = Some(s.member) == w.member(&i.user_id);
            if !mine {
                return Err("belongs to another member here; left as it is".into());
            }
            if !same {
                w.engine
                    .update_import(id, plan, opts, at)
                    .map_err(refused)?;
            }
        }
        None => {
            let m = w.ensure_member(&i.user_id).map_err(refused)?;
            if w.engine.latest_subscription(m).is_some_and(|s| s.is_live()) {
                return Err("not billed: the member already has a subscription here".into());
            }
            let nth = w
                .engine
                .member(m)
                .map(|x| x.subscriptions.len())
                .unwrap_or(0);
            let key = format!("import-{}-{nth}", i.row_id);
            let sub = w
                .engine
                .import_subscription(&mut Refuse, m, plan, opts, at, &key)
                .map_err(refused)?;
            w.add_link(Link::Import, &i.row_id, sub.0);
        }
    }
    Ok(true)
}

/// The provider an import runs with: every request fails, and none can be
/// mistaken for one that might have gone through.
pub(super) struct Refuse;

fn no() -> ProviderError {
    ProviderError::new("not_during_import", "an import never contacts the provider")
}

impl PaymentProvider for Refuse {
    fn create_customer(&mut self, _: &CreateCustomer) -> Result<CustomerRef, ProviderError> {
        Err(no())
    }
    fn attach_payment_method(
        &mut self,
        _: &CustomerRef,
        _: &PaymentMethodInput,
    ) -> Result<PaymentMethodRef, ProviderError> {
        Err(no())
    }
    fn charge(&mut self, _: &ChargeRequest) -> Result<ChargeOutcome, ProviderError> {
        Err(no())
    }
    fn refund(&mut self, _: &RefundRequest) -> Result<String, ProviderError> {
        Err(no())
    }
    fn payout(&mut self, _: &PayoutRequest) -> Result<String, ProviderError> {
        Err(no())
    }
}

/// The index entries a webhook event refers to.
pub fn webhook_refs(ev: &studio_billing::WebhookEvent) -> Vec<(IndexKind, String)> {
    use studio_billing::WebhookKind::*;
    let mut out = vec![(IndexKind::Event, ev.id.clone())];
    match &ev.kind {
        RefundCreated { refund, charge, .. } => {
            out.push((IndexKind::RefundRef, refund.clone()));
            out.push((IndexKind::ChargeRef, charge.clone()));
        }
        DisputeOpened {
            dispute, charge, ..
        } => {
            out.push((IndexKind::Dispute, dispute.clone()));
            out.push((IndexKind::ChargeRef, charge.clone()));
        }
        DisputeClosed { dispute, .. } => out.push((IndexKind::Dispute, dispute.clone())),
    }
    out
}
