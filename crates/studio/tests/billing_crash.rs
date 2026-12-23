//! A crash or a lost answer at any point neither loses nor repeats a charge.
//!
//! `every_command_survives_every_crash_point` stops the server at each point
//! of each command that moves money, restarts it on the same files, and
//! compares what the provider moved with what the books say. The provider
//! (the simulator with its own log) plays the outside world: what it did
//! before the crash stays done.
//!
//! `a_killed_process_...` does the same with a real process and `abort()`.

mod common;
use axum::http::{Method, StatusCode};
use common::*;
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering::SeqCst};
use studio::billing::payments::{NoPayments, Payments, TestPayments};
use studio::billing::{Billing, BillingFail, Done, Fault, Point, What};
use studio::db::{TenantDb, Want, plan_spec};
use studio::ids::TenantId;
use studio_billing::provider::*;
use studio_billing::{Account, Timestamp};

const DAY: i64 = 86_400;
const T0: i64 = 1_774_958_400; // 2026-03-31 12:00:00 UTC

/// What the provider moved: (charges, their sum, refunds and payouts told).
fn moved(h: &Harness, t: &TenantId) -> (usize, i64, u64) {
    let sim = h.state.billing.test_payments().unwrap().sim(t).unwrap();
    let s = sim.lock().unwrap();
    let (n, sum) = s.sim().successful_charges();
    (n, sum, s.sim().payouts())
}

/// The books agree with the provider, balance, and nothing is left hanging.
async fn check_books(h: &Harness, db: &TenantDb, ctx: &str) {
    assert!(
        db.billing_pending().await.unwrap().is_none(),
        "{ctx}: still pending"
    );
    let all = db
        .billing_read(&Want {
            everything: true,
            ..Want::default()
        })
        .await
        .unwrap();
    let e = &all.engine;
    let l = e.ledger(studio::db::SELF).unwrap();
    l.verify().unwrap_or_else(|x| panic!("{ctx}: {x}"));
    let booked = (
        e.charges().len(),
        e.charges().iter().map(|c| c.amount).sum::<i64>(),
        l.transactions()
            .iter()
            .filter(|t| t.kind == studio_billing::TxKind::Payout)
            .count() as u64,
    );
    assert_eq!(moved(h, db.tenant_id()), booked, "{ctx}: provider vs books");
    let mut refs: Vec<_> = e.charges().iter().map(|c| &c.provider_ref).collect();
    refs.sort();
    refs.dedup();
    assert_eq!(
        refs.len(),
        e.charges().len(),
        "{ctx}: one charge booked twice"
    );
}

/// Fail once, at the `skip`-th time `point` is reached.
fn fail_at(h: &Harness, point: Point, fault: Fault, skip: u64) -> Arc<AtomicU64> {
    let (seen, fired) = (AtomicU64::new(0), Arc::new(AtomicU64::new(0)));
    let f = fired.clone();
    h.state.billing.set_fault_hook(Some(Arc::new(move |p, _| {
        if p == point && f.load(SeqCst) == 0 && seen.fetch_add(1, SeqCst) == skip {
            f.store(1, SeqCst);
            return fault;
        }
        Fault::None
    })));
    fired
}

struct Scene {
    h: Harness,
    host: String,
    id: TenantId,
    me: Login,
    owner: Login,
    guest_id: String,
}

impl Scene {
    fn db(&self) -> TenantDb {
        self.h.state.db.tenant(&self.id)
    }
    async fn send(&self, who: &Login, m: Method, uri: &str, body: Value) -> Resp {
        self.h.json(m, &self.host, uri, Some(who), body).await
    }
    async fn restart(self) -> Scene {
        let clock = self.h.state.db.billing().clock();
        let h = self.h.restart().await;
        h.state.db.billing().freeze_clock(Some(clock));
        Scene { h, ..self }
    }
}

