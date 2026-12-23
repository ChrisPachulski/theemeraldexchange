//! What the server that drives the engine relies on: small amounts, members
//! without a payment method, unknown provider outcomes, corrected imports,
//! and storing the state in pieces.

mod common;
use common::*;
use studio_billing::provider::*;
use studio_billing::store::{Parts, RecordKind};
use studio_billing::*;

// ---- amounts below the smallest charge
// https://docs.stripe.com/currencies#minimum-and-maximum-charge-amounts and
// https://docs.stripe.com/billing/customer/balance (`invoice_too_small`),
// read 2026-12-23.

#[test]
fn minimums_are_stripes() {
    for (code, min) in [
        ("USD", 50),
        ("eur", 50),
        ("GBP", 30),
        ("CAD", 50),
        ("AUD", 50),
        ("JPY", 50),
    ] {
        assert_eq!(Currency::from_code(code).unwrap().minimum_charge(), min);
    }
    assert_eq!(Currency::from_code("xyz"), None);
}

/// "When the amount due on an invoice is less than the minimum chargeable
/// amount the invoice is marked as paid and the amount owed moved to the
/// invoice balance as a debit", and is added "to the amount due of the next
/// issued invoice".
#[test]
fn an_invoice_too_small_to_charge_is_carried_to_the_next() {
    let mut w = world();
    let plan = w.plan(Interval::Month, 30, 0);
    let m = w.member(SimCard::good());
    w.subscribe(m, plan, ts(2025, 1, 1, 0, 0, 0));
    // January: 0.30 is too small. Paid, nothing charged, 0.30 owed.
    let jan = w.invoices(m)[0].clone();
    assert_eq!(
        (jan.status, jan.total, jan.amount_due, jan.credit_applied),
        (InvoiceStatus::Paid, 30, 0, 30)
    );
    assert_eq!(w.e.member(m).unwrap().credit_balance, -30);
    assert!(w.charged(m).is_empty());
    assert!(w.e.can_watch(m, VideoId(1), ts(2025, 1, 15, 0, 0, 0)));
    // The books: earned, and owed by the member.
    assert_eq!(w.balance(Account::SubscriptionRevenue), -30);
    assert_eq!(w.balance(Account::CustomerCredit), 30);
    assert_eq!(w.balance(Account::Clearing), 0);
    // February collects both; March is carried again.
    w.advance(ts(2025, 3, 2, 0, 0, 0));
    assert_eq!(w.charged(m), list(&[("2025-02-01T00:00:00Z", 60)]));
    let feb = w.invoices(m)[1].clone();
    assert_eq!(
        (feb.total, feb.amount_due, feb.credit_applied),
        (30, 60, -30)
    );
    assert_eq!(w.e.member(m).unwrap().credit_balance, -30);
    w.e.ledger(w.tenant).unwrap().verify().unwrap();
}

/// The boundary itself: 0.50 USD is charged, 0.49 is not, and what credit
/// leaves over counts, not the invoice total.
#[test]
fn the_minimum_applies_to_what_is_left_after_credit() {
    let mut w = world();
    let fifty = w.plan(Interval::Month, 50, 0);
    let forty_nine = w.plan(Interval::Month, 49, 0);
    let (a, b) = (w.member(SimCard::good()), w.member(SimCard::good()));
    w.subscribe(a, fifty, ts(2025, 1, 1, 0, 0, 0));
    w.subscribe(b, forty_nine, ts(2025, 1, 1, 0, 0, 0));
    assert_eq!(w.charged(a).len(), 1);
    assert!(w.charged(b).is_empty());
    // 10.00 with 9.80 off leaves 0.20.
    let plan = w.plan(Interval::Month, 1000, 0);
    let off = w.coupon(CouponKind::Fixed { amount: 980 }, CouponDuration::Once);
    let c = w.member(SimCard::good());
    w.subscribe_with(c, plan, off, ts(2025, 1, 2, 0, 0, 0));
    assert!(w.charged(c).is_empty());
    w.advance(ts(2025, 2, 3, 0, 0, 0));
    assert_eq!(w.charged(c), list(&[("2025-02-02T00:00:00Z", 1020)]));
}

