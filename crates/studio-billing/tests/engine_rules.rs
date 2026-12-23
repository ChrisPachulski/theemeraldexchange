//! Rules that are the engine's own (ledger, fees, refunds, disputes,
//! idempotency, webhooks), each with numbers worked out by hand.

mod common;
use common::*;
use studio_billing::provider::{PaymentMethodInput, WebhookEvent, WebhookKind};
use studio_billing::*;

fn fee_world(bps: i64, rounding: Rounding, fixed: i64) -> World {
    world_with(
        PlatformFee {
            monthly_fixed: fixed,
            percent_bps: bps,
            rounding,
            refund_on_refund: true,
        },
        DunningPolicy {
            retry_days: vec![2],
            end: DunningEnd::Unpaid,
        },
    )
}

fn rental(w: &mut World, cents: i64, secs: Option<i64>) -> ProductId {
    w.e.create_product(
        w.tenant,
        NewProduct {
            name: "film".into(),
            kind: match secs {
                Some(duration_secs) => ProductKind::Rental { duration_secs },
                None => ProductKind::Purchase,
            },
            video: VideoId(7),
            amount: Money::usd(cents),
        },
        ts(2023, 12, 1, 0, 0, 0),
    )
    .unwrap()
}

/// 19.99 charge. Processor: 2.9% = 57.97 -> 58, + 30 = 88. Platform 3.33%
/// rounded up: 66.57 -> 67. Refund 5.00: fee returned so far =
/// ceil(67 * 500 / 1999 = 16.76) = 17. Refund the remaining 14.99: returned
/// so far = 67, so 50 more. The processor fee is never returned.
#[test]
fn refunds_and_platform_fee_to_the_cent() {
    let mut w = fee_world(333, Rounding::Up, 0);
    let film = rental(&mut w, 1999, Some(48 * HOUR));
    let m = w.member(SimCard::good());
    let t0 = ts(2025, 5, 1, 12, 0, 0);
    let k = w.key();
    let purchase = w.e.buy(&mut w.p, m, film, t0, &k).unwrap();
    let charge = w.e.purchase(purchase).unwrap().charge;
    assert_eq!(w.e.charge(charge).unwrap().processor_fee, 88);
    assert_eq!(w.e.charge(charge).unwrap().platform_fee, 67);
    assert_eq!(w.balance(Account::Clearing), 1999 - 88 - 67);
    assert_eq!(w.balance(Account::RentalRevenue), -1999);

    let k = w.key();
    w.e.refund(&mut w.p, charge, Money::usd(500), t0.plus_secs(HOUR), &k)
        .unwrap();
    assert_eq!(w.balance(Account::PlatformFees), 67 - 17);
    assert_eq!(w.balance(Account::Clearing), 1999 - 88 - 67 - 500 + 17);
    assert!(w.e.can_watch(m, VideoId(7), t0.plus_secs(2 * HOUR)));

    // More than what is left is refused and changes nothing.
    let k = w.key();
    assert!(matches!(
        w.e.refund(
            &mut w.p,
            charge,
            Money::usd(1500),
            t0.plus_secs(2 * HOUR),
            &k
        ),
        Err(BillingError::Invalid(_))
    ));
    let k = w.key();
    w.e.refund(
        &mut w.p,
        charge,
        Money::usd(1499),
        t0.plus_secs(3 * HOUR),
        &k,
    )
    .unwrap();
    assert_eq!(w.balance(Account::PlatformFees), 0);
    assert_eq!(w.balance(Account::Refunds), 1999);
    assert_eq!(w.balance(Account::Clearing), -88);
    // Access: from payment until the refund that completed it.
    assert!(!w.e.can_watch(m, VideoId(7), t0.plus_secs(-1)));
    assert!(w.e.can_watch(m, VideoId(7), t0));
    assert!(w.e.can_watch(m, VideoId(7), t0.plus_secs(3 * HOUR - 1)));
    assert!(!w.e.can_watch(m, VideoId(7), t0.plus_secs(3 * HOUR)));
    w.e.ledger(w.tenant).unwrap().verify().unwrap();
}

