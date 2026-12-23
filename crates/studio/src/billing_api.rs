//! Billing routes. Members act on their own billing only; the member is always
//! the signed-in one, never named in the request. Card numbers are never
//! accepted: a payment method is a provider's token, or in test mode the name
//! of a test card.

use crate::api::{Id, J, ok};
use crate::auth::{Member, Owner, Staff, TenantScope};
use crate::billing::{BillingFail, Done, What, views};
use crate::db::{OfferSpec, Want, plan_spec};
use crate::error::{ApiError, ApiResult};
use crate::state::AppState;
use axum::extract::State;
use axum::response::Response;
use serde::Deserialize;
use serde_json::{Value, json};
use studio_billing::BillingError;

/// Idempotency keys are the caller's own, and `what` names the request and its
/// parameters, so a reused id with other parameters is another request: scoped to who asks and what for, so
/// one member's request id can neither clash with nor reveal another's.
fn request_key(who: &str, what: &str, id: Option<&str>) -> ApiResult<String> {
    let id = match id {
        None => crate::ids::new_id("r"),
        Some(s) if crate::ids::is_safe_id(s) => s.to_string(),
        Some(_) => return Err(ApiError::BadRequest("request_id")),
    };
    Ok(format!("{who}/{what}/{id}"))
}

/// Paying is rate limited per member: an open sign-up form plus unlimited
/// attempts is how stolen cards get tested.
fn limit_payments(state: &AppState, m: &Member) -> ApiResult<()> {
    state
        .limiter
        .hit(&format!("{}|pay|{}", m.tenant.id, m.auth.user.id))
        .map_err(ApiError::TooMany)
}

fn mode(state: &AppState) -> &'static str {
    match state.billing.payments() {
        None => "unavailable",
        Some(p) if p.is_test() => "test",
        Some(_) => "live",
    }
}

async fn overview(state: &AppState, t: &TenantScope, user_id: &str) -> ApiResult<Value> {
    let w = views::load(&t.db, user_id).await?;
    let plans = t.db.list_plans(false).await?;
    let mut v = views::member(
        &w,
        user_id,
        &plans,
        state.billing.payments().map(|p| p.as_ref()),
    );
    v["mode"] = json!(mode(state));
    if v["currency"].is_null() {
        v["currency"] = json!(t.db.billing_currency().await?.code().to_ascii_uppercase());
    }
    if mode(state) == "test" {
        v["test_cards"] = json!(crate::billing::payments::TEST_CARDS);
    }
    Ok(v)
}

async fn mine(state: &AppState, m: &Member) -> ApiResult<Response> {
    Ok(ok(overview(state, &m.tenant, &m.auth.user.id).await?))
}

// ---------------------------------------------------------------- members

pub async fn get_billing(State(state): State<AppState>, m: Member) -> ApiResult<Response> {
    mine(&state, &m).await
}

async fn invoice_list(t: &TenantScope, user_id: &str, staff: bool) -> ApiResult<Vec<Value>> {
    let w = views::load(&t.db, user_id).await?;
    let plans = t.db.list_plans(false).await?;
    let mut list = views::invoices(&w, user_id, &plans, staff);
    for v in &mut list {
        if let Some(id) = v["video_id"].as_str() {
            let title = t.db.video(id).await?.map(|x| x.title);
            v["description"] = json!(title.unwrap_or_else(|| "A title no longer here".into()));
        }
    }
    Ok(list)
}

pub async fn get_invoices(m: Member) -> ApiResult<Response> {
    let list = invoice_list(&m.tenant, &m.auth.user.id, false).await?;
    Ok(ok(json!({ "invoices": list })))
}

#[derive(Deserialize)]
pub struct CardBody {
    payment_method: String,
}

