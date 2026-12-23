//! Billing over HTTP: what members and staff can do, the timer, the import,
//! entitlements, and what happens without a provider.

mod common;
use axum::http::{Method, StatusCode};
use common::*;
use serde_json::{Value, json};
use studio::billing::payments::PaymentsChoice;
use studio::db::ImportDoc;

const DAY: i64 = 86_400;
/// 2026-03-31 12:00:00 UTC: a billing day most months do not have.
const T0: i64 = 1_774_958_400;

struct Shop {
    h: Harness,
    a: Fixture,
    guest: Login,
    owner: Login,
    /// A second, billable plan.
    big: String,
    yearly: String,
}

async fn post(h: &Harness, f: &Fixture, who: &Login, uri: &str, body: Value) -> Resp {
    h.json(Method::POST, &f.host, uri, Some(who), body).await
}

impl Shop {
    async fn new() -> Shop {
        let h = Harness::new().await;
        h.state.db.billing().freeze_clock(Some(T0));
        let a = seed_tenant(&h, "alpha", "AAA", "public", "open").await;
        let guest = h.session_for(&a.id, &a.guest_id).await;
        let owner = h.session_for(&a.id, &a.owner_id).await;
        let mut ids = Vec::new();
        for (name, cents, interval) in [("Big", 1900, "month"), ("Yearly", 9000, "year")] {
            let r = post(
                &h,
                &a,
                &owner,
                "/api/admin/plans",
                json!({"name": name, "price_cents": cents, "interval": interval}),
            )
            .await;
            assert_eq!(r.status, StatusCode::CREATED, "{}", r.text());
            ids.push(r.json()["id"].as_str().unwrap().to_string());
        }
        let yearly = ids.pop().unwrap();
        let big = ids.pop().unwrap();
        Shop {
            h,
            a,
            guest,
            owner,
            big,
            yearly,
        }
    }
    async fn post(&self, who: &Login, uri: &str, body: Value) -> Resp {
        post(&self.h, &self.a, who, uri, body).await
    }
    async fn get(&self, who: &Login, uri: &str) -> Value {
        let r = self.h.get(&self.a.host, uri, Some(who)).await;
        assert_eq!(r.status, StatusCode::OK, "{uri}: {}", r.text());
        r.json()
    }
    async fn card(&self, who: &Login, card: &str) -> Resp {
        self.h
            .json(
                Method::PUT,
                &self.a.host,
                "/api/billing/payment-method",
                Some(who),
                json!({ "payment_method": card }),
            )
            .await
    }
    async fn subscribe(&self, who: &Login, plan: &str) -> Resp {
        self.post(who, "/api/billing/subscription", json!({ "plan_id": plan }))
            .await
    }
    async fn plays(&self, who: &Login) -> StatusCode {
        let uri = format!("/api/videos/{}/play", self.a.video_paid);
        self.post(who, &uri, json!({})).await.status
    }
    /// Set the billing clock and let the timer run once.
    async fn at(&self, t: i64) {
        self.h.state.db.billing().freeze_clock(Some(t));
        self.h.state.billing.tick(&self.h.state.db).await.unwrap();
    }
    async fn invoices(&self, who: &Login) -> Vec<Value> {
        self.get(who, "/api/billing/invoices").await["invoices"]
            .as_array()
            .unwrap()
            .clone()
    }
    /// (number, amount) of the charges the provider really made.
    fn moved(&self) -> (usize, i64) {
        let sim = self
            .h
            .state
            .billing
            .test_payments()
            .unwrap()
            .sim(&self.a.id)
            .unwrap();
        let s = sim.lock().unwrap();
        s.sim().successful_charges()
    }
}

