//! Hand-checked cases. Every expected number below was worked out by hand
//! from the rule quoted next to it, not copied from the engine's output.
//!
//! The Stripe pages cited were opened on 2026-12-22 (as `<url>.md`) and the
//! quoted sentences are from them. Where a case rests on a rule Stripe does
//! not spell out, the comment says "ASSUMED".

mod common;
use common::*;
use studio_billing::*;

const MONTH: Interval = Interval::Month;
const YEAR: Interval = Interval::Year;

/// Case 1. https://docs.stripe.com/billing/subscriptions/billing-cycle
/// "A monthly subscription with a billing cycle anchor date of January 31
/// bills the last day of the month closest to the anchor date, so February 28
/// (or February 29 in a leap year), then March 31, April 30, and so on."
#[test]
fn case01_anchor_31_non_leap_year() {
    let mut w = world();
    let plan = w.plan(MONTH, 1000, 0);
    let m = w.member(SimCard::good());
    w.subscribe(m, plan, ts(2025, 1, 31, 10, 0, 0));
    w.advance(ts(2025, 6, 1, 0, 0, 0));
    assert_eq!(
        w.charged(m),
        list(&[
            ("2025-01-31T10:00:00Z", 1000),
            ("2025-02-28T10:00:00Z", 1000),
            ("2025-03-31T10:00:00Z", 1000),
            ("2025-04-30T10:00:00Z", 1000),
            ("2025-05-31T10:00:00Z", 1000),
        ])
    );
}

/// Case 2. Same page, the leap-year branch of the same sentence.
#[test]
fn case02_anchor_31_leap_year() {
    let mut w = world();
    let plan = w.plan(MONTH, 1000, 0);
    let m = w.member(SimCard::good());
    w.subscribe(m, plan, ts(2024, 1, 31, 23, 59, 59));
    w.advance(ts(2024, 4, 1, 0, 0, 0));
    assert_eq!(
        w.charged(m),
        list(&[
            ("2024-01-31T23:59:59Z", 1000),
            ("2024-02-29T23:59:59Z", 1000),
            ("2024-03-31T23:59:59Z", 1000),
        ])
    );
}

/// Case 3. Same rule for the 30th and the 29th: the anchor "sets ... the day
/// of month for month and year intervals", so a short month clamps and the
/// next month returns to the anchor day (30th -> Feb 28 -> Mar 30).
#[test]
fn case03_anchor_30_and_29() {
    let mut w = world();
    let plan = w.plan(MONTH, 500, 0);
    let a = w.member(SimCard::good());
    let b = w.member(SimCard::good());
    w.subscribe(b, plan, ts(2025, 1, 29, 0, 0, 0));
    w.subscribe(a, plan, ts(2025, 1, 30, 0, 0, 0));
    w.advance(ts(2025, 4, 1, 0, 0, 0));
    let days = |m| -> Vec<String> {
        w.charged(m)
            .into_iter()
            .map(|c| c.0[..10].to_string())
            .collect()
    };
    assert_eq!(days(a), ["2025-01-30", "2025-02-28", "2025-03-30"]);
    assert_eq!(days(b), ["2025-01-29", "2025-02-28", "2025-03-29"]);
}

/// Case 4. Yearly plan started on leap day. The anchor fixes "the day of month
/// for month and year intervals, and the month of year for year intervals":
/// 29 February clamps to 28 February in common years and returns in 2028.
#[test]
fn case04_yearly_on_leap_day() {
    let mut w = world();
    let plan = w.plan(YEAR, 9900, 0);
    let m = w.member(SimCard::good());
    w.subscribe(m, plan, ts(2024, 2, 29, 8, 30, 0));
    w.advance(ts(2028, 3, 1, 0, 0, 0));
    assert_eq!(
        w.charged(m),
        list(&[
            ("2024-02-29T08:30:00Z", 9900),
            ("2025-02-28T08:30:00Z", 9900),
            ("2026-02-28T08:30:00Z", 9900),
            ("2027-02-28T08:30:00Z", 9900),
            ("2028-02-29T08:30:00Z", 9900),
        ])
    );
}