/// A studio whose member subscribed a month ago, minus a second: the renewal
/// is due in one second. There is a balance to pay out and a title for rent.
async fn scene() -> (Scene, Fixture, String) {
    let h = Harness::new().await;
    h.state.db.billing().freeze_clock(Some(T0));
    let a = seed_tenant(&h, "alpha", "AAA", "public", "open").await;
    let me = h.session_for(&a.id, &a.guest_id).await;
    let owner = h.session_for(&a.id, &a.owner_id).await;
    let yearly =
        a.db.create_plan("Yearly", 9000, "USD", "year")
            .await
            .unwrap();
    a.db.set_offer(
        &a.video_paid,
        Some(2 * DAY),
        true,
        Some(399),
        studio_billing::Currency::Usd,
    )
    .await
    .unwrap();
    let s = Scene {
        h,
        host: a.host.clone(),
        id: a.id.clone(),
        me,
        owner,
        guest_id: a.guest_id.clone(),
    };
    for (m, uri, body) in [
        (
            Method::PUT,
            "/api/billing/payment-method",
            json!({"payment_method": "test_ok"}),
        ),
        (
            Method::POST,
            "/api/billing/subscription",
            json!({"plan_id": a.plan}),
        ),
    ] {
        let r = s.send(&s.me, m, uri, body).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    }
    (s, a, yearly.id)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_command_survives_every_crash_point() {
    let mut runs = 0;
    let points = [
        (Point::Recorded, Fault::Crash),
        (Point::BeforeCall, Fault::Crash),
        (Point::AfterCall, Fault::Crash),
        (Point::AfterCall, Fault::LostAnswer),
        (Point::BeforeSave, Fault::Crash),
        (Point::AfterSave, Fault::Crash),
    ];
    for command in [
        "rent", "yearly", "payout", "refund", "pay", "renewal", "card",
    ] {
        for (point, fault) in points {
            // After the crash the caller either asks again with the same
            // request id, or never comes back and only the timer runs.
            for asks_again in [true, false] {
                let ctx = format!("{command} {point:?} {fault:?} asks_again={asks_again}");
                let (mut s, a, yearly) = scene().await;
                let id = json!("req-1");
                let (who, m, uri, body) = match command {
                    "rent" => (
                        s.me.clone(),
                        Method::POST,
                        format!("/api/videos/{}/buy", a.video_paid),
                        json!({"kind": "rent", "request_id": id}),
                    ),
                    "yearly" => (
                        s.me.clone(),
                        Method::PATCH,
                        "/api/billing/subscription".into(),
                        json!({"plan_id": yearly, "request_id": id}),
                    ),
                    "payout" => (
                        s.owner.clone(),
                        Method::POST,
                        "/api/admin/billing/payouts".into(),
                        json!({"request_id": id}),
                    ),
                    "refund" => (
                        s.owner.clone(),
                        Method::POST,
                        format!("/api/admin/members/{}/billing/refund", s.guest_id),
                        json!({"charge": 0, "amount_cents": 100, "request_id": id}),
                    ),
                    "card" => (
                        s.me.clone(),
                        Method::PUT,
                        "/api/billing/payment-method".into(),
                        json!({"payment_method": "test_recovers"}),
                    ),
                    "pay" => {
                        // First let the renewal fail, then fix the card.
                        let set = |c: &str| {
                            let b = json!({ "payment_method": c });
                            s.send(&s.me, Method::PUT, "/api/billing/payment-method", b)
                        };
                        set("test_declined").await;
                        s.h.state.db.billing().freeze_clock(Some(T0 + 30 * DAY));
                        s.h.state.billing.tick(&s.h.state.db).await.unwrap();
                        set("test_ok").await;
                        (
                            s.me.clone(),
                            Method::POST,
                            "/api/billing/pay".into(),
                            json!({"request_id": id}),
                        )
                    }
                    _ => (s.me.clone(), Method::GET, String::new(), Value::Null),
                };
                let before = moved(&s.h, &s.id);
                let fired = fail_at(&s.h, point, fault, 0);
                if command == "renewal" {
                    s.h.state.db.billing().freeze_clock(Some(T0 + 30 * DAY));
                    s.h.state.billing.tick(&s.h.state.db).await.unwrap();
                } else {
                    let r = s.send(&who, m.clone(), &uri, body.clone()).await;
                    assert_eq!(
                        r.status,
                        StatusCode::SERVICE_UNAVAILABLE,
                        "{ctx}: {}",
                        r.text()
                    );
                    assert_eq!(r.json()["error"], "payment_pending");
                }
                assert_eq!(fired.load(SeqCst), 1, "{ctx}: the fault was hit");
                if fault == Fault::Crash {
                    s = s.restart().await;
                }
                if asks_again && command != "renewal" {
                    let r = s.send(&who, m, &uri, body).await;
                    assert_eq!(r.status, StatusCode::OK, "{ctx}: {}", r.text());
                }
                // Someone else's command, then the timer.
                s.h.state.billing.tick(&s.h.state.db).await.unwrap();
                s.h.state.billing.tick(&s.h.state.db).await.unwrap();
                let after = moved(&s.h, &s.id);
                let want = match command {
                    "rent" => (1, 399, 0),
                    "yearly" => (1, 9000 - 900, 0), // the whole month is credited
                    "payout" => (0, 0, 1),
                    "pay" | "renewal" => (1, 900, 0),
                    _ => (0, 0, 0),
                };
                assert_eq!(
                    (after.0 - before.0, after.1 - before.1, after.2 - before.2),
                    want,
                    "{ctx}: exactly once"
                );
                check_books(&s.h, &s.db(), &ctx).await;
                let w = s.db().billing_read(&Want::default()).await.unwrap();
                let l = w.engine.ledger(studio::db::SELF).unwrap();
                let refunded = if command == "refund" { 100 } else { 0 };
                assert_eq!(l.balance(Account::Refunds), refunded, "{ctx}");
                runs += 1;
            }
        }
    }
    println!("crash matrix: {runs} runs, 0 lost, 0 repeated");
}

/// The next thing to happen after a crash is another member signing up. They
/// must wait for the interrupted command, and must not get its numbers.
#[tokio::test]
async fn another_member_cannot_step_into_an_interrupted_charge() {
    let (s, a, _) = scene().await;
    fail_at(&s.h, Point::BeforeSave, Fault::Crash, 0);
    let rent = format!("/api/videos/{}/buy", a.video_paid);
    let r = s
        .send(&s.me, Method::POST, &rent, json!({"kind": "rent"}))
        .await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE);
    let s = s.restart().await;
    let other = s.h.session_for(&s.id, &a.member_id).await;
    s.send(
        &other,
        Method::PUT,
        "/api/billing/payment-method",
        json!({"payment_method": "test_ok"}),
    )
    .await;
    let r = s
        .send(&other, Method::POST, &rent, json!({"kind": "rent"}))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert_eq!(
        moved(&s.h, &s.id).0,
        3,
        "sign-up, rental, the other's rental"
    );
    let mine = s.h.get(&s.host, "/api/billing", Some(&s.me)).await.json();
    assert_eq!(mine["purchases"].as_array().unwrap().len(), 1);
    check_books(&s.h, &s.db(), "two members").await;
}

