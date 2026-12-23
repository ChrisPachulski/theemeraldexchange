//! The scenario generator.

use super::*;
use crate::model::{DunningEnd, DunningPolicy, PlatformFee};
use crate::money::{Currency, Rounding};
use crate::sim::{SimCard, SimConfig};
use crate::time::{DAY, HOUR, Timestamp, add_months, days_in_month};

/// Size and seed of a generated scenario.
#[derive(Copy, Clone, Debug)]
pub struct GenParams {
    pub seed: u64,
    pub accounts: usize,
    pub tenants: usize,
    /// Length of the simulated span in months, from 2024-01-01T00:00:00Z.
    pub months: i64,
}

impl GenParams {
    /// The full check: 10,000 accounts, 50 tenants, two years.
    pub fn full(seed: u64) -> Self {
        GenParams {
            seed,
            accounts: 10_000,
            tenants: 50,
            months: 24,
        }
    }
}

/// A random instant in `lo..hi`, biased toward the awkward ones: the 29th,
/// 30th and 31st, leap day, midnight and the last second of the day.
fn awkward_time(rng: &mut Rng, lo: Timestamp, hi: Timestamp) -> Timestamp {
    let mut t = Timestamp(rng.range(lo.0, hi.0));
    if rng.chance(22) {
        let c = t.civil();
        let dim = days_in_month(c.year, c.month);
        let day = if rng.chance(8) && c.year == 2024 {
            // Leap day, and the days around the end of January before it.
            return clamp(
                Timestamp::from_ymd_hms(2024, rng.pick(&[1, 1, 1, 2]), 29, 0, 0, 0)
                    .plus_secs(rng.range(0, 3) * DAY * i64::from(rng.chance(50)))
                    .plus_secs(time_of_day(rng)),
                lo,
                hi,
            );
        } else {
            rng.pick(&[29, 30, 31]).min(dim)
        };
        t = Timestamp::from_ymd_hms(c.year, c.month, day, 0, 0, 0);
    } else {
        t = Timestamp(t.0 - t.0.rem_euclid(DAY));
    }
    clamp(t.plus_secs(time_of_day(rng)), lo, hi)
}

fn time_of_day(rng: &mut Rng) -> i64 {
    match rng.range(0, 100) {
        0..=19 => 0,
        20..=31 => DAY - 1,
        32..=37 => 12 * HOUR,
        _ => rng.range(0, DAY),
    }
}

fn clamp(t: Timestamp, lo: Timestamp, hi: Timestamp) -> Timestamp {
    Timestamp(t.0.clamp(lo.0, hi.0 - 1))
}

fn gen_card(rng: &mut Rng, around: Timestamp, start: Timestamp, end: Timestamp) -> SimCard {
    let mut card = SimCard::good();
    let window = |rng: &mut Rng| {
        let a = rng.range(start.0, end.0);
        (Timestamp(a), Timestamp(a + rng.range(HOUR, 25 * DAY)))
    };
    match rng.range(0, 100) {
        0..=61 => {}
        62..=75 => {
            for _ in 0..rng.range(1, 4) {
                card.decline_windows.push(window(rng));
            }
        }
        76..=79 => card.expires_at = Some(Timestamp(rng.range(around.0, end.0))),
        // Expiring on the exact second of a likely renewal (the charge at
        // that second must decline).
        80..=82 => card.expires_at = Some(add_months(around, rng.range(1, 8))),
        83..=87 => {
            card.decline_windows.push(window(rng));
            card.expires_at = Some(Timestamp(rng.range(around.0, end.0)));
        }
        88..=90 => card = SimCard::always_declines(),
        _ => {
            // Declines starting just before a likely renewal and lasting long
            // enough to hit some retries but not always all of them.
            let k = rng.range(1, 6);
            let renewal = add_months(around, k);
            let a = renewal.plus_secs(-rng.range(0, 3 * DAY));
            let b = if rng.chance(40) {
                // Ends on the exact second of a possible retry: windows are
                // half-open, so that retry must succeed.
                renewal.plus_secs(rng.pick(&[1, 2, 3, 4, 7, 8, 9, 14, 15]) * DAY)
            } else {
                a.plus_secs(rng.range(DAY, 20 * DAY))
            };
            card.decline_windows.push((a, b));
        }
    }
    card
}