/// Case 5. https://docs.stripe.com/billing/subscriptions/trials/free-trials
/// "An immediate invoice is still created, but the amount is 0"; "When the
/// trial ends ... we generate an invoice ... A new billing period also begins
/// for the customer when the trial ends." The billing-cycle page: the anchor's
/// "default value is either the subscription creation date or the trial end
/// date". 7-day trial from 31 January -> first charge 7 February, then the
/// 7th of each month. (Stripe waits about an hour before attempting the
/// charge; the engine charges at the instant the invoice is created.)
#[test]
fn case05_trial_moves_the_anchor() {
    let mut w = world();
    let plan = w.plan(MONTH, 1999, 7);
    let m = w.member(SimCard::good());
    w.subscribe(m, plan, ts(2025, 1, 31, 18, 0, 0));
    w.advance(ts(2025, 4, 1, 0, 0, 0));
    assert_eq!(
        w.billed(m),
        list(&[
            ("2025-01-31T18:00:00Z", 0),
            ("2025-02-07T18:00:00Z", 1999),
            ("2025-03-07T18:00:00Z", 1999),
        ])
    );
    assert_eq!(w.charged(m).len(), 2);
}

/// Case 6. https://docs.stripe.com/billing/subscriptions/prorations
/// "If a customer upgrades from a 10 USD monthly plan to a 20 USD option
/// halfway through the billing period, the customer is billed an additional
/// 5 USD": unused time on 10 USD = -5 USD, remaining time on 20 USD = +10 USD.
/// "positive prorations aren't immediately billed": they ride on the next
/// invoice, which is 20.00 + 10.00 - 5.00 = 25.00.
/// April has 30 days, so 16 April 00:00 is exactly halfway.
#[test]
fn case06_upgrade_halfway() {
    let mut w = world();
    let ten = w.plan(MONTH, 1000, 0);
    let twenty = w.plan(MONTH, 2000, 0);
    let m = w.member(SimCard::good());
    let s = w.subscribe(m, ten, ts(2025, 4, 1, 0, 0, 0));
    w.change_plan(s, twenty, ts(2025, 4, 16, 0, 0, 0));
    w.advance(ts(2025, 4, 30, 0, 0, 0));
    assert_eq!(w.billed(m), list(&[("2025-04-01T00:00:00Z", 1000)]));
    let pending: Vec<i64> =
        w.e.subscription(s)
            .unwrap()
            .pending_items
            .iter()
            .map(|i| i.amount)
            .collect();
    assert_eq!(pending, [-500, 1000]);
    w.advance(ts(2025, 5, 1, 0, 0, 0));
    assert_eq!(
        w.billed(m),
        list(&[
            ("2025-04-01T00:00:00Z", 1000),
            ("2025-05-01T00:00:00Z", 2500)
        ])
    );
}

/// Case 7. Same page, "Calculation logic with no prorations", classic mode:
/// on 21 April of a month that started 1 April "the latest invoice credits a
/// third of the month for 20 USD (-6.67 USD) ... It also debits a third of
/// the month for 10 USD (3.33 USD)", total -334. So thirds round to the
/// nearest cent (666.67 -> 667, 333.33 -> 333). The next invoice is
/// 10.00 - 3.34 = 6.66.
#[test]
fn case07_downgrade_two_thirds_through() {
    let mut w = world();
    let twenty = w.plan(MONTH, 2000, 0);
    let ten = w.plan(MONTH, 1000, 0);
    let m = w.member(SimCard::good());
    let s = w.subscribe(m, twenty, ts(2025, 4, 1, 0, 0, 0));
    w.change_plan(s, ten, ts(2025, 4, 21, 0, 0, 0));
    let pending: Vec<i64> =
        w.e.subscription(s)
            .unwrap()
            .pending_items
            .iter()
            .map(|i| i.amount)
            .collect();
    assert_eq!(pending, [-667, 333]);
    w.advance(ts(2025, 5, 1, 0, 0, 0));
    assert_eq!(
        w.billed(m).last().unwrap(),
        &("2025-05-01T00:00:00Z".to_string(), 666)
    );
}