pub async fn set_payment_method(
    State(state): State<AppState>,
    m: Member,
    J(b): J<CardBody>,
) -> ApiResult<Response> {
    limit_payments(&state, &m)?;
    let p = state
        .billing
        .payments()
        .ok_or(ApiError::PaymentsUnavailable)?;
    let at = studio_billing::Timestamp(
        m.tenant.db.billing_clock().clock() + m.tenant.db.billing_clock_offset().await?,
    );
    let token = p
        .accept(&b.payment_method, at)
        .ok_or(ApiError::BadRequest("payment_method"))?;
    let user = m.auth.user.id.clone();
    let key = request_key(&user, "card", None)?;
    state
        .billing
        .run(&m.tenant.db, &key, What::SetCard { user, token })
        .await?;
    mine(&state, &m).await
}

#[derive(Deserialize)]
pub struct PlanBody {
    plan_id: String,
    #[serde(default)]
    request_id: Option<String>,
}

async fn plan_on_sale(m: &Member, id: &str) -> ApiResult<crate::db::PlanSpec> {
    let row = m
        .tenant
        .db
        .plan(id)
        .await?
        .filter(|p| p.active)
        .ok_or(ApiError::NotFound)?;
    plan_spec(&row).map_err(|why| ApiError::Refused(why.into()))
}

pub async fn subscribe(
    State(state): State<AppState>,
    m: Member,
    J(b): J<PlanBody>,
) -> ApiResult<Response> {
    limit_payments(&state, &m)?;
    let plan = plan_on_sale(&m, &b.plan_id).await?;
    let user = m.auth.user.id.clone();
    let key = request_key(
        &user,
        &format!("subscribe-{}", plan.id),
        b.request_id.as_deref(),
    )?;
    state
        .billing
        .run(
            &m.tenant.db,
            &key,
            What::Subscribe {
                user,
                plan,
                trial_days: None,
                coupon: None,
            },
        )
        .await?;
    mine(&state, &m).await
}

pub async fn change_plan(
    State(state): State<AppState>,
    m: Member,
    J(b): J<PlanBody>,
) -> ApiResult<Response> {
    limit_payments(&state, &m)?;
    let plan = plan_on_sale(&m, &b.plan_id).await?;
    let user = m.auth.user.id.clone();
    let key = request_key(
        &user,
        &format!("change-{}", plan.id),
        b.request_id.as_deref(),
    )?;
    state
        .billing
        .run(&m.tenant.db, &key, What::ChangePlan { user, plan })
        .await?;
    mine(&state, &m).await
}

#[derive(Deserialize)]
pub struct CancelBody {
    /// Default: at the end of the paid period.
    #[serde(default)]
    now: bool,
    #[serde(default)]
    request_id: Option<String>,
}

pub async fn cancel(
    State(state): State<AppState>,
    m: Member,
    J(b): J<CancelBody>,
) -> ApiResult<Response> {
    let user = m.auth.user.id.clone();
    let key = request_key(&user, &format!("cancel-{}", b.now), b.request_id.as_deref())?;
    state
        .billing
        .run(&m.tenant.db, &key, What::Cancel { user, now: b.now })
        .await?;
    mine(&state, &m).await
}

#[derive(Deserialize)]
pub struct PayBody {
    #[serde(default)]
    request_id: Option<String>,
}

pub async fn pay(
    State(state): State<AppState>,
    m: Member,
    J(b): J<PayBody>,
) -> ApiResult<Response> {
    limit_payments(&state, &m)?;
    let user = m.auth.user.id.clone();
    let key = request_key(&user, "pay", b.request_id.as_deref())?;
    state
        .billing
        .run(&m.tenant.db, &key, What::Pay { user })
        .await?;
    mine(&state, &m).await
}

#[derive(Deserialize)]
pub struct BuyBody {
    /// "rent" or "buy".
    kind: String,
    #[serde(default)]
    request_id: Option<String>,
}

