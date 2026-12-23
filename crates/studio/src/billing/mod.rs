//! Billing commands: one at a time per tenant, each carried out exactly once
//! whatever fails in between.
//!
//! A command that may move money goes through four steps ([`Billing::run`]):
//!
//! 1. **Record it.** The command, with the instant it happens, is committed to
//!    `billing_pending`.
//! 2. **Run it.** The engine works on the rows it needs, in memory, and calls
//!    the payment provider. Every provider key follows from the command and
//!    the stored state alone.
//! 3. **Save.** What changed is written and the record removed, in one
//!    transaction.
//! 4. **Answer.**
//!
//! If the server dies, or the provider's answer is lost, anywhere between 1
//! and 3, the record is still there. Before anything else happens to that
//! tenant's billing the recorded command is run again on the same state at the
//! same instant ([`Billing::recover`], called by every command and by the
//! timer). It sends the same requests with the same keys, so a charge that did
//! happen is found, not repeated, and one that did not happen is made. Until
//! that has worked, no other command of this tenant runs: it could take the
//! numbers and keys the interrupted one had used.
//!
//! If the server dies after 3, the caller did not hear the answer; sending the
//! same request id again returns the saved result.

pub mod payments;
pub mod views;

use crate::db::{Db, DbError, DbResult, OfferSpec, PlanSpec, SELF, TenantDb, Want, Work};
use crate::error::ApiError;
use crate::ids::{TenantId, now};
use payments::{NoPayments, Payments, PaymentsChoice, TestPayments};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};
use studio_billing::provider::*;
use studio_billing::{
    BillingError, CancelMode, ChargeId, CouponId, Engine, IngestResult, Money, SubscribeOptions,
    Subscription, TenantConfig, Timestamp,
};

/// What somebody asked for, with everything needed to do it again later.
/// Written to the journal, so it holds ids and tokens only.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "do", rename_all = "snake_case")]
pub enum What {
    /// Renewals, retries, trial ends and monthly fees that are due.
    Advance {
        limit: i64,
    },
    SetCard {
        user: String,
        token: String,
    },
    Subscribe {
        user: String,
        plan: PlanSpec,
        /// `None`: the plan's own trial, unless the member has subscribed
        /// before. Ending a trial and starting again is not a way to watch
        /// for free.
        trial_days: Option<u32>,
        coupon: Option<u64>,
    },
    ChangePlan {
        user: String,
        plan: PlanSpec,
    },
    Cancel {
        user: String,
        now: bool,
    },
    /// Collect the member's open invoice.
    Pay {
        user: String,
    },
    Buy {
        user: String,
        offer: OfferSpec,
        /// Refuse if the member already holds this title.
        once: bool,
    },
    Pause {
        user: String,
    },
    Resume {
        user: String,
    },
    ApplyCoupon {
        user: String,
        coupon: u64,
    },
    /// `None`: whatever has not been refunded yet.
    Refund {
        user: String,
        charge: u64,
        amount: Option<i64>,
    },
    /// Pay out the whole balance.
    Payout,
    Webhook {
        event: WebhookEvent,
    },
}

impl What {
    fn user(&self) -> Option<&str> {
        match self {
            What::Advance { .. } | What::Payout | What::Webhook { .. } => None,
            What::SetCard { user, .. }
            | What::Subscribe { user, .. }
            | What::ChangePlan { user, .. }
            | What::Cancel { user, .. }
            | What::Pay { user }
            | What::Buy { user, .. }
            | What::Pause { user }
            | What::Resume { user }
            | What::ApplyCoupon { user, .. }
            | What::Refund { user, .. } => Some(user),
        }
    }

    /// Commands that make no sense without a provider. The rest (renewals,
    /// cancelling) must keep working for imported members.
    fn needs_provider(&self) -> bool {
        !matches!(
            self,
            What::Advance { .. } | What::Cancel { .. } | What::Webhook { .. }
        )
    }

    fn want(&self, key: &str) -> Want {
        Want {
            users: self.user().map(str::to_string).into_iter().collect(),
            keys: vec![key.to_string()],
            offers: match self {
                What::Buy { offer, .. } => vec![offer.key()],
                _ => Vec::new(),
            },
            due: match self {
                What::Advance { limit } => Some(*limit),
                _ => None,
            },
            index: match self {
                What::Webhook { event } => crate::db::webhook_refs(event),
                _ => Vec::new(),
            },
            parked: matches!(self, What::Webhook { .. }),
            ..Want::default()
        }
    }
}