/// Case 8. Same page: "By default, Stripe calculates prorations down to the
/// second." March has 31 days = 2,678,400 s. Switching 30 USD -> 60 USD at
/// 11 March 06:00:01 leaves 2,678,400 - 885,601 = 1,792,799 s.
/// credit = 3000 * 1792799 / 2678400 = 2008.06 -> 2008
/// debit  = 6000 * 1792799 / 2678400 = 4016.13 -> 4016
/// next invoice = 6000 + 4016 - 2008 = 8008.
#[test]
fn case08_proration_to_the_second() {
    let mut w = world();
    let a = w.plan(MONTH, 3000, 0);
    let b = w.plan(MONTH, 6000, 0);
    let m = w.member(SimCard::good());
    let s = w.subscribe(m, a, ts(2025, 3, 1, 0, 0, 0));
    w.change_plan(s, b, ts(2025, 3, 11, 6, 0, 1));
    w.advance(ts(2025, 4, 1, 0, 0, 0));
    assert_eq!(
        w.billed(m).last().unwrap(),
        &("2025-04-01T00:00:00Z".to_string(), 8008)
    );
}

/// Case 9. https://docs.stripe.com/billing/subscriptions/billing-cycle
/// "The billing_cycle_anchor resets to the current time when switching to a
/// price with a different recurring.interval." The change is invoiced at
/// once: credit for the unused half of the 10 USD month (-5.00) plus a full
/// year at 100 USD = 95.00, and the next renewal is one year after the switch.
#[test]
fn case09_monthly_to_yearly_resets_anchor() {
    let mut w = world();
    let monthly = w.plan(MONTH, 1000, 0);
    let yearly = w.plan(YEAR, 10_000, 0);
    let m = w.member(SimCard::good());
    let s = w.subscribe(m, monthly, ts(2025, 4, 1, 0, 0, 0));
    w.change_plan(s, yearly, ts(2025, 4, 16, 0, 0, 0));
    w.advance(ts(2026, 4, 17, 0, 0, 0));
    assert_eq!(
        w.billed(m),
        list(&[
            ("2025-04-01T00:00:00Z", 1000),
            ("2025-04-16T00:00:00Z", 9500),
            ("2026-04-16T00:00:00Z", 10_000),
        ])
    );
}

/// Case 10. https://docs.stripe.com/billing/customer/balance — a negative
/// invoice total is not refunded ("Negative prorations aren't automatically
/// refunded", prorations page); it becomes customer credit that pays the next
/// invoices. Yearly 120 USD from 1 Jan 2025 (365 days); switch to monthly
/// 10 USD at 2 July 12:00, exactly half-way (15,768,000 of 31,536,000 s):
/// credit -60.00 + first month 10.00 = -50.00 -> 50.00 of credit, which
/// covers the next five monthly invoices; the sixth is charged in full.
#[test]
fn case10_downgrade_credit_carries_forward() {
    let mut w = world();
    let yearly = w.plan(YEAR, 12_000, 0);
    let monthly = w.plan(MONTH, 1000, 0);
    let m = w.member(SimCard::good());
    let s = w.subscribe(m, yearly, ts(2025, 1, 1, 0, 0, 0));
    w.change_plan(s, monthly, ts(2025, 7, 2, 12, 0, 0));
    assert_eq!(w.e.member(m).unwrap().credit_balance, 5000);
    w.advance(ts(2026, 1, 3, 0, 0, 0));
    assert_eq!(
        w.charged(m),
        list(&[
            ("2025-01-01T00:00:00Z", 12_000),
            ("2026-01-02T12:00:00Z", 1000)
        ])
    );
    let dues: Vec<i64> = w.invoices(m).iter().map(|i| i.amount_due).collect();
    assert_eq!(dues, [12_000, 0, 0, 0, 0, 0, 0, 1000]);
    assert_eq!(w.e.member(m).unwrap().credit_balance, 0);
    assert_eq!(w.balance(Account::CustomerCredit), 0);
    // Revenue recognised = 12000 - 5000 + 5 * 1000 + 1000 = 13000 = cash in.
    assert_eq!(w.balance(Account::SubscriptionRevenue), -13_000);
}