/// The recovery itself is interrupted, several times over.
#[tokio::test]
async fn recovery_can_be_interrupted_too() {
    let (mut s, a, _) = scene().await;
    let rent = format!("/api/videos/{}/buy", a.video_paid);
    for point in [
        Point::AfterCall,
        Point::BeforeSave,
        Point::BeforeCall,
        Point::BeforeSave,
    ] {
        fail_at(&s.h, point, Fault::Crash, 0);
        let r = s
            .send(
                &s.me,
                Method::POST,
                &rent,
                json!({"kind": "rent", "request_id": "x"}),
            )
            .await;
        assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE);
        s = s.restart().await;
    }
    s.h.state.billing.tick(&s.h.state.db).await.unwrap();
    assert_eq!(moved(&s.h, &s.id).1, 900 + 399);
    check_books(&s.h, &s.db(), "again and again").await;
}

/// While an answer is outstanding an import must not touch billing, and a
/// renewal batch interrupted half-way charges the first half once.
#[tokio::test]
async fn a_batch_of_renewals_interrupted_half_way() {
    let (s, a, _) = scene().await;
    // Nine more members on the same second.
    let plan = plan_spec(&a.db.plan(&a.plan).await.unwrap().unwrap()).unwrap();
    for i in 0..9 {
        let u =
            a.db.create_user(&format!("m{i}@x.test"), "", studio::db::Role::Member, None)
                .await
                .unwrap();
        for what in [
            What::SetCard {
                user: u.id.clone(),
                token: format!("pm_test_ok_{T0}"),
            },
            What::Subscribe {
                user: u.id.clone(),
                plan: plan.clone(),
                trial_days: None,
                coupon: None,
            },
        ] {
            let key = studio::ids::new_id("k");
            s.h.state.billing.run(&a.db, &key, what).await.unwrap();
        }
    }
    s.h.state.db.billing().freeze_clock(Some(T0 + 30 * DAY));
    fail_at(&s.h, Point::AfterCall, Fault::Crash, 4);
    s.h.state.billing.tick(&s.h.state.db).await.unwrap();
    assert_eq!(moved(&s.h, &s.id).0, 15, "five of ten were charged");
    let s = s.restart().await;
    let doc = serde_json::from_value(json!({
        "plans": [{"source_id": "p", "name": "x", "price_cents": 700}],
        "members": [{"source_id": "m", "email": "x@old.test"}],
        "subscriptions": [{"source_id": "s", "member_source_id": "m", "plan_source_id": "p",
                           "next_renewal_at": T0 + 90 * DAY}]}))
    .unwrap();
    assert!(
        matches!(s.db().import(&doc).await, Err(studio::db::DbError::Busy)),
        "the import waits for the interrupted batch"
    );
    s.h.state.billing.tick(&s.h.state.db).await.unwrap();
    assert_eq!(moved(&s.h, &s.id), (20, 20 * 900, 0));
    check_books(&s.h, &s.db(), "batch").await;
    s.db().import(&doc).await.unwrap();
}

