//! Runs the real billing engine and the real mover inside a web page.
//! Text in, text out: `run(kind, json)`; kind 0 = billing, 1 = mover.
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use studio_billing::engine::*;
use studio_billing::model::*;
use studio_billing::money::{Currency, Money, Rounding};
use studio_billing::provider::PaymentMethodInput;
use studio_billing::sim::{SimCard, SimConfig, SimProvider};
use studio_billing::time::{Timestamp, add_months};
use studio_mover::{MemBundle, Options, run_move};

#[derive(Deserialize)]
struct BillingIn {
    /// Sign-up or import instant, unix seconds.
    start: i64,
    price: i64,
    price2: i64,
    yearly: bool,
    trial_days: u32,
    /// First renewal of a member moved from another platform.
    import_renewal: Option<i64>,
    /// Change to the second plan at this instant.
    switch_at: Option<i64>,
    /// Card declines in this window.
    decline: Option<(i64, i64)>,
    cancel_at: Option<i64>,
    percent_off: i64,
    fee_bps: i64,
    months: i64,
}

fn billing(input: &str) -> Result<Value, String> {
    let q: BillingIn = serde_json::from_str(input).map_err(|e| e.to_string())?;
    let e2 = |e: BillingError| format!("{e:?}");
    let start = Timestamp(q.start);
    let mut p = SimProvider::new(SimConfig::default());
    p.register_card(
        "card",
        SimCard {
            expires_at: None,
            decline_windows: q
                .decline
                .iter()
                .map(|d| (Timestamp(d.0), Timestamp(d.1)))
                .collect(),
        },
    );
    let mut e = Engine::new(start);
    let t = e
        .create_tenant(
            TenantConfig {
                name: "Try it".into(),
                currency: Currency::Usd,
                platform_fee: PlatformFee {
                    monthly_fixed: 0,
                    percent_bps: q.fee_bps,
                    rounding: Rounding::HalfUp,
                    refund_on_refund: true,
                },
                dunning: DunningPolicy::default(),
            },
            start,
        )
        .map_err(e2)?;
    let interval = if q.yearly {
        Interval::Year
    } else {
        Interval::Month
    };
    let mk = |name: &str, amount: i64| NewPlan {
        name: name.into(),
        interval,
        amount: Money {
            amount,
            currency: Currency::Usd,
        },
        trial_days: 0,
        access: Access::All,
    };
    let a = e
        .create_plan(t, mk("First plan", q.price), start)
        .map_err(e2)?;
    let b = e
        .create_plan(t, mk("Second plan", q.price2), start)
        .map_err(e2)?;
    let m = e.create_member(&mut p, t, "viewer").map_err(e2)?;
    e.attach_payment_method(
        &mut p,
        m,
        &PaymentMethodInput {
            token: "card".into(),
        },
    )
    .map_err(e2)?;
    let coupon = if q.percent_off > 0 {
        Some(
            e.create_coupon(
                t,
                NewCoupon {
                    name: "offer".into(),
                    kind: CouponKind::Percent {
                        bps: q.percent_off * 100,
                    },
                    duration: CouponDuration::Forever,
                },
            )
            .map_err(e2)?,
        )
    } else {
        None
    };
    let sub = match q.import_renewal {
        Some(r) => e
            .import_subscription(
                &mut p,
                m,
                a,
                ImportOptions {
                    next_renewal_at: Timestamp(r),
                    anchor_day: None,
                    coupon,
                },
                start,
                "s",
            )
            .map_err(e2)?,
        None => e
            .subscribe(
                &mut p,
                m,
                a,
                SubscribeOptions {
                    trial_days: Some(q.trial_days),
                    coupon,
                },
                start,
                "s",
            )
            .map_err(e2)?,
    };
    let mut notes = vec![];
    let mut acts: Vec<(i64, bool)> = vec![];
    if let Some(x) = q.switch_at {
        acts.push((x, true));
    }
    if let Some(x) = q.cancel_at {
        acts.push((x, false));
    }
    acts.sort();
    for (at, switch) in acts {
        let r = if switch {
            e.change_plan(&mut p, sub, b, Timestamp(at), "c")
                .map(|_| ())
        } else {
            e.cancel(&mut p, sub, CancelMode::AtPeriodEnd, Timestamp(at), "x")
        };
        if let Err(x) = r {
            notes.push(format!(
                "{}: {x:?}",
                if switch {
                    "Plan change refused"
                } else {
                    "Cancel refused"
                }
            ));
        }
    }
    let end = add_months(start, q.months);
    e.advance_to(&mut p, end);
    let l = e.ledger(t).map_err(e2)?;
    let bal: BTreeMap<String, i64> = l
        .trial_balance()
        .iter()
        .map(|(k, v)| (format!("{k:?}"), *v))
        .collect();
    // One reading a day of the question the player asks: may this member watch?
    let mut access = String::new();
    let mut at = start.0;
    while at < end.0 {
        access.push(
            if e.can_watch(m, studio_billing::ids::VideoId(1), Timestamp(at)) {
                '1'
            } else {
                '0'
            },
        );
        at += 86_400;
    }
    Ok(json!({
        "invoices": e.invoices().iter().collect::<Vec<_>>(),
        "status": e.subscription(sub).map_err(e2)?.status,
        "balances": bal,
        "balanced": l.verify().is_ok() && bal.values().sum::<i64>() == 0,
        "transactions": l.transactions().len(),
        "access": access,
        "notes": notes,
    }))
}

#[derive(Deserialize)]
struct MoverIn {
    files: BTreeMap<String, String>,
    tz: Option<String>,
}

fn mover(input: &str) -> Result<Value, String> {
    let q: MoverIn = serde_json::from_str(input).map_err(|e| e.to_string())?;
    let mut o = Options {
        tenant: "try-it".into(),
        ..Default::default()
    };
    if let Some(z) = q.tz.filter(|z| !z.is_empty()) {
        o.customers_naive_tz = Some(z.parse().map_err(|_| "Unknown time zone".to_string())?);
    }
    let b = MemBundle(
        q.files
            .into_iter()
            .map(|(k, v)| (k, v.into_bytes()))
            .collect(),
    );
    let (plan, rep) = run_move(&b, &o).map_err(|e| e.to_string())?;
    Ok(json!({ "plan": plan, "report": rep }))
}

#[unsafe(no_mangle)]
pub extern "C" fn alloc(n: usize) -> *mut u8 {
    Box::into_raw(vec![0u8; n].into_boxed_slice()) as *mut u8
}

/// Takes ownership of the input; returns a buffer that starts with its length.
/// # Safety
/// `ptr` must come from `alloc(n)`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn run(kind: u32, ptr: *mut u8, n: usize) -> *mut u8 {
    let input = unsafe { Vec::from_raw_parts(ptr, n, n) };
    let text = String::from_utf8_lossy(&input);
    let r = if kind == 0 {
        billing(&text)
    } else {
        mover(&text)
    };
    let v = match r {
        Ok(v) => json!({ "ok": v }),
        Err(e) => json!({ "error": e }),
    };
    let body = v.to_string().into_bytes();
    let mut out = (body.len() as u32).to_le_bytes().to_vec();
    out.extend(body);
    Box::into_raw(out.into_boxed_slice()) as *mut u8
}