/// Case 11. https://docs.stripe.com/billing/subscriptions/coupons
/// "a coupon for 50% off with duration_in_months=4 applies to all invoices in
/// the 4-month period starting when the coupon is first applied. In a monthly
/// subscription, the coupon applies to the first 4 invoices."
/// 25% for 3 months on 19.99: 1999 * 0.25 = 499.75 -> 500 off (ASSUMED:
/// half-up to the cent) for the first three invoices; the fourth, created
/// exactly three months after the start, is full price.
#[test]
fn case11_repeating_percent_coupon() {
    let mut w = world();
    let plan = w.plan(MONTH, 1999, 0);
    let c = w.coupon(
        CouponKind::Percent { bps: 2500 },
        CouponDuration::Repeating { months: 3 },
    );
    let m = w.member(SimCard::good());
    w.subscribe_with(m, plan, c, ts(2025, 1, 15, 9, 0, 0));
    w.advance(ts(2025, 5, 1, 0, 0, 0));
    let totals: Vec<i64> = w.billed(m).iter().map(|b| b.1).collect();
    assert_eq!(totals, [1499, 1499, 1499, 1999]);
}

/// Case 12. Same page: "Duration defaults to once, which applies only to the
/// first invoice." 3 USD off once on a 10 USD plan: 7.00, then 10.00.
#[test]
fn case12_once_coupon() {
    let mut w = world();
    let plan = w.plan(MONTH, 1000, 0);
    let c = w.coupon(CouponKind::Fixed { amount: 300 }, CouponDuration::Once);
    let m = w.member(SimCard::good());
    w.subscribe_with(m, plan, c, ts(2025, 1, 15, 9, 0, 0));
    w.advance(ts(2025, 3, 1, 0, 0, 0));
    let totals: Vec<i64> = w.billed(m).iter().map(|b| b.1).collect();
    assert_eq!(totals, [700, 1000]);
}

/// Case 13. Same page: `amount_off` is "the amount that is taken off the
/// subtotal". ASSUMED: an amount larger than the price takes the invoice to
/// zero, never below, and nothing carries over. 25 USD off forever on 10 USD:
/// every invoice is 0, paid without a charge, and the member is entitled.
#[test]
fn case13_fixed_coupon_larger_than_price() {
    let mut w = world();
    let plan = w.plan(MONTH, 1000, 0);
    let c = w.coupon(CouponKind::Fixed { amount: 2500 }, CouponDuration::Forever);
    let m = w.member(SimCard::always_declines());
    w.subscribe_with(m, plan, c, ts(2025, 1, 15, 9, 0, 0));
    w.advance(ts(2025, 3, 1, 0, 0, 0));
    assert_eq!(w.billed(m).iter().map(|b| b.1).collect::<Vec<_>>(), [0, 0]);
    assert!(w.charged(m).is_empty());
    assert!(w.e.can_watch(m, VideoId(1), ts(2025, 2, 20, 0, 0, 0)));
    assert_eq!(w.e.member(m).unwrap().credit_balance, 0);
}

/// Case 14. https://docs.stripe.com/billing/subscriptions/prorations
/// "When calculating proration credits or debits, Stripe uses the
/// subscription's discounted price, not the original price. However, no
/// additional discounts are applied to the proration line items themselves".
/// 50% forever, 10 -> 20 USD halfway: credit = half of 5.00 = -2.50, debit =
/// half of 10.00 = +5.00. Next invoice: 20.00 - 50% = 10.00, plus 2.50 of
/// prorations that are not discounted again = 12.50.
#[test]
fn case14_proration_uses_discounted_price() {
    let mut w = world();
    let ten = w.plan(MONTH, 1000, 0);
    let twenty = w.plan(MONTH, 2000, 0);
    let c = w.coupon(CouponKind::Percent { bps: 5000 }, CouponDuration::Forever);
    let m = w.member(SimCard::good());
    let s = w.subscribe_with(m, ten, c, ts(2025, 4, 1, 0, 0, 0));
    w.change_plan(s, twenty, ts(2025, 4, 16, 0, 0, 0));
    w.advance(ts(2025, 5, 1, 0, 0, 0));
    assert_eq!(
        w.billed(m).iter().map(|b| b.1).collect::<Vec<_>>(),
        [500, 1250]
    );
}