/// A browser that goes away while its payment is being made does not stop it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_caller_that_disconnects_does_not_interrupt_the_payment() {
    let (s, a, _) = scene().await;
    s.h.state.billing.set_fault_hook(Some(Arc::new(|p, _| {
        if p == Point::BeforeCall {
            std::thread::sleep(std::time::Duration::from_millis(300));
        }
        Fault::None
    })));
    let rent = format!("/api/videos/{}/buy", a.video_paid);
    let request = s.send(&s.me, Method::POST, &rent, json!({"kind": "rent"}));
    // Dropping the future is what the server does to a handler whose client
    // has closed the connection.
    let gone = tokio::time::timeout(std::time::Duration::from_millis(80), request).await;
    assert!(gone.is_err(), "still waiting for the provider");
    for _ in 0..100 {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        if s.db().billing_pending().await.unwrap().is_none() {
            break;
        }
    }
    assert_eq!(moved(&s.h, &s.id).0, 2);
    check_books(&s.h, &s.db(), "disconnected").await;
}

// ------------------------------------------------ a provider with a memory

/// A provider whose keys expire, wrapped around the test one.
struct Forgetful(Arc<TestPayments>, i64);

impl Payments for Forgetful {
    fn is_test(&self) -> bool {
        true
    }
    fn provider(&self, t: &TenantId) -> Result<Box<dyn PaymentProvider + Send>, String> {
        self.0.provider(t)
    }
    fn accept(&self, sent: &str, at: Timestamp) -> Option<String> {
        self.0.accept(sent, at)
    }
    fn describe(&self, m: &str) -> String {
        self.0.describe(m)
    }
    fn key_lifetime_secs(&self) -> Option<i64> {
        Some(self.1)
    }
    fn batch(&self) -> i64 {
        1
    }
}

