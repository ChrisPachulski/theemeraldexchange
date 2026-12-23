//! Billing as members and staff see it. No engine numbers reach a member:
//! they count all of a studio's customers. Staff see charge numbers, which
//! they need to refund.

use super::payments::Payments;
use crate::db::{DbResult, SELF, TenantDb};
use crate::db::{Link, Plan, Want, Work};
use serde_json::{Value, json};
use studio_billing::{
    Account, Charge, ChargePurpose, DisputeStatus, Invoice, InvoiceStatus, LineKind, MemberId,
    NO_PAYMENT_METHOD, SubJob, Subscription, SubscriptionStatus,
};

/// A provider's decline code in one of our own words.
pub fn decline_reason(code: &str) -> &'static str {
    match code {
        NO_PAYMENT_METHOD => NO_PAYMENT_METHOD,
        "insufficient_funds" => "insufficient_funds",
        "expired_card" => "expired_card",
        _ => "card_declined",
    }
}

/// Where a subscription stands, for a person.
/// `written_off`: its last invoice was given up on.
pub fn state_of(s: &Subscription, has_card: bool, written_off: bool) -> &'static str {
    match s.status {
        SubscriptionStatus::Canceled if written_off => "lapsed",
        SubscriptionStatus::Canceled => "ended",
        SubscriptionStatus::PastDue | SubscriptionStatus::Unpaid if !has_card => "needs_card",
        SubscriptionStatus::PastDue => "payment_failed",
        SubscriptionStatus::Unpaid => "unpaid",
        _ if s.cancel_at_period_end => "ending",
        _ if s.paused => "paused",
        SubscriptionStatus::Trialing => "trial",
        SubscriptionStatus::Active => "active",
    }
}

/// The same from the stored columns (the staff list reads all members at once).
pub fn state_from(m: &crate::db::MemberBilling) -> Option<&'static str> {
    Some(match (m.status.as_deref()?, m.has_card) {
        ("canceled", _) if m.written_off => "lapsed",
        ("canceled", _) => "ended",
        ("past_due" | "unpaid", false) => "needs_card",
        ("past_due", true) => "payment_failed",
        ("unpaid", true) => "unpaid",
        _ if m.cancel_at_period_end => "ending",
        ("trialing", _) => "trial",
        _ => "active",
    })
}

fn subscription(w: &Work, m: MemberId, plans: &[Plan]) -> Value {
    let Some(s) = w.engine.latest_subscription(m) else {
        return Value::Null;
    };
    let has_card = w.engine.member(m).is_ok_and(|x| x.payment_method.is_some());
    let row = w
        .key_of(Link::Plan, s.plan.0)
        .and_then(|id| plans.iter().find(|p| p.id == id));
    let plan = w.engine.plan(s.plan).ok();
    let open = s.open_invoice.and_then(|i| w.engine.invoice(i).ok());
    let last_failure = open
        .and_then(|i| i.attempts.last())
        .and_then(|a| a.code.as_deref())
        .map(decline_reason);
    let live = s.is_live();
    let written_off = s
        .invoices
        .last()
        .and_then(|i| w.engine.invoice(*i).ok())
        .is_some_and(|i| i.status == InvoiceStatus::Uncollectible);
    json!({
        "plan_id": row.map(|p| &p.id),
        "plan": row.map(|p| &p.name).or(plan.map(|p| &p.name)),
        "interval": plan.map(|p| p.interval),
        "price_cents": s.current_price,
        "state": state_of(s, has_card, written_off),
        "started_at": s.created_at.0,
        "trial": s.status == SubscriptionStatus::Trialing,
        "imported": s.imported_pending,
        "cancel_at_period_end": s.cancel_at_period_end,
        "current_period_end": live.then_some(s.current_end.0),
        // Held: the platform it comes from still charges it.
        "renews_at": (live && !s.cancel_at_period_end && !s.import_held).then_some(s.current_end.0),
        "ended_at": s.ended_at.map(|t| t.0),
        "amount_due_cents": open.map(|i| i.amount_due),
        "next_attempt_at": s.next_job.and_then(|(at, j)| (j == SubJob::Retry).then_some(at.0)),
        "last_failure": last_failure,
    })
}

/// A member's billing: what `GET /api/billing` answers.
pub fn member(w: &Work, user_id: &str, plans: &[Plan], payments: Option<&dyn Payments>) -> Value {
    let m = w.member(user_id);
    let rec = m.and_then(|m| w.engine.member(m).ok());
    let mut purchases: Vec<Value> = Vec::new();
    for p in rec.iter().flat_map(|r| &r.purchases) {
        let Ok(p) = w.engine.purchase(*p) else {
            continue;
        };
        let running = p.expires_at.is_none_or(|e| w.at < e)
            && m.is_some_and(|m| {
                w.engine.access(m, p.video, w.at) == Some(studio_billing::AccessBasis::Purchase)
            });
        if running {
            let key = w.key_of(Link::Offer, p.product.0).unwrap_or("");
            purchases.push(json!({
                "video_id": key.split(':').next().unwrap_or(""),
                "kind": if p.expires_at.is_some() { "rent" } else { "buy" },
                "until": p.expires_at.map(|t| t.0),
            }));
        }
    }
    json!({
        "currency": w.engine.currency(SELF).ok().map(|c| c.code().to_ascii_uppercase()),
        "now": w.at.0,
        "payment_method": rec.and_then(|r| r.payment_method.as_ref())
            .map(|pm| payments.map_or_else(|| "Payment method".to_string(), |p| p.describe(&pm.0))),
        "needs_payment_method": m.is_some_and(|m| w.engine.needs_payment_method(m)),
        "subscription": m.map_or(Value::Null, |m| subscription(w, m, plans)),
        "balance_cents": rec.map_or(0, |r| r.credit_balance),
        "purchases": purchases,
    })
}