#[test]
fn rental_window_is_half_open_and_purchase_is_forever() {
    let mut w = world();
    let rent = rental(&mut w, 399, Some(48 * HOUR));
    let buy =
        w.e.create_product(
            w.tenant,
            NewProduct {
                name: "own".into(),
                kind: ProductKind::Purchase,
                video: VideoId(8),
                amount: Money::usd(1299),
            },
            ts(2023, 12, 1, 0, 0, 0),
        )
        .unwrap();
    let m = w.member(SimCard::good());
    let t0 = ts(2025, 2, 27, 23, 0, 0);
    let (k1, k2) = (w.key(), w.key());
    w.e.buy(&mut w.p, m, rent, t0, &k1).unwrap();
    w.e.buy(&mut w.p, m, buy, t0, &k2).unwrap();
    assert!(w.e.can_watch(m, VideoId(7), t0.plus_secs(48 * HOUR - 1)));
    assert!(!w.e.can_watch(m, VideoId(7), t0.plus_secs(48 * HOUR)));
    assert!(!w.e.can_watch(m, VideoId(8), t0.plus_secs(-1)));
    assert!(w.e.can_watch(m, VideoId(8), ts(2035, 1, 1, 0, 0, 0)));
    assert!(!w.e.can_watch(m, VideoId(9), t0));
    assert_eq!(w.balance(Account::PurchaseRevenue), -1299);
    // A declined card buys nothing and books nothing.
    let broke = w.member(SimCard::always_declines());
    let k = w.key();
    let before = w.e.ledger(w.tenant).unwrap().transactions().len();
    assert!(matches!(
        w.e.buy(&mut w.p, broke, rent, t0.plus_secs(1), &k),
        Err(BillingError::PaymentFailed { .. })
    ));
    assert_eq!(w.e.ledger(w.tenant).unwrap().transactions().len(), before);
    assert!(!w.e.can_watch(broke, VideoId(7), t0.plus_secs(2)));
}

/// Dispute on a 10.00 invoice charge: 10.00 + 15.00 fee leave the balance
/// when it opens. Lost: the 10.00 becomes a loss. The `closed` event arrives
/// before the `opened` one and twice; the books must not care.
#[test]
fn dispute_lost_out_of_order_and_duplicated() {
    let mut w = world();
    let plan = w.plan(Interval::Month, 1000, 0);
    let m = w.member(SimCard::good());
    w.subscribe(m, plan, ts(2025, 1, 1, 0, 0, 0));
    let charge_ref = w.e.charges()[0].provider_ref.clone();
    let cash = 1000 - 59; // 2.9% = 29 + 30
    assert_eq!(w.balance(Account::Clearing), cash);
    let opened = WebhookEvent {
        id: "evt_a".into(),
        kind: WebhookKind::DisputeOpened {
            dispute: "dp_1".into(),
            charge: charge_ref,
            amount: 1000,
            fee: 1500,
            at: ts(2025, 1, 10, 0, 0, 0),
        },
    };
    let closed = WebhookEvent {
        id: "evt_b".into(),
        kind: WebhookKind::DisputeClosed {
            dispute: "dp_1".into(),
            won: false,
            fee_returned: 0,
            at: ts(2025, 1, 20, 0, 0, 0),
        },
    };
    // A malformed event books nothing and does not bring the engine down.
    let bad = WebhookEvent {
        id: "evt_bad".into(),
        kind: WebhookKind::RefundCreated {
            refund: "re_bad".into(),
            charge: w.e.charges()[0].provider_ref.clone(),
            amount: -5,
            at: ts(2025, 1, 2, 0, 0, 0),
        },
    };
    assert_eq!(w.e.ingest_webhook(bad), IngestResult::Rejected);
    assert_eq!(w.balance(Account::Refunds), 0);
    assert_eq!(w.e.ingest_webhook(closed.clone()), IngestResult::Parked);
    assert_eq!(w.e.ingest_webhook(closed.clone()), IngestResult::Duplicate);
    assert_eq!(w.balance(Account::Clearing), cash);
    assert_eq!(w.e.ingest_webhook(opened.clone()), IngestResult::Applied);
    assert!(w.e.parked_webhooks().is_empty());
    assert_eq!(w.e.ingest_webhook(opened), IngestResult::Duplicate);
    assert_eq!(w.e.ingest_webhook(closed), IngestResult::Duplicate);
    assert_eq!(w.balance(Account::Clearing), cash - 2500);
    assert_eq!(w.balance(Account::DisputeHold), 0);
    assert_eq!(w.balance(Account::DisputeLosses), 1000);
    assert_eq!(w.balance(Account::DisputeFees), 1500);
    let dated: Vec<(TxKind, Timestamp)> =
        w.e.ledger(w.tenant)
            .unwrap()
            .transactions()
            .iter()
            .skip(1)
            .map(|t| (t.kind, t.at))
            .collect();
    assert_eq!(
        dated,
        [
            (TxKind::DisputeOpened, ts(2025, 1, 10, 0, 0, 0)),
            (TxKind::DisputeLost, ts(2025, 1, 20, 0, 0, 0)),
        ]
    );
    // Access for that period stops when the dispute opens and never returns.
    assert!(w.e.can_watch(m, VideoId(0), ts(2025, 1, 9, 23, 59, 59)));
    assert!(!w.e.can_watch(m, VideoId(0), ts(2025, 1, 10, 0, 0, 0)));
    assert!(!w.e.can_watch(m, VideoId(0), ts(2025, 1, 25, 0, 0, 0)));
    // A disputed charge cannot be refunded.
    let k = w.key();
    let c = w.e.charges()[0].id;
    assert!(matches!(
        w.e.refund(&mut w.p, c, Money::usd(100), ts(2025, 1, 26, 0, 0, 0), &k),
        Err(BillingError::WrongState(_))
    ));
    w.e.ledger(w.tenant).unwrap().verify().unwrap();
}