fn gen_tenant(rng: &mut Rng, start: Timestamp, end: Timestamp) -> ScTenant {
    let created_at = Timestamp(start.0 - rng.range(DAY, 60 * DAY));
    let videos: u64 = 6;
    let price_changes = |rng: &mut Rng, base: i64, plans: bool| {
        let mut prices = vec![ScPrice {
            effective_at: created_at,
            amount: base,
            applies_to_existing: true,
        }];
        if rng.chance(if plans { 45 } else { 30 }) {
            let mut at = start.0;
            for _ in 0..rng.range(1, 3) {
                at = rng.range(at + DAY, end.0);
                let amount = (base + rng.pick(&[-300, -101, 100, 200, 333, 500])).max(99);
                prices.push(ScPrice {
                    effective_at: Timestamp(
                        at - at.rem_euclid(if rng.chance(70) { DAY } else { 1 }),
                    ),
                    amount,
                    applies_to_existing: !plans || rng.chance(50),
                });
            }
            prices.dedup_by_key(|p| p.effective_at);
        }
        prices
    };
    let mut plans = Vec::new();
    let monthly = rng.range(2, 4);
    for i in 0..monthly {
        let base = rng.pick(&[
            499, 799, 999, 1299, 1499, 1999, 2499, 733, 1001, 3333, 499, 45, 30,
        ]);
        plans.push(ScPlan {
            interval: "month".into(),
            trial_days: rng.pick(&[0, 0, 0, 7, 14, 30]),
            access: if i == 0 { Some(vec![0, 1, 2]) } else { None },
            prices: price_changes(rng, base, true),
        });
    }
    if rng.chance(85) {
        let base = rng.pick(&[4999, 7999, 9999, 14999, 10001, 19999]);
        plans.push(ScPlan {
            interval: "year".into(),
            trial_days: rng.pick(&[0, 0, 14]),
            access: None,
            prices: price_changes(rng, base, true),
        });
    }
    let mut products = Vec::new();
    for rental_secs in [Some(48 * HOUR), Some(rng.pick(&[7, 30]) * DAY), None] {
        let base = rng.pick(&[199, 299, 399, 499, 999, 1499]);
        products.push(ScProduct {
            rental_secs,
            video: rng.range(0, videos as i64) as u64,
            prices: price_changes(rng, base, false),
        });
    }
    let mut coupons = Vec::new();
    for _ in 0..4 {
        let percent = rng.chance(60);
        let duration = rng.pick(&["once", "repeating", "repeating", "forever"]);
        coupons.push(ScCoupon {
            percent_bps: percent.then(|| rng.pick(&[1000, 1500, 2500, 3333, 5000, 9500, 10_000])),
            amount_off: (!percent).then(|| rng.pick(&[100, 300, 460, 500, 1000, 2500])),
            duration: duration.into(),
            months: if duration == "repeating" {
                rng.pick(&[1, 2, 3, 6, 12])
            } else {
                0
            },
        });
    }
    ScTenant {
        currency: rng.pick(&[
            Currency::Usd,
            Currency::Usd,
            Currency::Eur,
            Currency::Gbp,
            Currency::Jpy,
        ]),
        created_at,
        platform_fee: PlatformFee {
            monthly_fixed: rng.pick(&[0, 900, 2900, 9900]),
            percent_bps: rng.pick(&[0, 250, 333, 500, 1000]),
            rounding: rng.pick(&[
                Rounding::HalfUp,
                Rounding::HalfEven,
                Rounding::Down,
                Rounding::Up,
            ]),
            refund_on_refund: rng.chance(60),
        },
        dunning: DunningPolicy {
            retry_days: match rng.range(0, 6) {
                0 | 1 => vec![3, 5, 7],
                2 => vec![1, 3, 5],
                3 => vec![7, 7, 7],
                4 => vec![2],
                _ => vec![],
            },
            end: if rng.chance(60) {
                DunningEnd::Cancel
            } else {
                DunningEnd::Unpaid
            },
        },
        videos,
        plans,
        products,
        coupons,
    }
}