/// A recorded command.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Op {
    /// Distinguishes two identical commands.
    id: String,
    at: i64,
    key: String,
    /// The terms the account is opened with, if this is its first command.
    config: TenantConfig,
    what: What,
}

/// What came of a command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Done {
    Ok,
    /// How many due jobs were found (0: nothing left to do).
    Advanced(usize),
    /// A payout of this much.
    PaidOut(i64),
    Webhook(IngestResult),
}

#[derive(Debug)]
pub enum BillingFail {
    /// The command was carried out and the answer is no. Final.
    Engine(BillingError),
    /// Interrupted; recorded and going to be finished. Never treated as
    /// failed, because it may have charged.
    Pending,
    /// No provider is configured.
    Unavailable,
    Db(DbError),
}

impl From<DbError> for BillingFail {
    fn from(e: DbError) -> Self {
        BillingFail::Db(e)
    }
}

impl From<BillingFail> for ApiError {
    fn from(e: BillingFail) -> Self {
        match e {
            BillingFail::Pending => ApiError::PaymentPending,
            BillingFail::Unavailable => ApiError::PaymentsUnavailable,
            BillingFail::Db(e) => e.into(),
            BillingFail::Engine(e) => match e {
                BillingError::NotFound(_) => ApiError::NotFound,
                BillingError::PaymentFailed { code, .. } => {
                    ApiError::PaymentFailed(views::decline_reason(&code))
                }
                BillingError::Invalid(s) | BillingError::WrongState(s) => ApiError::Refused(s),
                BillingError::CurrencyMismatch => ApiError::BadRequest("currency"),
                BillingError::IdempotencyKeyReused => ApiError::BadRequest("request_id"),
                BillingError::TimeWentBackwards => ApiError::Internal,
                BillingError::Provider(p) => {
                    tracing::warn!(code = %p.code, "payment provider refused a request");
                    ApiError::PaymentFailed("provider_refused")
                }
            },
        }
    }
}

/// Where tests can make things go wrong.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Point {
    /// The command is recorded, nothing has been sent.
    Recorded,
    /// A provider call is about to be made.
    BeforeCall,
    /// The provider has acted; its answer has arrived.
    AfterCall,
    /// The engine is done, nothing is saved.
    BeforeSave,
    /// Saved, the caller has not been answered.
    AfterSave,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Fault {
    None,
    /// The process stops here.
    Crash,
    /// `AfterCall` only: the answer is lost on the way.
    LostAnswer,
}

pub type FaultHook = Arc<dyn Fn(Point, &TenantId) -> Fault + Send + Sync>;

pub struct Billing {
    payments: Option<Arc<dyn Payments>>,
    test: Option<Arc<TestPayments>>,
    /// Dev and demo: owners may move their billing clock.
    pub clock_control: bool,
    hook: Mutex<Option<FaultHook>>,
}

/// The provider as one tenant's commands see it: keys carry the tenant, so
/// that two tenants on one provider account can never share one, and once an
/// outcome is unknown nothing more is sent.
struct Gate {
    inner: Box<dyn PaymentProvider + Send>,
    tenant: TenantId,
    hook: Option<FaultHook>,
    stopped: bool,
}

impl Gate {
    fn call<T>(
        &mut self,
        f: impl FnOnce(&mut dyn PaymentProvider, &str) -> Result<T, ProviderError>,
    ) -> Result<T, ProviderError> {
        let stop = || Err(ProviderError::unknown("interrupted", "not sent"));
        if self.stopped {
            return stop();
        }
        let fault = |p| {
            self.hook
                .as_ref()
                .map_or(Fault::None, |h| h(p, &self.tenant))
        };
        if fault(Point::BeforeCall) != Fault::None {
            self.stopped = true;
            return stop();
        }
        let r = f(self.inner.as_mut(), self.tenant.as_str());
        if fault(Point::AfterCall) != Fault::None {
            self.stopped = true;
            return stop();
        }
        if r.as_ref().is_err_and(|e| e.outcome_unknown) {
            self.stopped = true;
        }
        r
    }
}