#[test]
fn dispute_won_restores_money_and_access_from_the_win() {
    let mut w = world();
    let plan = w.plan(Interval::Year, 5000, 0);
    let m = w.member(SimCard::good());
    w.subscribe(m, plan, ts(2025, 1, 1, 0, 0, 0));
    let r = w.e.charges()[0].provider_ref.clone();
    w.p.open_dispute(
        &r,
        ts(2025, 2, 1, 0, 0, 0),
        Some((ts(2025, 3, 1, 0, 0, 0), true)),
    )
    .unwrap();
    w.p.advance(ts(2025, 3, 2, 0, 0, 0));
    for ev in w.p.drain_events().into_iter().rev() {
        w.e.ingest_webhook(ev);
    }
    let cash = 5000 - (145 + 30);
    // Won, fee not returned (the simulator's default): only the fee is gone.
    assert_eq!(w.balance(Account::Clearing), cash - 1500);
    assert_eq!(w.balance(Account::DisputeHold), 0);
    assert_eq!(w.balance(Account::DisputeLosses), 0);
    assert!(w.e.can_watch(m, VideoId(0), ts(2025, 1, 31, 0, 0, 0)));
    assert!(!w.e.can_watch(m, VideoId(0), ts(2025, 2, 15, 0, 0, 0)));
    assert!(w.e.can_watch(m, VideoId(0), ts(2025, 3, 1, 0, 0, 0)));
}

#[test]
fn external_refund_webhook_is_booked_once() {
    let mut w = fee_world(1000, Rounding::Down, 0);
    let film = rental(&mut w, 999, None);
    let m = w.member(SimCard::good());
    let k = w.key();
    w.e.buy(&mut w.p, m, film, ts(2025, 1, 1, 0, 0, 0), &k)
        .unwrap();
    let c = w.e.charges()[0].clone();
    // Engine-issued refund, then the provider's own event about it: no-op.
    let k = w.key();
    w.e.refund(&mut w.p, c.id, Money::usd(100), ts(2025, 1, 2, 0, 0, 0), &k)
        .unwrap();
    let known = w.e.charges()[0].refunds[0].provider_ref.clone();
    let echo = WebhookEvent {
        id: "evt_echo".into(),
        kind: WebhookKind::RefundCreated {
            refund: known,
            charge: c.provider_ref.clone(),
            amount: 100,
            at: ts(2025, 1, 2, 0, 0, 0),
        },
    };
    assert_eq!(w.e.ingest_webhook(echo), IngestResult::Duplicate);
    assert_eq!(w.balance(Account::Refunds), 100);
    // A refund made in the provider's dashboard arrives only as an event.
    w.p.external_refund(&c.provider_ref, 899, ts(2025, 1, 3, 0, 0, 0))
        .unwrap();
    w.p.advance(ts(2025, 1, 4, 0, 0, 0));
    let evs = w.p.drain_events();
    assert_eq!(evs.len(), 1);
    // It arrives a week late; it is booked on the day it happened.
    w.advance(ts(2025, 1, 10, 0, 0, 0));
    assert_eq!(w.e.ingest_webhook(evs[0].clone()), IngestResult::Applied);
    assert_eq!(w.e.ingest_webhook(evs[0].clone()), IngestResult::Duplicate);
    assert_eq!(w.balance(Account::Refunds), 999);
    let booked = w.e.ledger(w.tenant).unwrap().transactions().last().unwrap();
    assert_eq!(
        (booked.kind, booked.at),
        (TxKind::Refund, ts(2025, 1, 3, 0, 0, 0))
    );
    // 10% of 999 rounded down = 99, all of it back after the full refund.
    assert_eq!(w.balance(Account::PlatformFees), 0);
    assert!(!w.e.can_watch(m, VideoId(7), ts(2025, 1, 3, 0, 0, 0)));
}