fn charge_json(w: &Work, c: &Charge, staff: bool) -> Value {
    let dispute = c
        .dispute
        .as_ref()
        .and_then(|d| w.engine.dispute(d))
        .map(|d| match d.status {
            DisputeStatus::Open => "open",
            DisputeStatus::Won => "won",
            DisputeStatus::Lost => "lost",
        });
    let mut v = json!({
        "charged_cents": c.amount,
        "refunded_cents": c.refunded(),
        "dispute": dispute,
    });
    if staff {
        v["charge"] = json!(c.id.0);
        v["processor_fee_cents"] = json!(c.processor_fee);
        v["platform_fee_cents"] = json!(c.platform_fee - c.platform_fee_refunded);
    }
    v
}

fn merge(into: &mut Value, from: Value) {
    if let (Value::Object(a), Value::Object(b)) = (into, from) {
        a.extend(b);
    }
}

fn invoice_json(w: &Work, i: &Invoice, plans: &[Plan], staff: bool) -> Value {
    let plan = w
        .engine
        .subscription(i.subscription)
        .ok()
        .and_then(|s| s.plan_at(i.created_at));
    let name = plan
        .and_then(|p| w.key_of(Link::Plan, p.0))
        .and_then(|id| plans.iter().find(|p| p.id == id))
        .map(|p| p.name.clone())
        .unwrap_or_default();
    let status = match i.status {
        InvoiceStatus::Paid => "paid",
        InvoiceStatus::Open => "open",
        InvoiceStatus::Void => "void",
        InvoiceStatus::Uncollectible => "uncollected",
    };
    let mut v = json!({
        "at": i.created_at.0,
        "kind": "subscription",
        "description": name,
        "period": i.period.map(|(a, b)| json!({ "start": a.0, "end": b.0 })),
        "lines": i.lines.iter().map(|l| json!({
            "kind": match l.kind { LineKind::Recurring => "plan", LineKind::Proration => "proration" },
            "amount_cents": l.amount, "discount_cents": l.discount,
        })).collect::<Vec<_>>(),
        "total_cents": i.total,
        // Positive: paid from the member's balance. Negative: an earlier
        // small amount added to this invoice.
        "from_balance_cents": i.credit_applied,
        "due_cents": i.amount_due,
        "status": status,
        "paid_at": i.paid_at.map(|t| t.0),
        "attempts": i.attempts.iter().map(|a| json!({
            "at": a.at.0, "ok": a.succeeded, "reason": a.code.as_deref().map(decline_reason),
        })).collect::<Vec<_>>(),
        "charged_cents": 0,
        "refunded_cents": 0,
    });
    if let Some(c) = i.charge.and_then(|c| w.engine.charge(c).ok()) {
        merge(&mut v, charge_json(w, c, staff));
    }
    v
}

/// Everything a member was billed for, newest first. The first ever has
/// number 1: numbering is per member.
pub fn invoices(w: &Work, user_id: &str, plans: &[Plan], staff: bool) -> Vec<Value> {
    let Some(rec) = w.member(user_id).and_then(|m| w.engine.member(m).ok()) else {
        return Vec::new();
    };
    let mut out: Vec<Value> = Vec::new();
    for s in &rec.subscriptions {
        let Ok(s) = w.engine.subscription(*s) else {
            continue;
        };
        for i in &s.invoices {
            if let Ok(i) = w.engine.invoice(*i) {
                out.push(invoice_json(w, i, plans, staff));
            }
        }
    }
    for c in &rec.charges {
        let Ok(c) = w.engine.charge(*c) else { continue };
        let ChargePurpose::Purchase(p) = c.purpose else {
            continue;
        };
        let Ok(p) = w.engine.purchase(p) else {
            continue;
        };
        let key = w.key_of(Link::Offer, p.product.0).unwrap_or("");
        let mut v = json!({
            "at": p.at.0,
            "kind": if p.expires_at.is_some() { "rental" } else { "purchase" },
            "video_id": key.split(':').next().unwrap_or(""),
            "total_cents": c.amount,
            "due_cents": c.amount,
            "status": "paid",
            "paid_at": c.at.0,
        });
        merge(&mut v, charge_json(w, c, staff));
        out.push(v);
    }
    out.sort_by_key(|v| v["at"].as_i64());
    for (n, v) in out.iter_mut().enumerate() {
        v["number"] = json!(n + 1);
    }
    out.reverse();
    out
}

/// The tenant's books, in words. Income and liabilities are shown positive.
pub fn ledger(w: &Work) -> Value {
    let Ok(l) = w.engine.ledger(SELF) else {
        return Value::Null;
    };
    let b = |a| l.balance(a);
    json!({
        "subscriptions_cents": -b(Account::SubscriptionRevenue),
        "rentals_cents": -b(Account::RentalRevenue),
        "purchases_cents": -b(Account::PurchaseRevenue),
        "refunds_cents": b(Account::Refunds),
        "processor_fees_cents": b(Account::ProcessorFees),
        "platform_fees_cents": b(Account::PlatformFees),
        "dispute_fees_cents": b(Account::DisputeFees),
        "dispute_losses_cents": b(Account::DisputeLosses),
        "dispute_hold_cents": b(Account::DisputeHold),
        "member_credit_cents": -b(Account::CustomerCredit),
        "balance_cents": b(Account::Clearing),
        "paid_out_cents": b(Account::PaidOut),
    })
}

/// Load what the two member views need.
pub async fn load(db: &TenantDb, user_id: &str) -> DbResult<Work> {
    db.billing_read(&Want {
        users: vec![user_id.to_string()],
        ..Want::default()
    })
    .await
}
