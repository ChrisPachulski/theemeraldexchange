//! The billing engine: a deterministic state machine over [`BillingState`].
//!
//! Commands carry the instant they happen (`at`, UTC seconds) and an
//! idempotency key. Before a command runs, everything that was scheduled up to
//! and including `at` (renewals, trial ends, retries, monthly platform fees)
//! is processed in time order, so a command issued at the exact renewal
//! instant sees the renewed subscription.

use crate::ids::*;
use crate::ledger::{Account, Entry, Ledger, TxKind};
use crate::model::*;
use crate::money::{BPS, Currency, Money, Rounding, mul_div};
use crate::provider::*;
use crate::store::{
    Changes, IndexEntry, IndexKind, JobRow, Lens, Parts, RecordKind, StoreError, Table, diff, put,
    sparse,
};
use crate::time::{Anchor, DAY, Timestamp};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Why a command was refused.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum BillingError {
    NotFound(String),
    Invalid(String),
    /// The command does not apply to the object's current state.
    WrongState(String),
    CurrencyMismatch,
    /// The card was declined. `invoice` is the (voided or still open) invoice.
    PaymentFailed {
        code: String,
        invoice: Option<InvoiceId>,
    },
    Provider(ProviderError),
    /// `at` is earlier than the engine clock.
    TimeWentBackwards,
    /// The idempotency key was already used for a different command.
    IdempotencyKeyReused,
}

impl std::fmt::Display for BillingError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for BillingError {}

type Res<T> = Result<T, BillingError>;

