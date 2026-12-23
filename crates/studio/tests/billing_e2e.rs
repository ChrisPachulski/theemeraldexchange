//! Thousands of members over two years through the real server: its router,
//! its database file, its timer, its import, with restarts and crashes along
//! the way, and at the end every invoice, charge, balance and entitlement
//! compared with the independent Python oracle of `studio-billing`.
//!
//!   cargo test -p studio --release --test billing_e2e -- --ignored --nocapture
//!
//! runs the two full checks side by side: 10,000 members in 50 studios (split
//! over four servers), and 10,000 members in one studio, which also measures
//! how long a command takes when the studio is that big. A small version runs
//! with the ordinary tests.
//!
//! What goes over HTTP: sign-up for a plan, plan changes, cancelling, paying
//! an open invoice, renting and buying, refunds, payouts, price changes and
//! the import. What has no route (coupons, pausing, cards with scripted
//! behaviour, webhooks) goes to the same service the routes call.

mod common;
use axum::http::Method;
use common::*;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use studio::billing::{Fault, Point, What, may_watch};
use studio::db::{Link, OfferSpec, PlanSpec, SELF, TenantDb, Want, engine_video, plan_spec};
use studio::ids::TenantId;
use studio_billing::scenario::*;
use studio_billing::time::add_months;
use studio_billing::*;

const DAY: i64 = 86_400;

/// Probabilities are per million, at each point of each command.
#[derive(Copy, Clone)]
struct Chaos {
    crash: u64,
    lost_answer: u64,
}

struct Studio {
    id: TenantId,
    host: String,
    db: TenantDb,
    owner: Login,
    plans: Vec<String>,
    videos: Vec<String>,
    coupons: Vec<u64>,
    payouts: Vec<(Timestamp, i64)>,
}

struct Person {
    studio: usize,
    user: String,
    source: String,
    login: Login,
    ever_subscribed: bool,
    bought: BTreeSet<usize>,
}

/// A request exactly as it was sent, so that it can be sent again.
#[derive(Clone)]
enum Sent {
    Http {
        who: Login,
        method: Method,
        uri: String,
        body: Value,
    },
    Direct {
        key: String,
        what: What,
    },
}

enum Event {
    PlanPrice {
        studio: usize,
        plan: usize,
        price: ScPrice,
    },
    OfferPrice {
        studio: usize,
        product: usize,
        amount: i64,
    },
    Op {
        account: usize,
        op: usize,
    },
    Again(usize, Sent),
    Webhook(usize, WebhookEvent),
    Tick,
    Payout(usize),
}

#[derive(Default)]
struct Stats {
    http: u64,
    direct: u64,
    crashes: u64,
    lost_answers: u64,
    restarts: u64,
    gave_up: u64,
    replays: u64,
    webhooks: u64,
    slow: u64,
    latency: Vec<(&'static str, Duration)>,
}

/// One server with some of the scenario's studios.
struct Server {
    h: Option<Harness>,
    studios: BTreeMap<usize, Studio>,
    people: BTreeMap<usize, Person>,
    /// How the last fault ended the process: a crash needs a restart.
    crashed: Arc<AtomicU64>,
    lost: Arc<AtomicU64>,
    /// The command being sent got as far as being taken on (as opposed to
    /// failing while an earlier one was being finished).
    taken_on: Arc<AtomicBool>,
    chaos: Chaos,
    rng: Arc<Mutex<Rng>>,
    stats: Stats,
    clock: i64,
    fresh: bool,
}

impl Server {
    fn h(&self) -> &Harness {
        self.h.as_ref().unwrap()
    }

    fn arm(&self, on: bool) {
        let hook: Option<studio::billing::FaultHook> = on.then(|| {
            let (rng, chaos) = (self.rng.clone(), self.chaos);
            let (crashed, lost, taken_on) = (
                self.crashed.clone(),
                self.lost.clone(),
                self.taken_on.clone(),
            );
            let f: studio::billing::FaultHook = Arc::new(move |p, _| {
                if p == Point::Recorded {
                    taken_on.store(true, SeqCst);
                }
                let n = rng.lock().unwrap().next_u64() % 1_000_000;
                if n < chaos.crash {
                    crashed.fetch_add(1, SeqCst);
                    Fault::Crash
                } else if p == Point::AfterCall && n < chaos.crash + chaos.lost_answer {
                    lost.fetch_add(1, SeqCst);
                    Fault::LostAnswer
                } else {
                    Fault::None
                }
            });
            f
        });
        self.h().state.billing.set_fault_hook(hook);
    }

    async fn restart(&mut self) {
        let h = self.h.take().unwrap().restart().await;
        h.state.db.billing().freeze_clock(Some(self.clock));
        for s in self.studios.values_mut() {
            s.db = h.state.db.tenant(&s.id);
        }
        self.h = Some(h);
        self.stats.restarts += 1;
        self.fresh = true;
        self.arm(true);
    }