#[test]
fn idempotency_key_replay_is_a_no_op() {
    let mut w = world();
    let plan = w.plan(Interval::Month, 1000, 0);
    let other = w.plan(Interval::Month, 2000, 0);
    let film = rental(&mut w, 500, Some(DAY));
    let m = w.member(SimCard::good());
    let t0 = ts(2025, 1, 1, 0, 0, 0);
    let opts = SubscribeOptions::default();
    let s1 = w.e.subscribe(&mut w.p, m, plan, opts, t0, "sub-1").unwrap();
    let p1 =
        w.e.buy(&mut w.p, m, film, t0.plus_secs(5), "buy-1")
            .unwrap();
    let snapshot = serde_json::to_string(w.e.state()).unwrap();
    let attempts = w.p.charge_attempts;
    // Replays, including ones that arrive much later, return the first answer.
    assert_eq!(w.e.subscribe(&mut w.p, m, plan, opts, t0, "sub-1"), Ok(s1));
    assert_eq!(
        w.e.subscribe(&mut w.p, m, plan, opts, t0.plus_days(9), "sub-1"),
        Ok(s1)
    );
    assert_eq!(w.e.buy(&mut w.p, m, film, t0.plus_days(9), "buy-1"), Ok(p1));
    assert_eq!(serde_json::to_string(w.e.state()).unwrap(), snapshot);
    assert_eq!(w.p.charge_attempts, attempts);
    // The same key for a different command is refused.
    assert_eq!(
        w.e.subscribe(&mut w.p, m, other, opts, t0, "sub-1"),
        Err(BillingError::IdempotencyKeyReused)
    );
    // A stored failure is replayed too.
    let err =
        w.e.subscribe(&mut w.p, m, other, opts, t0.plus_secs(9), "sub-2");
    assert!(matches!(err, Err(BillingError::WrongState(_))));
    assert_eq!(
        w.e.subscribe(&mut w.p, m, other, opts, t0.plus_days(40), "sub-2"),
        err
    );
    assert_eq!(w.e.charges().len(), 2);
    // Time does not run backwards.
    assert_eq!(
        w.e.buy(&mut w.p, m, film, t0, "buy-2"),
        Err(BillingError::TimeWentBackwards)
    );
}

/// Retry once after 2 days, then `Unpaid`. Unpaid periods are void. Paying
/// the old invoice later settles the debt and, because the member is by then
/// in a void period, starts a new cycle at that instant.
#[test]
fn unpaid_then_paid_later_restarts_the_cycle() {
    let mut w = fee_world(0, Rounding::HalfUp, 0);
    let plan = w.plan(Interval::Month, 1000, 0);
    let card = SimCard {
        expires_at: Some(ts(2025, 1, 20, 0, 0, 0)),
        decline_windows: vec![],
    };
    let m = w.member(card);
    let s = w.subscribe(m, plan, ts(2025, 1, 1, 0, 0, 0));
    w.advance(ts(2025, 2, 4, 0, 0, 0));
    assert_eq!(
        w.e.subscription(s).unwrap().status,
        SubscriptionStatus::Unpaid
    );
    w.advance(ts(2025, 3, 10, 0, 0, 0));
    let statuses: Vec<InvoiceStatus> = w.invoices(m).iter().map(|i| i.status).collect();
    assert_eq!(
        statuses,
        [
            InvoiceStatus::Paid,
            InvoiceStatus::Open,
            InvoiceStatus::Void
        ]
    );
    assert!(!w.e.can_watch(m, VideoId(0), ts(2025, 2, 10, 0, 0, 0)));
    w.set_card(m, SimCard::good());
    let open = w.e.subscription(s).unwrap().open_invoice.unwrap();
    let k = w.key();
    w.e.pay_invoice(&mut w.p, open, ts(2025, 3, 10, 6, 0, 0), &k)
        .unwrap();
    let sub = w.e.subscription(s).unwrap();
    assert_eq!(sub.status, SubscriptionStatus::Active);
    assert_eq!(sub.current_end, ts(2025, 4, 10, 6, 0, 0));
    assert_eq!(
        w.charged(m),
        list(&[
            ("2025-01-01T00:00:00Z", 1000),
            ("2025-03-10T06:00:00Z", 1000), // the February debt
            ("2025-03-10T06:00:00Z", 1000), // the new cycle
        ])
    );
    // The debt bought no access (its period is over); the new cycle does.
    assert!(!w.e.can_watch(m, VideoId(0), ts(2025, 3, 10, 5, 59, 59)));
    assert!(w.e.can_watch(m, VideoId(0), ts(2025, 3, 10, 6, 0, 0)));
}