pub async fn buy(
    State(state): State<AppState>,
    m: Member,
    Id(id): Id,
    J(b): J<BuyBody>,
) -> ApiResult<Response> {
    limit_payments(&state, &m)?;
    let video = m
        .tenant
        .db
        .live_video(&id, crate::ids::now())
        .await?
        .ok_or(ApiError::NotFound)?;
    if video.is_free() {
        return Err(ApiError::Refused("this title is free".into()));
    }
    let offer: OfferSpec = m
        .tenant
        .db
        .offers_for(&video.id)
        .await?
        .iter()
        .find(|o| o.kind == b.kind)
        .and_then(|o| o.spec())
        .ok_or_else(|| ApiError::Refused("this title is not sold that way".into()))?;
    let user = m.auth.user.id.clone();
    let key = request_key(
        &user,
        &format!("buy-{}", offer.key()),
        b.request_id.as_deref(),
    )?;
    state
        .billing
        .run(
            &m.tenant.db,
            &key,
            What::Buy {
                user,
                offer,
                once: true,
            },
        )
        .await?;
    mine(&state, &m).await
}

// ------------------------------------------------------------------ staff

/// The tenant's billing at a glance: books, members who need attention, and
/// whether payments work here at all.
pub async fn admin_billing(State(state): State<AppState>, s: Staff) -> ApiResult<Response> {
    let db = &s.tenant.db;
    let w = db.billing_read(&Want::default()).await?;
    let members = db.billing_members().await?;
    let pending = db.billing_pending().await?;
    let mut counts = std::collections::BTreeMap::<&str, u64>::new();
    let mut attention = Vec::new();
    for m in &members {
        let Some(st) = views::state_from(m) else {
            continue;
        };
        *counts.entry(st).or_default() += 1;
        // Imported members with no card are worth chasing before the date.
        let soon = matches!(st, "active" | "trial") && !m.has_card;
        if (matches!(st, "needs_card" | "payment_failed" | "unpaid" | "lapsed") || soon)
            && attention.len() < 200
        {
            attention.push(json!({
                "user_id": m.user_id, "email": m.email,
                "state": if soon { "no_card_yet" } else { st }, "current_period_end": m.current_end,
            }));
        }
    }
    Ok(ok(json!({
        "mode": mode(&state),
        "currency": db.billing_currency().await?.code().to_ascii_uppercase(),
        "now": w.at.0,
        "clock_offset_secs": db.billing_clock_offset().await?,
        "clock_control": state.billing.clock_control,
        "waiting_since": pending.map(|p| p.started_at),
        "totals": views::ledger(&w),
        "subscriptions": counts,
        "attention": attention,
    })))
}

pub async fn admin_payouts(s: Staff) -> ApiResult<Response> {
    let list: Vec<Value> = s
        .tenant
        .db
        .billing_payouts()
        .await?
        .into_iter()
        .map(|(at, amount)| json!({ "at": at, "amount_cents": amount }))
        .collect();
    Ok(ok(json!({ "payouts": list })))
}

pub async fn admin_payout(
    State(state): State<AppState>,
    o: Owner,
    J(b): J<PayBody>,
) -> ApiResult<Response> {
    let key = request_key(&o.auth.user.id, "payout", b.request_id.as_deref())?;
    let paid = match state.billing.run(&o.tenant.db, &key, What::Payout).await? {
        Done::PaidOut(n) => Some(n),
        _ => None,
    };
    Ok(ok(json!({ "ok": true, "amount_cents": paid })))
}

pub async fn admin_member_billing(
    State(state): State<AppState>,
    s: Staff,
    Id(id): Id,
) -> ApiResult<Response> {
    let u = s.tenant.db.user(&id).await?.ok_or(ApiError::NotFound)?;
    let mut v = overview(&state, &s.tenant, &u.id).await?;
    if let Value::Object(m) = &mut v {
        m.remove("test_cards");
    }
    v["user"] = json!({ "id": u.id, "email": u.email });
    v["invoices"] = json!(invoice_list(&s.tenant, &u.id, true).await?);
    Ok(ok(v))
}

#[derive(Deserialize)]
pub struct RefundBody {
    charge: u64,
    /// Default: everything not refunded yet.
    #[serde(default)]
    amount_cents: Option<i64>,
    #[serde(default)]
    request_id: Option<String>,
}

