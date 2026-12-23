//! The engine's data model. Everything here is plain serialisable state.

use crate::ids::*;
use crate::money::{BPS, Currency, Rounding, mul_div};
use crate::provider::{CustomerRef, PaymentMethodRef};
use crate::time::{Anchor, Timestamp, add_months};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// What the platform charges a tenant.
///
/// * `monthly_fixed` is taken at 00:00:00 UTC on the 1st of every month that
///   starts strictly after the tenant was created (no proration of the first
///   partial month).
/// * `percent_bps` is taken per successful charge, on the gross amount charged
///   to the card: `mul_div(amount, percent_bps, 10_000, rounding)`. It is
///   rounded **per charge**, never on a monthly aggregate.
/// * When a charge is refunded and `refund_on_refund` is set, the percent fee
///   is returned pro rata using a cumulative rule, so partial refunds can never
///   return more or less than the fee in total:
///   `returned_so_far = mul_div(fee, refunded_so_far, charge_amount, rounding)`.
///   A full refund therefore returns exactly the whole fee.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlatformFee {
    pub monthly_fixed: i64,
    pub percent_bps: i64,
    pub rounding: Rounding,
    pub refund_on_refund: bool,
}

/// What happens to a subscription when every retry has failed.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DunningEnd {
    /// Cancel the subscription and write the invoice off as uncollectible.
    Cancel,
    /// Leave the subscription `Unpaid` with the invoice open.
    Unpaid,
}

/// Retry schedule for failed invoice payments. `retry_days[i]` is the number
/// of days between attempt `i` and attempt `i + 1`, as in Stripe's custom
/// retry schedule ("each with a specific number of days after the previous
/// attempt"). The total must stay under 28 days so that dunning always ends
/// before the next renewal.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DunningPolicy {
    pub retry_days: Vec<u32>,
    pub end: DunningEnd,
}