#[test]
fn declined_signup_leaves_no_subscription_and_gives_credit_back() {
    let mut w = world();
    let yearly = w.plan(Interval::Year, 12_000, 0);
    let monthly = w.plan(Interval::Month, 1000, 0);
    let big = w.plan(Interval::Month, 9000, 0);
    let m = w.member(SimCard::good());
    let s = w.subscribe(m, yearly, ts(2025, 1, 1, 0, 0, 0));
    w.change_plan(s, monthly, ts(2025, 7, 2, 12, 0, 0)); // 50.00 credit, see case 10
    w.cancel(s, CancelMode::Immediately, ts(2025, 7, 3, 0, 0, 0));
    assert_eq!(w.e.member(m).unwrap().credit_balance, 5000);
    w.set_card(m, SimCard::always_declines());
    let k = w.key();
    let r = w.e.subscribe(
        &mut w.p,
        m,
        big,
        SubscribeOptions::default(),
        ts(2025, 7, 4, 0, 0, 0),
        &k,
    );
    assert!(matches!(r, Err(BillingError::PaymentFailed { .. })));
    let last = *w.invoices(m).last().unwrap();
    assert_eq!(
        (last.total, last.credit_applied, last.amount_due),
        (9000, 5000, 4000)
    );
    assert_eq!(last.status, InvoiceStatus::Void);
    assert_eq!(w.e.member(m).unwrap().credit_balance, 5000);
    assert!(!w.e.latest_subscription(m).unwrap().is_live());
    assert!(!w.e.can_watch(m, VideoId(0), ts(2025, 7, 4, 0, 0, 1)));
    // The credit pays a cheaper plan outright: no card needed.
    let k = w.key();
    w.e.subscribe(
        &mut w.p,
        m,
        monthly,
        SubscribeOptions::default(),
        ts(2025, 7, 5, 0, 0, 0),
        &k,
    )
    .unwrap();
    assert_eq!(w.e.member(m).unwrap().credit_balance, 4000);
    assert_eq!(w.balance(Account::CustomerCredit), -4000);
    assert!(w.e.can_watch(m, VideoId(0), ts(2025, 7, 5, 0, 0, 0)));
}

/// Price changes: 10.00 at first; 12.00 from 1 March for new sign-ups only;
/// 15.00 from 1 May for everyone.
#[test]
fn price_changes_and_grandfathering() {
    let mut w = world();
    let plan = w.plan(Interval::Month, 1000, 0);
    w.e.set_plan_price(plan, Money::usd(1200), ts(2025, 3, 1, 0, 0, 0), false)
        .unwrap();
    w.e.set_plan_price(plan, Money::usd(1500), ts(2025, 5, 1, 0, 0, 0), true)
        .unwrap();
    assert_eq!(
        w.e.set_plan_price(
            plan,
            Money::new(1500, Currency::Eur),
            ts(2025, 6, 1, 0, 0, 0),
            true
        ),
        Err(BillingError::CurrencyMismatch)
    );
    let old = w.member(SimCard::good());
    let new = w.member(SimCard::good());
    w.subscribe(old, plan, ts(2025, 1, 15, 0, 0, 0));
    w.subscribe(new, plan, ts(2025, 3, 20, 0, 0, 0));
    w.advance(ts(2025, 6, 1, 0, 0, 0));
    let totals = |m| w.billed(m).iter().map(|b| b.1).collect::<Vec<_>>();
    assert_eq!(totals(old), [1000, 1000, 1000, 1000, 1500]);
    assert_eq!(totals(new), [1200, 1200, 1500]);
}

