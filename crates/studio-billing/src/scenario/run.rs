//! Plays a [`Scenario`] through the engine and the simulated provider.

use super::*;
use crate::engine::*;
use crate::ids::*;
use crate::ledger::Account;
use crate::model::*;
use crate::money::{BPS, Money, Rounding, mul_div};
use crate::provider::{PaymentMethodInput, WebhookEvent, WebhookKind};
use crate::sim::SimProvider;
use crate::time::{DAY, HOUR, Timestamp, add_months};
use std::collections::{BTreeMap, BTreeSet};

/// How the driver delivers things. The scenario fixes *what* happens; these
/// knobs only change delivery, and must not change the outcome.
#[derive(Copy, Clone, Debug)]
pub struct RunOptions {
    /// Seed for webhook delays, duplication and ordering.
    pub delivery_seed: u64,
    /// Replay commands flagged `replay_after` with the same idempotency key.
    pub replays: bool,
    /// Additionally replay *every* keyed command straight away.
    pub replay_everything: bool,
    /// Deliver webhooks late, duplicated and out of order (otherwise each is
    /// delivered once, as soon as the provider emits it).
    pub scramble_webhooks: bool,
    /// Pay out each tenant's positive balance on the 5th of every month.
    pub payouts: bool,
    /// Serialise engine and provider to JSON and restore them this many times
    /// during the run (spread evenly), to prove the state round-trips.
    pub checkpoints: usize,
    /// Compare the whole serialised engine state before and after every
    /// replayed command (slow; for small scenarios).
    pub verify_replays: bool,
}

impl Default for RunOptions {
    fn default() -> Self {
        RunOptions {
            delivery_seed: 1,
            replays: true,
            replay_everything: false,
            scramble_webhooks: true,
            payouts: true,
            checkpoints: 0,
            verify_replays: false,
        }
    }
}

/// Counters describing what a run exercised.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RunStats {
    pub commands: u64,
    pub commands_ok: u64,
    pub commands_rejected: u64,
    pub replays: u64,
    pub webhooks_delivered: u64,
    pub webhooks_duplicate: u64,
    pub webhooks_parked: u64,
    pub disputes_opened: u64,
    pub rejected_by_kind: BTreeMap<String, u64>,
}

pub struct RunOutput {
    pub engine: Engine,
    pub provider: SimProvider,
    pub results: Results,
    pub stats: RunStats,
}

/// What a keyed command resolved to the first time it ran.
type Resolved = (
    Option<SubscriptionId>,
    Option<InvoiceId>,
    Option<(ChargeId, i64)>,
);

enum Step {
    Op {
        account: usize,
        op: usize,
        replay: bool,
    },
    Payout {
        tenant: usize,
        n: u64,
    },
    Deliver(WebhookEvent),
}

struct Ids {
    tenant: TenantId,
    plans: Vec<PlanId>,
    products: Vec<ProductId>,
    coupons: Vec<CouponId>,
}

fn label<T: serde::Serialize>(v: &T) -> String {
    match serde_json::to_value(v) {
        Ok(serde_json::Value::String(s)) => s,
        Ok(other) => other.to_string(),
        Err(_) => String::new(),
    }
}