pub async fn admin_refund(
    State(state): State<AppState>,
    s: Staff,
    Id(id): Id,
    J(b): J<RefundBody>,
) -> ApiResult<Response> {
    let u = s.tenant.db.user(&id).await?.ok_or(ApiError::NotFound)?;
    let what = format!("refund-{}-{}-{:?}", u.id, b.charge, b.amount_cents);
    let key = request_key(&s.auth.user.id, &what, b.request_id.as_deref())?;
    state
        .billing
        .run(
            &s.tenant.db,
            &key,
            What::Refund {
                user: u.id.clone(),
                charge: b.charge,
                amount: b.amount_cents,
            },
        )
        .await?;
    let list = invoice_list(&s.tenant, &u.id, true).await?;
    Ok(ok(json!({ "ok": true, "invoices": list })))
}

/// Staff end a member's subscription for them.
pub async fn admin_cancel(
    State(state): State<AppState>,
    s: Staff,
    Id(id): Id,
    J(b): J<CancelBody>,
) -> ApiResult<Response> {
    let u = s.tenant.db.user(&id).await?.ok_or(ApiError::NotFound)?;
    let what = format!("cancel-{}-{}", u.id, b.now);
    let key = request_key(&s.auth.user.id, &what, b.request_id.as_deref())?;
    state
        .billing
        .run(
            &s.tenant.db,
            &key,
            What::Cancel {
                user: u.id,
                now: b.now,
            },
        )
        .await?;
    Ok(ok(json!({ "ok": true })))
}

pub async fn admin_offers(s: Staff) -> ApiResult<Response> {
    Ok(ok(json!({ "offers": s.tenant.db.offers().await? })))
}

#[derive(Deserialize)]
pub struct PricingBody {
    /// `null` or missing: not offered for rent.
    #[serde(default)]
    rent_cents: Option<i64>,
    #[serde(default)]
    rent_days: Option<i64>,
    #[serde(default)]
    buy_cents: Option<i64>,
}

/// Set both prices of a title at once. A changed price applies to the next
/// sale; what members already hold is untouched.
pub async fn admin_set_pricing(s: Staff, Id(id): Id, J(b): J<PricingBody>) -> ApiResult<Response> {
    let db = &s.tenant.db;
    let currency = db.billing_currency().await?;
    let days = b.rent_days.unwrap_or(2);
    if !(1..=365).contains(&days) {
        return Err(ApiError::BadRequest("rent_days"));
    }
    if db.video(&id).await?.is_none() {
        return Err(ApiError::NotFound);
    }
    db.set_offer(&id, Some(days * 86_400), true, b.rent_cents, currency)
        .await?;
    db.set_offer(&id, None, false, b.buy_cents, currency)
        .await?;
    Ok(ok(json!({ "offers": db.offers_for(&id).await? })))
}

#[derive(Deserialize)]
pub struct ClockBody {
    days: i64,
}

/// Dev and demo with test payments: move this tenant's billing clock forward
/// and run everything that falls due on the way. Elsewhere there is no such
/// route.
pub async fn admin_move_clock(
    State(state): State<AppState>,
    o: Owner,
    J(b): J<ClockBody>,
) -> ApiResult<Response> {
    if !state.billing.clock_control {
        return Err(ApiError::NotFound);
    }
    if !(1..=400).contains(&b.days) {
        return Err(ApiError::BadRequest("days"));
    }
    let db = &o.tenant.db;
    db.billing_move_clock(b.days * 86_400).await?;
    let ran = match state.billing.catch_up(db).await {
        Ok(n) => n,
        Err(BillingFail::Engine(BillingError::NotFound(_))) => 0,
        Err(e) => return Err(e.into()),
    };
    let w = db.billing_read(&Want::default()).await?;
    Ok(ok(json!({ "now": w.at.0, "processed": ran })))
}