    fn set_clock(&mut self, at: i64) {
        self.clock = at;
        self.h().state.db.billing().freeze_clock(Some(at));
    }

    /// Send once. `Ok(answer)` or `Err(())`: no answer, it is not known what
    /// became of it.
    async fn send(&mut self, studio: usize, req: &Sent) -> Result<Value, ()> {
        let started = Instant::now();
        let (kind, out) = match req {
            Sent::Http {
                who,
                method,
                uri,
                body,
            } => {
                self.stats.http += 1;
                let host = &self.studios[&studio].host;
                let r = self
                    .h()
                    .json(method.clone(), host, uri, Some(who), body.clone())
                    .await;
                let kind = if uri.contains("/buy") {
                    "rent or buy"
                } else if uri.ends_with("/subscription") {
                    "start or change plan"
                } else if uri.contains("cancel") {
                    "cancel"
                } else if uri.contains("refund") {
                    "refund"
                } else if uri.contains("import") {
                    "import of one member"
                } else {
                    "other command"
                };
                let v = r.json();
                assert!(
                    r.status.as_u16() < 500 || v["error"] == "payment_pending",
                    "{method} {uri}: {} {}",
                    r.status,
                    r.text()
                );
                let pending = v["error"] == "payment_pending";
                (kind, if pending { Err(()) } else { Ok(v) })
            }
            Sent::Direct { key, what } => {
                self.stats.direct += 1;
                let db = self.studios[&studio].db.clone();
                let r = self.h().state.billing.run(&db, key, what.clone()).await;
                let out = match r {
                    Ok(d) => Ok(json!({ "done": format!("{d:?}") })),
                    Err(studio::billing::BillingFail::Pending) => Err(()),
                    Err(studio::billing::BillingFail::Engine(e)) => {
                        Ok(json!({ "refused": e.to_string() }))
                    }
                    Err(e) => panic!("{what:?}: {e:?}"),
                };
                ("direct command", out)
            }
        };
        // The first call after a restart also has the simulator read its log
        // of two years back; a real provider keeps its own books.
        let first = std::mem::take(&mut self.fresh);
        if out.is_ok() && first {
            let k = "(first command after a restart)";
            self.stats.latency.push((k, started.elapsed()));
        } else if out.is_ok() {
            if started.elapsed() > Duration::from_millis(100) {
                self.stats.slow += 1;
            }
            self.stats.latency.push((kind, started.elapsed()));
        }
        out
    }

    /// Send as a stubborn or a fickle client would: after no answer, either
    /// ask again, or walk away if the server had already taken the command on.
    async fn deliver(&mut self, studio: usize, req: &Sent) -> Option<Value> {
        loop {
            let crashes = self.crashed.load(SeqCst);
            self.taken_on.store(false, SeqCst);
            match self.send(studio, req).await {
                Ok(v) => return Some(v),
                Err(()) => {
                    // Whoever walks away now relies on the server to finish.
                    // (Judged by how far it got, not by its journal: the
                    // journal is what is being tested.)
                    let accepted = self.taken_on.load(SeqCst);
                    if self.crashed.load(SeqCst) != crashes {
                        self.restart().await;
                    }
                    if accepted && self.rng.lock().unwrap().chance(50) {
                        self.stats.gave_up += 1;
                        return None;
                    }
                }
            }
        }
    }

    /// Until everything due has been done.
    async fn timer(&mut self) {
        loop {
            let crashes = self.crashed.load(SeqCst);
            let started = Instant::now();
            let (db, billing) = {
                let h = self.h();
                (h.state.db.clone(), h.state.billing.clone())
            };
            billing.tick(&db).await.unwrap();
            if self.crashed.load(SeqCst) != crashes {
                self.restart().await;
                continue;
            }
            if db
                .platform()
                .billing_due(db.billing().clock())
                .await
                .unwrap()
                .is_empty()
            {
                self.stats.latency.push(("timer round", started.elapsed()));
                return;
            }
        }
    }