/// A carried amount that was part of an invoice nobody paid is owed again.
#[test]
fn a_written_off_invoice_leaves_the_carried_amount_owed() {
    let mut w = world();
    let small = w.plan(Interval::Month, 30, 0);
    let m = w.member(SimCard::good());
    w.subscribe(m, small, ts(2025, 1, 1, 0, 0, 0));
    w.set_card(m, SimCard::always_declines());
    w.advance(ts(2025, 2, 20, 0, 0, 0)); // 0.60 declined, dunning runs out
    assert_eq!(w.invoices(m)[1].status, InvoiceStatus::Uncollectible);
    assert_eq!(w.e.member(m).unwrap().credit_balance, -30);
}

/// A sale has no next invoice, so it cannot be priced below the minimum.
#[test]
fn products_cannot_cost_less_than_the_smallest_charge() {
    let mut w = world();
    let film = |amount| NewProduct {
        name: "film".into(),
        kind: ProductKind::Purchase,
        video: VideoId(1),
        amount: Money::usd(amount),
    };
    let at = ts(2025, 1, 1, 0, 0, 0);
    assert!(w.e.create_product(w.tenant, film(49), at).is_err());
    let p = w.e.create_product(w.tenant, film(50), at).unwrap();
    assert!(
        w.e.set_product_price(p, Money::usd(49), at.plus_days(1))
            .is_err()
    );
}

// ---- no payment method

#[test]
fn without_a_payment_method_nothing_reaches_the_provider() {
    let mut w = world();
    let plan = w.plan(Interval::Month, 1000, 0);
    let m = w.e.add_member(w.tenant, "imported").unwrap();
    let t0 = ts(2025, 1, 1, 0, 0, 0);
    let renews = ts(2025, 1, 20, 9, 30, 0);
    let opts = ImportOptions {
        next_renewal_at: renews,
        anchor_day: None,
        coupon: None,
    };
    let sub =
        w.e.import_subscription(&mut w.p, m, plan, opts, t0, "i")
            .unwrap();
    assert_eq!(w.e.member(m).unwrap().customer, None);
    assert!(w.e.needs_payment_method(m));
    w.advance(renews);
    let s = w.e.subscription(sub).unwrap();
    assert_eq!(s.status, SubscriptionStatus::PastDue);
    let inv = w.e.invoice(s.open_invoice.unwrap()).unwrap().clone();
    assert_eq!(inv.created_at, renews);
    assert_eq!(inv.attempts[0].code.as_deref(), Some(NO_PAYMENT_METHOD));
    assert_eq!(w.p.charge_attempts, 0);
    assert!(!w.e.can_watch(m, VideoId(1), renews));
    // They add a card and pay: the cycle has not moved.
    w.set_card(m, SimCard::good());
    assert!(!w.e.needs_payment_method(m));
    w.e.pay_invoice(&mut w.p, inv.id, renews.plus_days(2), "pay")
        .unwrap();
    assert!(w.e.can_watch(m, VideoId(1), renews.plus_days(2)));
    assert_eq!(
        w.e.subscription(sub).unwrap().current_end,
        ts(2025, 2, 20, 9, 30, 0)
    );
}

// ---- unknown outcomes

/// Charges, then loses the answer the first `lose` times.
struct Flaky {
    sim: SimProvider,
    lose: u32,
}

impl PaymentProvider for Flaky {
    fn create_customer(&mut self, r: &CreateCustomer) -> Result<CustomerRef, ProviderError> {
        self.sim.create_customer(r)
    }
    fn attach_payment_method(
        &mut self,
        c: &CustomerRef,
        m: &PaymentMethodInput,
    ) -> Result<PaymentMethodRef, ProviderError> {
        self.sim.attach_payment_method(c, m)
    }
    fn charge(&mut self, r: &ChargeRequest) -> Result<ChargeOutcome, ProviderError> {
        let answer = self.sim.charge(r);
        if self.lose > 0 {
            self.lose -= 1;
            return Err(ProviderError::unknown("timeout", "no answer"));
        }
        answer
    }
    fn refund(&mut self, r: &RefundRequest) -> Result<String, ProviderError> {
        self.sim.refund(r)
    }
    fn payout(&mut self, r: &PayoutRequest) -> Result<String, ProviderError> {
        self.sim.payout(r)
    }
}