impl PaymentProvider for Gate {
    fn create_customer(&mut self, r: &CreateCustomer) -> Result<CustomerRef, ProviderError> {
        self.call(|p, t| {
            p.create_customer(&CreateCustomer {
                idempotency_key: format!("{t}:{}", r.idempotency_key),
                ..r.clone()
            })
        })
    }
    fn attach_payment_method(
        &mut self,
        c: &CustomerRef,
        m: &PaymentMethodInput,
    ) -> Result<PaymentMethodRef, ProviderError> {
        self.call(|p, _| p.attach_payment_method(c, m))
    }
    fn charge(&mut self, r: &ChargeRequest) -> Result<ChargeOutcome, ProviderError> {
        self.call(|p, t| {
            p.charge(&ChargeRequest {
                idempotency_key: format!("{t}:{}", r.idempotency_key),
                ..r.clone()
            })
        })
    }
    fn refund(&mut self, r: &RefundRequest) -> Result<String, ProviderError> {
        self.call(|p, t| {
            p.refund(&RefundRequest {
                idempotency_key: format!("{t}:{}", r.idempotency_key),
                ..r.clone()
            })
        })
    }
    fn payout(&mut self, r: &PayoutRequest) -> Result<String, ProviderError> {
        self.call(|p, t| {
            p.payout(&PayoutRequest {
                account: t.to_string(),
                idempotency_key: format!("{t}:{}", r.idempotency_key),
                ..r.clone()
            })
        })
    }
}

impl Billing {
    pub fn new(
        choice: PaymentsChoice,
        clock_control: bool,
        data_dir: &std::path::Path,
    ) -> std::io::Result<Self> {
        let test = match choice {
            PaymentsChoice::None => None,
            PaymentsChoice::Test => {
                Some(Arc::new(TestPayments::new(data_dir.join("test-payments"))?))
            }
        };
        Ok(Billing {
            payments: test.clone().map(|t| t as Arc<dyn Payments>),
            clock_control: clock_control && test.is_some(),
            test,
            hook: Mutex::new(None),
        })
    }

    /// With any provider: the way in for a real one, and for tests.
    pub fn with_provider(p: Arc<dyn Payments>) -> Self {
        Billing {
            payments: Some(p),
            test: None,
            clock_control: false,
            hook: Mutex::new(None),
        }
    }

    pub fn payments(&self) -> Option<&Arc<dyn Payments>> {
        self.payments.as_ref()
    }

    /// The simulator, when it is the provider.
    pub fn test_payments(&self) -> Option<&Arc<TestPayments>> {
        self.test.as_ref()
    }

    /// Test support: called at every [`Point`].
    pub fn set_fault_hook(&self, hook: Option<FaultHook>) {
        *self.hook.lock().unwrap_or_else(|e| e.into_inner()) = hook;
    }