    /// Everything of one studio that is due, before looking something up.
    async fn catch_up(&mut self, studio: usize) {
        loop {
            let crashes = self.crashed.load(SeqCst);
            let db = self.studios[&studio].db.clone();
            let ok = self.h().state.billing.catch_up(&db).await.is_ok();
            if self.crashed.load(SeqCst) != crashes {
                self.restart().await;
            }
            if ok {
                return;
            }
        }
    }
}

fn currency_code(c: Currency) -> String {
    c.code().to_ascii_uppercase()
}

fn offer(sc: &Scenario, st: &Studio, studio: usize, product: usize, at: Timestamp) -> OfferSpec {
    let p = &sc.tenants[studio].products[product];
    OfferSpec {
        video_id: st.videos[p.video as usize].clone(),
        rental_secs: p.rental_secs,
        price: p
            .prices
            .iter()
            .rev()
            .find(|v| v.effective_at <= at)
            .unwrap()
            .amount,
        currency: sc.tenants[studio].currency,
    }
}

async fn plan(db: &TenantDb, id: &str) -> PlanSpec {
    plan_spec(&db.plan(id).await.unwrap().unwrap()).unwrap()
}

async fn set_up(sc: &Scenario, mine: &[usize], chaos: Chaos, seed: u64) -> Server {
    // Terms differ per studio, so accounts are opened explicitly below.
    let h = Harness::new().await;
    let mut s = Server {
        h: Some(h),
        studios: BTreeMap::new(),
        people: BTreeMap::new(),
        crashed: Default::default(),
        lost: Default::default(),
        taken_on: Default::default(),
        chaos,
        rng: Arc::new(Mutex::new(Rng(seed))),
        stats: Stats::default(),
        clock: 0,
        fresh: false,
    };
    // Oldest first: the clock only moves forward.
    let mut order = mine.to_vec();
    order.sort_by_key(|t| sc.tenants[*t].created_at);
    for ti in order {
        let t = &sc.tenants[ti];
        s.set_clock(t.created_at.0);
        let h = s.h();
        let slug = format!("studio-{ti}");
        let rec = h
            .state
            .db
            .platform()
            .create_tenant(&slug, "Studio")
            .await
            .unwrap();
        let db = h.state.db.tenant(&rec.id);
        let owner = db
            .create_user("owner@x.test", "", studio::db::Role::Owner, None)
            .await
            .unwrap();
        let config = TenantConfig {
            name: String::new(),
            currency: t.currency,
            platform_fee: t.platform_fee.clone(),
            dunning: t.dunning.clone(),
        };
        let coupons = h
            .state
            .billing
            .edit(&db, &Want::default(), |w| {
                w.open(&config)?;
                t.coupons
                    .iter()
                    .map(|c| {
                        w.engine
                            .create_coupon(
                                SELF,
                                NewCoupon {
                                    name: "coupon".into(),
                                    kind: match (c.percent_bps, c.amount_off) {
                                        (Some(bps), _) => CouponKind::Percent { bps },
                                        (_, amount) => CouponKind::Fixed {
                                            amount: amount.unwrap(),
                                        },
                                    },
                                    duration: match c.duration.as_str() {
                                        "once" => CouponDuration::Once,
                                        "forever" => CouponDuration::Forever,
                                        _ => CouponDuration::Repeating { months: c.months },
                                    },
                                },
                            )
                            .map(|c| c.0)
                    })
                    .collect::<Result<Vec<_>, _>>()
            })
            .await
            .unwrap();
        // The catalogue and the members come in through the import.
        let members: Vec<Value> = sc
            .accounts
            .iter()
            .enumerate()
            .filter(|(_, a)| a.tenant == ti)
            .map(|(ai, _)| json!({ "source_id": format!("m{ai}"), "email": format!("m{ai}@x.test") }))
            .collect();
        let doc = json!({
            "videos": (0..t.videos).map(|v| json!({"source_id": format!("v{v}"), "title": format!("Film {v}"), "published": true})).collect::<Vec<_>>(),
            "plans": t.plans.iter().enumerate().map(|(pi, p)| json!({
                "source_id": format!("p{pi}"), "name": format!("Plan {pi}"), "price_cents": p.prices[0].amount,
                "currency": currency_code(t.currency), "interval": p.interval })).collect::<Vec<_>>(),
            "members": members,
        });
        db.import(&serde_json::from_value(doc).unwrap())
            .await
            .unwrap();
        let videos = db.list_videos().await.unwrap();
        for v in &videos {
            db.mark_packaged(&v.id, 60, 1, "360p", false).await.unwrap();
        }
        let videos = (0..t.videos)
            .map(|n| {
                let title = format!("Film {n}");
                videos.iter().find(|v| v.title == title).unwrap().id.clone()
            })
            .collect();
        let rows = db.list_plans(false).await.unwrap();
        let mut plans = Vec::new();
        for (pi, p) in t.plans.iter().enumerate() {
            let name = format!("Plan {pi}");
            let row = rows.iter().find(|r| r.name == name).unwrap();
            db.set_plan_terms(&row.id, row.price_cents, i64::from(p.trial_days))
                .await
                .unwrap();
            plans.push(row.id.clone());
        }
        let users: BTreeMap<String, String> = db
            .list_users()
            .await
            .unwrap()
            .into_iter()
            .map(|u| (u.email, u.id))
            .collect();
        for (ai, a) in sc.accounts.iter().enumerate() {
            if a.tenant != ti {
                continue;
            }
            let user = match users.get(&format!("m{ai}@x.test")) {
                Some(u) => u.clone(),
                // The list stops at 5,000.
                None => {
                    db.user_by_email(&format!("m{ai}@x.test"))
                        .await
                        .unwrap()
                        .unwrap()
                        .id
                }
            };
            s.people.insert(
                ai,
                Person {
                    studio: ti,
                    login: long_session(s.h(), &rec.id, &user).await,
                    user,
                    source: format!("m{ai}"),
                    ever_subscribed: false,
                    bought: BTreeSet::new(),
                },
            );
        }
        let owner = long_session(s.h(), &rec.id, &owner.id).await;
        s.studios.insert(
            ti,
            Studio {
                id: rec.id,
                host: format!("{slug}.{BASE}"),
                db,
                owner,
                plans,
                videos,
                coupons,
                payouts: Vec::new(),
            },
        );
    }
    s
}

async fn long_session(h: &Harness, t: &TenantId, user: &str) -> Login {
    let token = studio::ids::new_secret_token();
    let csrf = studio::ids::new_secret_token();
    h.state
        .db
        .tenant(t)
        .create_session(
            user,
            &studio::media::token::hash_token(t, &token),
            &csrf,
            DAY,
        )
        .await
        .unwrap();
    Login {
        cookie: format!("__Host-studio_session={token}"),
        csrf,
    }
}

/// Turn one thing an account does into a request. `None`: nothing to send.
async fn request(s: &mut Server, sc: &Scenario, ai: usize, oi: usize) -> Option<Sent> {
    let op = &sc.accounts[ai].ops[oi];
    let ti = sc.accounts[ai].tenant;
    let id = format!("a{ai}-o{oi}");
    let p = &s.people[&ai];
    let (who, user) = (p.login.clone(), p.user.clone());
    let http = |method: Method, uri: &str, mut body: Value| {
        body["request_id"] = json!(id);
        Some(Sent::Http {
            who: who.clone(),
            method,
            uri: uri.to_string(),
            body,
        })
    };
    let direct = |what: What| {
        Some(Sent::Direct {
            key: id.clone(),
            what,
        })
    };
    let owner = s.studios[&ti].owner.clone();
    let as_owner = |method: Method, uri: String, body: Value| {
        Some(Sent::Http {
            who: owner.clone(),
            method,
            uri,
            body,
        })
    };
    match &op.action {
        Action::SetCard { card } => {
            let token = format!("pm_script_{ai}_{oi}");
            let sims = s.h().state.billing.test_payments().unwrap().clone();
            sims.sim(&s.studios[&ti].id)
                .unwrap()
                .lock()
                .unwrap()
                .register_card(&token, card.clone());
            direct(What::SetCard { user, token })
        }
        Action::Subscribe {
            plan: pi,
            trial_days,
            coupon,
        } => {
            let first = !s.people[&ai].ever_subscribed;
            s.people.get_mut(&ai).unwrap().ever_subscribed = true;
            let st = &s.studios[&ti];
            if first && trial_days.is_none() && coupon.is_none() {
                return http(
                    Method::POST,
                    "/api/billing/subscription",
                    json!({ "plan_id": st.plans[*pi] }),
                );
            }
            direct(What::Subscribe {
                user,
                plan: plan(&st.db, &st.plans[*pi]).await,
                // The scenario gives the plan's trial to returning members
                // too; the shop does not, so say it outright.
                trial_days: trial_days.or(Some(sc.tenants[ti].plans[*pi].trial_days)),
                coupon: coupon.map(|c| st.coupons[c]),
            })
        }
        Action::Import {
            plan: pi,
            next_renewal_at,
            anchor_day,
        }
        | Action::Reimport {
            plan: pi,
            next_renewal_at,
            anchor_day,
        } => {
            s.people.get_mut(&ai).unwrap().ever_subscribed = true;
            as_owner(
                Method::POST,
                "/api/admin/import".into(),
                json!({ "subscriptions": [{
                    "source_id": format!("s{ai}"), "member_source_id": s.people[&ai].source,
                    "plan_source_id": format!("p{pi}"), "next_renewal_at": next_renewal_at.0,
                    "anchor_day": anchor_day }] }),
            )
        }
        Action::ChangePlan { plan: pi } => http(
            Method::PATCH,
            "/api/billing/subscription",
            json!({ "plan_id": s.studios[&ti].plans[*pi] }),
        ),
        Action::Cancel { immediate } => http(
            Method::POST,
            "/api/billing/subscription/cancel",
            json!({ "now": immediate }),
        ),
        Action::Pause => direct(What::Pause { user }),
        Action::Resume => direct(What::Resume { user }),
        Action::ApplyCoupon { coupon } => direct(What::ApplyCoupon {
            user,
            coupon: s.studios[&ti].coupons[*coupon],
        }),
        Action::PayInvoice => http(Method::POST, "/api/billing/pay", json!({})),
        Action::Buy { product } => {
            let st = &s.studios[&ti];
            let o = offer(sc, st, ti, *product, op.at);
            if s.people.get_mut(&ai).unwrap().bought.insert(*product) {
                let kind = if o.rental_secs.is_some() {
                    "rent"
                } else {
                    "buy"
                };
                return http(
                    Method::POST,
                    &format!("/api/videos/{}/buy", o.video_id),
                    json!({ "kind": kind }),
                );
            }
            // The shop does not sell a title twice; the scenario does.
            direct(What::Buy {
                user,
                offer: o,
                once: false,
            })
        }
        Action::Refund { bps } => {
            s.catch_up(ti).await;
            let page = format!("/api/admin/members/{user}/billing");
            let st = &s.studios[&ti];
            let v = s.h().get(&st.host, &page, Some(&owner)).await.json();
            let last = v["invoices"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|i| i["charge"].is_u64())
                .max_by_key(|i| i["charge"].as_u64())?;
            let (paid, back) = (
                last["charged_cents"].as_i64().unwrap(),
                last["refunded_cents"].as_i64().unwrap(),
            );
            let want = money::mul_div(paid, *bps, money::BPS, Rounding::HalfUp).max(1);
            as_owner(
                Method::POST,
                format!("{page}/refund"),
                json!({ "charge": last["charge"], "amount_cents": want.min(paid - back), "request_id": id }),
            )
        }
        Action::Dispute {
            close_after_secs,
            won,
        } => {
            s.catch_up(ti).await;
            let st = &s.studios[&ti];
            let w = st
                .db
                .billing_read(&Want {
                    users: vec![user.clone()],
                    ..Want::default()
                })
                .await
                .unwrap();
            let charge = w
                .member(&user)
                .and_then(|m| w.engine.member(m).unwrap().charges.last().copied())
                .map(|c| w.engine.charge(c).unwrap().provider_ref.clone())?;
            let sims = s.h().state.billing.test_payments().unwrap().clone();
            sims.sim(&st.id).unwrap().lock().unwrap().open_dispute(
                &charge,
                op.at,
                close_after_secs.map(|d| (op.at.plus_secs(d), *won)),
            );
            None
        }
    }
}

type Outcome = (
    Vec<(usize, OutAccount)>,
    Vec<(usize, OutTenant)>,
    Stats,
    BTreeMap<String, u64>,
);

/// Play the scenario's part that belongs to `mine` on a server of its own.
async fn play(sc: Arc<Scenario>, mine: Vec<usize>, chaos: Chaos, seed: u64) -> Outcome {
    let mut s = set_up(&sc, &mine, chaos, seed).await;
    let mut rng = Rng(seed ^ 0xe2e);
    let mut told: BTreeSet<(usize, String)> = BTreeSet::new();

    // (when, order within a second, sequence) -> what
    let mut agenda: BTreeMap<(i64, u8, u64), Event> = BTreeMap::new();
    let mut seq = 0u64;
    let mut add = |agenda: &mut BTreeMap<(i64, u8, u64), Event>, at: i64, class: u8, e: Event| {
        agenda.insert((at, class, seq), e);
        seq += 1;
    };
    for &ti in &mine {
        for (pi, p) in sc.tenants[ti].plans.iter().enumerate() {
            for v in &p.prices[1..] {
                let e = Event::PlanPrice {
                    studio: ti,
                    plan: pi,
                    price: v.clone(),
                };
                add(&mut agenda, v.effective_at.0, 0, e);
            }
        }
        for (pi, p) in sc.tenants[ti].products.iter().enumerate() {
            for v in &p.prices {
                let e = Event::OfferPrice {
                    studio: ti,
                    product: pi,
                    amount: v.amount,
                };
                add(
                    &mut agenda,
                    v.effective_at.0.max(sc.start.0 - 61 * DAY),
                    0,
                    e,
                );
            }
        }
        for n in 0.. {
            let at = add_months(sc.start.plus_secs(4 * DAY + 12 * HOUR), n);
            if at >= sc.end {
                break;
            }
            add(&mut agenda, at.0, 4, Event::Payout(ti));
        }
    }
    for (ai, a) in sc.accounts.iter().enumerate() {
        if mine.contains(&a.tenant) {
            for (oi, op) in a.ops.iter().enumerate() {
                add(
                    &mut agenda,
                    op.at.0,
                    1,
                    Event::Op {
                        account: ai,
                        op: oi,
                    },
                );
            }
        }
    }
    // The timer comes round once a day at an odd second, so most renewals are
    // processed late and must still be dated when they were due.
    let mut t = sc.start.0 + 4_321;
    while t < sc.end.0 {
        add(&mut agenda, t, 3, Event::Tick);
        t += DAY;
    }

    // Setting up left the clock at the youngest studio's creation; the first
    // prices are older than that.
    let floor = s.clock;
    s.arm(true);
    while let Some(((at, _, _), e)) = agenda.pop_first() {
        s.set_clock(at.max(floor));
        match e {
            Event::PlanPrice {
                studio,
                plan,
                price,
            } => {
                let st = &s.studios[&studio];
                let req = Sent::Http {
                    who: st.owner.clone(),
                    method: Method::PATCH,
                    uri: format!("/api/admin/plans/{}", st.plans[plan]),
                    body: json!({"price_cents": price.amount, "existing_members": price.applies_to_existing}),
                };
                while s.deliver(studio, &req).await.is_none() {}
            }
            Event::OfferPrice {
                studio,
                product,
                amount,
            } => {
                // The price list of a title is set as a whole.
                let st = &s.studios[&studio];
                let p = &sc.tenants[studio].products[product];
                let days = p.rental_secs.map(|x| x / DAY);
                let body = match days {
                    Some(d) => json!({ "rent_cents": amount, "rent_days": d }),
                    None => json!({ "buy_cents": amount }),
                };
                let req = Sent::Http {
                    who: st.owner.clone(),
                    method: Method::PUT,
                    uri: format!("/api/admin/videos/{}/pricing", st.videos[p.video as usize]),
                    body,
                };
                let v = s.deliver(studio, &req).await.unwrap();
                assert_eq!(v["offers"][0]["price_cents"], amount, "{v}");
            }
            Event::Op { account, op } => {
                let ti = sc.accounts[account].tenant;
                let o = &sc.accounts[account].ops[op];
                if let Some(req) = request(&mut s, &sc, account, op).await {
                    s.deliver(ti, &req).await;
                    // Importing an old document again is not a repeated
                    // request: it says what it says, and is applied.
                    let replay =
                        !matches!(o.action, Action::SetCard { .. } | Action::Import { .. });
                    if let Some(later) = o.replay_after.filter(|_| replay)
                        && at + later < sc.end.0
                    {
                        add(&mut agenda, at + later, 2, Event::Again(ti, req));
                    }
                }
            }
            Event::Again(studio, req) => {
                s.stats.replays += 1;
                s.deliver(studio, &req).await;
            }
            Event::Webhook(studio, event) => {
                s.stats.webhooks += 1;
                let req = Sent::Direct {
                    key: format!("hook-{}-{at}", event.id),
                    what: What::Webhook { event },
                };
                while s.deliver(studio, &req).await.is_none() {}
            }
            Event::Payout(studio) => {
                s.catch_up(studio).await;
                let st = &s.studios[&studio];
                let id = format!("payout-{at}");
                let page = "/api/admin/billing";
                let v = s.h().get(&st.host, page, Some(&st.owner)).await.json();
                let balance = v["totals"]["balance_cents"].as_i64().unwrap();
                if balance > 0 {
                    let req = Sent::Http {
                        who: st.owner.clone(),
                        method: Method::POST,
                        uri: "/api/admin/billing/payouts".into(),
                        body: json!({ "request_id": id }),
                    };
                    s.deliver(studio, &req).await;
                    let paid = (Timestamp(at), balance);
                    s.studios.get_mut(&studio).unwrap().payouts.push(paid);
                }
            }
            Event::Tick => {
                s.timer().await;
                // What the provider reports arrives late, twice, or both.
                for (ti, st) in &s.studios {
                    let sims = s.h().state.billing.test_payments().unwrap().clone();
                    let events = sims
                        .sim(&st.id)
                        .unwrap()
                        .lock()
                        .unwrap()
                        .events(Timestamp(at));
                    for ev in events {
                        // After a restart the simulator sends everything
                        // again; a few of those repeats are enough.
                        if !told.insert((*ti, ev.id.clone())) && !rng.chance(2) {
                            continue;
                        }
                        for _ in 0..=u8::from(rng.chance(20)) {
                            let when = at + rng.range(0, 3 * DAY);
                            let e = Event::Webhook(*ti, ev.clone());
                            add(&mut agenda, when.min(sc.end.0 - 1), 2, e);
                        }
                    }
                }
            }
        }
        if rng.chance(1) && rng.chance(20) {
            s.restart().await; // a deploy
        }
    }
    s.set_clock(sc.end.0);
    s.timer().await;
    let last: Vec<(usize, Vec<WebhookEvent>)> = s
        .studios
        .iter()
        .map(|(ti, st)| {
            let sims = s.h().state.billing.test_payments().unwrap().clone();
            let sim = sims.sim(&st.id).unwrap();
            let events = sim.lock().unwrap().events(sc.end);
            (*ti, events)
        })
        .collect();
    for (ti, events) in last {
        for event in events {
            let req = Sent::Direct {
                key: format!("last-{}", event.id),
                what: What::Webhook { event },
            };
            while s.deliver(ti, &req).await.is_none() {}
        }
    }
    s.arm(false);
    s.timer().await;

    // Read everything back from the database and collect.
    let mut accounts = Vec::new();
    let mut tenants = Vec::new();
    let mut totals: BTreeMap<String, u64> = BTreeMap::new();
    for (ti, st) in &s.studios {
        assert!(st.db.billing_pending().await.unwrap().is_none());
        let all = st
            .db
            .billing_read(&Want {
                everything: true,
                ..Want::default()
            })
            .await
            .unwrap();
        let e = &all.engine;
        e.ledger(SELF).unwrap().verify().unwrap();
        // Neither lost nor repeated: the provider moved exactly the charges
        // and payouts on the books.
        let sims = s.h().state.billing.test_payments().unwrap().clone();
        let sim = sims.sim(&st.id).unwrap();
        let sim = sim.lock().unwrap();
        let booked: i64 = e.charges().iter().map(|c| c.amount).sum();
        assert_eq!(
            sim.sim().successful_charges(),
            (e.charges().len(), booked),
            "studio {ti}: provider vs books"
        );
        assert_eq!(sim.sim().payouts(), st.payouts.len() as u64, "studio {ti}");
        for (k, n) in [
            ("invoices", e.invoices().len()),
            ("charges", e.charges().len()),
            (
                "ledger transactions",
                e.ledger(SELF).unwrap().transactions().len(),
            ),
            ("purchases", e.purchases().len()),
        ] {
            *totals.entry(k.into()).or_default() += n as u64;
        }
        // Plans nobody ever used are unknown to the engine.
        let plans: Vec<PlanId> = st
            .plans
            .iter()
            .map(|p| PlanId(all.link(Link::Plan, p).unwrap_or(u64::MAX)))
            .collect();
        tenants.push((*ti, tenant_results(e, SELF, st.payouts.clone())));
        for (ai, p) in s.people.iter().filter(|(_, p)| p.studio == *ti) {
            let mut out = match all.member(&p.user) {
                Some(m) => account_results(e, m, &plans),
                None => OutAccount {
                    invoices: vec![],
                    charges: vec![],
                    subs: vec![],
                    credit_balance: 0,
                    probes: vec![],
                },
            };
            for q in &sc.accounts[*ai].probes {
                let video = &st.videos[q.video as usize];
                out.probes.push(match all.member(&p.user) {
                    Some(m) => e.can_watch(m, engine_video(video), q.at),
                    None => false,
                });
            }
            accounts.push((*ai, out));
        }
    }
    // Entitlements once more through the question the player route asks, for
    // a sample: it reads only that member's rows.
    let started = Instant::now();
    let mut asked = 0u32;
    for (ai, out) in accounts.iter().step_by(7) {
        let p = &s.people[ai];
        let st = &s.studios[&p.studio];
        for (q, want) in sc.accounts[*ai].probes.iter().zip(&out.probes) {
            // Asked about the future, the server allows for its own renewals
            // running late; the oracle does not.
            if q.at > sc.end {
                continue;
            }
            let video = &st.videos[q.video as usize];
            let got = may_watch(&st.db, &p.user, video, q.at).await.unwrap();
            assert_eq!(got.is_some(), *want, "account {ai} {q:?}");
            asked += 1;
        }
    }
    s.stats.latency.push((
        "entitlement question (average)",
        started.elapsed() / asked.max(1),
    ));
    s.stats.crashes = s.crashed.load(SeqCst);
    s.stats.lost_answers = s.lost.load(SeqCst);

    // How big is it, and how long do the pages take now?
    let mut size = 0;
    for f in ["studio.db", "studio.db-wal"] {
        let path = s.h().dir.path().join(f);
        size += std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    }
    totals.insert("database MiB".into(), size >> 20);
    for st in s.studios.values() {
        for (name, uri) in [
            ("staff: billing page", "/api/admin/billing"),
            ("staff: member list", "/api/admin/members"),
            ("staff: payouts", "/api/admin/billing/payouts"),
        ] {
            let t = Instant::now();
            let r = s.h().get(&st.host, uri, Some(&st.owner)).await;
            assert!(r.status.is_success(), "{uri}");
            s.stats.latency.push((name, t.elapsed()));
        }
    }
    for p in s.people.values().step_by(101) {
        let st = &s.studios[&p.studio];
        for (name, uri) in [
            ("member: billing page", "/api/billing"),
            ("member: invoices", "/api/billing/invoices"),
        ] {
            let t = Instant::now();
            let r = s.h().get(&st.host, uri, Some(&p.login)).await;
            assert!(r.status.is_success(), "{uri}");
            s.stats.latency.push((name, t.elapsed()));
        }
    }
    (accounts, tenants, s.stats, totals)
}

/// Fit the generated scenario to what this server sells: every plan includes
/// every title, and a title has at most one rental and one purchase price.
fn scenario(params: GenParams) -> Scenario {
    let mut sc = generate(params);
    // The server's simulator has its own terms; the oracle must know them.
    sc.sim = SimConfig::default();
    for t in &mut sc.tenants {
        for p in &mut t.plans {
            p.access = None;
        }
        for (i, p) in t.products.iter_mut().enumerate() {
            p.video = i as u64;
        }
    }
    sc
}

fn check(name: &str, params: GenParams, servers: usize, chaos: Chaos) {
    let started = Instant::now();
    let sc = Arc::new(scenario(params));
    let parts: Vec<_> = (0..servers)
        .map(|k| {
            let mine: Vec<usize> = (0..sc.tenants.len()).filter(|t| t % servers == k).collect();
            let sc = sc.clone();
            std::thread::spawn(move || {
                tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(play(sc, mine, chaos, params.seed + 1000 * k as u64))
            })
        })
        .collect();
    let mut accounts: BTreeMap<usize, OutAccount> = BTreeMap::new();
    let mut tenants: BTreeMap<usize, OutTenant> = BTreeMap::new();
    let mut totals: BTreeMap<String, u64> = BTreeMap::new();
    let mut all = Stats::default();
    for p in parts {
        let (a, t, s, n) = p.join().expect("a server's part failed");
        accounts.extend(a);
        tenants.extend(t);
        for (k, v) in n {
            *totals.entry(k).or_default() += v;
        }
        all.http += s.http;
        all.direct += s.direct;
        all.crashes += s.crashes;
        all.lost_answers += s.lost_answers;
        all.restarts += s.restarts;
        all.gave_up += s.gave_up;
        all.replays += s.replays;
        all.webhooks += s.webhooks;
        all.slow += s.slow;
        all.latency.extend(s.latency);
    }
    let played = started.elapsed();
    let results = Results {
        accounts: accounts.into_values().collect(),
        tenants: tenants.into_values().collect(),
    };
    assert_eq!(results.accounts.len(), params.accounts);
    let file = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}.json"));
    dump(&sc, &results, &file).unwrap();
    let (mismatches, report) = run_oracle(&file).unwrap();