#[test]
fn an_unknown_outcome_is_repeated_not_retried_as_a_new_attempt() {
    let mut w = world();
    let plan = w.plan(Interval::Month, 1000, 0);
    let (a, b) = (w.member(SimCard::good()), w.member(SimCard::good()));
    let t0 = ts(2025, 1, 1, 0, 0, 0);
    w.subscribe(a, plan, t0);
    w.subscribe(b, plan, t0);
    let feb = ts(2025, 2, 1, 0, 0, 0);
    let mut p = Flaky {
        sim: w.p.clone(),
        lose: 2,
    };
    for _ in 0..2 {
        let mut trial = w.e.clone();
        trial.advance_to(&mut p, feb);
        assert_eq!(trial.interrupted().unwrap().code, "timeout");
        // Nothing after the lost answer was attempted; `trial` is dropped.
        assert_eq!(p.sim.successful_charges().0, 3);
    }
    w.e.advance_to(&mut p, feb);
    assert!(w.e.interrupted().is_none());
    assert_eq!(w.e.charges().len(), 4);
    assert_eq!(p.sim.successful_charges(), (4, 4000));
}

/// A command is lost after its charge went through, and before it is run
/// again somebody else signs up and gets the invoice number it had used. The
/// key must not lead that other member to the first one's charge.
#[test]
fn a_lost_charge_is_never_credited_to_another_member() {
    let mut w = world();
    let plan = w.plan(Interval::Month, 1000, 0);
    let (a, b) = (w.member(SimCard::good()), w.member(SimCard::good()));
    let t0 = ts(2025, 1, 1, 0, 0, 0);
    let opts = SubscribeOptions::default();
    let mut lost = w.e.clone();
    lost.subscribe(&mut w.p, a, plan, opts, t0, "a").unwrap();
    drop(lost);
    w.e.subscribe(&mut w.p, b, plan, opts, t0, "b").unwrap();
    assert_eq!(w.p.successful_charges(), (2, 2000), "both really paid");
    w.e.subscribe(&mut w.p, a, plan, opts, t0, "a").unwrap();
    assert_eq!(w.p.successful_charges(), (2, 2000), "and neither twice");
    let refs: std::collections::BTreeSet<_> =
        w.e.charges()
            .iter()
            .map(|c| c.provider_ref.clone())
            .collect();
    assert_eq!(refs.len(), 2);
}

#[test]
fn customers_and_payouts_are_not_repeated() {
    let mut p = SimProvider::new(SimConfig::default());
    let c = CreateCustomer {
        reference: "m".into(),
        idempotency_key: "k".into(),
    };
    assert_eq!(p.create_customer(&c), p.create_customer(&c));
    let payout = PayoutRequest {
        account: "t".into(),
        amount: Money::usd(500),
        at: Timestamp(0),
        idempotency_key: "k".into(),
    };
    assert_eq!(p.payout(&payout), p.payout(&payout));
    assert_eq!(p.payouts(), 1);
}

// ---- corrected imports

#[test]
fn an_import_can_be_corrected_until_its_first_charge() {
    let mut w = world();
    let (plan, other) = (
        w.plan(Interval::Month, 1000, 0),
        w.plan(Interval::Year, 9000, 0),
    );
    let m = w.member(SimCard::good());
    let t0 = ts(2025, 1, 1, 0, 0, 0);
    let on = |next_renewal_at, anchor_day| ImportOptions {
        next_renewal_at,
        anchor_day,
        coupon: None,
    };
    let sub =
        w.e.import_subscription(
            &mut w.p,
            m,
            plan,
            on(ts(2025, 1, 20, 0, 0, 0), None),
            t0,
            "i",
        )
        .unwrap();
    // Moved to the last day of February, billing day 31.
    let feb = ts(2025, 2, 28, 7, 0, 0);
    w.e.update_import(sub, plan, on(feb, Some(31)), t0.plus_days(3))
        .unwrap();
    assert_eq!(w.e.subscriptions().len(), 1);
    w.advance(ts(2025, 2, 28, 6, 59, 59));
    assert!(w.charged(m).is_empty());
    assert!(w.e.can_watch(m, VideoId(1), ts(2025, 2, 28, 6, 59, 59)));
    // On the renewal second it is too late to move, even before the renewal
    // has been processed, and refusing charges nothing.
    assert!(
        w.e.update_import(sub, other, on(ts(2025, 3, 9, 0, 0, 0), None), feb)
            .is_err()
    );
    assert!(w.charged(m).is_empty());
    w.advance(ts(2025, 4, 1, 0, 0, 0));
    assert_eq!(
        w.charged(m),
        list(&[
            ("2025-02-28T07:00:00Z", 1000),
            ("2025-03-31T07:00:00Z", 1000)
        ])
    );
}