/// Stripe forgets keys after a day and says not to retry an unknown outcome
/// after that. An interrupted command older than that is not run again: it
/// stays, visibly, for somebody to compare with the provider.
#[tokio::test]
async fn a_command_too_old_to_repeat_safely_is_left_for_a_person() {
    let (s, a, _) = scene().await;
    let sims = s.h.state.billing.test_payments().unwrap().clone();
    fail_at(&s.h, Point::AfterCall, Fault::Crash, 0);
    let rent = format!("/api/videos/{}/buy", a.video_paid);
    s.send(&s.me, Method::POST, &rent, json!({"kind": "rent"}))
        .await;
    let before = moved(&s.h, &s.id);
    let late = Arc::new(Billing::with_provider(Arc::new(Forgetful(sims.clone(), 0))));
    assert!(matches!(
        late.recover(&s.db()).await,
        Err(BillingFail::Pending)
    ));
    let r = late.run(&s.db(), "k", What::Payout).await;
    assert!(
        matches!(r, Err(BillingFail::Pending)),
        "nothing overtakes it"
    );
    assert_eq!(moved(&s.h, &s.id), before);
    let staff =
        s.h.get(&s.host, "/api/admin/billing", Some(&s.owner))
            .await
            .json();
    assert!(
        staff["waiting_since"].as_i64().is_some(),
        "staff can see it"
    );
    // In time, it is simply finished.
    let soon = Arc::new(Billing::with_provider(Arc::new(Forgetful(sims, 86_400))));
    assert!(soon.recover(&s.db()).await.unwrap());
    assert_eq!(moved(&s.h, &s.id), before);
    check_books(&s.h, &s.db(), "in time").await;
}

/// The provider is taken out of the configuration while members have cards:
/// their renewals are held, not failed, and go through when it is back.
#[tokio::test]
async fn renewals_wait_for_a_missing_provider() {
    let (s, _, _) = scene().await;
    s.h.state.db.billing().freeze_clock(Some(T0 + 30 * DAY));
    let none = Arc::new(Billing::new(Default::default(), true, s.h.dir.path()).unwrap());
    none.tick(&s.h.state.db).await.unwrap();
    assert!(s.db().billing_pending().await.unwrap().is_some());
    let mut p = NoPayments;
    assert!(
        p.create_customer(&CreateCustomer {
            reference: "x".into(),
            idempotency_key: "x".into()
        })
        .unwrap_err()
        .outcome_unknown
    );
    s.h.state.billing.tick(&s.h.state.db).await.unwrap();
    let b = s.h.get(&s.host, "/api/billing", Some(&s.me)).await.json();
    assert_eq!(b["subscription"]["state"], "active");
    assert_eq!(moved(&s.h, &s.id), (2, 1800, 0));
}

/// Two servers on one database (a rolling deploy): both try the same work and
/// it is done once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_servers_on_one_database_do_not_charge_twice() {
    let (s, a, _) = scene().await;
    let sims = s.h.state.billing.test_payments().unwrap().clone();
    let path = s.h.dir.path().join("studio.db");
    let mut servers = Vec::new();
    for _ in 0..2 {
        // Its own connections and its own locks; the provider is shared.
        let db = studio::db::Db::open(&path).await.unwrap();
        db.billing().freeze_clock(Some(T0 + 30 * DAY));
        let b = Arc::new(Billing::with_provider(Arc::new(Forgetful(
            sims.clone(),
            86_400,
        ))));
        servers.push((db, b));
    }
    let offer = a.db.offers_for(&a.video_paid).await.unwrap()[0]
        .spec()
        .unwrap();
    let tasks = servers.iter().map(|(db, b)| {
        let (tdb, offer) = (db.tenant(&a.id), offer.clone());
        let (b, db, user) = (b.clone(), db.clone(), a.guest_id.clone());
        async move {
            for i in 0..20 {
                b.tick(&db).await.unwrap();
                let what = What::Buy {
                    user: user.clone(),
                    offer: offer.clone(),
                    once: false,
                };
                // The same twenty requests from both.
                loop {
                    match b.run(&tdb, &format!("k{i}"), what.clone()).await {
                        Ok(d) => break assert_eq!(d, Done::Ok),
                        Err(BillingFail::Pending) => continue,
                        Err(e) => panic!("{e:?}"),
                    }
                }
            }
        }
    });
    futures_util::future::join_all(tasks).await;
    assert_eq!(moved(&s.h, &s.id), (22, 1800 + 20 * 399, 0));
    check_books(&s.h, &s.db(), "two servers").await;
}

// ----------------------------------------------------------- a real process

const CHILD_DIR: &str = "STUDIO_CRASH_TEST_DIR";