/// Fixed platform fee on the 1st of each month after creation (tenant created
/// 1 Dec 2023): 1 Jan, 1 Feb, 1 Mar 2024 by 15 March = 3 * 29.00. Payouts
/// cannot exceed the balance.
#[test]
fn monthly_platform_fee_and_payouts() {
    let mut w = fee_world(500, Rounding::HalfEven, 2900);
    let plan = w.plan(Interval::Year, 100_050, 0);
    let m = w.member(SimCard::good());
    w.subscribe(m, plan, ts(2024, 1, 10, 0, 0, 0));
    w.advance(ts(2024, 3, 15, 0, 0, 0));
    // 5% of 1000.50 = 50.025 -> half-even -> 50.02. Processor: 2901.45 -> 2901 + 30.
    let charge = &w.e.charges()[0];
    assert_eq!((charge.platform_fee, charge.processor_fee), (5002, 2931));
    assert_eq!(w.balance(Account::PlatformFees), 5002 + 3 * 2900);
    let cash = 100_050 - 5002 - 2931 - 3 * 2900;
    assert_eq!(w.balance(Account::Clearing), cash);
    let k = w.key();
    assert!(matches!(
        w.e.payout(
            &mut w.p,
            w.tenant,
            Money::usd(cash + 1),
            ts(2024, 3, 15, 0, 0, 0),
            &k
        ),
        Err(BillingError::Invalid(_))
    ));
    let k = w.key();
    w.e.payout(
        &mut w.p,
        w.tenant,
        Money::usd(cash),
        ts(2024, 3, 15, 0, 0, 0),
        &k,
    )
    .unwrap();
    assert_eq!(w.balance(Account::Clearing), 0);
    assert_eq!(w.balance(Account::PaidOut), cash);
    w.e.ledger(w.tenant).unwrap().verify().unwrap();
}

#[test]
fn state_survives_serialisation_mid_dunning() {
    let mut w = world();
    let plan = w.plan(Interval::Month, 1000, 0);
    let card = SimCard {
        expires_at: None,
        decline_windows: vec![(ts(2025, 2, 20, 0, 0, 0), ts(2025, 3, 8, 0, 0, 0))],
    };
    let m = w.member(card);
    w.subscribe(m, plan, ts(2025, 2, 1, 0, 0, 0));
    w.advance(ts(2025, 3, 5, 0, 0, 0));
    let json = serde_json::to_string(w.e.state()).unwrap();
    let mut restored = Engine::from_state(serde_json::from_str(&json).unwrap());
    assert_eq!(restored.state(), w.e.state());
    let mut p2: SimProvider = serde_json::from_str(&serde_json::to_string(&w.p).unwrap()).unwrap();
    w.advance(ts(2025, 6, 1, 0, 0, 0));
    restored.advance_to(&mut p2, ts(2025, 6, 1, 0, 0, 0));
    assert_eq!(restored.state(), w.e.state());
    assert_eq!(w.charged(m).len(), 5);
}

#[test]
fn a_member_without_a_card_is_declined_not_broken() {
    let mut w = world();
    let plan = w.plan(Interval::Month, 1000, 7);
    let m = w.e.create_member(&mut w.p, w.tenant, "cardless").unwrap();
    let s = w.subscribe(m, plan, ts(2025, 1, 1, 0, 0, 0));
    w.advance(ts(2025, 1, 9, 0, 0, 0));
    assert_eq!(
        w.e.subscription(s).unwrap().status,
        SubscriptionStatus::PastDue
    );
    let inv = w.e.subscription(s).unwrap().open_invoice.unwrap();
    assert_eq!(
        w.e.invoice(inv).unwrap().attempts[0].code.as_deref(),
        Some("no_payment_method")
    );
    // Unknown payment-method tokens are a provider error, not a panic.
    let bad = PaymentMethodInput {
        token: "pm_nope".into(),
    };
    assert!(matches!(
        w.e.attach_payment_method(&mut w.p, m, &bad),
        Err(BillingError::Provider(_))
    ));
}