/// Run a scenario to its end and collect what the engine produced.
pub fn run(sc: &Scenario, opts: RunOptions) -> RunOutput {
    let setup = sc
        .tenants
        .iter()
        .map(|t| t.created_at)
        .min()
        .unwrap_or(sc.start);
    let mut engine = Engine::new(setup);
    let mut sim = SimProvider::new(sc.sim);
    let mut stats = RunStats::default();
    let mut rng = Rng(opts.delivery_seed ^ 0xde11_7e57);

    // Catalogue.
    let mut ids: Vec<Ids> = Vec::new();
    for (ti, t) in sc.tenants.iter().enumerate() {
        let tenant = engine
            .create_tenant(
                TenantConfig {
                    name: format!("tenant-{ti}"),
                    currency: t.currency,
                    platform_fee: t.platform_fee.clone(),
                    dunning: t.dunning.clone(),
                },
                t.created_at,
            )
            .expect("tenant");
        let money = |a: i64| Money::new(a, t.currency);
        let mut plans = Vec::new();
        for (pi, p) in t.plans.iter().enumerate() {
            let id = engine
                .create_plan(
                    tenant,
                    NewPlan {
                        name: format!("plan-{pi}"),
                        interval: if p.interval == "year" {
                            Interval::Year
                        } else {
                            Interval::Month
                        },
                        amount: money(p.prices[0].amount),
                        trial_days: p.trial_days,
                        access: match &p.access {
                            None => Access::All,
                            Some(v) => Access::Only(v.iter().map(|x| VideoId(*x)).collect()),
                        },
                    },
                    p.prices[0].effective_at,
                )
                .expect("plan");
            for v in &p.prices[1..] {
                engine
                    .set_plan_price(id, money(v.amount), v.effective_at, v.applies_to_existing)
                    .expect("plan price");
            }
            plans.push(id);
        }
        let mut products = Vec::new();
        for (pi, p) in t.products.iter().enumerate() {
            let id = engine
                .create_product(
                    tenant,
                    NewProduct {
                        name: format!("product-{pi}"),
                        kind: match p.rental_secs {
                            Some(duration_secs) => ProductKind::Rental { duration_secs },
                            None => ProductKind::Purchase,
                        },
                        video: VideoId(p.video),
                        amount: money(p.prices[0].amount),
                    },
                    p.prices[0].effective_at,
                )
                .expect("product");
            for v in &p.prices[1..] {
                engine
                    .set_product_price(id, money(v.amount), v.effective_at)
                    .expect("product price");
            }
            products.push(id);
        }
        let mut coupons = Vec::new();
        for (ci, c) in t.coupons.iter().enumerate() {
            coupons.push(
                engine
                    .create_coupon(
                        tenant,
                        NewCoupon {
                            name: format!("coupon-{ci}"),
                            kind: match (c.percent_bps, c.amount_off) {
                                (Some(bps), _) => CouponKind::Percent { bps },
                                (_, Some(amount)) => CouponKind::Fixed { amount },
                                _ => panic!("coupon without value"),
                            },
                            duration: match c.duration.as_str() {
                                "once" => CouponDuration::Once,
                                "forever" => CouponDuration::Forever,
                                _ => CouponDuration::Repeating { months: c.months },
                            },
                        },
                    )
                    .expect("coupon"),
            );
        }
        ids.push(Ids {
            tenant,
            plans,
            products,
            coupons,
        });
    }
    let members: Vec<MemberId> = sc
        .accounts
        .iter()
        .enumerate()
        .map(|(ai, a)| {
            engine
                .create_member(&mut sim, ids[a.tenant].tenant, &format!("acct-{ai}"))
                .expect("member")
        })
        .collect();

    // Agenda: (time, class, sequence) -> step. Sequence keeps it deterministic.
    let mut agenda: BTreeSet<(Timestamp, u8, u64)> = BTreeSet::new();
    let mut steps: BTreeMap<u64, Step> = BTreeMap::new();
    let mut seq: u64 = 0;
    let mut push = |agenda: &mut BTreeSet<(Timestamp, u8, u64)>,
                    steps: &mut BTreeMap<u64, Step>,
                    at: Timestamp,
                    class: u8,
                    step: Step| {
        agenda.insert((at, class, seq));
        steps.insert(seq, step);
        seq += 1;
    };
    for (ai, a) in sc.accounts.iter().enumerate() {
        for (oi, op) in a.ops.iter().enumerate() {
            push(
                &mut agenda,
                &mut steps,
                op.at,
                0,
                Step::Op {
                    account: ai,
                    op: oi,
                    replay: false,
                },
            );
            let replay_at = if opts.replay_everything {
                Some(op.at)
            } else if opts.replays {
                op.replay_after.map(|d| op.at.plus_secs(d))
            } else {
                None
            };
            if let Some(at) = replay_at
                && at < sc.end
            {
                push(
                    &mut agenda,
                    &mut steps,
                    at,
                    1,
                    Step::Op {
                        account: ai,
                        op: oi,
                        replay: true,
                    },
                );
            }
        }
    }
    if opts.payouts {
        let mut at = add_months(sc.start, 0).plus_secs(4 * DAY + 12 * HOUR);
        let mut n = 0;
        while at < sc.end {
            for tenant in 0..sc.tenants.len() {
                push(&mut agenda, &mut steps, at, 2, Step::Payout { tenant, n });
            }
            n += 1;
            at = add_months(sc.start.plus_secs(4 * DAY + 12 * HOUR), n as i64);
        }
    }
    let total_steps = agenda.len().max(1);
    let checkpoint_every = total_steps.checked_div(opts.checkpoints + 1).unwrap_or(0);
    let mut done_steps = 0usize;
    let mut payouts: Vec<Vec<(Timestamp, i64)>> = vec![Vec::new(); sc.tenants.len()];
    let mut card_seq = 0u64;
    // What each keyed command resolved to the first time, so a replay sends
    // the very same request.
    let mut resolved: BTreeMap<(usize, usize), Resolved> = BTreeMap::new();

    while let Some((at, class, n)) = agenda.pop_first() {
        let step = steps.remove(&n).expect("step");
        sim.advance(at.min(sc.end));
        for ev in sim.drain_events() {
            if !opts.scramble_webhooks {
                push(&mut agenda, &mut steps, at, 3, Step::Deliver(ev));
                continue;
            }
            let delay = match ev.kind {
                WebhookKind::DisputeClosed { .. } => rng.range(0, 2 * HOUR),
                _ => rng.range(0, 3 * DAY),
            };
            if rng.chance(20) {
                let again = delay + rng.range(0, 5 * DAY);
                push(
                    &mut agenda,
                    &mut steps,
                    at.plus_secs(again),
                    3,
                    Step::Deliver(ev.clone()),
                );
            }
            push(
                &mut agenda,
                &mut steps,
                at.plus_secs(delay),
                3,
                Step::Deliver(ev),
            );
        }
        let _ = class;
        match step {
            Step::Deliver(ev) => match engine.ingest_webhook(ev) {
                IngestResult::Applied => stats.webhooks_delivered += 1,
                IngestResult::Duplicate => stats.webhooks_duplicate += 1,
                IngestResult::Parked => stats.webhooks_parked += 1,
                IngestResult::Rejected => panic!("simulator sent a malformed event"),
            },
            Step::Payout { tenant, n } => {
                let id = ids[tenant].tenant;
                engine.advance_to(&mut sim, at);
                let balance = engine
                    .ledger(id)
                    .expect("ledger")
                    .balance(Account::Clearing);
                if balance > 0 {
                    let money = Money::new(balance, sc.tenants[tenant].currency);
                    engine
                        .payout(&mut sim, id, money, at, &format!("payout-{tenant}-{n}"))
                        .expect("payout");
                    payouts[tenant].push((at, balance));
                }
            }
            Step::Op {
                account,
                op,
                replay,
            } => {
                let a = &sc.accounts[account];
                let o = &a.ops[op];
                let tids = &ids[a.tenant];
                let member = members[account];
                let key = format!("a{account}-o{op}");
                let now = if replay { at } else { o.at };
                let mut target = match resolved.get(&(account, op)) {
                    Some(t) if replay => *t,
                    _ => (engine.latest_subscription(member).map(|s| s.id), None, None),
                };
                let sub = target.0;
                let no_sub = || BillingError::NotFound("subscription".into());
                if replay {
                    stats.replays += 1;
                }
                let before = (replay && opts.verify_replays)
                    .then(|| serde_json::to_string(engine.state()).expect("json"));
                let result: Result<(), BillingError> = match &o.action {
                    Action::SetCard { card } => {
                        if !replay {
                            let token = format!("pm_sim_{card_seq}");
                            card_seq += 1;
                            sim.register_card(&token, card.clone());
                            engine.advance_to(&mut sim, now);
                            engine
                                .attach_payment_method(
                                    &mut sim,
                                    member,
                                    &PaymentMethodInput { token },
                                )
                                .map(|_| ())
                        } else {
                            Ok(())
                        }
                    }
                    Action::Subscribe {
                        plan,
                        trial_days,
                        coupon,
                    } => engine
                        .subscribe(
                            &mut sim,
                            member,
                            tids.plans[*plan],
                            SubscribeOptions {
                                trial_days: *trial_days,
                                coupon: coupon.map(|c| tids.coupons[c]),
                            },
                            now,
                            &key,
                        )
                        .map(|_| ()),
                    Action::Import {
                        plan,
                        next_renewal_at,
                        anchor_day,
                    } => engine
                        .import_subscription(
                            &mut sim,
                            member,
                            tids.plans[*plan],
                            ImportOptions {
                                next_renewal_at: *next_renewal_at,
                                anchor_day: *anchor_day,
                                coupon: None,
                            },
                            now,
                            &key,
                        )
                        .map(|_| ()),
                    Action::Reimport {
                        plan,
                        next_renewal_at,
                        anchor_day,
                    } => {
                        engine.advance_to(&mut sim, now);
                        match sub {
                            Some(s) => engine.update_import(
                                s,
                                tids.plans[*plan],
                                ImportOptions {
                                    next_renewal_at: *next_renewal_at,
                                    anchor_day: *anchor_day,
                                    coupon: None,
                                },
                                now,
                            ),
                            None => Err(no_sub()),
                        }
                    }
                    Action::ChangePlan { plan } => match sub {
                        Some(s) => engine
                            .change_plan(&mut sim, s, tids.plans[*plan], now, &key)
                            .map(|_| ()),
                        None => Err(no_sub()),
                    },
                    Action::Cancel { immediate } => match sub {
                        Some(s) => engine.cancel(
                            &mut sim,
                            s,
                            if *immediate {
                                CancelMode::Immediately
                            } else {
                                CancelMode::AtPeriodEnd
                            },
                            now,
                            &key,
                        ),
                        None => Err(no_sub()),
                    },
                    Action::Pause => match sub {
                        Some(s) => engine.pause(&mut sim, s, now, &key),
                        None => Err(no_sub()),
                    },
                    Action::Resume => match sub {
                        Some(s) => engine.resume(&mut sim, s, now, &key).map(|_| ()),
                        None => Err(no_sub()),
                    },
                    Action::ApplyCoupon { coupon } => match sub {
                        Some(s) => {
                            engine.apply_coupon(&mut sim, s, tids.coupons[*coupon], now, &key)
                        }
                        None => Err(no_sub()),
                    },
                    Action::PayInvoice => {
                        // The open invoice must be looked up after the clock
                        // has moved: a renewal at this very second may have
                        // just created it.
                        if !replay {
                            engine.advance_to(&mut sim, now);
                            target.1 = engine
                                .latest_subscription(member)
                                .and_then(|s| s.open_invoice);
                        }
                        match target.1 {
                            Some(inv) => engine.pay_invoice(&mut sim, inv, now, &key),
                            None => Err(BillingError::NotFound("open invoice".into())),
                        }
                    }
                    Action::Buy { product } => engine
                        .buy(&mut sim, member, tids.products[*product], now, &key)
                        .map(|_| ()),
                    Action::Refund { bps } => {
                        if !replay {
                            engine.advance_to(&mut sim, now);
                            let latest = engine
                                .member(member)
                                .ok()
                                .and_then(|m| m.charges.last().copied());
                            target.2 = latest.map(|c| {
                                let ch = engine.charge(c).expect("charge");
                                let left = ch.amount - ch.refunded();
                                let want = mul_div(ch.amount, *bps, BPS, Rounding::HalfUp).max(1);
                                (c, want.min(left))
                            });
                        }
                        match target.2 {
                            Some((c, amount)) => {
                                let amount = Money::new(amount, sc.tenants[a.tenant].currency);
                                engine.refund(&mut sim, c, amount, now, &key)
                            }
                            None => Err(BillingError::NotFound("charge".into())),
                        }
                    }
                    Action::Dispute {
                        close_after_secs,
                        won,
                    } => {
                        engine.advance_to(&mut sim, now);
                        let latest = engine
                            .member(member)
                            .ok()
                            .and_then(|m| m.charges.last().copied());
                        match latest {
                            Some(c) => {
                                let r = engine.charge(c).expect("charge").provider_ref.clone();
                                let close = close_after_secs.map(|d| (now.plus_secs(d), *won));
                                match sim.open_dispute(&r, now, close) {
                                    Ok(_) => {
                                        stats.disputes_opened += 1;
                                        Ok(())
                                    }
                                    Err(e) => Err(BillingError::WrongState(format!("{e:?}"))),
                                }
                            }
                            None => Err(BillingError::NotFound("charge".into())),
                        }
                    }
                };
                if !replay {
                    resolved.insert((account, op), target);
                }
                if replay && !opts.verify_replays {
                } else if let Some(before) = before {
                    // A replay must leave the state byte-for-byte unchanged.
                    let after = serde_json::to_string(engine.state()).expect("json");
                    assert!(before == after, "replay of {key} changed the engine state");
                } else {
                    stats.commands += 1;
                    match result {
                        Ok(()) => stats.commands_ok += 1,
                        Err(e) => {
                            stats.commands_rejected += 1;
                            let kind = match e {
                                BillingError::PaymentFailed { .. } => "payment_failed".to_string(),
                                BillingError::WrongState(_) => "wrong_state".to_string(),
                                BillingError::NotFound(w) => format!("no_{w}"),
                                BillingError::Invalid(w) => format!("invalid: {w}"),
                                BillingError::Provider(p) => format!("provider: {}", p.code),
                                other => format!("{other:?}"),
                            };
                            *stats.rejected_by_kind.entry(kind).or_insert(0) += 1;
                        }
                    }
                }
            }
        }
        done_steps += 1;
        if checkpoint_every > 0 && done_steps.is_multiple_of(checkpoint_every) {
            let e = serde_json::to_string(engine.state()).expect("engine json");
            let s = serde_json::to_string(&sim).expect("sim json");
            engine = Engine::from_state(serde_json::from_str(&e).expect("engine restore"));
            sim = serde_json::from_str(&s).expect("sim restore");
        }
    }
    engine.advance_to(&mut sim, sc.end);
    // Whatever the provider emits up to the very end still arrives.
    sim.advance(sc.end);
    for ev in sim.drain_events() {
        match engine.ingest_webhook(ev) {
            IngestResult::Applied => stats.webhooks_delivered += 1,
            IngestResult::Duplicate => stats.webhooks_duplicate += 1,
            IngestResult::Parked => stats.webhooks_parked += 1,
            IngestResult::Rejected => panic!("simulator sent a malformed event"),
        }
    }

    // Collect.
    let accounts = sc
        .accounts
        .iter()
        .enumerate()
        .map(|(ai, a)| {
            let mut out = account_results(&engine, members[ai], &ids[a.tenant].plans);
            out.probes = a
                .probes
                .iter()
                .map(|p| engine.can_watch(members[ai], VideoId(p.video), p.at))
                .collect();
            out
        })
        .collect();
    let tenants = ids
        .iter()
        .enumerate()
        .map(|(ti, t)| tenant_results(&engine, t.tenant, payouts[ti].clone()))
        .collect();
    RunOutput {
        engine,
        provider: sim,
        results: Results { accounts, tenants },
        stats,
    }
}