/// When a cancellation takes effect.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CancelMode {
    /// Access ends now. No refund and no proration credit (Stripe's default
    /// for an immediate cancel); refund separately if wanted.
    Immediately,
    /// The paid period runs out, then the subscription ends without renewing.
    AtPeriodEnd,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewPlan {
    pub name: String,
    pub interval: Interval,
    pub amount: Money,
    pub trial_days: u32,
    pub access: Access,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewProduct {
    pub name: String,
    pub kind: ProductKind,
    pub video: VideoId,
    pub amount: Money,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewCoupon {
    pub name: String,
    pub kind: CouponKind,
    pub duration: CouponDuration,
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct SubscribeOptions {
    /// Overrides the plan's default trial length. `Some(0)` = no trial.
    pub trial_days: Option<u32>,
    pub coupon: Option<CouponId>,
}

/// A subscription carried over from another platform. Nothing is charged now;
/// the first charge lands exactly on `next_renewal_at`, and the cycle follows
/// the anchor from there.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct ImportOptions {
    pub next_renewal_at: Timestamp,
    /// The original billing day of month, when it is later than the day of
    /// `next_renewal_at` because that month is short (a cycle anchored on the
    /// 31st whose next renewal is 28 February). `None`: anchor on the day of
    /// `next_renewal_at`.
    pub anchor_day: Option<u32>,
    pub coupon: Option<CouponId>,
}

/// What became of a webhook event.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum IngestResult {
    Applied,
    /// Seen before (same event id, or the fact was already known).
    Duplicate,
    /// Refers to something not known yet; kept and applied when it arrives.
    Parked,
    /// Malformed (a negative or zero amount, a fee returned that exceeds the
    /// fee): ignored, nothing booked.
    Rejected,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
enum Job {
    PlatformFee(TenantId),
    Sub(SubscriptionId),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum Outcome {
    Unit,
    Subscription(SubscriptionId),
    Invoice(Option<InvoiceId>),
    Purchase(PurchaseId),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Stored {
    fingerprint: u64,
    result: Result<Outcome, BillingError>,
}

/// The whole persistent state of the engine. Serialise it with serde after any
/// command, or store only what changed (see [`crate::store`]);
/// [`Engine::from_state`] resumes exactly where it left off.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BillingState {
    now: Timestamp,
    tenants: Vec<Tenant>,
    plans: Table<Plan>,
    products: Table<Product>,
    coupons: Table<Coupon>,
    members: Table<Member>,
    subscriptions: Table<Subscription>,
    invoices: Table<Invoice>,
    charges: Table<Charge>,
    purchases: Table<Purchase>,
    disputes: BTreeMap<String, Dispute>,
    charge_refs: BTreeMap<String, ChargeId>,
    refund_refs: BTreeSet<String>,
    ledgers: Vec<Ledger>,
    jobs: BTreeSet<(Timestamp, Job)>,
    idempotency: BTreeMap<String, Stored>,
    seen_events: BTreeSet<String>,
    parked: Vec<WebhookEvent>,
}

/// The billing engine. See the crate documentation for the rules.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Engine {
    s: BillingState,
    interrupted: Option<ProviderError>,
}

/// What an entitlement rests on.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum AccessBasis {
    /// A rental that is running, or a purchase.
    Purchase,
    /// A subscription period.
    Subscription,
}

/// Everything in the state that is not a row of its own.
#[derive(Serialize, Deserialize)]
struct Head {
    now: Timestamp,
    tenant: Tenant,
    lens: Lens,
    balances: BTreeMap<Account, i64>,
    parked: Vec<WebhookEvent>,
}

impl BillingState {
    /// Put a state together from stored rows, which may be only some of them.
    /// See [`crate::store`] for what must be there.
    pub fn from_parts(parts: &Parts) -> Result<Self, StoreError> {
        let h: Head = serde_json::from_str(&parts.head)?;
        let mut s = Engine::new(h.now).s;
        s.tenants.push(h.tenant);
        s.parked = h.parked;
        s.plans = sparse(h.lens.plans);
        s.products = sparse(h.lens.products);
        s.coupons = sparse(h.lens.coupons);
        s.members = sparse(h.lens.members);
        s.subscriptions = sparse(h.lens.subscriptions);
        s.invoices = sparse(h.lens.invoices);
        s.charges = sparse(h.lens.charges);
        s.purchases = sparse(h.lens.purchases);
        let mut ledger = Ledger {
            transactions: sparse(h.lens.ledger),
            balances: h.balances,
        };
        for r in &parts.records {
            match r.kind {
                RecordKind::Plan => put(&mut s.plans, r.id, &r.doc)?,
                RecordKind::Product => put(&mut s.products, r.id, &r.doc)?,
                RecordKind::Coupon => put(&mut s.coupons, r.id, &r.doc)?,
                RecordKind::Member => put(&mut s.members, r.id, &r.doc)?,
                RecordKind::Subscription => put(&mut s.subscriptions, r.id, &r.doc)?,
                RecordKind::Invoice => put(&mut s.invoices, r.id, &r.doc)?,
                RecordKind::Charge => put(&mut s.charges, r.id, &r.doc)?,
                RecordKind::Purchase => put(&mut s.purchases, r.id, &r.doc)?,
                RecordKind::LedgerEntry => put(&mut ledger.transactions, r.id, &r.doc)?,
            }
        }
        s.ledgers.push(ledger);
        for e in &parts.index {
            let key = e.key.clone();
            match e.kind {
                IndexKind::Key => {
                    s.idempotency.insert(key, serde_json::from_str(&e.doc)?);
                }
                IndexKind::ChargeRef => {
                    s.charge_refs.insert(key, serde_json::from_str(&e.doc)?);
                }
                IndexKind::RefundRef => {
                    s.refund_refs.insert(key);
                }
                IndexKind::Dispute => {
                    s.disputes.insert(key, serde_json::from_str(&e.doc)?);
                }
                IndexKind::Event => {
                    s.seen_events.insert(key);
                }
            }
        }
        for j in &parts.jobs {
            s.jobs
                .insert((Timestamp(j.due_at), serde_json::from_str(&j.job)?));
        }
        Ok(s)
    }

    /// Whether a tenant has been created. An empty state cannot be stored.
    pub fn is_open(&self) -> bool {
        !self.tenants.is_empty()
    }

    fn head(&self) -> Result<String, StoreError> {
        let ([tenant], [ledger]) = (self.tenants.as_slice(), self.ledgers.as_slice()) else {
            return Err(StoreError("only a one-tenant state can be split".into()));
        };
        Ok(serde_json::to_string(&Head {
            now: self.now,
            tenant: tenant.clone(),
            lens: Lens {
                plans: self.plans.len() as u64,
                products: self.products.len() as u64,
                coupons: self.coupons.len() as u64,
                members: self.members.len() as u64,
                subscriptions: self.subscriptions.len() as u64,
                invoices: self.invoices.len() as u64,
                charges: self.charges.len() as u64,
                purchases: self.purchases.len() as u64,
                ledger: ledger.transactions.len() as u64,
            },
            balances: ledger.balances.clone(),
            parked: self.parked.clone(),
        })?)
    }

    /// Everything in `self` that `before` does not have in the same form. For
    /// a new state, compare with an empty one ([`Engine::new`]).
    pub fn changes_since(&self, before: &BillingState) -> Result<Changes, StoreError> {
        let mut records = Vec::new();
        let r = &mut records;
        diff(r, RecordKind::Plan, &self.plans, &before.plans, |_| None)?;
        diff(
            r,
            RecordKind::Product,
            &self.products,
            &before.products,
            |_| None,
        )?;
        diff(
            r,
            RecordKind::Coupon,
            &self.coupons,
            &before.coupons,
            |_| None,
        )?;
        diff(r, RecordKind::Member, &self.members, &before.members, |x| {
            Some(x.id)
        })?;
        diff(
            r,
            RecordKind::Subscription,
            &self.subscriptions,
            &before.subscriptions,
            |x| Some(x.member),
        )?;
        diff(
            r,
            RecordKind::Invoice,
            &self.invoices,
            &before.invoices,
            |x| Some(x.member),
        )?;
        diff(r, RecordKind::Charge, &self.charges, &before.charges, |x| {
            Some(x.member)
        })?;
        diff(
            r,
            RecordKind::Purchase,
            &self.purchases,
            &before.purchases,
            |x| Some(x.member),
        )?;
        let none = Table::default();
        // Ledger entries are not given a member: they are never needed to
        // run a command, so they must not be fetched with one.
        diff(
            r,
            RecordKind::LedgerEntry,
            self.ledgers.first().map_or(&none, |l| &l.transactions),
            before.ledgers.first().map_or(&none, |l| &l.transactions),
            |_| None,
        )?;
        let mut index = Vec::new();
        let mut entry = |kind, key: &String, member: Option<MemberId>, doc: String| {
            index.push(IndexEntry {
                kind,
                key: key.clone(),
                member: member.map(|m| m.0),
                doc,
            });
        };
        for (k, v) in &self.idempotency {
            if before.idempotency.get(k) != Some(v) {
                entry(IndexKind::Key, k, None, serde_json::to_string(v)?);
            }
        }
        for (k, v) in &self.charge_refs {
            if before.charge_refs.get(k) != Some(v) {
                let m = self.charges[v.idx()].member;
                entry(IndexKind::ChargeRef, k, Some(m), serde_json::to_string(v)?);
            }
        }
        for (k, v) in &self.disputes {
            if before.disputes.get(k) != Some(v) {
                let m = self.charges[v.charge.idx()].member;
                entry(IndexKind::Dispute, k, Some(m), serde_json::to_string(v)?);
            }
        }
        for k in self.refund_refs.difference(&before.refund_refs) {
            entry(IndexKind::RefundRef, k, None, "null".into());
        }
        for k in self.seen_events.difference(&before.seen_events) {
            entry(IndexKind::Event, k, None, "null".into());
        }
        let row = |(at, job): &(Timestamp, Job)| -> Result<JobRow, StoreError> {
            Ok(JobRow {
                due_at: at.0,
                job: serde_json::to_string(job)?,
                member: match job {
                    Job::PlatformFee(_) => None,
                    Job::Sub(id) => Some(self.subscriptions[id.idx()].member.0),
                },
            })
        };
        Ok(Changes {
            head: self.head()?,
            records,
            index,
            jobs_added: self
                .jobs
                .difference(&before.jobs)
                .map(row)
                .collect::<Result<_, _>>()?,
            jobs_removed: before
                .jobs
                .difference(&self.jobs)
                .map(row)
                .collect::<Result<_, _>>()?,
        })
    }
}

fn fingerprint(text: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in text.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

fn not_found(what: &str) -> BillingError {
    BillingError::NotFound(what.to_string())
}

fn wrong_state(what: &str) -> BillingError {
    BillingError::WrongState(what.to_string())
}

fn invalid(what: &str) -> BillingError {
    BillingError::Invalid(what.to_string())
}

fn import_anchor(opts: &ImportOptions) -> Res<Anchor> {
    match opts.anchor_day {
        None => Ok(Anchor::from_timestamp(opts.next_renewal_at)),
        Some(day) => Anchor::with_nominal_day(opts.next_renewal_at, day)
            .ok_or_else(|| invalid("anchor day does not produce the given renewal date")),
    }
}

impl Engine {
    /// A fresh engine whose clock starts at `now`.
    pub fn new(now: Timestamp) -> Self {
        Engine {
            s: BillingState {
                now,
                tenants: Vec::new(),
                plans: Table::default(),
                products: Table::default(),
                coupons: Table::default(),
                members: Table::default(),
                subscriptions: Table::default(),
                invoices: Table::default(),
                charges: Table::default(),
                purchases: Table::default(),
                disputes: BTreeMap::new(),
                charge_refs: BTreeMap::new(),
                refund_refs: BTreeSet::new(),
                ledgers: Vec::new(),
                jobs: BTreeSet::new(),
                idempotency: BTreeMap::new(),
                seen_events: BTreeSet::new(),
                parked: Vec::new(),
            },
            interrupted: None,
        }
    }

    pub fn from_state(state: BillingState) -> Self {
        Engine {
            s: state,
            interrupted: None,
        }
    }

    /// Set when the provider could not say whether a request took effect
    /// ([`ProviderError::outcome_unknown`]).
    ///
    /// The state must then be thrown away, not saved: go back to the state
    /// before the command and run the same command at the same instant again,
    /// before any other. It sends the same keys, so a charge that did happen
    /// is found rather than repeated.
    pub fn interrupted(&self) -> Option<&ProviderError> {
        self.interrupted.as_ref()
    }

    fn provider_error(&mut self, e: ProviderError) -> BillingError {
        if e.outcome_unknown && self.interrupted.is_none() {
            self.interrupted = Some(e.clone());
        }
        BillingError::Provider(e)
    }

    pub fn state(&self) -> &BillingState {
        &self.s
    }

    pub fn into_state(self) -> BillingState {
        self.s
    }

    /// The engine clock: the latest instant it has processed.
    pub fn now(&self) -> Timestamp {
        self.s.now
    }

    // ------------------------------------------------------------------
    // Catalogue
    // ------------------------------------------------------------------

    pub fn create_tenant(&mut self, config: TenantConfig, created_at: Timestamp) -> Res<TenantId> {
        let fee = &config.platform_fee;
        if fee.monthly_fixed < 0 || !(0..=BPS).contains(&fee.percent_bps) {
            return Err(invalid("platform fee out of range"));
        }
        let d = &config.dunning;
        if d.retry_days.contains(&0) || d.retry_days.iter().sum::<u32>() > 27 {
            return Err(invalid("retry schedule must be 1..=27 days in total"));
        }
        let id = TenantId(self.s.tenants.len() as u64);
        self.s.tenants.push(Tenant {
            id,
            config,
            created_at,
        });
        self.s.ledgers.push(Ledger::default());
        self.s
            .jobs
            .insert((created_at.first_of_next_month(), Job::PlatformFee(id)));
        Ok(id)
    }

    fn check_money(&self, tenant: TenantId, m: Money) -> Res<i64> {
        let t = self.tenant(tenant)?;
        if t.config.currency != m.currency {
            return Err(BillingError::CurrencyMismatch);
        }
        Ok(m.amount)
    }

    /// Create a plan whose first price takes effect at `effective_at`.
    pub fn create_plan(
        &mut self,
        tenant: TenantId,
        plan: NewPlan,
        effective_at: Timestamp,
    ) -> Res<PlanId> {
        let amount = self.check_money(tenant, plan.amount)?;
        if amount <= 0 {
            return Err(invalid("plan price must be positive"));
        }
        let id = PlanId(self.s.plans.len() as u64);
        self.s.plans.push(Plan {
            id,
            tenant,
            name: plan.name,
            interval: plan.interval,
            trial_days: plan.trial_days,
            access: plan.access,
            prices: vec![PriceVersion {
                effective_at,
                amount,
                applies_to_existing: true,
            }],
        });
        Ok(id)
    }

    /// Add a price version to a plan. Versions are append-only and must be
    /// strictly later than the last one. See [`PriceVersion`] for who pays it.
    pub fn set_plan_price(
        &mut self,
        plan: PlanId,
        amount: Money,
        effective_at: Timestamp,
        applies_to_existing: bool,
    ) -> Res<()> {
        let tenant = self.plan(plan)?.tenant;
        let amount = self.check_money(tenant, amount)?;
        if amount <= 0 {
            return Err(invalid("plan price must be positive"));
        }
        let p = &mut self.s.plans[plan.idx()];
        if p.prices
            .last()
            .is_some_and(|v| v.effective_at >= effective_at)
        {
            return Err(invalid(
                "price versions must be strictly increasing in time",
            ));
        }
        p.prices.push(PriceVersion {
            effective_at,
            amount,
            applies_to_existing,
        });
        Ok(())
    }

    pub fn create_product(
        &mut self,
        tenant: TenantId,
        product: NewProduct,
        effective_at: Timestamp,
    ) -> Res<ProductId> {
        let currency = product.amount.currency;
        let amount = self.check_money(tenant, product.amount)?;
        if amount <= 0 {
            return Err(invalid("product price must be positive"));
        }
        // A one-off sale has no next invoice to carry a small amount to.
        if amount < currency.minimum_charge() {
            return Err(invalid("price is below the smallest possible charge"));
        }
        if let ProductKind::Rental { duration_secs } = product.kind
            && duration_secs <= 0
        {
            return Err(invalid("rental duration must be positive"));
        }
        let id = ProductId(self.s.products.len() as u64);
        self.s.products.push(Product {
            id,
            tenant,
            name: product.name,
            kind: product.kind,
            video: product.video,
            prices: vec![PriceVersion {
                effective_at,
                amount,
                applies_to_existing: true,
            }],
        });
        Ok(id)
    }

    pub fn set_product_price(
        &mut self,
        product: ProductId,
        amount: Money,
        effective_at: Timestamp,
    ) -> Res<()> {
        let tenant = self.product(product)?.tenant;
        let currency = amount.currency;
        let amount = self.check_money(tenant, amount)?;
        if amount <= 0 {
            return Err(invalid("product price must be positive"));
        }
        // A one-off sale has no next invoice to carry a small amount to.
        if amount < currency.minimum_charge() {
            return Err(invalid("price is below the smallest possible charge"));
        }
        let p = &mut self.s.products[product.idx()];
        if p.prices
            .last()
            .is_some_and(|v| v.effective_at >= effective_at)
        {
            return Err(invalid(
                "price versions must be strictly increasing in time",
            ));
        }
        p.prices.push(PriceVersion {
            effective_at,
            amount,
            applies_to_existing: true,
        });
        Ok(())
    }

    pub fn create_coupon(&mut self, tenant: TenantId, coupon: NewCoupon) -> Res<CouponId> {
        self.tenant(tenant)?;
        match coupon.kind {
            CouponKind::Percent { bps } if !(1..=BPS).contains(&bps) => {
                return Err(invalid("percent coupon must be 0.01%..=100%"));
            }
            CouponKind::Fixed { amount } if amount <= 0 => {
                return Err(invalid("fixed coupon must be positive"));
            }
            _ => {}
        }
        if coupon.duration == (CouponDuration::Repeating { months: 0 }) {
            return Err(invalid("repeating coupon needs at least one month"));
        }
        let id = CouponId(self.s.coupons.len() as u64);
        self.s.coupons.push(Coupon {
            id,
            tenant,
            name: coupon.name,
            kind: coupon.kind,
            duration: coupon.duration,
        });
        Ok(id)
    }

    /// Register a member of a tenant. Nothing is sent to the provider: its
    /// customer is created with the first payment method.
    /// `reference` is an opaque handle, unique within the tenant; do not put
    /// personal data in it.
    pub fn add_member(&mut self, tenant: TenantId, reference: &str) -> Res<MemberId> {
        self.tenant(tenant)?;
        let id = MemberId(self.s.members.len() as u64);
        self.s.members.push(Member {
            id,
            tenant,
            reference: reference.to_string(),
            customer: None,
            payment_method: None,
            credit_balance: 0,
            subscriptions: Vec::new(),
            purchases: Vec::new(),
            charges: Vec::new(),
        });
        Ok(id)
    }

    /// [`Engine::add_member`], and create the provider customer straight away.
    pub fn create_member(
        &mut self,
        p: &mut dyn PaymentProvider,
        tenant: TenantId,
        reference: &str,
    ) -> Res<MemberId> {
        let id = self.add_member(tenant, reference)?;
        self.customer(p, id)?;
        Ok(id)
    }

    /// The member's provider customer, created now if there is none.
    fn customer(&mut self, p: &mut dyn PaymentProvider, member: MemberId) -> Res<CustomerRef> {
        let m = self.member(member)?;
        if let Some(c) = &m.customer {
            return Ok(c.clone());
        }
        let req = CreateCustomer {
            reference: m.reference.clone(),
            idempotency_key: format!("customer-{}", member.0),
        };
        let customer = p
            .create_customer(&req)
            .map_err(|e| self.provider_error(e))?;
        self.s.members[member.idx()].customer = Some(customer.clone());
        Ok(customer)
    }

    /// Attach a tokenised payment method and make it the member's default.
    /// It is used from the next attempt on; it does not itself pay anything.
    pub fn attach_payment_method(
        &mut self,
        p: &mut dyn PaymentProvider,
        member: MemberId,
        method: &PaymentMethodInput,
    ) -> Res<PaymentMethodRef> {
        let customer = self.customer(p, member)?;
        let method = p
            .attach_payment_method(&customer, method)
            .map_err(|e| self.provider_error(e))?;
        self.s.members[member.idx()].payment_method = Some(method.clone());
        Ok(method)
    }

    // ------------------------------------------------------------------
    // Clock
    // ------------------------------------------------------------------

    /// Process everything scheduled up to and including `to`, in time order.
    pub fn advance_to(&mut self, p: &mut dyn PaymentProvider, to: Timestamp) {
        while let Some(&(at, job)) = self.s.jobs.first() {
            if at > to {
                break;
            }
            if self.interrupted.is_some() {
                return;
            }
            self.s.jobs.remove(&(at, job));
            if at > self.s.now {
                self.s.now = at;
            }
            match job {
                Job::PlatformFee(t) => self.run_platform_fee(t, at),
                Job::Sub(id) => self.run_sub_job(p, id, at),
            }
        }
        if to > self.s.now {
            self.s.now = to;
        }
    }

    fn run_platform_fee(&mut self, tenant: TenantId, at: Timestamp) {
        let fixed = self.s.tenants[tenant.idx()]
            .config
            .platform_fee
            .monthly_fixed;
        self.post(
            tenant,
            Entry::new(at, TxKind::PlatformMonthlyFee)
                .debit(Account::PlatformFees, fixed)
                .credit(Account::Clearing, fixed),
        );
        self.s
            .jobs
            .insert((at.first_of_next_month(), Job::PlatformFee(tenant)));
    }

    fn post(&mut self, tenant: TenantId, entry: Entry) {
        self.s.ledgers[tenant.idx()]
            .post(entry)
            .expect("engine built an unbalanced ledger entry");
    }

    fn set_job(&mut self, sub: SubscriptionId, job: Option<(Timestamp, SubJob)>) {
        let s = &mut self.s.subscriptions[sub.idx()];
        if let Some((at, _)) = s.next_job.take() {
            self.s.jobs.remove(&(at, Job::Sub(sub)));
        }
        if let Some((at, kind)) = job {
            s.next_job = Some((at, kind));
            self.s.jobs.insert((at, Job::Sub(sub)));
        }
    }

    fn run_sub_job(&mut self, p: &mut dyn PaymentProvider, id: SubscriptionId, at: Timestamp) {
        let Some((due, kind)) = self.s.subscriptions[id.idx()].next_job.take() else {
            return;
        };
        debug_assert_eq!(due, at);
        match kind {
            SubJob::Boundary => self.run_boundary(p, id, at),
            SubJob::Retry => {
                let inv = self.s.subscriptions[id.idx()]
                    .open_invoice
                    .expect("retry without an open invoice");
                if self.attempt_charge(p, inv, at).is_ok() {
                    self.settle_paid(id);
                } else {
                    self.after_failed_attempt(id, at);
                }
            }
        }
    }

    // ------------------------------------------------------------------
    // Idempotency
    // ------------------------------------------------------------------

    fn run<F>(
        &mut self,
        p: &mut dyn PaymentProvider,
        key: &str,
        what: String,
        at: Timestamp,
        f: F,
    ) -> Res<Outcome>
    where
        F: FnOnce(&mut Self, &mut dyn PaymentProvider) -> Res<Outcome>,
    {
        let fp = fingerprint(&what);
        if let Some(stored) = self.s.idempotency.get(key) {
            if stored.fingerprint != fp {
                return Err(BillingError::IdempotencyKeyReused);
            }
            return stored.result.clone();
        }
        if at < self.s.now {
            return Err(BillingError::TimeWentBackwards);
        }
        self.advance_to(p, at);
        let result = f(self, p);
        self.s.idempotency.insert(
            key.to_string(),
            Stored {
                fingerprint: fp,
                result: result.clone(),
            },
        );
        result
    }

    // ------------------------------------------------------------------
    // Invoices and charges
    // ------------------------------------------------------------------

    fn record_charge(
        &mut self,
        member: MemberId,
        amount: i64,
        at: Timestamp,
        provider_ref: String,
        processor_fee: i64,
        purpose: ChargePurpose,
    ) -> ChargeId {
        let tenant = self.s.members[member.idx()].tenant;
        let fee = &self.s.tenants[tenant.idx()].config.platform_fee;
        let platform_fee = mul_div(amount, fee.percent_bps, BPS, fee.rounding);
        let id = ChargeId(self.s.charges.len() as u64);
        self.s.charge_refs.insert(provider_ref.clone(), id);
        self.s.charges.push(Charge {
            id,
            provider_ref,
            tenant,
            member,
            amount,
            at,
            processor_fee,
            platform_fee,
            platform_fee_refunded: 0,
            purpose,
            refunds: Vec::new(),
            dispute: None,
        });
        self.s.members[member.idx()].charges.push(id);
        id
    }

    /// Mark an invoice paid at `at` and book it.
    fn mark_paid(&mut self, id: InvoiceId, at: Timestamp, charge: Option<ChargeId>) {
        let inv = &mut self.s.invoices[id.idx()];
        inv.status = InvoiceStatus::Paid;
        inv.paid_at = Some(at);
        inv.charge = charge;
        let (tenant, member, total, applied, due) = (
            inv.tenant,
            inv.member,
            inv.total,
            inv.credit_applied,
            inv.amount_due,
        );
        let entry = if total < 0 {
            Entry::new(at, TxKind::InvoiceCredit)
                .debit(Account::SubscriptionRevenue, -total)
                .credit(Account::CustomerCredit, -total)
        } else {
            let mut e = Entry::new(at, TxKind::InvoicePayment)
                .debit(Account::Clearing, due)
                .debit(Account::CustomerCredit, applied.max(0))
                .credit(Account::CustomerCredit, (-applied).max(0))
                .credit(Account::SubscriptionRevenue, total);
            if let Some(c) = charge {
                let ch = &self.s.charges[c.idx()];
                e = e
                    .debit(Account::ProcessorFees, ch.processor_fee)
                    .debit(Account::PlatformFees, ch.platform_fee)
                    .credit(Account::Clearing, ch.processor_fee + ch.platform_fee)
                    .charge(c);
            }
            e
        };
        self.post(tenant, entry.member(member).invoice(id));
    }

    /// Charge a member's default payment method. `Ok(Err(code))` is a decline.
    fn charge_member(
        &mut self,
        p: &mut dyn PaymentProvider,
        member: MemberId,
        amount: i64,
        at: Timestamp,
        idempotency_key: String,
        description: String,
    ) -> Res<Result<(String, i64), String>> {
        let m = &self.s.members[member.idx()];
        let (Some(customer), Some(_)) = (&m.customer, &m.payment_method) else {
            return Ok(Err(NO_PAYMENT_METHOD.to_string()));
        };
        let req = ChargeRequest {
            customer: customer.clone(),
            amount: Money::new(amount, self.s.tenants[m.tenant.idx()].config.currency),
            at,
            idempotency_key,
            description,
        };
        match p.charge(&req) {
            Ok(ChargeOutcome::Succeeded { charge, fee }) => Ok(Ok((charge, fee.max(0)))),
            Ok(ChargeOutcome::Declined { code }) => Ok(Err(code)),
            Err(e) => Err(self.provider_error(e)),
        }
    }

    /// The key of the next attempt to collect an invoice. It is made only of
    /// the member's own history (their nth subscription, its nth invoice), not
    /// of the invoice's number, which is shared by all members: if a command
    /// is lost in a crash, the number it used can go to somebody else.
    fn attempt_key(&self, id: InvoiceId) -> String {
        let inv = &self.s.invoices[id.idx()];
        let nth = |found: Option<usize>| found.expect("invoice belongs to its subscription");
        let sub = nth(self.s.members[inv.member.idx()]
            .subscriptions
            .iter()
            .position(|s| *s == inv.subscription));
        let n = nth(self.s.subscriptions[inv.subscription.idx()]
            .invoices
            .iter()
            .position(|i| *i == id));
        format!(
            "member-{}-sub-{sub}-inv-{n}-attempt-{}",
            inv.member.0,
            inv.attempts.len()
        )
    }

    /// Try to collect an open invoice. `Err` carries the decline code.
    fn attempt_charge(
        &mut self,
        p: &mut dyn PaymentProvider,
        id: InvoiceId,
        at: Timestamp,
    ) -> Result<(), String> {
        let inv = &self.s.invoices[id.idx()];
        let (member, due) = (inv.member, inv.amount_due);
        let key = self.attempt_key(id);
        let outcome = match self.charge_member(p, member, due, at, key, format!("invoice {}", id.0))
        {
            Ok(answer) => answer,
            // The provider refused the request: a failed attempt, dunning (or
            // the caller) retries later with a fresh attempt key. If it is
            // not known what happened, `interrupted` is set and this whole
            // state is going to be thrown away.
            Err(BillingError::Provider(e)) => Err(format!("provider_error:{}", e.code)),
            Err(e) => Err(format!("{e:?}")),
        };
        match outcome {
            Ok((charge_ref, fee)) => {
                let c = self.record_charge(
                    member,
                    due,
                    at,
                    charge_ref,
                    fee,
                    ChargePurpose::Invoice(id),
                );
                self.mark_paid(id, at, Some(c));
                self.s.invoices[id.idx()].attempts.push(PaymentAttempt {
                    at,
                    succeeded: true,
                    code: None,
                });
                Ok(())
            }
            Err(code) => {
                self.s.invoices[id.idx()].attempts.push(PaymentAttempt {
                    at,
                    succeeded: false,
                    code: Some(code.clone()),
                });
                Err(code)
            }
        }
    }

    /// Build, finalise and try to collect an invoice for a subscription:
    /// pending prorations, extra prorations, then the recurring line.
    fn issue_invoice(
        &mut self,
        p: &mut dyn PaymentProvider,
        sub_id: SubscriptionId,
        at: Timestamp,
        reason: InvoiceReason,
        recurring: Option<(i64, Timestamp, Timestamp)>,
        extra: &[i64],
    ) -> InvoiceId {
        let sub = &mut self.s.subscriptions[sub_id.idx()];
        let mut lines: Vec<InvoiceLine> = sub
            .pending_items
            .drain(..)
            .map(|i| i.amount)
            .chain(extra.iter().copied())
            .filter(|a| *a != 0)
            .map(|amount| InvoiceLine {
                kind: LineKind::Proration,
                amount,
                discount: 0,
            })
            .collect();
        if let Some((price, _, _)) = recurring {
            let mut discount = 0;
            if let Some(d) = sub.discount.as_mut()
                && d.active_at(at)
            {
                discount = d.kind.discount_on(price);
                if d.once {
                    d.consumed = true;
                }
            }
            lines.push(InvoiceLine {
                kind: LineKind::Recurring,
                amount: price,
                discount,
            });
        }
        let total: i64 = lines.iter().map(|l| l.amount - l.discount).sum();
        let (tenant, member) = (sub.tenant, sub.member);
        let id = InvoiceId(self.s.invoices.len() as u64);
        sub.invoices.push(id);
        let minimum = self.s.tenants[tenant.idx()]
            .config
            .currency
            .minimum_charge();
        let m = &mut self.s.members[member.idx()];
        let credit_applied = if total < 0 {
            m.credit_balance += -total;
            0
        } else {
            // Credit pays for as much of the total as it can; an amount
            // carried over from an earlier invoice (negative) is added.
            let mut a = m.credit_balance.min(total);
            if (1..minimum).contains(&(total - a)) {
                // Too small to charge. As Stripe does, the invoice counts as
                // paid and what is due moves to the member's balance, to be
                // collected with the next invoice (`invoice_too_small`).
                a = total;
            }
            m.credit_balance -= a;
            a
        };
        let amount_due = total.max(0) - credit_applied;
        self.s.invoices.push(Invoice {
            id,
            tenant,
            member,
            subscription: sub_id,
            reason,
            created_at: at,
            period: recurring.map(|(_, s, e)| (s, e)),
            lines,
            total,
            credit_applied,
            amount_due,
            status: InvoiceStatus::Open,
            paid_at: None,
            charge: None,
            attempts: Vec::new(),
        });
        if amount_due == 0 {
            self.mark_paid(id, at, None);
        } else {
            let _ = self.attempt_charge(p, id, at);
        }
        id
    }

    /// Close an unpaid invoice as void or uncollectible and give back any
    /// member credit it had absorbed (or owe again what it had carried).
    fn write_off(&mut self, id: InvoiceId, status: InvoiceStatus) {
        let inv = &mut self.s.invoices[id.idx()];
        if inv.status != InvoiceStatus::Open {
            return;
        }
        inv.status = status;
        let (member, applied) = (inv.member, inv.credit_applied);
        self.s.members[member.idx()].credit_balance += applied;
    }

    /// After issuing an invoice for a new period: go active or start dunning.
    fn settle(&mut self, sub_id: SubscriptionId, inv: InvoiceId, at: Timestamp) {
        if self.s.invoices[inv.idx()].status == InvoiceStatus::Paid {
            self.settle_paid(sub_id);
        } else {
            let sub = &mut self.s.subscriptions[sub_id.idx()];
            sub.status = SubscriptionStatus::PastDue;
            sub.open_invoice = Some(inv);
            sub.retries_scheduled = 0;
            self.after_failed_attempt(sub_id, at);
        }
    }

    fn settle_paid(&mut self, sub_id: SubscriptionId) {
        let sub = &mut self.s.subscriptions[sub_id.idx()];
        sub.status = SubscriptionStatus::Active;
        sub.open_invoice = None;
        sub.retries_scheduled = 0;
        let end = sub.current_end;
        self.set_job(sub_id, Some((end, SubJob::Boundary)));
    }

    fn after_failed_attempt(&mut self, sub_id: SubscriptionId, at: Timestamp) {
        let sub = &self.s.subscriptions[sub_id.idx()];
        let policy = &self.s.tenants[sub.tenant.idx()].config.dunning;
        let n = sub.retries_scheduled as usize;
        if let Some(days) = policy.retry_days.get(n) {
            let next = at.plus_secs(i64::from(*days) * DAY);
            self.s.subscriptions[sub_id.idx()].retries_scheduled += 1;
            self.set_job(sub_id, Some((next, SubJob::Retry)));
            return;
        }
        match policy.end {
            DunningEnd::Cancel => {
                if let Some(inv) = sub.open_invoice {
                    self.write_off(inv, InvoiceStatus::Uncollectible);
                }
                self.cancel_now(sub_id, at);
            }
            DunningEnd::Unpaid => {
                let end = sub.current_end;
                self.s.subscriptions[sub_id.idx()].status = SubscriptionStatus::Unpaid;
                self.set_job(sub_id, Some((end, SubJob::Boundary)));
            }
        }
    }

    fn cancel_now(&mut self, sub_id: SubscriptionId, at: Timestamp) {
        if let Some(inv) = self.s.subscriptions[sub_id.idx()].open_invoice {
            self.write_off(inv, InvoiceStatus::Void);
        }
        self.set_job(sub_id, None);
        let sub = &mut self.s.subscriptions[sub_id.idx()];
        sub.status = SubscriptionStatus::Canceled;
        sub.ended_at = Some(at);
        sub.open_invoice = None;
        sub.pending_items.clear();
        if let Some(last) = sub.periods.last_mut()
            && last.end > at
        {
            last.end = at;
        }
    }

    fn run_boundary(&mut self, p: &mut dyn PaymentProvider, id: SubscriptionId, at: Timestamp) {
        let sub = &self.s.subscriptions[id.idx()];
        debug_assert_eq!(sub.current_end, at);
        if sub.cancel_at_period_end {
            if let Some(inv) = sub.open_invoice {
                self.write_off(inv, InvoiceStatus::Uncollectible);
                self.s.subscriptions[id.idx()].open_invoice = None;
            }
            if !self.s.subscriptions[id.idx()].pending_items.is_empty() {
                // Stripe: "any pending prorations are left in place and still
                // collected at the end of the period". One attempt; the
                // subscription is over, so there is no dunning.
                let inv = self.issue_invoice(p, id, at, InvoiceReason::Final, None, &[]);
                self.write_off(inv, InvoiceStatus::Uncollectible);
            }
            self.cancel_now(id, at);
            return;
        }
        let plan = &self.s.plans[sub.plan.idx()];
        let step = plan.interval.months();
        let start = at;
        let end_months = sub.end_months + step;
        let end = sub.anchor.boundary(end_months);
        let price = plan
            .renewal_price(start, sub.price_locked_at)
            .unwrap_or(sub.current_price);
        let skip = sub.paused || sub.status == SubscriptionStatus::Unpaid;
        let (tenant, member) = (sub.tenant, sub.member);
        let sub = &mut self.s.subscriptions[id.idx()];
        sub.end_months = end_months;
        sub.current_start = start;
        sub.current_end = end;
        if skip {
            // Collection paused (or unpaid): the cycle keeps turning, the
            // invoice is void, nothing is collected and there is no access.
            let inv = InvoiceId(self.s.invoices.len() as u64);
            sub.invoices.push(inv);
            sub.periods.push(PeriodRecord {
                start,
                end,
                basis: PeriodBasis::Void,
            });
            self.s.invoices.push(Invoice {
                id: inv,
                tenant,
                member,
                subscription: id,
                reason: InvoiceReason::SubscriptionCycle,
                created_at: at,
                period: Some((start, end)),
                lines: vec![InvoiceLine {
                    kind: LineKind::Recurring,
                    amount: price,
                    discount: 0,
                }],
                total: price,
                credit_applied: 0,
                amount_due: price,
                status: InvoiceStatus::Void,
                paid_at: None,
                charge: None,
                attempts: Vec::new(),
            });
            self.set_job(id, Some((end, SubJob::Boundary)));
            return;
        }
        sub.current_price = price;
        sub.imported_pending = false;
        let inv = self.issue_invoice(
            p,
            id,
            at,
            InvoiceReason::SubscriptionCycle,
            Some((price, start, end)),
            &[],
        );
        self.s.subscriptions[id.idx()].periods.push(PeriodRecord {
            start,
            end,
            basis: PeriodBasis::Invoice(inv),
        });
        self.settle(id, inv, at);
    }

    /// Start a fresh cycle at `at` (anchor reset) and bill a full period now.
    /// `extra` are proration amounts to put on the same invoice.
    fn restart_cycle(
        &mut self,
        p: &mut dyn PaymentProvider,
        id: SubscriptionId,
        at: Timestamp,
        price: i64,
        extra: &[i64],
    ) -> InvoiceId {
        let sub = &mut self.s.subscriptions[id.idx()];
        let step = self.s.plans[sub.plan.idx()].interval.months();
        if let Some(last) = sub.periods.last_mut()
            && last.end > at
        {
            last.end = at;
        }
        sub.anchor = Anchor::from_timestamp(at);
        sub.end_months = step;
        sub.current_start = at;
        sub.current_end = sub.anchor.boundary(step);
        sub.current_price = price;
        let end = sub.current_end;
        let inv = self.issue_invoice(
            p,
            id,
            at,
            InvoiceReason::SubscriptionUpdate,
            Some((price, at, end)),
            extra,
        );
        self.s.subscriptions[id.idx()].periods.push(PeriodRecord {
            start: at,
            end,
            basis: PeriodBasis::Invoice(inv),
        });
        self.settle(id, inv, at);
        inv
    }

    // ------------------------------------------------------------------
    // Subscription commands
    // ------------------------------------------------------------------

    fn check_new_subscription(
        &self,
        member: MemberId,
        plan: PlanId,
        coupon: Option<CouponId>,
        at: Timestamp,
    ) -> Res<(TenantId, i64, Option<Discount>)> {
        let m = self.member(member)?;
        let pl = self.plan(plan)?;
        if pl.tenant != m.tenant {
            return Err(invalid("plan belongs to another tenant"));
        }
        if m.subscriptions
            .iter()
            .any(|s| self.s.subscriptions[s.idx()].is_live())
        {
            return Err(wrong_state("member already has a subscription"));
        }
        let price = pl
            .price_at(at)
            .ok_or_else(|| invalid("plan is not on sale yet"))?;
        let discount = match coupon {
            None => None,
            Some(c) => {
                let c = self.coupon(c)?;
                if c.tenant != m.tenant {
                    return Err(invalid("coupon belongs to another tenant"));
                }
                Some(Discount::new(c, at))
            }
        };
        Ok((m.tenant, price, discount))
    }

    #[allow(clippy::too_many_arguments)]
    fn new_subscription(
        &mut self,
        tenant: TenantId,
        member: MemberId,
        plan: PlanId,
        at: Timestamp,
        price: i64,
        discount: Option<Discount>,
        status: SubscriptionStatus,
        anchor: Anchor,
        end_months: i64,
        basis: Option<PeriodBasis>,
    ) -> SubscriptionId {
        let id = SubscriptionId(self.s.subscriptions.len() as u64);
        let end = anchor.boundary(end_months);
        self.s.subscriptions.push(Subscription {
            id,
            tenant,
            member,
            plan,
            status,
            paused: false,
            cancel_at_period_end: false,
            imported_pending: basis == Some(PeriodBasis::Imported),
            import_held: false,
            anchor,
            end_months,
            current_start: at,
            current_end: end,
            current_price: price,
            price_locked_at: at,
            discount,
            pending_items: Vec::new(),
            periods: basis
                .map(|basis| PeriodRecord {
                    start: at,
                    end,
                    basis,
                })
                .into_iter()
                .collect(),
            plan_history: vec![(at, plan)],
            open_invoice: None,
            retries_scheduled: 0,
            next_job: None,
            invoices: Vec::new(),
            created_at: at,
            ended_at: None,
        });
        self.s.members[member.idx()].subscriptions.push(id);
        id
    }

    /// Subscribe a member to a plan.
    ///
    /// With a trial: a zero invoice now, and the first charge at the trial end,
    /// which becomes the billing-cycle anchor. Without: the first period is
    /// charged now and `at` is the anchor. If that first charge is declined
    /// the subscription never starts (`PaymentFailed`; the invoice is voided,
    /// like Stripe's `incomplete_expired`).
    pub fn subscribe(
        &mut self,
        p: &mut dyn PaymentProvider,
        member: MemberId,
        plan: PlanId,
        opts: SubscribeOptions,
        at: Timestamp,
        key: &str,
    ) -> Res<SubscriptionId> {
        let what = format!("subscribe:{member:?}:{plan:?}:{opts:?}");
        match self.run(p, key, what, at, |e, p| {
            let (tenant, price, discount) =
                e.check_new_subscription(member, plan, opts.coupon, at)?;
            let pl = &e.s.plans[plan.idx()];
            let trial = opts.trial_days.unwrap_or(pl.trial_days);
            let step = pl.interval.months();
            if trial > 0 {
                let trial_end = at.plus_secs(i64::from(trial) * DAY);
                let id = e.new_subscription(
                    tenant,
                    member,
                    plan,
                    at,
                    price,
                    discount,
                    SubscriptionStatus::Trialing,
                    Anchor::from_timestamp(trial_end),
                    0,
                    Some(PeriodBasis::Trial),
                );
                let inv = InvoiceId(e.s.invoices.len() as u64);
                e.s.invoices.push(Invoice {
                    id: inv,
                    tenant,
                    member,
                    subscription: id,
                    reason: InvoiceReason::SubscriptionCreate,
                    created_at: at,
                    period: Some((at, trial_end)),
                    lines: Vec::new(),
                    total: 0,
                    credit_applied: 0,
                    amount_due: 0,
                    status: InvoiceStatus::Paid,
                    paid_at: Some(at),
                    charge: None,
                    attempts: Vec::new(),
                });
                e.s.subscriptions[id.idx()].invoices.push(inv);
                e.set_job(id, Some((trial_end, SubJob::Boundary)));
                return Ok(Outcome::Subscription(id));
            }
            let id = e.new_subscription(
                tenant,
                member,
                plan,
                at,
                price,
                discount,
                SubscriptionStatus::Active,
                Anchor::from_timestamp(at),
                step,
                None,
            );
            let end = e.s.subscriptions[id.idx()].current_end;
            let inv = e.issue_invoice(
                p,
                id,
                at,
                InvoiceReason::SubscriptionCreate,
                Some((price, at, end)),
                &[],
            );
            e.s.subscriptions[id.idx()].periods.push(PeriodRecord {
                start: at,
                end,
                basis: PeriodBasis::Invoice(inv),
            });
            if e.s.invoices[inv.idx()].status == InvoiceStatus::Paid {
                e.settle_paid(id);
                Ok(Outcome::Subscription(id))
            } else {
                let code = e.s.invoices[inv.idx()]
                    .attempts
                    .last()
                    .and_then(|a| a.code.clone())
                    .unwrap_or_default();
                e.s.subscriptions[id.idx()].open_invoice = Some(inv);
                e.cancel_now(id, at);
                Err(BillingError::PaymentFailed {
                    code,
                    invoice: Some(inv),
                })
            }
        })? {
            Outcome::Subscription(id) => Ok(id),
            _ => Err(BillingError::IdempotencyKeyReused),
        }
    }

    /// Import a subscription that is already paid up elsewhere until
    /// `next_renewal_at`. See [`ImportOptions`].
    pub fn import_subscription(
        &mut self,
        p: &mut dyn PaymentProvider,
        member: MemberId,
        plan: PlanId,
        opts: ImportOptions,
        at: Timestamp,
        key: &str,
    ) -> Res<SubscriptionId> {
        let what = format!("import:{member:?}:{plan:?}:{opts:?}");
        match self.run(p, key, what, at, |e, _| {
            let (tenant, price, discount) =
                e.check_new_subscription(member, plan, opts.coupon, at)?;
            if opts.next_renewal_at <= at {
                return Err(invalid("next renewal must be in the future"));
            }
            let anchor = import_anchor(&opts)?;
            let id = e.new_subscription(
                tenant,
                member,
                plan,
                at,
                price,
                discount,
                SubscriptionStatus::Active,
                anchor,
                0,
                Some(PeriodBasis::Imported),
            );
            e.set_job(id, Some((opts.next_renewal_at, SubJob::Boundary)));
            Ok(Outcome::Subscription(id))
        })? {
            Outcome::Subscription(id) => Ok(id),
            _ => Err(BillingError::IdempotencyKeyReused),
        }
    }

    /// Correct an imported subscription that has not been charged here yet:
    /// another renewal date, billing day or plan, as if it had been imported
    /// this way in the first place, at the plan's price now. Nothing is
    /// charged, and nothing that is due runs first: if the renewal instant has
    /// already come (unless it is held), or the subscription is already billed
    /// here, it is refused and left alone. `opts.coupon` is ignored.
    pub fn update_import(
        &mut self,
        sub: SubscriptionId,
        plan: PlanId,
        opts: ImportOptions,
        at: Timestamp,
    ) -> Res<()> {
        self.check_import(sub, at)?;
        let new_plan = self.plan(plan)?;
        if new_plan.tenant != self.subscription(sub)?.tenant {
            return Err(invalid("plan belongs to another tenant"));
        }
        let price = new_plan
            .price_at(at)
            .ok_or_else(|| invalid("plan is not on sale yet"))?;
        self.redate_import(sub, opts, at)?;
        let s = &mut self.s.subscriptions[sub.idx()];
        if s.plan != plan {
            s.plan = plan;
            s.plan_history.push((at, plan));
        }
        s.price_locked_at = at;
        s.current_price = price;
        Ok(())
    }

    /// Like [`Engine::update_import`], but only the renewal date and billing
    /// day: plan, price and a cancellation stay as they are.
    pub fn redate_import(
        &mut self,
        sub: SubscriptionId,
        opts: ImportOptions,
        at: Timestamp,
    ) -> Res<()> {
        self.check_import(sub, at)?;
        if opts.next_renewal_at <= at {
            return Err(invalid("next renewal must be in the future"));
        }
        let anchor = import_anchor(&opts)?;
        self.s.now = at;
        let s = &mut self.s.subscriptions[sub.idx()];
        s.anchor = anchor;
        s.end_months = 0;
        s.current_end = opts.next_renewal_at;
        if let Some(p) = s.periods.last_mut() {
            p.end = opts.next_renewal_at;
        }
        if !s.import_held {
            self.set_job(sub, Some((opts.next_renewal_at, SubJob::Boundary)));
        }
        Ok(())
    }

    fn check_import(&self, sub: SubscriptionId, at: Timestamp) -> Res<()> {
        let s = self.subscription(sub)?;
        if at < self.s.now {
            return Err(BillingError::TimeWentBackwards);
        }
        let due = s.current_end <= at && !s.import_held;
        if s.status != SubscriptionStatus::Active || !s.imported_pending || due {
            return Err(wrong_state("subscription is already billed here"));
        }
        Ok(())
    }

    /// The platform an imported subscription comes from still bills it.
    /// Nothing happens to it here, whatever its renewal date, until
    /// [`Engine::release_import`].
    pub fn hold_import(&mut self, sub: SubscriptionId, at: Timestamp) -> Res<()> {
        self.check_import(sub, at)?;
        self.s.now = at;
        self.s.subscriptions[sub.idx()].import_held = true;
        self.set_job(sub, None);
        Ok(())
    }

    /// From now on it is billed here. Refused if its renewal date has passed:
    /// the other platform may have charged for it, so it must be given the
    /// next one first. (If it is set to end, it ends.)
    pub fn release_import(&mut self, sub: SubscriptionId, at: Timestamp) -> Res<()> {
        self.check_import(sub, at)?;
        let s = self.subscription(sub)?;
        if !s.import_held {
            return Ok(());
        }
        let (end, ends) = (s.current_end, s.cancel_at_period_end);
        if end <= at && !ends {
            return Err(wrong_state("its renewal date has passed"));
        }
        self.s.now = at;
        self.s.subscriptions[sub.idx()].import_held = false;
        if end <= at {
            self.cancel_now(sub, at);
        } else {
            self.set_job(sub, Some((end, SubJob::Boundary)));
        }
        Ok(())
    }

    /// Upgrade or downgrade (Stripe `proration_behavior=create_prorations`).
    ///
    /// * Trialing, or imported and not yet charged here: the plan is swapped,
    ///   nothing is prorated.
    /// * Same billing interval: a credit for the unused time on the old price
    ///   and a debit for the remaining time on the new price, both prorated to
    ///   the second, wait for the next invoice. Returns `None`.
    /// * Different interval: the anchor resets to `at` and an invoice for the
    ///   credit plus a full new period is collected now. Returns it.
    pub fn change_plan(
        &mut self,
        p: &mut dyn PaymentProvider,
        sub: SubscriptionId,
        plan: PlanId,
        at: Timestamp,
        key: &str,
    ) -> Res<Option<InvoiceId>> {
        let what = format!("change_plan:{sub:?}:{plan:?}");
        match self.run(p, key, what, at, |e, p| {
            let s = e.subscription(sub)?;
            let new_plan = e.plan(plan)?;
            if new_plan.tenant != s.tenant {
                return Err(invalid("plan belongs to another tenant"));
            }
            if s.plan == plan {
                return Err(invalid("already on this plan"));
            }
            let free_ride = s.status == SubscriptionStatus::Trialing
                || (s.status == SubscriptionStatus::Active && s.imported_pending);
            if !(free_ride || s.status == SubscriptionStatus::Active) || s.paused {
                return Err(wrong_state("subscription cannot change plan now"));
            }
            let new_price = new_plan
                .price_at(at)
                .ok_or_else(|| invalid("plan is not on sale yet"))?;
            let same_interval = new_plan.interval == e.s.plans[s.plan.idx()].interval;
            let discount = s.discount.filter(|d| d.active_at(at));
            let net = |price: i64| price - discount.map_or(0, |d| d.kind.discount_on(price));
            let remaining = s.current_end.0 - at.0;
            let total = s.current_end.0 - s.current_start.0;
            let credit = mul_div(net(s.current_price), remaining, total, Rounding::HalfUp);
            let debit = mul_div(net(new_price), remaining, total, Rounding::HalfUp);
            let s = &mut e.s.subscriptions[sub.idx()];
            s.plan = plan;
            s.plan_history.push((at, plan));
            s.price_locked_at = at;
            if free_ride {
                s.current_price = new_price;
                return Ok(Outcome::Invoice(None));
            }
            if same_interval {
                s.current_price = new_price;
                for amount in [-credit, debit] {
                    if amount != 0 {
                        s.pending_items.push(PendingItem {
                            amount,
                            created_at: at,
                        });
                    }
                }
                return Ok(Outcome::Invoice(None));
            }
            let inv = e.restart_cycle(p, sub, at, new_price, &[-credit]);
            Ok(Outcome::Invoice(Some(inv)))
        })? {
            Outcome::Invoice(i) => Ok(i),
            _ => Err(BillingError::IdempotencyKeyReused),
        }
    }

    /// Cancel now or at the end of the current period.
    pub fn cancel(
        &mut self,
        p: &mut dyn PaymentProvider,
        sub: SubscriptionId,
        mode: CancelMode,
        at: Timestamp,
        key: &str,
    ) -> Res<()> {
        let what = format!("cancel:{sub:?}:{mode:?}");
        self.run(p, key, what, at, |e, _| {
            let s = e.subscription(sub)?;
            if !s.is_live() {
                return Err(wrong_state("subscription already ended"));
            }
            match mode {
                CancelMode::AtPeriodEnd => {
                    if s.cancel_at_period_end {
                        return Err(wrong_state("already set to cancel at period end"));
                    }
                    e.s.subscriptions[sub.idx()].cancel_at_period_end = true;
                }
                CancelMode::Immediately => e.cancel_now(sub, at),
            }
            Ok(Outcome::Unit)
        })
        .map(|_| ())
    }

    /// Pause collection. The period already paid for stays watchable; every
    /// later period is void (no charge, no access) until [`Engine::resume`].
    pub fn pause(
        &mut self,
        p: &mut dyn PaymentProvider,
        sub: SubscriptionId,
        at: Timestamp,
        key: &str,
    ) -> Res<()> {
        self.run(p, key, format!("pause:{sub:?}"), at, |e, _| {
            let s = e.subscription(sub)?;
            if s.status != SubscriptionStatus::Active || s.paused || s.imported_pending {
                return Err(wrong_state(
                    "only an active, charged subscription can pause",
                ));
            }
            e.s.subscriptions[sub.idx()].paused = true;
            Ok(Outcome::Unit)
        })
        .map(|_| ())
    }

    /// Resume collection. If the paid period is still running nothing is
    /// billed. If the member is in a void period, a new cycle starts now: the
    /// anchor resets to `at` and a full period is collected (returned).
    pub fn resume(
        &mut self,
        p: &mut dyn PaymentProvider,
        sub: SubscriptionId,
        at: Timestamp,
        key: &str,
    ) -> Res<Option<InvoiceId>> {
        match self.run(p, key, format!("resume:{sub:?}"), at, |e, p| {
            let s = e.subscription(sub)?;
            if !s.is_live() || !s.paused {
                return Err(wrong_state("subscription is not paused"));
            }
            e.s.subscriptions[sub.idx()].paused = false;
            Ok(Outcome::Invoice(e.reactivate_if_void(p, sub, at)))
        })? {
            Outcome::Invoice(i) => Ok(i),
            _ => Err(BillingError::IdempotencyKeyReused),
        }
    }

    fn reactivate_if_void(
        &mut self,
        p: &mut dyn PaymentProvider,
        sub: SubscriptionId,
        at: Timestamp,
    ) -> Option<InvoiceId> {
        let s = &self.s.subscriptions[sub.idx()];
        if s.periods.last().map(|r| r.basis) != Some(PeriodBasis::Void) {
            return None;
        }
        let price = self.s.plans[s.plan.idx()]
            .renewal_price(at, s.price_locked_at)
            .unwrap_or(s.current_price);
        Some(self.restart_cycle(p, sub, at, price, &[]))
    }

    /// Attach a coupon to a subscription, replacing any current one. It
    /// applies to invoices created from `at` on; nothing is prorated.
    pub fn apply_coupon(
        &mut self,
        p: &mut dyn PaymentProvider,
        sub: SubscriptionId,
        coupon: CouponId,
        at: Timestamp,
        key: &str,
    ) -> Res<()> {
        let what = format!("apply_coupon:{sub:?}:{coupon:?}");
        self.run(p, key, what, at, |e, _| {
            let s = e.subscription(sub)?;
            let c = e.coupon(coupon)?;
            if !s.is_live() {
                return Err(wrong_state("subscription already ended"));
            }
            if c.tenant != s.tenant {
                return Err(invalid("coupon belongs to another tenant"));
            }
            let d = Discount::new(c, at);
            e.s.subscriptions[sub.idx()].discount = Some(d);
            Ok(Outcome::Unit)
        })
        .map(|_| ())
    }

    /// Try to collect an open invoice right now (for example after the member
    /// updated their card). Success ends dunning. Coming back from `Unpaid`
    /// into a void period starts a new cycle at `at`, as [`Engine::resume`].
    pub fn pay_invoice(
        &mut self,
        p: &mut dyn PaymentProvider,
        invoice: InvoiceId,
        at: Timestamp,
        key: &str,
    ) -> Res<()> {
        self.run(p, key, format!("pay_invoice:{invoice:?}"), at, |e, p| {
            let inv = e.invoice(invoice)?;
            if inv.status != InvoiceStatus::Open {
                return Err(wrong_state("invoice is not open"));
            }
            let sub = inv.subscription;
            if let Err(code) = e.attempt_charge(p, invoice, at) {
                return Err(BillingError::PaymentFailed {
                    code,
                    invoice: Some(invoice),
                });
            }
            e.settle_paid(sub);
            e.reactivate_if_void(p, sub, at);
            Ok(Outcome::Unit)
        })
        .map(|_| ())
    }

    // ------------------------------------------------------------------
    // Rentals, purchases, refunds, payouts
    // ------------------------------------------------------------------

    /// Rent or buy a product: one immediate charge. Access starts at `at`.
    pub fn buy(
        &mut self,
        p: &mut dyn PaymentProvider,
        member: MemberId,
        product: ProductId,
        at: Timestamp,
        key: &str,
    ) -> Res<PurchaseId> {
        let what = format!("buy:{member:?}:{product:?}");
        match self.run(p, key, what, at, |e, p| {
            let m = e.member(member)?;
            let pr = e.product(product)?;
            if pr.tenant != m.tenant {
                return Err(invalid("product belongs to another tenant"));
            }
            let tenant = m.tenant;
            let amount = pr
                .price_at(at)
                .ok_or_else(|| invalid("product is not on sale yet"))?;
            let (kind, video) = (pr.kind, pr.video);
            let (charge_ref, fee) = match e.charge_member(
                p,
                member,
                amount,
                at,
                format!("buy-{key}"),
                format!("product {}", product.0),
            )? {
                Ok(paid) => paid,
                Err(code) => {
                    return Err(BillingError::PaymentFailed {
                        code,
                        invoice: None,
                    });
                }
            };
            let id = PurchaseId(e.s.purchases.len() as u64);
            let c = e.record_charge(
                member,
                amount,
                at,
                charge_ref,
                fee,
                ChargePurpose::Purchase(id),
            );
            let (expires_at, revenue) = match kind {
                ProductKind::Rental { duration_secs } => {
                    (Some(at.plus_secs(duration_secs)), Account::RentalRevenue)
                }
                ProductKind::Purchase => (None, Account::PurchaseRevenue),
            };
            e.s.purchases.push(Purchase {
                id,
                tenant,
                member,
                product,
                video,
                at,
                expires_at,
                charge: c,
            });
            e.s.members[member.idx()].purchases.push(id);
            let platform_fee = e.s.charges[c.idx()].platform_fee;
            e.post(
                tenant,
                Entry::new(at, TxKind::Sale)
                    .debit(Account::Clearing, amount)
                    .credit(revenue, amount)
                    .debit(Account::ProcessorFees, fee)
                    .debit(Account::PlatformFees, platform_fee)
                    .credit(Account::Clearing, fee + platform_fee)
                    .member(member)
                    .charge(c),
            );
            Ok(Outcome::Purchase(id))
        })? {
            Outcome::Purchase(id) => Ok(id),
            _ => Err(BillingError::IdempotencyKeyReused),
        }
    }

    /// Refund part or all of a charge. Refunds on one charge can never add up
    /// to more than the charge. A disputed charge cannot be refunded. A full
    /// refund revokes whatever the charge bought (the rental, the purchase, or
    /// that subscription period) from the refund instant.
    pub fn refund(
        &mut self,
        p: &mut dyn PaymentProvider,
        charge: ChargeId,
        amount: Money,
        at: Timestamp,
        key: &str,
    ) -> Res<()> {
        let what = format!("refund:{charge:?}:{amount:?}");
        self.run(p, key, what, at, |e, p| {
            let ch = e.charge(charge)?;
            let amt = e.check_money(ch.tenant, amount)?;
            if amt <= 0 || ch.refunded() + amt > ch.amount {
                return Err(invalid("refund must be positive and within the charge"));
            }
            if ch.dispute.is_some() {
                return Err(wrong_state("charge is disputed"));
            }
            let refund_ref = p
                .refund(&RefundRequest {
                    charge: ch.provider_ref.clone(),
                    amount,
                    at,
                    idempotency_key: format!("refund-{key}"),
                })
                .map_err(|err| e.provider_error(err))?;
            e.apply_refund(charge, refund_ref, amt, at);
            Ok(Outcome::Unit)
        })
        .map(|_| ())
    }

    fn apply_refund(&mut self, charge: ChargeId, refund_ref: String, amount: i64, at: Timestamp) {
        self.s.refund_refs.insert(refund_ref.clone());
        let ch = &mut self.s.charges[charge.idx()];
        ch.refunds.push(RefundRecord {
            provider_ref: refund_ref,
            amount,
            at,
        });
        let tenant = ch.tenant;
        let member = ch.member;
        let fee = &self.s.tenants[tenant.idx()].config.platform_fee;
        let mut fee_back = 0;
        if fee.refund_on_refund {
            let refunded = ch.refunded().min(ch.amount);
            let target = mul_div(ch.platform_fee, refunded, ch.amount, fee.rounding);
            fee_back = (target - ch.platform_fee_refunded).max(0);
            ch.platform_fee_refunded += fee_back;
        }
        self.post(
            tenant,
            Entry::new(at, TxKind::Refund)
                .debit(Account::Refunds, amount)
                .credit(Account::Clearing, amount)
                .debit(Account::Clearing, fee_back)
                .credit(Account::PlatformFees, fee_back)
                .member(member)
                .charge(charge),
        );
    }

    /// Record a payout of part of the tenant's processor balance to its bank.
    pub fn payout(
        &mut self,
        p: &mut dyn PaymentProvider,
        tenant: TenantId,
        amount: Money,
        at: Timestamp,
        key: &str,
    ) -> Res<()> {
        let what = format!("payout:{tenant:?}:{amount:?}");
        self.run(p, key, what, at, |e, p| {
            let amt = e.check_money(tenant, amount)?;
            if amt <= 0 || amt > e.s.ledgers[tenant.idx()].balance(Account::Clearing) {
                return Err(invalid("payout must be positive and within the balance"));
            }
            p.payout(&PayoutRequest {
                account: format!("tenant-{}", tenant.0),
                amount,
                at,
                idempotency_key: format!("payout-{key}"),
            })
            .map_err(|err| e.provider_error(err))?;
            e.post(
                tenant,
                Entry::new(at, TxKind::Payout)
                    .debit(Account::PaidOut, amt)
                    .credit(Account::Clearing, amt),
            );
            Ok(Outcome::Unit)
        })
        .map(|_| ())
    }

    // ------------------------------------------------------------------
    // Webhooks
    // ------------------------------------------------------------------

    /// Ingest a provider event. Safe against duplicates (by event id and by
    /// the id of the refund/dispute it describes) and against reordering: an
    /// event that refers to something not yet known is parked and applied as
    /// soon as its prerequisite arrives. Facts are booked at the instant the
    /// provider says they happened, so the final books do not depend on the
    /// order of arrival.
    pub fn ingest_webhook(&mut self, event: WebhookEvent) -> IngestResult {
        if !self.s.seen_events.insert(event.id.clone()) {
            return IngestResult::Duplicate;
        }
        match self.try_apply(&event) {
            Some(result) => {
                // Something new is known: parked events may now apply.
                loop {
                    let parked = std::mem::take(&mut self.s.parked);
                    let before = parked.len();
                    for ev in parked {
                        if self.try_apply(&ev).is_none() {
                            self.s.parked.push(ev);
                        }
                    }
                    if self.s.parked.len() == before {
                        break;
                    }
                }
                result
            }
            None => {
                self.s.parked.push(event);
                IngestResult::Parked
            }
        }
    }

    /// `None` = prerequisite missing.
    fn try_apply(&mut self, event: &WebhookEvent) -> Option<IngestResult> {
        match &event.kind {
            WebhookKind::RefundCreated {
                refund,
                charge,
                amount,
                at,
            } => {
                if *amount <= 0 {
                    return Some(IngestResult::Rejected);
                }
                if self.s.refund_refs.contains(refund) {
                    return Some(IngestResult::Duplicate);
                }
                let c = *self.s.charge_refs.get(charge)?;
                self.apply_refund(c, refund.clone(), *amount, *at);
                Some(IngestResult::Applied)
            }
            WebhookKind::DisputeOpened {
                dispute,
                charge,
                amount,
                fee,
                at,
            } => {
                if *amount <= 0 || *fee < 0 {
                    return Some(IngestResult::Rejected);
                }
                if self.s.disputes.contains_key(dispute) {
                    return Some(IngestResult::Duplicate);
                }
                let c = *self.s.charge_refs.get(charge)?;
                let ch = &mut self.s.charges[c.idx()];
                ch.dispute = Some(dispute.clone());
                let (tenant, member) = (ch.tenant, ch.member);
                self.s.disputes.insert(
                    dispute.clone(),
                    Dispute {
                        provider_ref: dispute.clone(),
                        charge: c,
                        amount: *amount,
                        fee: *fee,
                        opened_at: *at,
                        status: DisputeStatus::Open,
                        closed_at: None,
                    },
                );
                self.post(
                    tenant,
                    Entry::new(*at, TxKind::DisputeOpened)
                        .debit(Account::DisputeHold, *amount)
                        .debit(Account::DisputeFees, *fee)
                        .credit(Account::Clearing, *amount + *fee)
                        .member(member)
                        .charge(c),
                );
                Some(IngestResult::Applied)
            }
            WebhookKind::DisputeClosed {
                dispute,
                won,
                fee_returned,
                at,
            } => {
                let d = self.s.disputes.get_mut(dispute)?;
                if !(0..=d.fee).contains(fee_returned) {
                    return Some(IngestResult::Rejected);
                }
                if d.status != DisputeStatus::Open {
                    return Some(IngestResult::Duplicate);
                }
                d.status = if *won {
                    DisputeStatus::Won
                } else {
                    DisputeStatus::Lost
                };
                d.closed_at = Some(*at);
                let (c, amount) = (d.charge, d.amount);
                let ch = &self.s.charges[c.idx()];
                let (tenant, member) = (ch.tenant, ch.member);
                let entry = if *won {
                    Entry::new(*at, TxKind::DisputeWon)
                        .debit(Account::Clearing, amount + *fee_returned)
                        .credit(Account::DisputeHold, amount)
                        .credit(Account::DisputeFees, *fee_returned)
                } else {
                    Entry::new(*at, TxKind::DisputeLost)
                        .debit(Account::DisputeLosses, amount)
                        .credit(Account::DisputeHold, amount)
                };
                self.post(tenant, entry.member(member).charge(c));
                Some(IngestResult::Applied)
            }
        }
    }

    /// Events waiting for something the engine has not seen yet.
    pub fn parked_webhooks(&self) -> &[WebhookEvent] {
        &self.s.parked
    }

    // ------------------------------------------------------------------
    // Queries
    // ------------------------------------------------------------------

    /// Whether what a charge bought still stands at `at`: not fully refunded,
    /// and not under (or lost to) a dispute.
    fn charge_stands_at(&self, charge: ChargeId, at: Timestamp) -> bool {
        let ch = &self.s.charges[charge.idx()];
        if ch.fully_refunded_at(at) {
            return false;
        }
        match ch.dispute.as_ref().and_then(|d| self.s.disputes.get(d)) {
            Some(d) if d.opened_at <= at => {
                d.status == DisputeStatus::Won && d.closed_at.is_some_and(|c| c <= at)
            }
            _ => true,
        }
    }

    /// May `member` watch `video` at instant `at`?
    ///
    /// Yes if, at `at`, the member holds a rental (not yet expired) or
    /// purchase of that video whose charge stands, or a subscription period
    /// covering `at` on a plan that includes the video, where the period is a
    /// free trial, an imported pre-paid period, or an invoice that was paid at
    /// or before `at` and whose charge stands. A pure function of the state.
    pub fn can_watch(&self, member: MemberId, video: VideoId, at: Timestamp) -> bool {
        self.access(member, video, at).is_some()
    }

    /// [`Engine::can_watch`], and what the answer rests on.
    pub fn access(&self, member: MemberId, video: VideoId, at: Timestamp) -> Option<AccessBasis> {
        let m = self.s.members.get(member.idx())?;
        let by_purchase = m.purchases.iter().any(|p| {
            let p = &self.s.purchases[p.idx()];
            p.video == video
                && p.at <= at
                && p.expires_at.is_none_or(|e| at < e)
                && self.charge_stands_at(p.charge, at)
        });
        if by_purchase {
            return Some(AccessBasis::Purchase);
        }
        let by_subscription = {
            m.subscriptions.iter().any(|s| {
                let s = &self.s.subscriptions[s.idx()];
                s.periods.iter().any(|r| {
                    r.start <= at
                        && at < r.end
                        && s.plan_at(at)
                            .is_some_and(|pl| self.s.plans[pl.idx()].access.grants(video))
                        && match r.basis {
                            PeriodBasis::Trial | PeriodBasis::Imported => true,
                            PeriodBasis::Void => false,
                            PeriodBasis::Invoice(i) => {
                                let inv = &self.s.invoices[i.idx()];
                                inv.status == InvoiceStatus::Paid
                                    && inv.paid_at.is_some_and(|t| t <= at)
                                    && inv.charge.is_none_or(|c| self.charge_stands_at(c, at))
                            }
                        }
                })
            })
        };
        by_subscription.then_some(AccessBasis::Subscription)
    }

    /// The instant a renewal of this member's subscription became due that has
    /// not been processed yet: the scheduler is late, or the provider is not
    /// answering. Whoever asks [`Engine::can_watch`] may want to let such a
    /// member keep watching for a while. `None` if nothing is overdue, if the
    /// subscription ends there anyway, or if it was not in good standing.
    pub fn renewal_overdue_since(&self, member: MemberId, at: Timestamp) -> Option<Timestamp> {
        let s = self.latest_subscription(member)?;
        let standing = matches!(
            s.status,
            SubscriptionStatus::Active | SubscriptionStatus::Trialing
        );
        match s.next_job {
            Some((due, SubJob::Boundary))
                if standing && due <= at && !s.paused && !s.cancel_at_period_end =>
            {
                Some(due)
            }
            _ => None,
        }
    }

    /// A member with nothing to collect from: something is or will be due and
    /// there is no payment method on file.
    pub fn needs_payment_method(&self, member: MemberId) -> bool {
        self.s
            .members
            .get(member.idx())
            .is_some_and(|m| m.payment_method.is_none())
            && self.latest_subscription(member).is_some_and(|s| {
                s.is_live() && !(s.cancel_at_period_end && s.open_invoice.is_none())
            })
    }

    pub fn tenant(&self, id: TenantId) -> Res<&Tenant> {
        self.s
            .tenants
            .get(id.idx())
            .ok_or_else(|| not_found("tenant"))
    }
    /// The answer already given under an idempotency key, if there is one.
    pub fn answer(&self, key: &str) -> Option<Res<()>> {
        self.s
            .idempotency
            .get(key)
            .map(|s| s.result.clone().map(|_| ()))
    }
    /// Remember a refusal the caller decided on itself, so that repeating the
    /// request later gets the same answer. Does nothing if the key has one.
    pub fn remember_refusal(&mut self, key: &str, why: &BillingError) {
        self.s
            .idempotency
            .entry(key.to_string())
            .or_insert_with(|| Stored {
                fingerprint: 0,
                result: Err(why.clone()),
            });
    }
    pub fn plan(&self, id: PlanId) -> Res<&Plan> {
        self.s.plans.get(id.idx()).ok_or_else(|| not_found("plan"))
    }
    pub fn product(&self, id: ProductId) -> Res<&Product> {
        self.s
            .products
            .get(id.idx())
            .ok_or_else(|| not_found("product"))
    }
    pub fn coupon(&self, id: CouponId) -> Res<&Coupon> {
        self.s
            .coupons
            .get(id.idx())
            .ok_or_else(|| not_found("coupon"))
    }
    pub fn member(&self, id: MemberId) -> Res<&Member> {
        self.s
            .members
            .get(id.idx())
            .ok_or_else(|| not_found("member"))
    }
    pub fn subscription(&self, id: SubscriptionId) -> Res<&Subscription> {
        self.s
            .subscriptions
            .get(id.idx())
            .ok_or_else(|| not_found("subscription"))
    }
    pub fn invoice(&self, id: InvoiceId) -> Res<&Invoice> {
        self.s
            .invoices
            .get(id.idx())
            .ok_or_else(|| not_found("invoice"))
    }
    pub fn charge(&self, id: ChargeId) -> Res<&Charge> {
        self.s
            .charges
            .get(id.idx())
            .ok_or_else(|| not_found("charge"))
    }
    pub fn purchase(&self, id: PurchaseId) -> Res<&Purchase> {
        self.s
            .purchases
            .get(id.idx())
            .ok_or_else(|| not_found("purchase"))
    }
    pub fn dispute(&self, provider_ref: &str) -> Option<&Dispute> {
        self.s.disputes.get(provider_ref)
    }
    /// The member's most recent subscription, live or not.
    pub fn latest_subscription(&self, member: MemberId) -> Option<&Subscription> {
        let m = self.s.members.get(member.idx())?;
        m.subscriptions
            .last()
            .map(|s| &self.s.subscriptions[s.idx()])
    }
    pub fn ledger(&self, tenant: TenantId) -> Res<&Ledger> {
        self.s
            .ledgers
            .get(tenant.idx())
            .ok_or_else(|| not_found("tenant"))
    }
    pub fn tenants(&self) -> &[Tenant] {
        &self.s.tenants
    }
    pub fn plans(&self) -> &Table<Plan> {
        &self.s.plans
    }
    pub fn products(&self) -> &Table<Product> {
        &self.s.products
    }
    pub fn members(&self) -> &Table<Member> {
        &self.s.members
    }
    pub fn subscriptions(&self) -> &Table<Subscription> {
        &self.s.subscriptions
    }
    pub fn invoices(&self) -> &Table<Invoice> {
        &self.s.invoices
    }
    pub fn charges(&self) -> &Table<Charge> {
        &self.s.charges
    }
    pub fn purchases(&self) -> &Table<Purchase> {
        &self.s.purchases
    }
    /// Currency of a tenant.
    pub fn currency(&self, tenant: TenantId) -> Res<Currency> {
        Ok(self.tenant(tenant)?.config.currency)
    }
}