impl Default for DunningPolicy {
    fn default() -> Self {
        DunningPolicy {
            retry_days: vec![3, 5, 7],
            end: DunningEnd::Cancel,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TenantConfig {
    pub name: String,
    pub currency: Currency,
    pub platform_fee: PlatformFee,
    pub dunning: DunningPolicy,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tenant {
    pub id: TenantId,
    pub config: TenantConfig,
    pub created_at: Timestamp,
}

/// Billing interval of a plan.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Interval {
    Month,
    Year,
}

impl Interval {
    pub fn months(self) -> i64 {
        match self {
            Interval::Month => 1,
            Interval::Year => 12,
        }
    }
}

/// Which videos a plan unlocks.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Access {
    All,
    Only(BTreeSet<VideoId>),
}

impl Access {
    pub fn grants(&self, video: VideoId) -> bool {
        match self {
            Access::All => true,
            Access::Only(set) => set.contains(&video),
        }
    }
}

/// One price of a plan or product from `effective_at` onwards.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PriceVersion {
    pub effective_at: Timestamp,
    pub amount: i64,
    /// Plans only. `true`: existing subscribers move to this price at their
    /// first renewal on or after `effective_at`. `false`: they keep the price
    /// they signed up (or last switched) at; only new sign-ups and switches
    /// see it.
    pub applies_to_existing: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plan {
    pub id: PlanId,
    pub tenant: TenantId,
    pub name: String,
    pub interval: Interval,
    /// Default free-trial length for new subscribers; 0 = none.
    pub trial_days: u32,
    pub access: Access,
    /// Sorted by `effective_at`, unique.
    pub prices: Vec<PriceVersion>,
}

impl Plan {
    /// The list price a new subscriber gets at `at`.
    pub fn price_at(&self, at: Timestamp) -> Option<i64> {
        self.prices
            .iter()
            .rev()
            .find(|p| p.effective_at <= at)
            .map(|p| p.amount)
    }

    /// The price an existing subscriber renews at for a period starting at
    /// `period_start`, given the instant their price was locked.
    pub fn renewal_price(&self, period_start: Timestamp, locked_at: Timestamp) -> Option<i64> {
        self.prices
            .iter()
            .rev()
            .find(|p| {
                p.effective_at <= period_start
                    && (p.applies_to_existing || p.effective_at <= locked_at)
            })
            .map(|p| p.amount)
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProductKind {
    /// Access to one video for `duration_secs` from the moment of payment.
    Rental { duration_secs: i64 },
    /// Access to one video for good.
    Purchase,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Product {
    pub id: ProductId,
    pub tenant: TenantId,
    pub name: String,
    pub kind: ProductKind,
    pub video: VideoId,
    pub prices: Vec<PriceVersion>,
}

impl Product {
    pub fn price_at(&self, at: Timestamp) -> Option<i64> {
        self.prices
            .iter()
            .rev()
            .find(|p| p.effective_at <= at)
            .map(|p| p.amount)
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CouponKind {
    /// Percent off in basis points (2500 = 25%).
    Percent { bps: i64 },
    /// Fixed amount off, in the tenant's currency.
    Fixed { amount: i64 },
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CouponDuration {
    Once,
    Repeating { months: u32 },
    Forever,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Coupon {
    pub id: CouponId,
    pub tenant: TenantId,
    pub name: String,
    pub kind: CouponKind,
    pub duration: CouponDuration,
}

impl CouponKind {
    /// Discount on a non-negative `price`. Percent discounts round half-up to
    /// the minor unit; a fixed discount never exceeds the price.
    pub fn discount_on(self, price: i64) -> i64 {
        match self {
            CouponKind::Percent { bps } => mul_div(price, bps, BPS, Rounding::HalfUp),
            CouponKind::Fixed { amount } => amount.min(price),
        }
    }
}

/// A coupon applied to a subscription.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Discount {
    pub coupon: CouponId,
    pub kind: CouponKind,
    pub start: Timestamp,
    /// `Repeating` only: `start` plus the coupon's months (calendar months,
    /// clamped). The discount applies to invoices created before this instant.
    pub end: Option<Timestamp>,
    /// `Once` only: whether an invoice has consumed it.
    pub once: bool,
    pub consumed: bool,
}

impl Discount {
    pub fn new(coupon: &Coupon, start: Timestamp) -> Self {
        Discount {
            coupon: coupon.id,
            kind: coupon.kind,
            start,
            end: match coupon.duration {
                CouponDuration::Repeating { months } => Some(add_months(start, i64::from(months))),
                _ => None,
            },
            once: coupon.duration == CouponDuration::Once,
            consumed: false,
        }
    }

    pub fn active_at(&self, at: Timestamp) -> bool {
        if self.once {
            return !self.consumed;
        }
        self.end.is_none_or(|e| at < e)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Member {
    pub id: MemberId,
    pub tenant: TenantId,
    /// The opaque reference the member was registered under.
    pub reference: String,
    /// The provider's customer; created when the first payment method is
    /// attached, so registering or importing members calls nobody.
    pub customer: Option<CustomerRef>,
    /// The default payment method. Without one nothing can be collected:
    /// attempts fail with [`NO_PAYMENT_METHOD`] and never reach the provider.
    pub payment_method: Option<PaymentMethodRef>,
    /// Positive: credit owed to the member, applied to their next invoices.
    /// Negative: invoices that were too small to charge, added to the next
    /// one. Never as low as `-Currency::minimum_charge()`.
    pub credit_balance: i64,
    pub subscriptions: Vec<SubscriptionId>,
    pub purchases: Vec<PurchaseId>,
    pub charges: Vec<ChargeId>,
}

/// The code of a payment attempt that failed because the member has no
/// payment method on file.
pub const NO_PAYMENT_METHOD: &str = "no_payment_method";

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubscriptionStatus {
    Trialing,
    Active,
    PastDue,
    Unpaid,
    Canceled,
}

/// What a stretch of subscription time rests on.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PeriodBasis {
    /// Free trial: access without payment.
    Trial,
    /// Paid on the previous platform before import: access without a charge
    /// here.
    Imported,
    /// Covered by this invoice; access only once (and while) it is paid.
    Invoice(InvoiceId),
    /// Collection was paused or the subscription unpaid: no invoice was
    /// collected and there is no access.
    Void,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeriodRecord {
    pub start: Timestamp,
    /// Exclusive. Shortened if the period is cut short (immediate cancel,
    /// interval change, reactivation).
    pub end: Timestamp,
    pub basis: PeriodBasis,
}

/// A proration waiting for the next invoice.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingItem {
    pub amount: i64,
    pub created_at: Timestamp,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubJob {
    /// The current period ends: renew, void, or cancel.
    Boundary,
    /// Retry the open invoice.
    Retry,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Subscription {
    pub id: SubscriptionId,
    pub tenant: TenantId,
    pub member: MemberId,
    pub plan: PlanId,
    pub status: SubscriptionStatus,
    /// Collection paused (Stripe `pause_collection`, behaviour `void`).
    pub paused: bool,
    pub cancel_at_period_end: bool,
    /// True until the first charge of an imported subscription.
    pub imported_pending: bool,
    /// Imported, and still billed by the platform it comes from: nothing is
    /// scheduled here until [`crate::Engine::release_import`].
    #[serde(default)]
    pub import_held: bool,
    pub anchor: Anchor,
    /// `current_end == anchor.boundary(end_months)`.
    pub end_months: i64,
    pub current_start: Timestamp,
    pub current_end: Timestamp,
    /// Undiscounted unit price currently in force.
    pub current_price: i64,
    pub price_locked_at: Timestamp,
    pub discount: Option<Discount>,
    pub pending_items: Vec<PendingItem>,
    pub periods: Vec<PeriodRecord>,
    pub plan_history: Vec<(Timestamp, PlanId)>,
    pub open_invoice: Option<InvoiceId>,
    /// Retries already scheduled for the open invoice.
    pub retries_scheduled: u32,
    pub next_job: Option<(Timestamp, SubJob)>,
    pub invoices: Vec<InvoiceId>,
    pub created_at: Timestamp,
    pub ended_at: Option<Timestamp>,
}

impl Subscription {
    pub fn is_live(&self) -> bool {
        self.status != SubscriptionStatus::Canceled
    }
    /// The plan held at `at`.
    pub fn plan_at(&self, at: Timestamp) -> Option<PlanId> {
        self.plan_history
            .iter()
            .rev()
            .find(|(from, _)| *from <= at)
            .map(|(_, p)| *p)
    }
}

/// Why an invoice exists (Stripe `billing_reason`).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InvoiceReason {
    /// Sign-up: the first period, or the zero invoice that opens a trial.
    SubscriptionCreate,
    /// Renewal, including the first charge after a trial or an import.
    SubscriptionCycle,
    /// A plan change that bills immediately (different interval), or a
    /// reactivation after a pause / unpaid stretch.
    SubscriptionUpdate,
    /// Pending prorations collected when a subscription ends at period end.
    Final,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InvoiceStatus {
    Open,
    Paid,
    Void,
    Uncollectible,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LineKind {
    /// A full period of the plan. Discountable.
    Recurring,
    /// A proration credit or debit. Never discounted on the invoice (the
    /// discount is already inside the prorated amount).
    Proration,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvoiceLine {
    pub kind: LineKind,
    pub amount: i64,
    pub discount: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaymentAttempt {
    pub at: Timestamp,
    pub succeeded: bool,
    pub code: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Invoice {
    pub id: InvoiceId,
    pub tenant: TenantId,
    pub member: MemberId,
    pub subscription: SubscriptionId,
    pub reason: InvoiceReason,
    pub created_at: Timestamp,
    /// The service period of the recurring line, if there is one.
    pub period: Option<(Timestamp, Timestamp)>,
    pub lines: Vec<InvoiceLine>,
    /// Sum of line amounts minus line discounts. May be negative.
    pub total: i64,
    /// Taken from the member's balance: positive is credit used up, negative
    /// is an earlier small amount collected with this invoice. When what is
    /// left would be too small to charge, this is the whole total and the
    /// difference stays on the balance for the next invoice.
    pub credit_applied: i64,
    /// `max(total, 0) - credit_applied`: what the card is asked for.
    pub amount_due: i64,
    pub status: InvoiceStatus,
    pub paid_at: Option<Timestamp>,
    pub charge: Option<ChargeId>,
    pub attempts: Vec<PaymentAttempt>,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChargePurpose {
    Invoice(InvoiceId),
    Purchase(PurchaseId),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefundRecord {
    pub provider_ref: String,
    pub amount: i64,
    pub at: Timestamp,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisputeStatus {
    Open,
    Won,
    Lost,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dispute {
    pub provider_ref: String,
    pub charge: ChargeId,
    pub amount: i64,
    pub fee: i64,
    pub opened_at: Timestamp,
    pub status: DisputeStatus,
    pub closed_at: Option<Timestamp>,
}

/// A successful charge.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Charge {
    pub id: ChargeId,
    pub provider_ref: String,
    pub tenant: TenantId,
    pub member: MemberId,
    pub amount: i64,
    pub at: Timestamp,
    pub processor_fee: i64,
    pub platform_fee: i64,
    pub platform_fee_refunded: i64,
    pub purpose: ChargePurpose,
    pub refunds: Vec<RefundRecord>,
    pub dispute: Option<String>,
}

impl Charge {
    pub fn refunded(&self) -> i64 {
        self.refunds.iter().map(|r| r.amount).sum()
    }
    /// Whether everything was refunded by refunds dated at or before `at`.
    pub fn fully_refunded_at(&self, at: Timestamp) -> bool {
        self.refunds
            .iter()
            .filter(|r| r.at <= at)
            .map(|r| r.amount)
            .sum::<i64>()
            >= self.amount
    }
}

/// A rental or one-off purchase.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Purchase {
    pub id: PurchaseId,
    pub tenant: TenantId,
    pub member: MemberId,
    pub product: ProductId,
    pub video: VideoId,
    pub at: Timestamp,
    /// Exclusive end of access; `None` for a purchase.
    pub expires_at: Option<Timestamp>,
    pub charge: ChargeId,
}