#[tokio::test]
async fn a_member_subscribes_renews_and_cancels() {
    let s = Shop::new().await;
    let me = &s.guest;
    assert_eq!(s.plays(me).await, StatusCode::PAYMENT_REQUIRED);
    let b = s.get(me, "/api/billing").await;
    assert_eq!(
        (b["mode"].as_str(), b["currency"].as_str()),
        (Some("test"), Some("USD"))
    );
    assert_eq!(b["test_cards"].as_array().unwrap().len(), 4);

    // No card: refused, nothing started.
    let r = s.subscribe(me, &s.a.plan).await;
    assert_eq!(r.status, StatusCode::PAYMENT_REQUIRED);
    assert_eq!(r.json()["field"], "no_payment_method");
    assert_eq!(s.card(me, "test_declined").await.status, StatusCode::OK);
    let r = s.subscribe(me, &s.a.plan).await;
    assert_eq!(r.json()["error"], "payment_failed");
    assert_eq!(s.plays(me).await, StatusCode::PAYMENT_REQUIRED);
    assert_eq!(s.moved(), (0, 0));

    s.card(me, "test_ok").await;
    let r = s.subscribe(me, &s.a.plan).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    let sub = &r.json()["subscription"];
    assert_eq!(sub["state"], "active");
    assert_eq!(sub["price_cents"], 900);
    // 31 March + 1 month = 30 April, then back to the 31st.
    assert_eq!(sub["renews_at"], T0 + 30 * DAY);
    assert_eq!(s.plays(me).await, StatusCode::OK);
    // Starting twice does not start two.
    assert_eq!(
        s.subscribe(me, &s.a.plan).await.status,
        StatusCode::CONFLICT
    );

    s.at(T0 + 30 * DAY).await;
    let sub = s.get(me, "/api/billing").await["subscription"].clone();
    assert_eq!(sub["renews_at"], T0 + 61 * DAY);
    assert_eq!(s.moved(), (2, 1800));

    let r = s
        .post(me, "/api/billing/subscription/cancel", json!({}))
        .await;
    assert_eq!(r.json()["subscription"]["state"], "ending");
    assert_eq!(
        s.plays(me).await,
        StatusCode::OK,
        "the paid period runs out"
    );
    s.at(T0 + 61 * DAY).await;
    assert_eq!(s.plays(me).await, StatusCode::PAYMENT_REQUIRED);
    assert_eq!(s.moved(), (2, 1800), "no charge after cancelling");
    let inv = s.invoices(me).await;
    // Two declined sign-ups (void), two paid; newest first, own numbering.
    assert_eq!(inv.len(), 4);
    assert_eq!(inv[0]["number"], 4);
    assert_eq!(inv[0]["status"], "paid");
    assert_eq!(inv[3]["status"], "void");
    assert!(
        inv[0].get("charge").is_none(),
        "engine numbers stay private"
    );
}