    println!("\n=== {name} (seed {}) ===", params.seed);
    println!(
        "{} members, {} studios, {} months, {servers} server(s)",
        params.accounts, params.tenants, params.months
    );
    for (k, v) in &totals {
        println!("{k}: {v}");
    }
    println!(
        "commands: {} over HTTP, {} direct; {} replayed, {} webhooks",
        all.http, all.direct, all.replays, all.webhooks
    );
    println!(
        "crashes: {}, lost answers: {}, restarts: {}; clients that never asked again: {}",
        all.crashes, all.lost_answers, all.restarts, all.gave_up
    );
    let mut by: BTreeMap<&str, Vec<Duration>> = BTreeMap::new();
    for (k, d) in all.latency {
        by.entry(k).or_default().push(d);
    }
    println!(
        "{:<32} {:>7} {:>9} {:>9} {:>9}",
        "milliseconds", "n", "median", "p99", "worst"
    );
    for (k, mut v) in by {
        v.sort();
        let ms = |d: Duration| d.as_secs_f64() * 1000.0;
        println!(
            "{k:<32} {:>7} {:>9.1} {:>9.1} {:>9.1}",
            v.len(),
            ms(v[v.len() / 2]),
            ms(v[v.len() * 99 / 100]),
            ms(v[v.len() - 1])
        );
    }
    println!("commands over 100 ms: {}", all.slow);
    println!("mismatches vs oracle: {mismatches}");
    println!(
        "played in {:.0} s, all in {:.0} s",
        played.as_secs_f64(),
        started.elapsed().as_secs_f64()
    );
    assert_eq!(mismatches, 0, "{report}");
    assert!(all.crashes > 0 && all.lost_answers > 0 && all.gave_up > 0);
}

fn seed() -> u64 {
    std::env::var("SIM_SEED")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(18)
}

#[test]
fn a_few_hundred_members_with_many_crashes() {
    check(
        "billing-e2e-small",
        GenParams {
            seed: seed(),
            accounts: 240,
            tenants: 4,
            months: 24,
        },
        2,
        Chaos {
            crash: 8_000,
            lost_answer: 8_000,
        },
    );
}

#[test]
#[ignore = "about ten thousand members in 50 studios over two years; run with --release -- --ignored"]
fn ten_thousand_members_in_fifty_studios() {
    check(
        "billing-e2e-50-studios",
        GenParams::full(seed()),
        4,
        Chaos {
            crash: 1_000,
            lost_answer: 1_000,
        },
    );
}

#[test]
#[ignore = "ten thousand members in ONE studio over two years; run with --release -- --ignored"]
fn ten_thousand_members_in_one_studio() {
    check(
        "billing-e2e-one-studio",
        GenParams {
            tenants: 1,
            ..GenParams::full(seed())
        },
        1,
        Chaos {
            crash: 300,
            lost_answer: 300,
        },
    );
}
