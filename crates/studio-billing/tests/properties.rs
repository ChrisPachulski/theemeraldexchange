//! Property tests. Each case is a freshly generated scenario (a few dozen
//! accounts over 14 months, with everything the generator can throw at the
//! engine), played through the engine and the simulated provider.

mod common;
use common::*;
use proptest::prelude::*;
use std::collections::{BTreeMap, BTreeSet};
use studio_billing::provider::{WebhookEvent, WebhookKind};
use studio_billing::scenario::{GenParams, RunOptions, RunOutput, Scenario, generate, run};
use studio_billing::time::{add_months, days_in_month};
use studio_billing::*;

fn scenario(seed: u64) -> Scenario {
    generate(GenParams {
        seed,
        accounts: 48,
        tenants: 3,
        months: 14,
    })
}

fn opts() -> RunOptions {
    RunOptions::default()
}

/// Everything about a run that must not depend on delivery: what the oracle
/// compares, plus every ledger posting (without its sequence number).
fn canonical(out: &RunOutput) -> (String, Vec<Vec<String>>) {
    let results = serde_json::to_string(&out.results.accounts).unwrap();
    let books = out
        .engine
        .tenants()
        .iter()
        .map(|t| {
            let mut txs: Vec<String> = out
                .engine
                .ledger(t.id)
                .unwrap()
                .transactions()
                .iter()
                .filter(|tx| tx.kind != TxKind::Payout)
                .map(|tx| {
                    format!(
                        "{:?} {:?} {:?} {:?}",
                        tx.at, tx.kind, tx.postings, tx.charge
                    )
                })
                .collect();
            txs.sort();
            txs
        })
        .collect();
    (results, books)
}

fn config() -> ProptestConfig {
    ProptestConfig {
        cases: 24,
        failure_persistence: None,
        ..ProptestConfig::default()
    }
}