/// Case 15. https://docs.stripe.com/billing/subscriptions/cancel
/// "If you set the subscription to cancel at period end, any pending
/// prorations are left in place and still collected at the end of the
/// period." Upgrade halfway (+5.00 net pending), then cancel at period end:
/// no renewal, one final invoice of 5.00 at the period end, access until then.
#[test]
fn case15_cancel_at_period_end_collects_pending_prorations() {
    let mut w = world();
    let ten = w.plan(MONTH, 1000, 0);
    let twenty = w.plan(MONTH, 2000, 0);
    let m = w.member(SimCard::good());
    let s = w.subscribe(m, ten, ts(2025, 4, 1, 0, 0, 0));
    w.change_plan(s, twenty, ts(2025, 4, 16, 0, 0, 0));
    w.cancel(s, CancelMode::AtPeriodEnd, ts(2025, 4, 20, 0, 0, 0));
    assert!(w.e.can_watch(m, VideoId(0), ts(2025, 4, 30, 23, 59, 59)));
    w.advance(ts(2025, 7, 1, 0, 0, 0));
    assert_eq!(
        w.billed(m),
        list(&[
            ("2025-04-01T00:00:00Z", 1000),
            ("2025-05-01T00:00:00Z", 500)
        ])
    );
    assert_eq!(
        w.e.subscription(s).unwrap().status,
        SubscriptionStatus::Canceled
    );
    assert!(!w.e.can_watch(m, VideoId(0), ts(2025, 5, 1, 0, 0, 0)));
}

/// Case 16. Same page: "By default, cancellation takes effect immediately";
/// "Cancel the subscription immediately without prorating: The subscription
/// cancels immediately without any prorating"; and for pending items, "If you
/// cancel the subscription before the end of the period, invoice items remain
/// and won't be processed". So: no refund, no credit, nothing more billed,
/// access ends at that second. (The engine drops the pending items.)
#[test]
fn case16_cancel_immediately() {
    let mut w = world();
    let ten = w.plan(MONTH, 1000, 0);
    let twenty = w.plan(MONTH, 2000, 0);
    let m = w.member(SimCard::good());
    let s = w.subscribe(m, ten, ts(2025, 4, 1, 0, 0, 0));
    w.change_plan(s, twenty, ts(2025, 4, 16, 0, 0, 0));
    w.cancel(s, CancelMode::Immediately, ts(2025, 4, 20, 0, 0, 0));
    assert!(w.e.can_watch(m, VideoId(0), ts(2025, 4, 19, 23, 59, 59)));
    assert!(!w.e.can_watch(m, VideoId(0), ts(2025, 4, 20, 0, 0, 0)));
    w.advance(ts(2025, 7, 1, 0, 0, 0));
    assert_eq!(w.billed(m), list(&[("2025-04-01T00:00:00Z", 1000)]));
    assert_eq!(w.e.member(m).unwrap().credit_balance, 0);
    assert_eq!(w.balance(Account::Refunds), 0);
}