fn gen_account(rng: &mut Rng, tenants: &[ScTenant], start: Timestamp, end: Timestamp) -> ScAccount {
    let n = tenants.len() as i64;
    let tenant = rng.range(0, n).min(rng.range(0, n)) as usize;
    let t = &tenants[tenant];
    let (n_plans, n_coupons, n_products) = (t.plans.len(), t.coupons.len(), t.products.len());
    let span = end.0 - start.0;
    let late = rng.chance(6);
    let t0 = awkward_time(
        rng,
        if late {
            Timestamp(end.0 - span / 12)
        } else {
            start.plus_secs(HOUR)
        },
        if late {
            end
        } else {
            Timestamp(end.0 - span / 6)
        },
    );
    let mut raw: Vec<(Timestamp, Action)> = Vec::new();
    if !rng.chance(4) {
        raw.push((
            t0.plus_secs(-60),
            Action::SetCard {
                card: gen_card(rng, t0, start, end),
            },
        ));
    }
    let plan = rng.range(0, n_plans as i64) as usize;
    let mut subscribed_plain_at: Option<Timestamp> = None;
    let style = rng.range(0, 100);
    if style < 13 {
        let yearly = t.plans[plan].interval == "year";
        let horizon = if yearly { 365 * DAY } else { 31 * DAY };
        let mut renew = awkward_time(rng, t0.plus_secs(HOUR), t0.plus_secs(horizon));
        if renew <= t0 {
            renew = t0.plus_secs(HOUR);
        }
        let c = renew.civil();
        let dim = days_in_month(c.year, c.month);
        let anchor_day = (c.day == dim && dim < 31 && rng.chance(60))
            .then(|| rng.range(i64::from(dim) + 1, 32) as u32);
        raw.push((
            t0,
            Action::Import {
                plan,
                next_renewal_at: renew,
                anchor_day,
            },
        ));
        if rng.chance(40) {
            // The import is run again with corrected terms, usually before
            // the first charge, sometimes on that very second or after it.
            let at = if rng.chance(15) {
                renew.plus_secs(rng.pick(&[0, 0, 1, DAY]))
            } else {
                Timestamp(rng.range(t0.0 + 1, renew.0))
            };
            let next = awkward_time(rng, at.plus_secs(1), at.plus_secs(horizon));
            let c = next.civil();
            let dim = days_in_month(c.year, c.month);
            raw.push((
                at,
                Action::Reimport {
                    plan: if rng.chance(30) {
                        rng.range(0, n_plans as i64) as usize
                    } else {
                        plan
                    },
                    next_renewal_at: next.max(at.plus_secs(1)),
                    anchor_day: (c.day == dim && dim < 31 && rng.chance(40))
                        .then(|| rng.range(i64::from(dim) + 1, 32) as u32),
                },
            ));
        }
    } else if style < 92 {
        let trial_days = match rng.range(0, 10) {
            0..=5 => None,
            6 | 7 => Some(0),
            _ => Some(rng.pick(&[3, 7, 14, 30])),
        };
        if trial_days == Some(0) || (trial_days.is_none() && t.plans[plan].trial_days == 0) {
            subscribed_plain_at = Some(t0);
        }
        raw.push((
            t0,
            Action::Subscribe {
                plan,
                trial_days,
                coupon: rng
                    .chance(22)
                    .then(|| rng.range(0, n_coupons as i64) as usize),
            },
        ));
    }
    let mut at = t0;
    let events = rng.range(0, 4) + rng.range(0, 6) * i64::from(rng.chance(55));
    for _ in 0..events {
        at = at.plus_secs(if rng.chance(30) {
            rng.range(60, 4 * DAY)
        } else {
            rng.range(DAY, 100 * DAY)
        });
        // Some commands land on the exact second of a renewal.
        let mut when = at;
        if let Some(s) = subscribed_plain_at
            && rng.chance(7)
        {
            let k = (at.0 - s.0) / (30 * DAY) + 1;
            when = add_months(s, k);
            at = when;
        }
        if when >= end {
            break;
        }
        let action = match rng.range(0, 100) {
            0..=19 => Action::ChangePlan {
                plan: rng.range(0, n_plans as i64) as usize,
            },
            20..=30 => Action::Cancel {
                immediate: rng.chance(40),
            },
            31..=38 => {
                raw.push((when, Action::Pause));
                if !rng.chance(80) {
                    continue;
                }
                at = at.plus_secs(rng.range(HOUR, 80 * DAY));
                when = at;
                if when >= end {
                    break;
                }
                Action::Resume
            }
            39..=46 => Action::ApplyCoupon {
                coupon: rng.range(0, n_coupons as i64) as usize,
            },
            47..=56 => Action::Refund {
                bps: rng.pick(&[10_000, 10_000, 5000, 2500, 3333, 1, 9999]),
            },
            57..=60 => Action::Dispute {
                close_after_secs: (!rng.chance(10)).then(|| {
                    if rng.chance(35) {
                        rng.range(60, 2 * DAY)
                    } else {
                        rng.range(2 * DAY, 75 * DAY)
                    }
                }),
                won: rng.chance(35),
            },
            61..=73 => {
                raw.push((
                    when,
                    Action::SetCard {
                        card: gen_card(rng, when, start, end),
                    },
                ));
                if !rng.chance(55) {
                    continue;
                }
                at = at.plus_secs(rng.range(1, HOUR));
                when = at;
                if when >= end {
                    break;
                }
                Action::PayInvoice
            }
            74..=78 => Action::PayInvoice,
            79..=91 => Action::Buy {
                product: rng.range(0, n_products as i64) as usize,
            },
            92..=97 => Action::Subscribe {
                plan: rng.range(0, n_plans as i64) as usize,
                trial_days: rng.chance(30).then(|| rng.pick(&[0, 7])),
                coupon: rng
                    .chance(15)
                    .then(|| rng.range(0, n_coupons as i64) as usize),
            },
            _ => Action::Resume,
        };
        raw.push((when, action));
    }
    // Strictly increasing times.
    raw.sort_by_key(|(t, _)| *t);
    let mut ops: Vec<ScOp> = Vec::new();
    let mut last = Timestamp(i64::MIN);
    for (mut t, action) in raw {
        if t <= last {
            t = last.plus_secs(1);
        }
        if t >= end {
            break;
        }
        last = t;
        let keyed = !matches!(
            action,
            Action::SetCard { .. } | Action::Dispute { .. } | Action::Reimport { .. }
        );
        let replay_after = (keyed && rng.chance(7)).then(|| {
            if rng.chance(50) {
                0
            } else {
                rng.range(1, 40 * DAY)
            }
        });
        ops.push(ScOp {
            at: t,
            action,
            replay_after,
        });
    }
    let mut probes = Vec::new();
    for _ in 0..5 {
        probes.push(ScProbe {
            video: rng.range(0, t.videos as i64) as u64,
            at: Timestamp(rng.range(t0.0 - 5 * DAY, end.0)),
        });
    }
    for _ in 0..3 {
        if !ops.is_empty() {
            let op = &ops[rng.range(0, ops.len() as i64) as usize];
            probes.push(ScProbe {
                video: rng.range(0, t.videos as i64) as u64,
                at: op
                    .at
                    .plus_secs(rng.pick(&[-1, 0, 1, DAY, 30 * DAY, 48 * HOUR - 1, 48 * HOUR])),
            });
        }
    }
    ScAccount {
        tenant,
        ops,
        probes,
    }
}

/// Generate a scenario. The same parameters always give the same scenario.
pub fn generate(params: GenParams) -> Scenario {
    let mut rng = Rng(params.seed ^ 0x5eed_5eed_5eed_5eed);
    let start = Timestamp::from_ymd_hms(2024, 1, 1, 0, 0, 0);
    let end = add_months(start, params.months);
    let tenants: Vec<ScTenant> = (0..params.tenants)
        .map(|_| gen_tenant(&mut rng, start, end))
        .collect();
    let accounts = (0..params.accounts)
        .map(|_| gen_account(&mut rng, &tenants, start, end))
        .collect();
    Scenario {
        seed: params.seed,
        start,
        end,
        sim: SimConfig {
            fee_bps: 290,
            fee_fixed: 30,
            dispute_fee: 1500,
            return_dispute_fee_on_win: rng.chance(50),
        },
        tenants,
        accounts,
    }
}