proptest! {
    #![proptest_config(config())]

    /// Debits equal credits in every transaction, the running balances match
    /// the postings, and every tenant's ledger sums to exactly zero.
    #[test]
    fn ledger_always_balances(seed in any::<u64>()) {
        let out = run(&scenario(seed), opts());
        for t in out.engine.tenants() {
            let ledger = out.engine.ledger(t.id).unwrap();
            prop_assert_eq!(ledger.verify(), Ok(()));
            for tx in ledger.transactions() {
                let d: i64 = tx.postings.iter().map(|p| p.debit).sum();
                let c: i64 = tx.postings.iter().map(|p| p.credit).sum();
                prop_assert_eq!(d, c);
                prop_assert!(tx.postings.iter().all(|p| p.debit >= 0 && p.credit >= 0));
            }
            prop_assert_eq!(ledger.trial_balance().values().sum::<i64>(), 0);
        }
    }

    /// Replaying every keyed command with the same idempotency key changes
    /// nothing: the serialised state is compared before and after each replay
    /// (inside the driver), no extra charge reaches the provider, and the
    /// outcome equals a run without replays.
    #[test]
    fn replays_are_no_ops(seed in any::<u64>()) {
        let sc = scenario(seed);
        let plain = run(&sc, RunOptions { replays: false, ..opts() });
        let replayed = run(&sc, RunOptions {
            replay_everything: true,
            verify_replays: true,
            ..opts()
        });
        prop_assert!(replayed.stats.replays > 0);
        prop_assert_eq!(canonical(&plain), canonical(&replayed));
        prop_assert_eq!(plain.provider.charge_attempts, replayed.provider.charge_attempts);
        prop_assert_eq!(plain.provider.successful_charges(), replayed.provider.successful_charges());
    }

    /// Webhooks delivered late, duplicated and out of order, in two different
    /// scrambles, give the same invoices, charges, entitlements and ledger
    /// postings as webhooks delivered once, on time, in order.
    #[test]
    fn webhook_order_does_not_matter(seed in any::<u64>(), a in any::<u64>(), b in any::<u64>()) {
        let sc = scenario(seed);
        let base = RunOptions { payouts: false, ..opts() };
        let in_order = run(&sc, RunOptions { scramble_webhooks: false, ..base });
        let one = run(&sc, RunOptions { delivery_seed: a, ..base });
        let two = run(&sc, RunOptions { delivery_seed: b, ..base });
        prop_assert_eq!(canonical(&in_order), canonical(&one));
        prop_assert_eq!(canonical(&in_order), canonical(&two));
        prop_assert_eq!(&in_order.results, &one.results);
        prop_assert!(one.engine.parked_webhooks().is_empty());
        // With payouts on, how much was paid out when may differ with arrival
        // order, but never where the money ends up in total.
        let p1 = run(&sc, RunOptions { delivery_seed: a, ..opts() });
        let p2 = run(&sc, RunOptions { scramble_webhooks: false, ..opts() });
        for (x, y) in p1.results.tenants.iter().zip(&p2.results.tenants) {
            for (name, v) in &x.balances {
                if name != "clearing" && name != "paid_out" {
                    prop_assert_eq!(v, &y.balances[name]);
                }
            }
            let cash = |t: &scenario::OutTenant| t.balances["clearing"] + t.balances["paid_out"];
            prop_assert_eq!(cash(x), cash(y));
        }
    }

    /// Saving and restoring engine and provider through JSON in the middle of
    /// a run (seven times) changes nothing at all.
    #[test]
    fn state_round_trips_through_serde(seed in any::<u64>()) {
        let sc = scenario(seed);
        let straight = run(&sc, opts());
        let checkpointed = run(&sc, RunOptions { checkpoints: 7, ..opts() });
        prop_assert_eq!(straight.engine.state(), checkpointed.engine.state());
        prop_assert_eq!(&straight.provider, &checkpointed.provider);
    }

    /// No entitlement without payment or trial. Whenever `can_watch` says yes
    /// there is, independently of `can_watch`, a reason on the books: a rental
    /// or purchase with a `Sale` ledger transaction for a charge that reached
    /// the provider; a trial or imported period; or a subscription invoice
    /// that is paid, either by a ledger `InvoicePayment` with a charge or with
    /// nothing due. And a member is never entitled before their first command.
    #[test]
    fn no_entitlement_without_payment_or_trial(seed in any::<u64>(), probe_seed in any::<u64>()) {
        let sc = scenario(seed);
        let out = run(&sc, opts());
        let e = &out.engine;
        let mut rng = scenario::Rng(probe_seed);
        for (ai, acct) in sc.accounts.iter().enumerate() {
            let member = MemberId(ai as u64);
            let m = e.member(member).unwrap();
            let ledger = e.ledger(m.tenant).unwrap();
            let first_op = acct.ops.first().map(|o| o.at);
            for _ in 0..40 {
                let video = VideoId(rng.range(0, 6) as u64);
                let at = Timestamp(rng.range(sc.start.0 - DAY, sc.end.0 + 40 * DAY));
                if !e.can_watch(member, video, at) {
                    continue;
                }
                prop_assert!(first_op.is_some_and(|t| t <= at), "entitled before any command");
                let paid_purchase = m.purchases.iter().any(|p| {
                    let p = e.purchase(*p).unwrap();
                    p.video == video
                        && p.at <= at
                        && ledger.transactions().iter().any(|tx| {
                            tx.kind == TxKind::Sale && tx.charge == Some(p.charge) && tx.at <= at
                        })
                });
                let by_subscription = m.subscriptions.iter().any(|s| {
                    let s = e.subscription(*s).unwrap();
                    s.periods.iter().any(|r| {
                        r.start <= at && at < r.end && match r.basis {
                            PeriodBasis::Trial | PeriodBasis::Imported => true,
                            PeriodBasis::Void => false,
                            PeriodBasis::Invoice(i) => {
                                let inv = e.invoice(i).unwrap();
                                inv.status == InvoiceStatus::Paid
                                    && (inv.amount_due == 0
                                        || ledger.transactions().iter().any(|tx| {
                                            tx.kind == TxKind::InvoicePayment
                                                && tx.invoice == Some(i)
                                                && tx.charge.is_some()
                                                && tx.at <= at
                                        }))
                            }
                        }
                    })
                });
                prop_assert!(paid_purchase || by_subscription,
                    "account {} entitled to {:?} at {} with nothing behind it", ai, video, at.iso());
            }
        }
    }

    /// No double charge for a period. The stretches of time a subscription's
    /// paid invoices cover never overlap; an invoice is collected at most
    /// once; every charge belongs to exactly one invoice or purchase; and the
    /// provider moved exactly the charges the engine knows about.
    #[test]
    fn no_double_charge_for_a_period(seed in any::<u64>()) {
        let out = run(&scenario(seed), opts());
        let e = &out.engine;
        for s in e.subscriptions() {
            let mut covered: Vec<(Timestamp, Timestamp)> = Vec::new();
            let mut seen = BTreeSet::new();
            for r in &s.periods {
                prop_assert!(r.start <= r.end);
                if let PeriodBasis::Invoice(i) = r.basis {
                    prop_assert!(seen.insert(i), "invoice covers two periods");
                    if e.invoice(i).unwrap().status == InvoiceStatus::Paid {
                        covered.push((r.start, r.end));
                    }
                }
            }
            // All periods of a subscription, paid or not, are consecutive.
            for pair in s.periods.windows(2) {
                prop_assert!(pair[0].end <= pair[1].start, "periods overlap");
            }
            for pair in covered.windows(2) {
                prop_assert!(pair[0].1 <= pair[1].0, "paid periods overlap");
            }
        }
        let mut uses: BTreeMap<String, u32> = BTreeMap::new();
        for c in e.charges() {
            *uses.entry(format!("{:?}", c.purpose)).or_insert(0) += 1;
            match c.purpose {
                ChargePurpose::Invoice(i) => {
                    let inv = e.invoice(i).unwrap();
                    prop_assert_eq!(inv.charge, Some(c.id));
                    prop_assert_eq!(inv.amount_due, c.amount);
                    prop_assert_eq!(inv.paid_at, Some(c.at));
                }
                ChargePurpose::Purchase(p) => prop_assert_eq!(e.purchase(p).unwrap().charge, c.id),
            }
            prop_assert!(c.refunded() <= c.amount);
            prop_assert!(c.platform_fee_refunded <= c.platform_fee);
        }
        prop_assert!(uses.values().all(|n| *n == 1), "two charges for one invoice or purchase");
        for inv in e.invoices() {
            prop_assert!(inv.attempts.iter().filter(|a| a.succeeded).count() <= 1);
            prop_assert_eq!(inv.amount_due, inv.total.max(0) - inv.credit_applied);
            // Negative: a small amount carried from an earlier invoice. It is
            // always less than the smallest charge, and so is what a member
            // can be left owing; nothing smaller is ever charged.
            let min = e.currency(inv.tenant).unwrap().minimum_charge();
            prop_assert!(inv.credit_applied > -min);
            prop_assert!(inv.status == InvoiceStatus::Void
                || inv.amount_due == 0 || inv.amount_due >= min);
        }
        for m in e.members() {
            prop_assert!(m.credit_balance > -e.currency(m.tenant).unwrap().minimum_charge());
        }
        let total: i64 = e.charges().iter().map(|c| c.amount).sum();
        prop_assert_eq!(out.provider.successful_charges(), (e.charges().len(), total));
    }

    /// Sum of invoices == sum of ledger revenue entries, per tenant, and the
    /// rest of the books reconcile to the records: cash in equals charges,
    /// fees equal the fees on the charges, refunds equal refunds, member
    /// credit equals the members' balances.
    #[test]
    fn invoices_reconcile_with_the_ledger(seed in any::<u64>()) {
        let sc = scenario(seed);
        let out = run(&sc, opts());
        let e = &out.engine;
        for t in e.tenants() {
            let l = e.ledger(t.id).unwrap();
            let paid: i64 = e.invoices().iter()
                .filter(|i| i.tenant == t.id && i.status == InvoiceStatus::Paid)
                .map(|i| i.total).sum();
            prop_assert_eq!(paid, -l.balance(Account::SubscriptionRevenue));
            // ... and entry by entry: every revenue posting belongs to an invoice.
            let mut by_invoice: BTreeMap<InvoiceId, i64> = BTreeMap::new();
            for tx in l.transactions() {
                for p in &tx.postings {
                    if p.account == Account::SubscriptionRevenue {
                        *by_invoice.entry(tx.invoice.expect("revenue without invoice")).or_insert(0)
                            += p.credit - p.debit;
                    }
                }
            }
            for i in e.invoices().iter().filter(|i| i.tenant == t.id) {
                let booked = by_invoice.get(&i.id).copied().unwrap_or(0);
                let want = if i.status == InvoiceStatus::Paid { i.total } else { 0 };
                prop_assert_eq!(booked, want);
            }
            let charges: Vec<&Charge> = e.charges().iter().filter(|c| c.tenant == t.id).collect();
            let sales: i64 = e.purchases().iter().filter(|p| p.tenant == t.id)
                .map(|p| e.charge(p.charge).unwrap().amount).sum();
            prop_assert_eq!(sales,
                -(l.balance(Account::RentalRevenue) + l.balance(Account::PurchaseRevenue)));
            let refunded: i64 = charges.iter().map(|c| c.refunded()).sum();
            prop_assert_eq!(refunded, l.balance(Account::Refunds));
            let processor: i64 = charges.iter().map(|c| c.processor_fee).sum();
            prop_assert_eq!(processor, l.balance(Account::ProcessorFees));
            let credit: i64 = e.members().iter().filter(|m| m.tenant == t.id)
                .map(|m| m.credit_balance).sum();
            // Credit reserved by an invoice that is still open is not on the
            // books yet (cash basis): it is neither spent nor available.
            let reserved: i64 = e.invoices().iter()
                .filter(|i| i.tenant == t.id && i.status == InvoiceStatus::Open)
                .map(|i| i.credit_applied).sum();
            prop_assert_eq!(credit + reserved, -l.balance(Account::CustomerCredit));
            let cash_in: i64 = l.transactions().iter()
                .filter(|tx| matches!(tx.kind, TxKind::InvoicePayment | TxKind::Sale))
                .flat_map(|tx| tx.postings.iter())
                .filter(|p| p.account == Account::Clearing)
                .map(|p| p.debit).sum();
            prop_assert_eq!(cash_in, charges.iter().map(|c| c.amount).sum::<i64>());
        }
    }

    /// Billing dates follow the anchor: every renewal lands on the anchor's
    /// day of month (or the month's last day if shorter), at the anchor's time
    /// of day, exactly one interval after the previous boundary.
    #[test]
    fn renewals_follow_the_anchor(seed in any::<u64>()) {
        let out = run(&scenario(seed), opts());
        let e = &out.engine;
        for s in e.subscriptions() {
            let end = s.current_end.civil();
            prop_assert_eq!(end.day, s.anchor.day.min(days_in_month(end.year, end.month)));
            prop_assert_eq!(end.secs_of_day, s.anchor.secs_of_day);
            prop_assert_eq!(s.current_end, s.anchor.boundary(s.end_months));
        }
        for inv in e.invoices() {
            if let (InvoiceReason::SubscriptionCycle, Some((start, end))) = (inv.reason, inv.period) {
                prop_assert_eq!(inv.created_at, start);
                let months = (end.civil().year - start.civil().year) * 12
                    + i64::from(end.civil().month) - i64::from(start.civil().month);
                prop_assert!(months == 1 || months == 12);
            }
        }
    }

    /// Month arithmetic: clamped, anchored, strictly increasing.
    #[test]
    fn add_months_clamps_and_returns(secs in 0i64..4_102_444_800, k in 0i64..240) {
        let t = Timestamp(secs);
        let (a, b) = (add_months(t, k), add_months(t, k + 1));
        prop_assert!(a < b);
        let (c0, c) = (t.civil(), a.civil());
        prop_assert_eq!(c.day, c0.day.min(days_in_month(c.year, c.month)));
        prop_assert_eq!(c.secs_of_day, c0.secs_of_day);
        prop_assert_eq!((c.year * 12 + i64::from(c.month)) - (c0.year * 12 + i64::from(c0.month)), k);
        prop_assert_eq!(add_months(t, 0), t);
    }

    /// Proration never invents or loses more than rounding: the credit for
    /// the time left plus the charge for the time used is within one cent of
    /// the price, and each part is within the price.
    #[test]
    fn proration_is_within_a_cent(price in 1i64..5_000_000, total in 1i64..40_000_000, used in 0i64..40_000_000) {
        let used = used.min(total);
        let left = money::mul_div(price, total - used, total, Rounding::HalfUp);
        let spent = money::mul_div(price, used, total, Rounding::HalfUp);
        prop_assert!((0..=price).contains(&left));
        prop_assert!((left + spent - price).abs() <= 1);
    }

    /// Any order and any duplication of the provider's events about one charge
    /// (two external refunds, a dispute opening and closing) gives the same
    /// balances and the same answers.
    #[test]
    fn shuffled_events_give_the_same_books(order in Just((0..8usize).collect::<Vec<_>>()).prop_shuffle(), won in any::<bool>()) {
        let build = |order: &[usize]| {
            let mut w = world();
            let plan = w.plan(Interval::Month, 2000, 0);
            let m = w.member(SimCard::good());
            w.subscribe(m, plan, ts(2025, 1, 1, 0, 0, 0));
            let charge = w.e.charges()[0].provider_ref.clone();
            let d = |n| ts(2025, 1, n, 0, 0, 0);
            let events = [
                WebhookKind::RefundCreated { refund: "re_a".into(), charge: charge.clone(), amount: 300, at: d(3) },
                WebhookKind::RefundCreated { refund: "re_b".into(), charge: charge.clone(), amount: 450, at: d(5) },
                WebhookKind::DisputeOpened { dispute: "dp".into(), charge, amount: 1250, fee: 1500, at: d(9) },
                WebhookKind::DisputeClosed { dispute: "dp".into(), won, fee_returned: 0, at: d(20) },
            ];
            for i in order {
                // Indices 4..8 are second deliveries of events 0..4.
                w.e.ingest_webhook(WebhookEvent { id: format!("evt_{}", i % 4), kind: events[i % 4].clone() });
            }
            let answers: Vec<bool> = (1..28)
                .map(|n| w.e.can_watch(m, VideoId(0), d(n)))
                .collect();
            let ledger = w.e.ledger(w.tenant).unwrap();
            // Every posting, with the instant it is booked at, in a canonical
            // order: facts are dated by the provider, not by arrival.
            let mut postings: Vec<String> = ledger
                .transactions()
                .iter()
                .map(|tx| format!("{:?} {:?} {:?}", tx.at, tx.kind, tx.postings))
                .collect();
            postings.sort();
            (
                ledger.trial_balance(),
                answers,
                w.e.parked_webhooks().len(),
                postings,
            )
        };
        let shuffled = build(&order);
        prop_assert_eq!(&shuffled, &build(&[0, 1, 2, 3]));
        prop_assert_eq!(shuffled.2, 0);
    }
}