/// Case 17. https://docs.stripe.com/billing/revenue-recovery/smart-retries
/// "You can configure up to three retries, each with a specific number of
/// days after the previous attempt." With 3, 5, 7: attempts on 1, 4, 9 and
/// 16 March. A card that recovers on 8 March pays on the 9 March retry; the
/// cycle is untouched (next invoice 1 April) and there is no access between
/// 1 and 9 March.
#[test]
fn case17_dunning_recovers_on_second_retry() {
    let mut w = world();
    let plan = w.plan(MONTH, 1000, 0);
    let card = SimCard {
        expires_at: None,
        decline_windows: vec![(ts(2025, 2, 20, 0, 0, 0), ts(2025, 3, 8, 0, 0, 0))],
    };
    let m = w.member(card);
    let s = w.subscribe(m, plan, ts(2025, 2, 1, 0, 0, 0));
    w.advance(ts(2025, 3, 5, 0, 0, 0));
    assert_eq!(
        w.e.subscription(s).unwrap().status,
        SubscriptionStatus::PastDue
    );
    assert!(!w.e.can_watch(m, VideoId(0), ts(2025, 3, 4, 0, 0, 0)));
    w.advance(ts(2025, 4, 2, 0, 0, 0));
    let march = w.invoices(m)[1];
    let attempts: Vec<(String, bool)> = march
        .attempts
        .iter()
        .map(|a| (a.at.iso(), a.succeeded))
        .collect();
    assert_eq!(
        attempts,
        [
            ("2025-03-01T00:00:00Z".to_string(), false),
            ("2025-03-04T00:00:00Z".to_string(), false),
            ("2025-03-09T00:00:00Z".to_string(), true),
        ]
    );
    assert_eq!(
        w.charged(m),
        list(&[
            ("2025-02-01T00:00:00Z", 1000),
            ("2025-03-09T00:00:00Z", 1000),
            ("2025-04-01T00:00:00Z", 1000),
        ])
    );
    assert!(!w.e.can_watch(m, VideoId(0), ts(2025, 3, 8, 23, 59, 59)));
    assert!(w.e.can_watch(m, VideoId(0), ts(2025, 3, 9, 0, 0, 0)));
}

/// Case 18. Same page, the table of end states: "Cancel the subscription |
/// The subscription changes to canceled after the maximum number of days
/// defined in the retry schedule." All four attempts (1, 4, 9, 16 March)
/// fail: canceled on 16 March, nothing collected, invoice written off.
#[test]
fn case18_dunning_exhausted_cancels() {
    let mut w = world();
    let plan = w.plan(MONTH, 1000, 0);
    let card = SimCard {
        expires_at: Some(ts(2025, 2, 15, 0, 0, 0)),
        decline_windows: vec![],
    };
    let m = w.member(card);
    let s = w.subscribe(m, plan, ts(2025, 2, 1, 0, 0, 0));
    w.advance(ts(2025, 6, 1, 0, 0, 0));
    let sub = w.e.subscription(s).unwrap();
    assert_eq!(sub.status, SubscriptionStatus::Canceled);
    assert_eq!(sub.ended_at, Some(ts(2025, 3, 16, 0, 0, 0)));
    let march = w.invoices(m)[1];
    assert_eq!(march.status, InvoiceStatus::Uncollectible);
    assert_eq!(march.attempts.len(), 4);
    assert_eq!(w.charged(m), list(&[("2025-02-01T00:00:00Z", 1000)]));
    assert_eq!(w.invoices(m).len(), 2);
}

/// Case 19. The import rule (ours; on Stripe it is `billing_cycle_anchor` in
/// the future with `proration_behavior=none`, which per the billing-cycle
/// page makes "the initial period up to the first full invoice date free" and
/// "doesn't generate an invoice at all until the first billing period").
/// A subscription billed on the 31st elsewhere, next renewal 28 Feb 2025
/// 09:00, imported on 10 January: no charge at import, access meanwhile,
/// first charge exactly on 28 Feb 09:00, then 31 March, 30 April.
#[test]
fn case19_imported_subscription_follows_its_old_anchor() {
    let mut w = world();
    let plan = w.plan(MONTH, 1500, 0);
    let m = w.member(SimCard::good());
    let k = w.key();
    let opts = ImportOptions {
        next_renewal_at: ts(2025, 2, 28, 9, 0, 0),
        anchor_day: Some(31),
        coupon: None,
    };
    w.e.import_subscription(&mut w.p, m, plan, opts, ts(2025, 1, 10, 12, 0, 0), &k)
        .unwrap();
    assert!(w.billed(m).is_empty());
    assert!(w.e.can_watch(m, VideoId(0), ts(2025, 2, 1, 0, 0, 0)));
    w.advance(ts(2025, 5, 1, 0, 0, 0));
    assert_eq!(
        w.charged(m),
        list(&[
            ("2025-02-28T09:00:00Z", 1500),
            ("2025-03-31T09:00:00Z", 1500),
            ("2025-04-30T09:00:00Z", 1500),
        ])
    );
}