/// What the engine did for one member, in the shape the oracle compares.
/// `plans` are the tenant's plans in the scenario's order. The entitlement
/// probes are left for the caller to answer.
pub fn account_results(engine: &Engine, member: MemberId, plans: &[PlanId]) -> OutAccount {
    let m = engine.member(member).expect("member");
    let mut invoices = Vec::new();
    let mut subs = Vec::new();
    for (si, sid) in m.subscriptions.iter().enumerate() {
        let s = engine.subscription(*sid).expect("sub");
        subs.push(OutSub {
            status: label(&s.status),
            plan: plans.iter().position(|p| *p == s.plan).expect("plan"),
            ended_at: s.ended_at,
        });
        for iid in &s.invoices {
            let i = engine.invoice(*iid).expect("invoice");
            invoices.push(OutInvoice {
                sub: si,
                reason: label(&i.reason),
                created_at: i.created_at,
                period: i.period,
                total: i.total,
                credit_applied: i.credit_applied,
                amount_due: i.amount_due,
                status: label(&i.status),
                paid_at: i.paid_at,
            });
        }
    }
    let charges = m
        .charges
        .iter()
        .map(|c| {
            let c = engine.charge(*c).expect("charge");
            OutCharge {
                at: c.at,
                amount: c.amount,
                processor_fee: c.processor_fee,
                platform_fee: c.platform_fee,
                platform_fee_refunded: c.platform_fee_refunded,
                refunded: c.refunded(),
                dispute: match c.dispute.as_ref().and_then(|d| engine.dispute(d)) {
                    None => "none".to_string(),
                    Some(d) => label(&d.status),
                },
            }
        })
        .collect();
    OutAccount {
        invoices,
        charges,
        subs,
        credit_balance: m.credit_balance,
        probes: Vec::new(),
    }
}

/// One tenant's books, in the shape the oracle compares.
pub fn tenant_results(
    engine: &Engine,
    tenant: TenantId,
    payouts: Vec<(Timestamp, i64)>,
) -> OutTenant {
    let l = engine.ledger(tenant).expect("ledger");
    OutTenant {
        balances: l
            .trial_balance()
            .iter()
            .map(|(a, v)| (label(a), *v))
            .collect(),
        payouts,
        transactions: l.transactions().len(),
    }
}