#[test]
fn a_held_import_waits_for_its_release() {
    let mut w = world();
    let plan = w.plan(Interval::Month, 1000, 0);
    let t0 = ts(2025, 1, 1, 0, 0, 0);
    let on = |at| ImportOptions {
        next_renewal_at: at,
        anchor_day: None,
        coupon: None,
    };
    let jan = ts(2025, 1, 20, 7, 0, 0);
    let feb = ts(2025, 2, 20, 7, 0, 0);
    let mut held = |w: &mut World, key: &str| {
        let m = w.member(SimCard::good());
        let s =
            w.e.import_subscription(&mut w.p, m, plan, on(jan), t0, key)
                .unwrap();
        w.e.hold_import(s, t0).unwrap();
        (m, s)
    };
    let (a, sa) = held(&mut w, "a");
    let (b, sb) = held(&mut w, "b");
    let (c, sc) = held(&mut w, "c");
    w.e.cancel(&mut w.p, sb, CancelMode::AtPeriodEnd, t0, "leave")
        .unwrap();
    // The old platform renews them on 20 January. Nothing happens here.
    let now = ts(2025, 2, 1, 0, 0, 0);
    w.advance(now);
    for m in [a, b, c] {
        assert!(w.charged(m).is_empty());
    }
    // Not without the new date: that would charge what is already paid.
    assert!(w.e.release_import(sa, now).is_err());
    // The date moves; the price does not follow the plan's.
    w.e.set_plan_price(plan, Money::new(1500, Currency::Usd), now, false)
        .unwrap();
    for s in [sa, sb] {
        w.e.redate_import(s, on(feb), now).unwrap();
        w.e.release_import(s, now).unwrap();
    }
    assert!(w.e.can_watch(b, VideoId(1), ts(2025, 2, 20, 6, 59, 59)));
    w.advance(ts(2025, 3, 1, 0, 0, 0));
    assert_eq!(w.charged(a), list(&[("2025-02-20T07:00:00Z", 1000)]));
    assert!(w.charged(b).is_empty() && w.charged(c).is_empty());
    assert!(!w.e.subscription(sb).unwrap().is_live());
    assert!(w.e.subscription(sc).unwrap().import_held);
}

// ---- the state in pieces

#[test]
fn a_state_survives_being_split_and_put_back() {
    let empty = Engine::new(Timestamp(0));
    let mut w = world();
    let plan = w.plan(Interval::Month, 1000, 0);
    let (a, b) = (w.member(SimCard::good()), w.member(SimCard::good()));
    let t0 = ts(2025, 1, 1, 0, 0, 0);
    w.subscribe(a, plan, t0);
    w.subscribe(b, plan, t0.plus_secs(60));
    let all = w.e.state().changes_since(empty.state()).unwrap();
    let full = Parts {
        head: all.head.clone(),
        records: all.records.clone(),
        index: all.index.clone(),
        jobs: all.jobs_added.clone(),
    };
    assert_eq!(&BillingState::from_parts(&full).unwrap(), w.e.state());
    let nothing = w.e.state().changes_since(w.e.state()).unwrap();
    assert!(nothing.records.is_empty() && nothing.index.is_empty());
    assert!(nothing.jobs_added.is_empty() && nothing.jobs_removed.is_empty());

    // Only member a's rows: their renewal runs, b's is untouched, and the new
    // rows are numbered as if everything had been there.
    let mine = |m: Option<u64>| m == Some(a.0);
    let part = Parts {
        head: full.head.clone(),
        records: full
            .records
            .iter()
            .filter(|r| mine(r.member) || r.kind == RecordKind::Plan)
            .cloned()
            .collect(),
        index: full
            .index
            .iter()
            .filter(|e| mine(e.member))
            .cloned()
            .collect(),
        jobs: full
            .jobs
            .iter()
            .filter(|j| mine(j.member))
            .cloned()
            .collect(),
    };
    let before = BillingState::from_parts(&part).unwrap();
    let mut e = Engine::from_state(before.clone());
    e.advance_to(&mut w.p, ts(2025, 2, 1, 0, 1, 0));
    let ch = e.state().changes_since(&before).unwrap();
    let ids = |k| {
        ch.records
            .iter()
            .filter(|r| r.kind == k)
            .map(|r| r.id)
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(RecordKind::Invoice), vec![2]);
    assert_eq!(ids(RecordKind::Charge), vec![2]);
    assert_eq!(ids(RecordKind::LedgerEntry), vec![2]);
    assert_eq!((ch.jobs_added.len(), ch.jobs_removed.len()), (1, 1));
    assert!(ch.records.iter().all(|r| r.member != Some(b.0)));
}