/// Case 20. https://docs.stripe.com/billing/subscriptions/pause-payment
/// With `pause_collection[behavior]=void`, "invoices continue to generate,
/// but Stripe doesn't collect payment" and they "are voided. No record of
/// charges is created for these periods." Paused on 10 April: the 1 May and
/// 1 June invoices are void. Resumed on 20 June inside a void period: OUR
/// RULE (not Stripe's default) starts a new cycle then and there, charged in
/// full, anchored on the 20th. Our rule also withholds access in void
/// periods, where Stripe leaves that to the merchant.
#[test]
fn case20_pause_voids_invoices_and_resume_restarts() {
    let mut w = world();
    let plan = w.plan(MONTH, 1000, 0);
    let m = w.member(SimCard::good());
    let s = w.subscribe(m, plan, ts(2025, 4, 1, 0, 0, 0));
    let k = w.key();
    w.e.pause(&mut w.p, s, ts(2025, 4, 10, 0, 0, 0), &k)
        .unwrap();
    assert!(w.e.can_watch(m, VideoId(0), ts(2025, 4, 30, 0, 0, 0)));
    let k = w.key();
    w.e.resume(&mut w.p, s, ts(2025, 6, 20, 0, 0, 0), &k)
        .unwrap();
    w.advance(ts(2025, 7, 21, 0, 0, 0));
    let seen: Vec<(String, InvoiceStatus)> = w
        .invoices(m)
        .iter()
        .map(|i| (i.created_at.iso()[..10].to_string(), i.status))
        .collect();
    assert_eq!(
        seen,
        [
            ("2025-04-01".to_string(), InvoiceStatus::Paid),
            ("2025-05-01".to_string(), InvoiceStatus::Void),
            ("2025-06-01".to_string(), InvoiceStatus::Void),
            ("2025-06-20".to_string(), InvoiceStatus::Paid),
            ("2025-07-20".to_string(), InvoiceStatus::Paid),
        ]
    );
    assert_eq!(w.charged(m).len(), 3);
    assert!(!w.e.can_watch(m, VideoId(0), ts(2025, 5, 15, 0, 0, 0)));
    assert!(!w.e.can_watch(m, VideoId(0), ts(2025, 6, 19, 23, 59, 59)));
    assert!(w.e.can_watch(m, VideoId(0), ts(2025, 6, 20, 0, 0, 0)));
}

/// Case 21. Coupons page: "In a yearly subscription, the 50% discount applies
/// to the entire year if the subscription renews within the 4-month window."
/// So a 4-month 50% coupon halves the first yearly invoice and not the second.
#[test]
fn case21_repeating_coupon_on_yearly_plan() {
    let mut w = world();
    let plan = w.plan(YEAR, 9999, 0);
    let c = w.coupon(
        CouponKind::Percent { bps: 5000 },
        CouponDuration::Repeating { months: 4 },
    );
    let m = w.member(SimCard::good());
    w.subscribe_with(m, plan, c, ts(2025, 3, 1, 0, 0, 0));
    w.advance(ts(2026, 3, 2, 0, 0, 0));
    // 9999 / 2 = 4999.5 -> 5000 off (ASSUMED half-up) -> 4999.
    assert_eq!(
        w.billed(m).iter().map(|b| b.1).collect::<Vec<_>>(),
        [4999, 9999]
    );
}

/// Case 22. Trial cancelled before it ends: free-trials page, the trial
/// invoice is 0 and nothing else is ever invoiced.
#[test]
fn case22_cancel_during_trial_never_charges() {
    let mut w = world();
    let plan = w.plan(MONTH, 1000, 14);
    let m = w.member(SimCard::good());
    let s = w.subscribe(m, plan, ts(2025, 1, 1, 0, 0, 0));
    w.cancel(s, CancelMode::AtPeriodEnd, ts(2025, 1, 5, 0, 0, 0));
    w.advance(ts(2025, 3, 1, 0, 0, 0));
    assert_eq!(w.billed(m), list(&[("2025-01-01T00:00:00Z", 0)]));
    assert!(w.charged(m).is_empty());
    assert!(w.e.can_watch(m, VideoId(0), ts(2025, 1, 14, 23, 59, 59)));
    assert!(!w.e.can_watch(m, VideoId(0), ts(2025, 1, 15, 0, 0, 0)));
}