/// Runs only as a child of the test below: opens the server on the given
/// files, keeps renting for the member, and dies by `abort()` in the middle.
#[tokio::test]
async fn crash_child() {
    let Ok(dir) = std::env::var(CHILD_DIR) else {
        return;
    };
    let die_at: u64 = std::env::var("STUDIO_CRASH_TEST_AT")
        .unwrap()
        .parse()
        .unwrap();
    let state = studio::state::AppState::open(test_config(std::path::Path::new(&dir)))
        .await
        .unwrap();
    let job: Value =
        serde_json::from_slice(&std::fs::read(format!("{dir}/job.json")).unwrap()).unwrap();
    let t = state
        .db
        .platform()
        .tenant_by_slug("alpha")
        .await
        .unwrap()
        .unwrap();
    let db = state.db.tenant(&t.id);
    let n = Arc::new(AtomicU64::new(0));
    let clock = Arc::new(AtomicI64::new(job["clock"].as_i64().unwrap()));
    state.db.billing().freeze_clock(Some(clock.load(SeqCst)));
    state.billing.set_fault_hook(Some(Arc::new(move |_, _| {
        if n.fetch_add(1, SeqCst) == die_at {
            std::process::abort();
        }
        Fault::None
    })));
    let offer = db.offers_for(job["video"].as_str().unwrap()).await.unwrap()[0]
        .spec()
        .unwrap();
    for i in job["from"].as_i64().unwrap().. {
        std::fs::write(format!("{dir}/asked"), i.to_string()).unwrap();
        let what = What::Buy {
            user: job["user"].as_str().unwrap().into(),
            offer: offer.clone(),
            once: false,
        };
        let _ = state.billing.run(&db, &format!("rent-{i}"), what).await;
        std::fs::write(format!("{dir}/answered"), i.to_string()).unwrap();
        state
            .db
            .billing()
            .freeze_clock(Some(clock.fetch_add(3 * DAY, SeqCst) + 3 * DAY));
        state.billing.tick(&state.db).await.unwrap();
    }
}

#[tokio::test]
async fn a_killed_process_neither_loses_nor_repeats_a_charge() {
    let (s, a, _) = scene().await;
    let dir = s.h.dir.path().to_path_buf();
    let mut from = 0;
    let mut clock = T0;
    let mut deaths = 0;
    // Close our own copy while a child runs; reopen to look.
    let mut s = Some(s);
    for die_at in 0..24u64 {
        let scene = s.take().unwrap();
        std::fs::write(
            dir.join("job.json"),
            json!({"user": a.guest_id, "video": a.video_paid, "from": from, "clock": clock})
                .to_string(),
        )
        .unwrap();
        scene.h.state.db.close().await;
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["crash_child", "--exact", "--nocapture"])
            .env(CHILD_DIR, &dir)
            .env("STUDIO_CRASH_TEST_AT", (die_at % 12).to_string())
            .output()
            .unwrap();
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(out.status.signal(), Some(6), "aborted: {:?}", out);
        deaths += 1;
        let read = |f: &str| -> i64 {
            std::fs::read_to_string(dir.join(f))
                .ok()
                .and_then(|t| t.parse().ok())
                .unwrap_or(-1)
        };
        let asked = read("asked");
        clock += 40 * DAY;
        let scene = scene.restart().await;
        scene.h.state.db.billing().freeze_clock(Some(clock));
        scene.h.state.billing.tick(&scene.h.state.db).await.unwrap();
        check_books(&scene.h, &scene.db(), &format!("death {die_at}")).await;
        // Every rental the provider charged is on the books (checked above),
        // and no request was carried out twice.
        let all = scene
            .db()
            .billing_read(&Want {
                everything: true,
                ..Want::default()
            })
            .await
            .unwrap();
        let rentals = all.engine.purchases().len() as i64;
        assert!(
            rentals <= asked + 1,
            "{rentals} rentals for {} requests",
            asked + 1
        );
        assert!(
            rentals > read("answered"),
            "an answered request is on the books"
        );
        from = asked + 1;
        s = Some(scene);
    }
    println!("killed {deaths} times, books and provider agree each time");
}