#[tokio::test]
async fn plan_changes_prorate_or_bill_now() {
    let s = Shop::new().await;
    let me = &s.guest;
    s.card(me, "test_ok").await;
    s.subscribe(me, &s.a.plan).await;
    // Half-way through a 30-day period, 9.00 -> 19.00: 5.00 more, next time.
    s.at(T0 + 15 * DAY).await;
    let change = |plan: &str| {
        s.h.json(
            Method::PATCH,
            &s.a.host,
            "/api/billing/subscription",
            Some(me),
            json!({ "plan_id": plan }),
        )
    };
    let r = change(&s.big).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert_eq!(r.json()["subscription"]["plan"], "Big");
    assert_eq!(s.moved(), (1, 900));
    s.at(T0 + 30 * DAY).await;
    assert_eq!(s.moved(), (2, 900 + 1900 + 500));
    // To a yearly plan: billed now, less what is left of the month.
    s.at(T0 + 30 * DAY + 15 * DAY + DAY / 2).await; // half of 31 days
    assert_eq!(change(&s.yearly).await.status, StatusCode::OK);
    assert_eq!(s.moved(), (3, 3300 + 9000 - 950));
    assert_eq!(
        change(&s.yearly).await.status,
        StatusCode::CONFLICT,
        "already on it"
    );
    assert_eq!(change("p_nosuchplan").await.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn renting_and_buying() {
    let s = Shop::new().await;
    let me = &s.guest;
    let video = s.a.video_paid.clone();
    let pricing_uri = format!("/api/admin/videos/{video}/pricing");
    let buy_uri = format!("/api/videos/{video}/buy");
    let price = |body: Value| {
        s.h.json(Method::PUT, &s.a.host, &pricing_uri, Some(&s.owner), body)
    };
    let buy = |kind: &str| s.post(me, &buy_uri, json!({ "kind": kind }));
    assert_eq!(
        buy("rent").await.status,
        StatusCode::CONFLICT,
        "not for sale"
    );
    let r = price(json!({"rent_cents": 49, "rent_days": 2})).await;
    assert_eq!(r.json()["field"], "rent_cents", "below the smallest charge");
    let r = price(json!({"rent_cents": 399, "rent_days": 2, "buy_cents": 1299})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    let v = s.get(me, &format!("/api/videos/{video}")).await;
    assert_eq!(v["offers"].as_array().unwrap().len(), 2);

    s.card(me, "test_ok").await;
    let r = buy("rent").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert_eq!(r.json()["purchases"][0]["until"], T0 + 2 * DAY);
    assert_eq!(s.plays(me).await, StatusCode::OK);
    assert_eq!(
        buy("rent").await.status,
        StatusCode::CONFLICT,
        "already rented"
    );
    assert_eq!(s.moved(), (1, 399));
    s.at(T0 + 2 * DAY).await;
    assert_eq!(
        s.plays(me).await,
        StatusCode::PAYMENT_REQUIRED,
        "to the second"
    );
    // A new price is for the next sale.
    price(json!({"rent_cents": 499, "rent_days": 3, "buy_cents": 1500})).await;
    s.at(T0 + 3 * DAY).await;
    assert_eq!(buy("buy").await.status, StatusCode::OK);
    s.at(T0 + 900 * DAY).await;
    assert_eq!(s.plays(me).await, StatusCode::OK, "bought for good");
    assert_eq!(s.moved(), (2, 399 + 1500));
    let inv = s.invoices(me).await;
    assert_eq!(inv[0]["kind"], "purchase");
    assert!(
        inv[0]["description"]
            .as_str()
            .unwrap()
            .contains("paidtitle")
    );
    // Free titles are not sold; a withdrawn price is not honoured.
    let free = format!("/api/videos/{}/buy", s.a.video_free);
    assert_eq!(
        s.post(me, &free, json!({"kind": "buy"})).await.status,
        StatusCode::CONFLICT
    );
    price(json!({})).await;
    assert_eq!(buy("rent").await.status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn a_failed_card_recovers_and_a_dead_one_ends() {
    let s = Shop::new().await;
    let (me, other) = (&s.guest, &s.h.session_for(&s.a.id, &s.a.member_id).await);
    s.card(me, "test_recovers").await;
    s.card(other, "test_expires").await;
    s.subscribe(me, &s.a.plan).await;
    s.subscribe(other, &s.a.plan).await;
    // (The fixture's staff grant to `other` ran out long ago on this clock,
    // but it is checked against real time: take it away.)
    s.a.db
        .set_subscription(&s.a.member_id, &s.a.plan, "canceled", None)
        .await
        .unwrap();
    let renewal = T0 + 30 * DAY;
    s.at(renewal).await;
    let b = s.get(me, "/api/billing").await["subscription"].clone();
    assert_eq!(b["state"], "payment_failed");
    assert_eq!(b["amount_due_cents"], 900);
    assert_eq!(b["next_attempt_at"], renewal + 3 * DAY);
    assert_eq!(s.plays(me).await, StatusCode::PAYMENT_REQUIRED);
    let staff = s.get(&s.owner, "/api/admin/billing").await;
    assert_eq!(staff["subscriptions"]["payment_failed"], 2);
    assert_eq!(
        staff["attention"].as_array().unwrap().len(),
        3,
        "and the imported one"
    );
    s.at(renewal + 3 * DAY).await;
    assert_eq!(s.plays(me).await, StatusCode::PAYMENT_REQUIRED);
    s.at(renewal + 8 * DAY).await;
    assert_eq!(
        s.plays(me).await,
        StatusCode::OK,
        "the second retry went through"
    );
    // The other card is dead; its owner pays with a new one before it ends.
    s.card(other, "test_ok").await;
    let r = s.post(other, "/api/billing/pay", json!({})).await;
    assert_eq!(r.json()["subscription"]["state"], "active", "{}", r.text());
    assert_eq!(s.plays(other).await, StatusCode::OK);
    assert_eq!(r.json()["subscription"]["renews_at"], T0 + 61 * DAY);
    assert_eq!(
        s.post(other, "/api/billing/pay", json!({})).await.status,
        StatusCode::CONFLICT
    );
    assert_eq!(s.moved(), (4, 3600));
    // From here nobody pays any more.
    s.card(me, "test_declined").await;
    s.at(T0 + 61 * DAY).await;
    s.at(T0 + 61 * DAY + 15 * DAY).await;
    let b = s.get(me, "/api/billing").await["subscription"].clone();
    assert_eq!(
        b["state"], "lapsed",
        "ended because nobody could be charged"
    );
    let staff = s.get(&s.owner, "/api/admin/billing").await;
    assert_eq!(staff["subscriptions"]["lapsed"], 1, "and staff see who");
}

#[tokio::test]
async fn staff_see_refund_and_pay_out() {
    let s = Shop::new().await;
    let me = &s.guest;
    s.card(me, "test_ok").await;
    s.subscribe(me, &s.a.plan).await;
    let page = format!("/api/admin/members/{}/billing", s.a.guest_id);
    let b = s.get(&s.owner, &page).await;
    let charge = b["invoices"][0]["charge"].as_u64().unwrap();
    assert_eq!(b["invoices"][0]["processor_fee_cents"], 56); // 2.9% + 0.30
    let refund = format!("{page}/refund");
    let r = s
        .post(
            &s.owner,
            &refund,
            json!({"charge": charge, "amount_cents": 400}),
        )
        .await;
    assert_eq!(
        r.json()["invoices"][0]["refunded_cents"],
        400,
        "{}",
        r.text()
    );
    assert_eq!(s.plays(me).await, StatusCode::OK);
    let r = s
        .post(
            &s.owner,
            &refund,
            json!({"charge": charge, "amount_cents": 501}),
        )
        .await;
    assert_eq!(r.status, StatusCode::CONFLICT, "more than is left");
    // Someone else's page cannot refund it; a member cannot refund at all.
    let wrong = format!("/api/admin/members/{}/billing/refund", s.a.member_id);
    let r = s.post(&s.owner, &wrong, json!({"charge": charge})).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    let r = s.post(me, &refund, json!({"charge": charge})).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    // The rest, twice with one request id: refunded once, access ends.
    for _ in 0..2 {
        let r = s
            .post(
                &s.owner,
                &refund,
                json!({"charge": charge, "request_id": "r1"}),
            )
            .await;
        assert_eq!(
            r.json()["invoices"][0]["refunded_cents"],
            900,
            "{}",
            r.text()
        );
    }
    assert_eq!(s.plays(me).await, StatusCode::PAYMENT_REQUIRED);

    // Another month, so there is something to pay out.
    s.at(T0 + 30 * DAY).await;
    let t = s.get(&s.owner, "/api/admin/billing").await["totals"].clone();
    assert_eq!(t["subscriptions_cents"], 1800);
    assert_eq!(t["refunds_cents"], 900);
    assert_eq!(t["balance_cents"], 1800 - 900 - 2 * 56);
    let r = s
        .post(&s.owner, "/api/admin/billing/payouts", json!({}))
        .await;
    assert_eq!(r.json()["amount_cents"], 788, "{}", r.text());
    let r = s
        .post(&s.owner, "/api/admin/billing/payouts", json!({}))
        .await;
    assert_eq!(r.status, StatusCode::CONFLICT, "nothing left");
    let p = s.get(&s.owner, "/api/admin/billing/payouts").await;
    assert_eq!(
        p["payouts"],
        json!([{"at": T0 + 30 * DAY, "amount_cents": 788}])
    );
    let t = s.get(&s.owner, "/api/admin/billing").await["totals"].clone();
    assert_eq!(
        (t["balance_cents"].as_i64(), t["paid_out_cents"].as_i64()),
        (Some(0), Some(788))
    );
}

#[tokio::test]
async fn price_changes_and_trials() {
    let s = Shop::new().await;
    let me = &s.guest;
    let plan_uri = format!("/api/admin/plans/{}", s.big);
    let patch = |body: Value| {
        s.h.json(Method::PATCH, &s.a.host, &plan_uri, Some(&s.owner), body)
    };
    s.card(me, "test_ok").await;
    s.subscribe(me, &s.big).await;
    s.at(T0 + DAY).await;
    assert_eq!(
        patch(json!({"price_cents": 20})).await.json()["field"],
        "price_cents"
    );
    assert_eq!(
        patch(json!({"price_cents": 0})).await.json()["field"],
        "price_cents"
    );
    // New members only, then everyone.
    assert_eq!(
        patch(json!({"price_cents": 2500})).await.status,
        StatusCode::OK
    );
    s.at(T0 + 30 * DAY).await;
    assert_eq!(s.moved(), (2, 3800));
    patch(json!({"price_cents": 2600, "existing_members": true, "trial_days": 7})).await;
    s.at(T0 + 61 * DAY).await;
    assert_eq!(s.moved(), (3, 3800 + 2600));

    // First for new members only, then the very same price for everyone.
    patch(json!({"price_cents": 2700, "trial_days": 7})).await;
    s.at(T0 + 61 * DAY + 60).await;
    patch(json!({"price_cents": 2700, "existing_members": true})).await;
    s.at(T0 + 91 * DAY).await;
    assert_eq!(s.moved(), (4, 6400 + 2700));
    s.post(me, "/api/billing/subscription/cancel", json!({"now": true}))
        .await;

    // A new member gets the trial: access now, first charge a week later.
    let other = &s.h.session_for(&s.a.id, &s.a.member_id).await;
    s.card(other, "test_ok").await;
    let r = s.subscribe(other, &s.big).await;
    assert_eq!(r.json()["subscription"]["state"], "trial");
    assert_eq!(s.moved().0, 4);
    s.post(
        other,
        "/api/billing/subscription/cancel",
        json!({"now": true}),
    )
    .await;
    // Not a second trial.
    s.at(T0 + 92 * DAY).await;
    let r = s.subscribe(other, &s.big).await;
    assert_eq!(r.json()["subscription"]["state"], "active", "{}", r.text());
    assert_eq!(s.moved(), (5, 6400 + 2 * 2700));
    // A withdrawn plan is not sold, and stops nobody.
    patch(json!({"active": false})).await;
    let r = s.subscribe(other, &s.big).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
}

/// The same request id again (a double click, a retry after a lost answer)
/// returns the first answer and does nothing. Two members may use the same.
#[tokio::test]
async fn a_repeated_request_is_answered_once() {
    let s = Shop::new().await;
    let other = &s.h.session_for(&s.a.id, &s.a.member_id).await;
    for who in [&s.guest, other] {
        s.card(who, "test_ok").await;
        let body = json!({ "plan_id": s.a.plan, "request_id": "same" });
        let (a, b) = tokio::join!(
            s.post(who, "/api/billing/subscription", body.clone()),
            s.post(who, "/api/billing/subscription", body.clone())
        );
        assert_eq!((a.status, b.status), (StatusCode::OK, StatusCode::OK));
        s.at(s.h.state.db.billing().clock() + 60).await;
        let c = s.post(who, "/api/billing/subscription", body).await;
        assert_eq!(c.status, StatusCode::OK);
    }
    assert_eq!(s.moved(), (2, 1800));
}

/// A refused request stays refused when it arrives again, even if by then it
/// could be carried out.
#[tokio::test]
async fn a_refused_request_does_not_come_true_later() {
    let s = Shop::new().await;
    let me = &s.guest;
    s.card(me, "test_ok").await;
    let late = json!({"now": true, "request_id": "old"});
    let uri = "/api/billing/subscription/cancel";
    let r = s.post(me, uri, late.clone()).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "nothing to cancel");
    s.subscribe(me, &s.a.plan).await;
    let r = s.post(me, uri, late).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    let b = s.get(me, "/api/billing").await;
    assert_eq!(b["subscription"]["state"], "active");
}

#[tokio::test]
async fn card_numbers_are_refused_and_stored_nowhere() {
    let s = Shop::new().await;
    for bad in ["4242424242424242", "4242 4242 4242 4242", "tok_visa", ""] {
        let r = s.card(&s.guest, bad).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{bad}");
        assert_eq!(r.json()["field"], "payment_method");
    }
    s.card(&s.guest, "test_ok").await;
    for f in ["studio.db", "studio.db-wal"] {
        let bytes = std::fs::read(s.h.dir.path().join(f)).unwrap();
        assert!(!bytes.windows(12).any(|w| w == b"424242424242"), "{f}");
    }
}

/// Without a provider: no checkout, said plainly, and nothing simulated.
/// Import, renewal dates and cancelling still work.
#[tokio::test]
async fn without_a_provider_checkout_is_unavailable() {
    let h = Harness::with(|c| c.payments = PaymentsChoice::None).await;
    h.state.db.billing().freeze_clock(Some(T0));
    let a = seed_tenant(&h, "alpha", "AAA", "public", "open").await;
    let me = h.session_for(&a.id, &a.guest_id).await;
    let owner = h.session_for(&a.id, &a.owner_id).await;
    let b = h.get(&a.host, "/api/billing", Some(&me)).await.json();
    assert_eq!(b["mode"], "unavailable");
    assert!(b.get("test_cards").is_none());
    let cat = h.get(&a.host, "/api/catalogue", None).await.json();
    assert!(
        cat["plans"]
            .as_array()
            .unwrap()
            .iter()
            .all(|p| p["for_sale"] == false)
    );
    for (m, uri, body) in [
        (
            Method::PUT,
            "/api/billing/payment-method".to_string(),
            json!({"payment_method": "test_ok"}),
        ),
        (
            Method::POST,
            "/api/billing/subscription".into(),
            json!({"plan_id": a.plan}),
        ),
        (
            Method::PATCH,
            "/api/billing/subscription".into(),
            json!({"plan_id": a.plan}),
        ),
        (Method::POST, "/api/billing/pay".into(), json!({})),
    ] {
        let r = h.json(m, &a.host, &uri, Some(&me), body).await;
        assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{uri}");
        assert_eq!(r.json()["error"], "payments_unavailable");
    }
    let r = post(
        &h,
        &a,
        &owner,
        "/api/admin/billing/clock",
        json!({"days": 1}),
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "no moving clocks either");
    // The imported member's date still arrives, visibly.
    let ivy =
        a.db.list_users()
            .await
            .unwrap()
            .into_iter()
            .find(|u| u.email.contains("imported"))
            .unwrap();
    let ivy = h.session_for(&a.id, &ivy.id).await;
    let b = h.get(&a.host, "/api/billing", Some(&ivy)).await.json();
    let due = b["subscription"]["renews_at"].as_i64().unwrap();
    h.state.db.billing().freeze_clock(Some(due));
    h.state.billing.tick(&h.state.db).await.unwrap();
    let b = h.get(&a.host, "/api/billing", Some(&ivy)).await.json();
    assert_eq!(b["subscription"]["state"], "needs_card");
    let r = post(
        &h,
        &a,
        &ivy,
        "/api/billing/subscription/cancel",
        json!({"now": true}),
    )
    .await;
    assert_eq!(r.json()["subscription"]["state"], "ended", "{}", r.text());
}

/// Staff grants and free titles work as before, next to billing.
#[tokio::test]
async fn staff_grants_and_free_titles_do_not_need_billing() {
    let s = Shop::new().await;
    let me = &s.guest;
    let free = format!("/api/videos/{}/play", s.a.video_free);
    assert_eq!(s.post(me, &free, json!({})).await.status, StatusCode::OK);
    let grant = |status: &str| {
        s.a.db.set_subscription(
            &s.a.guest_id,
            &s.a.plan,
            Box::leak(status.to_string().into_boxed_str()),
            None,
        )
    };
    grant("active").await.unwrap();
    assert_eq!(s.plays(me).await, StatusCode::OK);
    // A grant also carries a member whose own subscription ended.
    s.card(me, "test_ok").await;
    s.subscribe(me, &s.a.plan).await;
    s.post(me, "/api/billing/subscription/cancel", json!({"now": true}))
        .await;
    assert_eq!(s.plays(me).await, StatusCode::OK);
    grant("canceled").await.unwrap();
    assert_eq!(s.plays(me).await, StatusCode::PAYMENT_REQUIRED);
}

/// An owner moves the billing clock and watches a year go by.
#[tokio::test]
async fn the_demo_clock_runs_renewals() {
    let s = Shop::new().await;
    s.card(&s.guest, "test_ok").await;
    s.subscribe(&s.guest, &s.a.plan).await;
    let mv = |who: &Login, days: i64| {
        let who = who.clone();
        let s = &s;
        async move {
            s.post(&who, "/api/admin/billing/clock", json!({ "days": days }))
                .await
        }
    };
    assert_eq!(mv(&s.guest, 5).await.status, StatusCode::FORBIDDEN);
    assert_eq!(mv(&s.owner, 0).await.status, StatusCode::BAD_REQUEST);
    let r = mv(&s.owner, 365).await;
    assert_eq!(r.json()["now"], T0 + 365 * DAY, "{}", r.text());
    assert_eq!(s.moved(), (13, 13 * 900));
    // The owner's page and the member's agree on what day it is.
    assert_eq!(s.get(&s.guest, "/api/billing").await["now"], T0 + 365 * DAY);
    assert_eq!(s.plays(&s.guest).await, StatusCode::OK);
    // Another tenant's clock has not moved.
    let b = seed_tenant(&s.h, "bravo", "BBB", "public", "open").await;
    assert_eq!(b.db.billing_clock_offset().await.unwrap(), 0);
}

/// A renewal the timer has not got to yet does not lock out a member in good
/// standing; one that failed does.
#[tokio::test]
async fn a_late_timer_does_not_lock_members_out() {
    let s = Shop::new().await;
    s.card(&s.guest, "test_ok").await;
    s.subscribe(&s.guest, &s.a.plan).await;
    s.h.state
        .db
        .billing()
        .freeze_clock(Some(T0 + 30 * DAY + 3600));
    assert_eq!(s.plays(&s.guest).await, StatusCode::OK, "an hour late");
    s.h.state.db.billing().freeze_clock(Some(T0 + 31 * DAY));
    assert_eq!(
        s.plays(&s.guest).await,
        StatusCode::PAYMENT_REQUIRED,
        "a day late"
    );
    // When it does run, it bills for the date it was due.
    s.at(T0 + 31 * DAY).await;
    assert_eq!(s.plays(&s.guest).await, StatusCode::OK);
    let inv = s.invoices(&s.guest).await;
    assert_eq!(inv[0]["at"], T0 + 30 * DAY);
}

#[tokio::test]
async fn switching_an_account_off_stops_its_billing() {
    let s = Shop::new().await;
    s.card(&s.guest, "test_ok").await;
    s.subscribe(&s.guest, &s.a.plan).await;
    let r =
        s.h.json(
            Method::PATCH,
            &s.a.host,
            &format!("/api/admin/members/{}", s.a.guest_id),
            Some(&s.owner),
            json!({"active": false}),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    s.at(T0 + 100 * DAY).await;
    assert_eq!(s.moved(), (1, 900));
}

// ----------------------------------------------------------------- import

fn doc(renew: i64, status: &str, cents: i64) -> ImportDoc {
    serde_json::from_value(json!({
        "plans": [{"source_id": "p", "name": "Old plan", "price_cents": cents, "currency": "USD", "interval": "month"},
                  {"source_id": "once", "name": "Lifetime", "price_cents": 5000, "currency": "USD", "interval": "once"}],
        "members": [{"source_id": "m", "email": "ann@old.test"}, {"source_id": "m2", "email": "bob@old.test"},
                    {"source_id": "m3", "email": "cat@old.test"}],
        "subscriptions": [
            {"source_id": "s", "member_source_id": "m", "plan_source_id": "p", "status": status, "next_renewal_at": renew, "anchor_day": null},
            {"source_id": "s2", "member_source_id": "m2", "plan_source_id": "once", "next_renewal_at": renew},
            {"source_id": "s3", "member_source_id": "m3", "plan_source_id": "p", "next_renewal_at": T0 - 5}],
    }))
    .unwrap()
}

#[tokio::test]
async fn an_import_charges_first_on_the_imported_instant() {
    let s = Shop::new().await;
    let renew = T0 + 17 * DAY + 12_345;
    let r1 = s.a.db.import(&doc(renew, "active", 1500)).await.unwrap();
    assert_eq!(r1.subscriptions_created, 3);
    // Two will not renew here, and the report says so.
    assert_eq!(r1.attention.len(), 2, "{:?}", r1.attention);
    assert!(
        r1.attention[0].starts_with("subscriptions[1]")
            && r1.attention[0].contains("does not renew")
    );
    assert!(r1.attention[1].starts_with("subscriptions[2]") && r1.attention[1].contains("future"));
    let ann = s.a.db.user_by_email("ann@old.test").await.unwrap().unwrap();
    let me = s.h.session_for(&s.a.id, &ann.id).await;
    let b = s.get(&me, "/api/billing").await;
    assert_eq!(b["needs_payment_method"], true);
    assert_eq!(b["subscription"]["renews_at"], renew);
    assert_eq!(b["subscription"]["state"], "active");
    assert_eq!(s.plays(&me).await, StatusCode::OK);

    // Again, corrected: another date and price. Still one subscription.
    let renew = renew + 3 * DAY;
    s.at(T0 + DAY).await;
    let r2 = s.a.db.import(&doc(renew, "active", 1600)).await.unwrap();
    assert_eq!((r2.subscriptions_created, r2.subscriptions_updated), (0, 3));
    let b = s.get(&me, "/api/billing").await;
    assert_eq!(b["subscription"]["renews_at"], renew);
    assert_eq!(b["subscription"]["price_cents"], 1600);
    // The very same document changes nothing at all.
    let rows = s.a.db.debug_dump().await.unwrap();
    s.a.db.import(&doc(renew, "active", 1600)).await.unwrap();
    let again = s.a.db.debug_dump().await.unwrap();
    for t in [
        "billing_records",
        "billing_index",
        "billing_jobs",
        "billing_links",
        "subscriptions",
    ] {
        assert_eq!(rows[t], again[t], "{t}");
    }

    s.card(&me, "test_ok").await;
    s.at(renew - 1).await;
    assert_eq!(
        s.moved(),
        (0, 0),
        "importing and adding a card charge nobody"
    );
    s.at(renew).await;
    assert_eq!(s.moved(), (1, 1600));
    let inv = s.invoices(&me).await;
    assert_eq!((inv.len(), inv[0]["paid_at"].as_i64()), (1, Some(renew)));

    // Now it is billed here: the old platform's document no longer counts.
    let r3 =
        s.a.db
            .import(&doc(renew + 9 * DAY, "canceled", 100))
            .await
            .unwrap();
    assert!(
        r3.attention
            .iter()
            .any(|x| x.contains("already billed here"))
    );
    assert_eq!(
        s.get(&me, "/api/billing").await["subscription"]["state"],
        "active"
    );
    assert_eq!(s.moved(), (1, 1600));
}

/// Importing on or after the renewal instant, before the timer has run it,
/// must not charge either.
#[tokio::test]
async fn an_import_never_runs_a_renewal_that_is_due() {
    let s = Shop::new().await;
    let renew = T0 + 5 * DAY;
    s.a.db.import(&doc(renew, "active", 1500)).await.unwrap();
    let ann = s.a.db.user_by_email("ann@old.test").await.unwrap().unwrap();
    let me = s.h.session_for(&s.a.id, &ann.id).await;
    s.card(&me, "test_ok").await;
    s.h.state.db.billing().freeze_clock(Some(renew + 10));
    let r =
        s.a.db
            .import(&doc(renew + 9 * DAY, "active", 1500))
            .await
            .unwrap();
    assert!(
        r.attention
            .iter()
            .any(|x| x.contains("already billed here"))
    );
    assert_eq!(s.moved(), (0, 0));
    s.at(renew + 10).await;
    assert_eq!(s.moved(), (1, 1500));
}

#[tokio::test]
async fn an_imported_member_without_a_card_is_visible_not_lost() {
    let s = Shop::new().await;
    let renew = T0 + 5 * DAY;
    s.a.db.import(&doc(renew, "active", 1500)).await.unwrap();
    let ann = s.a.db.user_by_email("ann@old.test").await.unwrap().unwrap();
    let me = s.h.session_for(&s.a.id, &ann.id).await;
    let list = |v: Value| -> Vec<(String, String)> {
        v["attention"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| {
                (
                    x["email"].as_str().unwrap().to_string(),
                    x["state"].as_str().unwrap().to_string(),
                )
            })
            .collect()
    };
    let before = list(s.get(&s.owner, "/api/admin/billing").await);
    assert!(
        before.contains(&("ann@old.test".into(), "no_card_yet".into())),
        "{before:?}"
    );
    s.at(renew).await;
    let after = list(s.get(&s.owner, "/api/admin/billing").await);
    assert!(
        after.contains(&("ann@old.test".into(), "needs_card".into())),
        "{after:?}"
    );
    let members = s.get(&s.owner, "/api/admin/members").await;
    let row = members["members"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["email"] == "ann@old.test")
        .unwrap()
        .clone();
    assert_eq!(
        (row["billing"].as_str(), row["subscribed"].as_bool()),
        (Some("needs_card"), Some(false))
    );
    let b = s.get(&me, "/api/billing").await["subscription"].clone();
    assert_eq!(b["state"], "needs_card");
    assert_eq!(b["last_failure"], "no_payment_method");
    assert_eq!(b["amount_due_cents"], 1500);
    assert_eq!(s.plays(&me).await, StatusCode::PAYMENT_REQUIRED);
    // A card and one click put them back, on the same cycle.
    s.at(renew + DAY).await;
    s.card(&me, "test_ok").await;
    let r = s.post(&me, "/api/billing/pay", json!({})).await;
    assert_eq!(r.json()["subscription"]["state"], "active", "{}", r.text());
    assert_eq!(s.plays(&me).await, StatusCode::OK);
}

#[tokio::test]
async fn an_import_cancelled_before_its_first_charge_stops() {
    let s = Shop::new().await;
    s.a.db
        .import(&doc(T0 + 5 * DAY, "active", 1500))
        .await
        .unwrap();
    let ann = s.a.db.user_by_email("ann@old.test").await.unwrap().unwrap();
    let me = s.h.session_for(&s.a.id, &ann.id).await;
    s.card(&me, "test_ok").await;
    s.a.db
        .import(&doc(T0 + 5 * DAY, "canceled", 1500))
        .await
        .unwrap();
    s.at(T0 + 50 * DAY).await;
    assert_eq!(s.moved(), (0, 0));
    assert_eq!(
        s.get(&me, "/api/billing").await["subscription"]["state"],
        "ended"
    );
    // The old platform had it wrong: active after all.
    let later = T0 + 60 * DAY;
    s.a.db.import(&doc(later, "active", 1500)).await.unwrap();
    s.at(later).await;
    assert_eq!(s.moved(), (1, 1500));
}

/// A member who cancelled here stays cancelled, whatever the old platform's
/// list still says.
#[tokio::test]
async fn an_import_does_not_revive_what_the_member_cancelled() {
    let s = Shop::new().await;
    s.a.db
        .import(&doc(T0 + 5 * DAY, "active", 1500))
        .await
        .unwrap();
    let ann = s.a.db.user_by_email("ann@old.test").await.unwrap().unwrap();
    let me = s.h.session_for(&s.a.id, &ann.id).await;
    s.card(&me, "test_ok").await;
    s.post(
        &me,
        "/api/billing/subscription/cancel",
        json!({"now": true}),
    )
    .await;
    let r =
        s.a.db
            .import(&doc(T0 + 5 * DAY, "active", 1500))
            .await
            .unwrap();
    assert!(r.attention.iter().any(|x| x.contains("ended here")));
    s.at(T0 + 50 * DAY).await;
    assert_eq!(s.moved(), (0, 0));
}