    fn hook(&self) -> Option<FaultHook> {
        self.hook.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn fault(&self, p: Point, t: &TenantId) -> Result<(), BillingFail> {
        match self.hook() {
            Some(h) if h(p, t) != Fault::None => Err(BillingFail::Pending),
            _ => Ok(()),
        }
    }

    /// Carry out a command. `key` identifies the request: the same key with
    /// the same command returns the first result and does nothing.
    ///
    /// The work is done in its own task: if the caller goes away (a browser
    /// closing the connection drops the handler), the command still finishes.
    pub async fn run(
        self: &Arc<Self>,
        db: &TenantDb,
        key: &str,
        what: What,
    ) -> Result<Done, BillingFail> {
        let (me, db, key) = (self.clone(), db.clone(), key.to_string());
        tokio::spawn(async move { me.run_here(&db, &key, what).await })
            .await
            .unwrap_or_else(|e| {
                tracing::error!(error = %e, "billing command stopped");
                Err(BillingFail::Pending)
            })
    }

    async fn run_here(&self, db: &TenantDb, key: &str, what: What) -> Result<Done, BillingFail> {
        if self.payments.is_none() && what.needs_provider() {
            return Err(BillingFail::Unavailable);
        }
        let _lock = db.billing_lock().await;
        for _ in 0..5 {
            match self.once(db, key, &what).await {
                // Another process got in between: look again.
                Err(BillingFail::Db(DbError::Conflict)) => continue,
                other => return other,
            }
        }
        Err(BillingFail::Pending)
    }

    async fn once(&self, db: &TenantDb, key: &str, what: &What) -> Result<Done, BillingFail> {
        self.finish_pending(db).await?;
        let w = db.billing_load(&what.want(key), None).await?;
        if matches!(what, What::Advance { .. }) && w.due_jobs == 0 {
            return Ok(Done::Advanced(0));
        }
        if !w.open
            && !matches!(
                what,
                What::SetCard { .. } | What::Subscribe { .. } | What::Buy { .. }
            )
        {
            return Err(BillingFail::Engine(BillingError::NotFound(
                "billing".into(),
            )));
        }
        let currency = match what {
            What::Subscribe { plan, .. } => plan.currency,
            What::Buy { offer, .. } => offer.currency,
            _ if w.open => w.engine.currency(SELF).map_err(BillingFail::Engine)?,
            _ => db.billing_currency().await?,
        };
        let op = Op {
            id: crate::ids::new_id("op"),
            at: w.at.0,
            key: key.to_string(),
            config: db.billing_config(currency),
            what: what.clone(),
        };
        let text = serde_json::to_string(&op)
            .map_err(|e| BillingFail::Db(DbError::Billing(e.to_string())))?;
        db.billing_begin(&text, &w).await?;
        self.fault(Point::Recorded, db.tenant_id())?;
        let done = self.carry_out(db, w, op, &text).await;
        if done.is_ok() || matches!(done, Err(BillingFail::Engine(_))) {
            self.fault(Point::AfterSave, db.tenant_id())?;
        }
        done
    }

    /// Finish the command an earlier crash or lost answer left behind.
    /// Returns whether there was one.
    pub async fn recover(&self, db: &TenantDb) -> Result<bool, BillingFail> {
        let _lock = db.billing_lock().await;
        self.finish_pending(db).await
    }

    async fn finish_pending(&self, db: &TenantDb) -> Result<bool, BillingFail> {
        let Some(p) = db.billing_pending().await? else {
            return Ok(false);
        };
        if let Some(max) = self.payments.as_ref().and_then(|p| p.key_lifetime_secs())
            && now() - p.started_at >= max
        {
            // The provider may have forgotten the keys: running this again
            // could charge a second time. Somebody has to look at the
            // provider's records.
            tracing::error!(
                tenant = %db.tenant_id(),
                started_at = p.started_at,
                "interrupted billing command is too old to repeat safely; compare it with the payment provider by hand"
            );
            return Err(BillingFail::Pending);
        }
        let op: Op = serde_json::from_str(&p.op)
            .map_err(|e| BillingFail::Db(DbError::Billing(e.to_string())))?;
        tracing::warn!(tenant = %db.tenant_id(), at = op.at, "finishing an interrupted billing command");
        let w = db.billing_load(&op.what.want(&op.key), Some(op.at)).await?;
        match self.carry_out(db, w, op, &p.op).await {
            Ok(_) | Err(BillingFail::Engine(_)) => Ok(true),
            Err(e) => Err(e),
        }
    }

    /// Steps 2 and 3 for a recorded command.
    async fn carry_out(
        &self,
        db: &TenantDb,
        w: Work,
        op: Op,
        recorded: &str,
    ) -> Result<Done, BillingFail> {
        let tenant = db.tenant_id().clone();
        let mut gate = Gate {
            inner: match &self.payments {
                Some(p) => p
                    .provider(&tenant)
                    .map_err(|e| BillingFail::Db(DbError::Billing(e)))?,
                None => Box::new(NoPayments),
            },
            tenant: tenant.clone(),
            hook: self.hook(),
            stopped: false,
        };
        let (w, result) = tokio::task::spawn_blocking(move || {
            let mut w = w;
            let r = apply(&mut w, &mut gate, &op);
            (w, r)
        })
        .await
        .map_err(|e| {
            tracing::error!(tenant = %tenant, error = %e, "billing command failed inside the engine");
            BillingFail::Pending
        })?;
        if let Some(e) = w.engine.interrupted() {
            tracing::warn!(tenant = %tenant, code = %e.code, "the payment provider's answer is unknown; the command will be run again");
            return Err(BillingFail::Pending);
        }
        self.fault(Point::BeforeSave, &tenant)?;
        db.billing_save(&w, Some(recorded)).await?;
        result.map_err(BillingFail::Engine)
    }

    /// Change plans or prices, or read under the lock. `f` must not need the
    /// provider, so there is nothing to record: it is saved or it is not.
    ///
    /// Not for anything a caller must be able to repeat after a lost answer.
    pub async fn edit<T>(
        &self,
        db: &TenantDb,
        want: &Want,
        f: impl Fn(&mut Work) -> Result<T, BillingError>,
    ) -> Result<T, BillingFail> {
        let _lock = db.billing_lock().await;
        for _ in 0..5 {
            self.finish_pending(db).await?;
            let mut w = db.billing_load(want, None).await?;
            let out = f(&mut w).map_err(BillingFail::Engine)?;
            match db.billing_save(&w, None).await {
                Err(DbError::Conflict) => continue,
                r => {
                    r?;
                    return Ok(out);
                }
            }
        }
        Err(BillingFail::Pending)
    }

    /// Do everything that is due for a tenant, a batch per transaction, so
    /// that members' own commands get their turn in between.
    pub async fn catch_up(self: &Arc<Self>, db: &TenantDb) -> Result<usize, BillingFail> {
        let limit = self.payments.as_ref().map_or(50, |p| p.batch());
        let mut total = 0;
        loop {
            // The key only has to be unused: batches are not requests.
            let key = crate::ids::new_id("tick");
            match self.run(db, &key, What::Advance { limit }).await? {
                Done::Advanced(0) => return Ok(total),
                Done::Advanced(n) => total += n,
                _ => return Ok(total),
            }
        }
    }

    /// One round of the timer: finish what was interrupted, then run what is
    /// due, for every tenant. One tenant's trouble does not stop the others.
    pub async fn tick(self: &Arc<Self>, db: &Db) -> DbResult<()> {
        use futures_util::StreamExt;
        let due = db.platform().billing_due(db.billing().clock()).await?;
        futures_util::stream::iter(due)
            .for_each_concurrent(4, |t| async move {
                let tdb = db.tenant(&t);
                if let Err(e) = self.catch_up_or_recover(&tdb, db).await {
                    tracing::warn!(tenant = %t, error = ?e, "billing is waiting");
                }
            })
            .await;
        Ok(())
    }

    async fn catch_up_or_recover(
        self: &Arc<Self>,
        tdb: &TenantDb,
        db: &Db,
    ) -> Result<(), BillingFail> {
        self.recover(tdb).await?;
        let suspended = db
            .platform()
            .tenant_by_id(tdb.tenant_id().as_str())
            .await?
            .is_none_or(|t| t.suspended);
        if !suspended {
            self.catch_up(tdb).await?;
        }
        Ok(())
    }
}

fn live(
    e: &Engine,
    w_member: Option<studio_billing::MemberId>,
) -> Result<&Subscription, BillingError> {
    w_member
        .and_then(|m| e.latest_subscription(m))
        .ok_or_else(|| BillingError::NotFound("subscription".into()))
}

/// Run one command on the engine. Must depend on nothing but its arguments:
/// after a crash it is run again and has to do exactly the same.
fn apply(w: &mut Work, p: &mut dyn PaymentProvider, op: &Op) -> Result<Done, BillingError> {
    w.open(&op.config)?;
    let (at, key) = (w.at, op.key.as_str());
    if let What::Advance { .. } = &op.what {
        w.engine.advance_to(p, at);
        return Ok(Done::Advanced(w.due_jobs));
    }
    if let What::Webhook { event } = &op.what {
        return Ok(Done::Webhook(w.engine.ingest_webhook(event.clone())));
    }
    // The same request again: the answer is the one it got the first time.
    // Whoever makes up the key puts the request's parameters in it.
    if let Some(first) = w.engine.answer(key) {
        return first.map(|()| Done::Ok);
    }
    // Anything of this member's that is due comes first: a card that is about
    // to be replaced, or an invoice about to be paid, depends on it.
    w.engine.advance_to(p, at);
    let done = member_command(w, p, op);
    if let Err(why) = &done {
        // Also when it was refused here rather than by the engine: the same
        // request weeks later must not suddenly be carried out.
        w.engine.remember_refusal(key, why);
    }
    done
}

fn member_command(
    w: &mut Work,
    p: &mut dyn PaymentProvider,
    op: &Op,
) -> Result<Done, BillingError> {
    let (at, key) = (w.at, op.key.as_str());
    match &op.what {
        What::Advance { .. } | What::Webhook { .. } => {}
        What::SetCard { user, token } => {
            let m = w.ensure_member(user)?;
            let token = token.clone();
            w.engine
                .attach_payment_method(p, m, &PaymentMethodInput { token })?;
        }
        What::Subscribe {
            user,
            plan,
            trial_days,
            coupon,
        } => {
            let m = w.ensure_member(user)?;
            let returning = !w.engine.member(m)?.subscriptions.is_empty();
            // The plan row is what the member saw; its trial may have changed
            // since the engine first met the plan.
            let trial = if returning { 0 } else { plan.trial_days };
            let plan = w.ensure_plan(plan)?;
            let opts = SubscribeOptions {
                trial_days: Some(trial_days.unwrap_or(trial)),
                coupon: coupon.map(CouponId),
            };
            w.engine.subscribe(p, m, plan, opts, at, key)?;
        }
        What::ChangePlan { user, plan } => {
            let plan = w.ensure_plan(plan)?;
            let s = live(&w.engine, w.member(user))?.id;
            w.engine.change_plan(p, s, plan, at, key)?;
        }
        What::Cancel { user, now } => {
            let s = live(&w.engine, w.member(user))?.id;
            let mode = if *now {
                CancelMode::Immediately
            } else {
                CancelMode::AtPeriodEnd
            };
            w.engine.cancel(p, s, mode, at, key)?;
        }
        What::Pay { user } => {
            let s = live(&w.engine, w.member(user))?;
            let inv = s
                .open_invoice
                .ok_or_else(|| BillingError::WrongState("nothing is waiting to be paid".into()))?;
            w.engine.pay_invoice(p, inv, at, key)?;
        }
        What::Buy { user, offer, once } => {
            let m = w.ensure_member(user)?;
            let video = crate::db::engine_video(&offer.video_id);
            if *once && w.engine.access(m, video, at) == Some(studio_billing::AccessBasis::Purchase)
            {
                return Err(BillingError::WrongState(
                    "you already have this title".into(),
                ));
            }
            let product = w.ensure_offer(offer)?;
            w.engine.buy(p, m, product, at, key)?;
        }
        What::Pause { user } => {
            let s = live(&w.engine, w.member(user))?.id;
            w.engine.pause(p, s, at, key)?;
        }
        What::Resume { user } => {
            let s = live(&w.engine, w.member(user))?.id;
            w.engine.resume(p, s, at, key)?;
        }
        What::ApplyCoupon { user, coupon } => {
            let s = live(&w.engine, w.member(user))?.id;
            w.engine.apply_coupon(p, s, CouponId(*coupon), at, key)?;
        }
        What::Refund {
            user,
            charge,
            amount,
        } => {
            // Only charges of the member named are loaded, but say so anyway.
            let ch = w.engine.charge(ChargeId(*charge))?;
            if Some(ch.member) != w.member(user) {
                return Err(BillingError::NotFound("charge".into()));
            }
            let amount = amount.unwrap_or(ch.amount - ch.refunded());
            let money = Money::new(amount, w.engine.currency(SELF)?);
            w.engine.refund(p, ChargeId(*charge), money, at, key)?;
        }
        What::Payout => {
            let balance = w
                .engine
                .ledger(SELF)?
                .balance(studio_billing::Account::Clearing);
            if balance <= 0 {
                return Err(BillingError::WrongState(
                    "there is nothing to pay out".into(),
                ));
            }
            let money = Money::new(balance, w.engine.currency(SELF)?);
            w.engine.payout(p, SELF, money, at, key)?;
            return Ok(Done::PaidOut(balance));
        }
    }
    Ok(Done::Ok)
}

/// The engine's side of an entitlement question, at an instant of the
/// tenant's billing clock.
pub async fn may_watch(
    db: &TenantDb,
    user_id: &str,
    video_id: &str,
    at: Timestamp,
) -> DbResult<Option<studio_billing::AccessBasis>> {
    let want = Want {
        users: vec![user_id.to_string()],
        ..Want::default()
    };
    let w = db.billing_read(&want).await?;
    let Some(m) = w.member(user_id) else {
        return Ok(None);
    };
    let video = crate::db::engine_video(video_id);
    if let Some(basis) = w.engine.access(m, video, at) {
        return Ok(Some(basis));
    }
    // A renewal that is due but has not run yet (the timer is a few seconds
    // behind, or the provider is not answering) does not lock out a member
    // in good standing.
    Ok(w.engine
        .renewal_overdue_since(m, at)
        .filter(|due| at.0 - due.0 < RENEWAL_GRACE_SECS)
        .and_then(|due| w.engine.access(m, video, due.plus_secs(-1))))
}

/// How long a renewal may be late before the member loses access.
pub const RENEWAL_GRACE_SECS: i64 = 24 * 3600;
