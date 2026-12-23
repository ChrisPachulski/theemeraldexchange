//! The same customer moved more than once, decisions made by hand, and a
//! server killed in the middle of a move.
//!
//!   cargo test -p studio --release --test mover_passes -- --include-ignored

mod common;
mod moving;

use axum::http::Method;
use common::*;
use moving::*;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use studio::db::Role;
use studio_mover::check::generate::{AS_OF, GenConfig, Generated, generate};
use studio_mover::dates::parse_utc;
use studio_mover::{MemBundle, Options};

const HEADER: &str = "customer_id,email,first_name,last_name,city,state,country,product_id,product_name,action,action_type,status,frequency,platform,coupon_code,coupon_code_id,promotion_id,promotion_code,campaign,referrer,event_created_at,customer_created_at,expiration_date,marketing_opt_in,converted_to_paid,stripe_customer_id";

fn at(s: &str) -> i64 {
    parse_utc(s).unwrap()
}

/// One line of the customers file.
struct Row<'a> {
    id: &'a str,
    name: &'a str,
    first: &'a str,
    status: &'a str,
    platform: &'a str,
    date: &'a str,
    promo: &'a str,
}

fn row<'a>(id: &'a str, name: &'a str, date: &'a str) -> Row<'a> {
    Row {
        id,
        name,
        first: name,
        status: "enabled",
        platform: "web",
        date,
        promo: "",
    }
}

fn line(r: &Row) -> String {
    format!(
        "{},{}@example.com,{},Doe,Town,IL,US,501,Studio Pass,subscription,paid,{},monthly,{},,,,{},,,2021-05-06T07:08:09Z,2021-05-06T07:08:09Z,{},true,true,",
        r.id, r.name, r.first, r.status, r.platform, r.promo, r.date
    )
}

/// The mover's own clean fixture as catalogue, with these members.
fn export(rows: &[Row]) -> MemBundle {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../studio-mover/tests/fixtures/01_clean");
    let mut b = MemBundle(BTreeMap::new());
    for f in ["products.json", "videos.json", "collections.json"] {
        b.0.insert(f.into(), std::fs::read(dir.join(f)).unwrap());
    }
    let mut csv = HEADER.to_string();
    for r in rows {
        csv.push('\n');
        csv.push_str(&line(r));
    }
    csv.push('\n');
    b.0.insert("customers.csv".into(), csv.into_bytes());
    b
}

struct Town {
    h: Harness,
    s: Studio,
}

impl Town {
    async fn new(now: &str) -> Town {
        let h = Harness::new().await;
        h.state.db.billing().freeze_clock(Some(at(now)));
        let s = studio(&h, "town").await;
        Town { h, s }
    }

    fn clock(&self, now: &str) {
        self.h.state.db.billing().freeze_clock(Some(at(now)));
    }

    async fn pass(&self, b: &MemBundle, answers: Value, cut_over: bool) -> (Value, Value) {
        let id = upload_files(&self.h, &self.s, b, false).await;
        let g = Generated {
            bundle: b.clone(),
            truth: Default::default(),
            classes: vec![],
            options: Options::default(),
        };
        let p = preview_move(&self.h, &self.s, id, &g, &answers, cut_over).await;
        let would = p.body["summary"]["would"].clone();
        let did = apply(&self.h, &self.s, &p).await;
        for k in ["counts", "renew_here", "access_only", "held_by_reason"] {
            assert_eq!(would[k], did[k], "the preview said something else: {k}");
        }
        (did, p.body)
    }

    async fn user(&self, name: &str) -> (String, Login) {
        let u = self
            .s
            .db
            .user_by_email(&format!("{name}@example.com"))
            .await
            .unwrap()
            .unwrap_or_else(|| panic!("{name} is not here"));
        let l = self.h.session_for(self.s.db.tenant_id(), &u.id).await;
        (u.id, l)
    }

    async fn as_member(&self, name: &str, m: Method, uri: &str, body: Value) -> Value {
        let (_, l) = self.user(name).await;
        let r = self.h.json(m, &self.s.host, uri, Some(&l), body).await;
        assert!(r.status.is_success(), "{name} {uri}: {}", r.text());
        r.json()
    }

    async fn as_owner(&self, m: Method, uri: &str, body: Value) -> Resp {
        self.h
            .json(m, &self.s.host, uri, Some(&self.s.owner), body)
            .await
    }

    async fn card(&self, name: &str) {
        self.as_member(
            name,
            Method::PUT,
            "/api/billing/payment-method",
            json!({"payment_method": "test_ok"}),
        )
        .await;
    }

    async fn tick(&self, now: &str) {
        self.clock(now);
        self.h.state.billing.tick(&self.h.state.db).await.unwrap();
    }

    /// (when, how much), per member.
    async fn charges(&self) -> BTreeMap<String, Vec<(String, i64)>> {
        let w = everything(&self.s).await;
        let who = emails(&self.h, &self.s).await;
        let mut out: BTreeMap<String, Vec<_>> = BTreeMap::new();
        for c in w.engine.charges() {
            let email = &who[&w.engine.member(c.member).unwrap().reference];
            out.entry(email.split('@').next().unwrap().into())
                .or_default()
                .push((studio_mover::dates::fmt_utc(c.at.0), c.amount));
        }
        out
    }

    /// May they watch a paid film at this instant of the billing clock?
    async fn may_watch(&self, name: &str, when: &str) -> bool {
        let (id, _) = self.user(name).await;
        let at = at(when);
        let film = &self.s.db.list_videos().await.unwrap()[0].id;
        self.s.db.has_granted_subscription(&id, at).await.unwrap()
            || studio::billing::may_watch(&self.s.db, &id, film, studio_billing::Timestamp(at))
                .await
                .unwrap()
                .is_some()
    }

    async fn held(&self) -> BTreeMap<String, (String, Vec<String>)> {
        let r = call_get(&self.h, &self.s, "/api/admin/held").await;
        r["held"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| {
                let why = i["why"].as_array().unwrap();
                (
                    i["name"].as_str().unwrap().replace("@example.com", ""),
                    (
                        format!(
                            "{}/{}",
                            i["kind"].as_str().unwrap(),
                            i["id"].as_str().unwrap()
                        ),
                        why.iter()
                            .map(|w| w["code"].as_str().unwrap().to_string())
                            .collect(),
                    ),
                )
            })
            .collect()
    }

    async fn resolve(&self, name: &str, fix: Value) -> Resp {
        let (path, _) = self.held().await[name].clone();
        self.as_owner(Method::POST, &format!("/api/admin/held/{path}"), fix)
            .await
    }
}

#[tokio::test]
async fn a_second_export_updates_and_overwrites_nothing_done_here() {
    let t = Town::new("2027-01-01T00:00:00Z").await;
    let jan = "2027-01-20T08:30:01Z";
    let feb = "2027-02-20T08:30:01Z";
    let first = export(&[
        row("1", "stay", jan),
        row("2", "leaves", jan),
        row("3", "gone", jan),
        row("4", "ended", jan),
        row("5", "doubt", jan),
        row("6", "switch", jan),
        // Damaged id: known by the address alone, for now.
        row("7.0E+12", "newid", jan),
        Row {
            platform: "ios",
            ..row("8", "apple", jan)
        },
        row("9", "steady", feb),
    ]);
    let (r, _) = t.pass(&first, json!({}), false).await;
    assert_eq!(r["renew_here"], 8);
    assert_eq!(r["app_store"], 1);

    // Life goes on here between the two exports.
    for m in [
        "stay", "leaves", "gone", "ended", "doubt", "switch", "newid", "apple", "steady",
    ] {
        t.card(m).await;
    }
    t.as_member(
        "leaves",
        Method::POST,
        "/api/billing/subscription/cancel",
        json!({"request_id": "x"}),
    )
    .await;
    let hash = t.h.state.hasher.hash(PASSWORD).await;
    t.s.db
        .set_password_hash(&t.user("stay").await.0, &hash)
        .await
        .unwrap();
    let videos = t.s.db.list_videos().await.unwrap();
    let edited = videos
        .iter()
        .find(|v| v.title == "Warm-up")
        .unwrap()
        .id
        .clone();
    let r = t
        .as_owner(
            Method::PATCH,
            &format!("/api/admin/videos/{edited}"),
            json!({"title": "Our own title"}),
        )
        .await;
    assert!(r.status.is_success());
    let plans = t.s.db.list_plans(false).await.unwrap();
    let plan = |n: &str| {
        plans
            .iter()
            .find(|p| p.name.contains(n))
            .unwrap()
            .id
            .clone()
    };
    t.as_member(
        "switch",
        Method::PATCH,
        "/api/billing/subscription",
        json!({"plan_id": plan("yearly"), "request_id": "y"}),
    )
    .await;
    // A higher price for whoever comes from now on.
    let r = t
        .as_owner(
            Method::PATCH,
            &format!("/api/admin/plans/{}", plan("monthly")),
            json!({"price_cents": 1500}),
        )
        .await;
    assert!(r.status.is_success(), "{}", r.text());

    // The old platform charges everybody on 20 January. We must not.
    t.tick("2027-02-01T00:00:00Z").await;
    assert_eq!(
        t.charges().await,
        BTreeMap::new(),
        "charged while the old platform still charges"
    );

    let mut b = export(&[
        Row {
            first: "Stacy",
            ..row("1", "stay", feb)
        },
        row("2", "leaves", feb),
        Row {
            status: "canceled",
            ..row("4", "ended", feb)
        },
        row("5", "doubt", "20/02/27"),
        row("6", "switch", feb),
        row("7000000000001", "newid", feb),
        Row {
            platform: "ios",
            ..row("8", "apple", feb)
        },
        row("9", "steady", feb),
        row("10", "late", feb),
    ]);
    let v = String::from_utf8(b.0["videos.json"].clone()).unwrap();
    b.0.insert(
        "videos.json".into(),
        v.replace("\"Warm-up\"", "\"Warm-up 2\"")
            .replace("\"Flow\"", "\"Flow 2\"")
            .into_bytes(),
    );
    let (r, p) = t.pass(&b, json!({}), true).await;
    let kept = r["kept"].to_string();
    for k in [
        "Our own title: title",
        "leaves@example.com: cancelled here",
        "switch@example.com: changed plan here",
    ] {
        assert!(kept.contains(k), "{k} not in {kept}");
    }
    assert_eq!(r["absent_members"], json!(["gone@example.com"]));
    assert_eq!(
        p["summary"]["would"]["absent_members"],
        json!(["gone@example.com"])
    );

    // Nobody twice, nobody deleted.
    let who = emails(&t.h, &t.s).await;
    assert_eq!(who.len(), 10);
    let titles: Vec<_> =
        t.s.db
            .list_videos()
            .await
            .unwrap()
            .into_iter()
            .map(|v| v.title)
            .collect();
    assert_eq!(titles.len(), 3);
    assert!(titles.contains(&"Our own title".into()) && titles.contains(&"Flow 2".into()));
    let (id, _) = t.user("stay").await;
    assert_eq!(t.s.db.user(&id).await.unwrap().unwrap().name, "Stacy Doe");
    assert!(
        t.h.login(&t.s.host, "stay@example.com", PASSWORD)
            .await
            .is_some()
    );

    let held = t.held().await;
    assert_eq!(held["gone"].1, ["absent_from_newer_export"]);
    assert_eq!(held["doubt"].1, ["date_date_only"]);
    // The raised price: a newcomer from the old platform pays the old one, so
    // that is for a person.
    assert_eq!(held["late"].1, ["price_differs_here"]);
    assert!(!held.contains_key("stay") && !held.contains_key("leaves"));

    // Held, with what was paid for.
    assert!(t.may_watch("leaves", "2027-02-20T08:30:00Z").await);
    assert!(!t.may_watch("leaves", feb).await);
    assert!(t.may_watch("ended", "2027-02-20T08:30:00Z").await);
    assert!(!t.may_watch("ended", feb).await);
    assert!(t.may_watch("apple", "2027-02-20T08:30:00Z").await);

    // The owner looks up the date and gives it.
    let r = t
        .resolve(
            "doubt",
            json!({"do": "renew", "at": at("2027-01-20T00:00:00Z")}),
        )
        .await;
    assert_eq!(r.status, 400, "a date that has passed would charge at once");
    // (The price differs for them now as well; the plan row says 1500.)
    let r = t
        .resolve(
            "doubt",
            json!({"do": "renew", "at": at("2027-02-25T10:00:00Z"), "plan_id": plan("monthly")}),
        )
        .await;
    assert_eq!(r.status, 200, "{}", r.text());
    let r = t
        .resolve("late", json!({"do": "access", "at": at(feb)}))
        .await;
    assert_eq!(r.status, 200, "{}", r.text());
    let r = t.resolve("gone", json!({"do": "dismiss"})).await;
    assert_eq!(r.status, 200, "{}", r.text());
    assert!(t.held().await.is_empty(), "{:?}", t.held().await);

    t.tick("2027-03-10T00:00:00Z").await;
    let c = t.charges().await;
    let on = |d: &str, cents| vec![(d.to_string(), cents)];
    let mut want = BTreeMap::new();
    want.insert("stay".to_string(), on(feb, 999));
    want.insert("steady".into(), on(feb, 999));
    want.insert("newid".into(), on(feb, 999));
    want.insert("switch".into(), on(feb, 9900));
    want.insert("doubt".into(), on("2027-02-25T10:00:00Z", 1500));
    assert_eq!(c, want);

    // The same export once more, after cut-over: everything stands.
    let before = t.charges().await;
    let subs = everything(&t.s).await.engine.subscriptions().len();
    let (r, _) = t.pass(&b, json!({}), false).await;
    assert_eq!(t.charges().await, before);
    assert_eq!(everything(&t.s).await.engine.subscriptions().len(), subs);
    assert_eq!(emails(&t.h, &t.s).await.len(), 10);
    for k in ["product", "plan", "video", "collection", "member"] {
        assert_eq!(r["counts"][k]["created"], 0, "{k}");
    }
    t.tick("2027-03-25T00:00:00Z").await;
    assert_eq!(
        t.charges().await["stay"].len(),
        2,
        "still renewing after another pass"
    );
}

#[tokio::test]
async fn the_same_export_twice_changes_nothing() {
    let g = generate(&GenConfig {
        seed: 21,
        members: 40,
        corrupt: true,
    });
    let h = Harness::new().await;
    h.state.db.billing().freeze_clock(Some(AS_OF));
    let s = studio(&h, "twice").await;
    let answers = answers_for(&h, &s, &g, 1).await;
    let p = preview(&h, &s, &g, &answers, true).await;
    apply(&h, &s, &p).await;
    // Versions and rewritten bookkeeping aside, not a row may differ.
    let look = |r: Vec<(&'static str, Vec<String>)>| -> Vec<(&'static str, Vec<String>)> {
        r.into_iter()
            .filter(|(t, _)| *t != "billing_accounts")
            .collect()
    };
    let before = look(rows(&s).await);
    h.state.db.billing().freeze_clock(Some(AS_OF + 30));
    let id = upload(&h, &s, &g, true).await;
    let p = preview_move(&h, &s, id, &g, &answers, true).await;
    let r = apply(&h, &s, &p).await;
    for (k, c) in r["counts"].as_object().unwrap() {
        assert_eq!(
            (&c["created"], &c["updated"]),
            (&json!(0), &json!(0)),
            "{k}"
        );
    }
    assert_eq!(before, look(rows(&s).await));
}

#[tokio::test]
async fn what_the_owner_answers_brings_held_things_in() {
    let t = Town::new("2027-01-01T00:00:00Z").await;
    let feb = "2027-02-20T08:30:01Z";
    let b = export(&[
        Row {
            promo: "HALF",
            ..row("1", "half", feb)
        },
        Row {
            promo: "GIFT5",
            ..row("2", "five", feb)
        },
        Row {
            promo: "OLD",
            ..row("3", "old", feb)
        },
        Row {
            status: "paused",
            ..row("4", "paused", feb)
        },
        // Nobody knows who bills them.
        Row {
            platform: "",
            ..row("5", "nobody", feb)
        },
        row("6", "past", "2026-12-20T00:00:00Z"),
    ]);
    let (r, p) = t.pass(&b, json!({}), true).await;
    assert_eq!(r["renew_here"], 0);
    assert_eq!(
        p["summary"]["would"]["questions"].as_array().unwrap().len(),
        3
    );
    let held = t.held().await;
    assert_eq!(held["half"].1, ["coupon_value_unknown"]);
    assert_eq!(held["paused"].1, ["paused"]);
    assert_eq!(held["nobody"].1, ["platform_unknown"]);
    assert_eq!(held["past"].1, ["renewal_date_has_passed"]);
    assert_eq!(held.len(), 6);
    for m in ["half", "five", "old", "paused", "nobody", "past"] {
        t.card(m).await;
    }
    let bad = t
        .as_owner(
            Method::PUT,
            "/api/admin/move-decisions",
            json!({"coupons": {"HALF": {"percent_bps": 20000}}}),
        )
        .await;
    assert_eq!(bad.status, 400);
    let r = t
        .as_owner(
            Method::PUT,
            "/api/admin/move-decisions",
            json!({"coupons": {"HALF": {"percent_bps": 5000}, "GIFT5": {"amount_cents": 500, "once": true}, "OLD": {}}}),
        )
        .await;
    assert_eq!(r.status, 200, "{}", r.text());
    assert_eq!(t.held().await.len(), 3);
    // A decision that does not fit the thing.
    assert_eq!(
        t.resolve("paused", json!({"do": "accept"})).await.status,
        400
    );
    assert_eq!(
        t.resolve("paused", json!({"do": "renew", "at": at(feb)}))
            .await
            .status,
        200
    );
    t.tick("2027-03-25T00:00:00Z").await;
    let c = t.charges().await;
    let amounts = |n: &str| c.get(n).map(|v| v.iter().map(|x| x.1).collect::<Vec<_>>());
    assert_eq!(amounts("half"), Some(vec![499, 499]));
    assert_eq!(amounts("five"), Some(vec![499, 999]));
    assert_eq!(amounts("old"), Some(vec![999, 999]));
    assert_eq!(amounts("paused"), Some(vec![999, 999]));
    assert_eq!(amounts("nobody"), None);
    assert_eq!(amounts("past"), None);
    assert!(c.values().all(|v| v[0].0 == feb));
}

#[tokio::test]
async fn the_operator_can_do_it_and_nobody_else() {
    let t = Town::new("2027-01-01T00:00:00Z").await;
    let id = t.s.db.tenant_id().as_str();
    let staff =
        t.s.db
            .create_user("staff@studio.test", "S", Role::Staff, None)
            .await
            .unwrap();
    let staff = t.h.session_for(t.s.db.tenant_id(), &staff.id).await;
    let own =
        t.h.json(
            Method::POST,
            &t.s.host,
            "/api/admin/move",
            Some(&staff),
            json!({}),
        )
        .await;
    assert_eq!(
        own.status, 403,
        "it can start charging people: the owner's decision"
    );
    let base = format!("/api/platform/tenants/{id}");
    let op = |m: Method, uri: String, auth: bool, raw: Option<Vec<u8>>, body: Value| {
        let h = &t.h;
        async move {
            h.send(Req {
                method: Some(m),
                host: BASE.into(),
                uri,
                headers: if auth { h.operator() } else { vec![] },
                json: raw.is_none().then(|| body.to_string()),
                raw: raw.map(|r| (r, "application/octet-stream")),
                ..Default::default()
            })
            .await
        }
    };
    assert_eq!(
        op(Method::POST, format!("{base}/move"), false, None, json!({}))
            .await
            .status,
        401
    );
    let r = op(Method::POST, format!("{base}/move"), true, None, json!({})).await;
    let mv = r.json()["id"].as_str().unwrap().to_string();
    let files: Vec<(String, Vec<u8>)> = export(&[row("1", "ann", "2027-02-20T08:30:01Z")])
        .0
        .into_iter()
        .collect();
    let r = op(
        Method::PUT,
        format!("{base}/move/{mv}/files?name=x.zip"),
        true,
        Some(zipped(&files)),
        json!({}),
    )
    .await;
    assert_eq!(r.json()["files"], 4, "{}", r.text());
    let r = op(
        Method::POST,
        format!("{base}/move/{mv}/preview"),
        true,
        None,
        json!({"cut_over": true}),
    )
    .await;
    let digest = r.json()["digest"].clone();
    let yes = json!({"digest": digest, "date_order_confirmed": true, "time_zone_confirmed": true});
    let r = op(
        Method::POST,
        format!("{base}/move/{mv}/apply"),
        true,
        None,
        yes,
    )
    .await;
    assert_eq!(r.json()["result"]["renew_here"], 1, "{}", r.text());
    assert_eq!(
        op(Method::GET, format!("{base}/held"), true, None, json!({}))
            .await
            .status,
        200
    );
    // Without a member's address in anything: the report is the owner's.
    assert_eq!(
        op(
            Method::GET,
            format!("{base}/move/{mv}/report"),
            true,
            None,
            json!({})
        )
        .await
        .status,
        200
    );
    assert_eq!(
        op(
            Method::GET,
            "/api/platform/tenants/t_no/held".into(),
            true,
            None,
            json!({})
        )
        .await
        .status,
        404
    );
}

// ------------------------------------------------------------- a killed move

const CHILD_DIR: &str = "STUDIO_MOVE_CRASH_DIR";

/// Runs only as a child of the test below: applies the previewed move.
#[tokio::test]
async fn crash_child() {
    let Ok(dir) = std::env::var(CHILD_DIR) else {
        return;
    };
    let dir = std::path::Path::new(&dir);
    let state = studio::state::AppState::open(test_config(dir))
        .await
        .unwrap();
    state.db.billing().freeze_clock(Some(AS_OF));
    let t = state
        .db
        .platform()
        .tenant_by_slug("crash")
        .await
        .unwrap()
        .unwrap();
    let db = state.db.tenant(&t.id);
    let row = db.move_latest().await.unwrap().unwrap();
    std::fs::write(dir.join("started"), "").unwrap();
    studio::moving::apply(&state, &db, &row.id, row.digest.as_deref().unwrap())
        .await
        .unwrap();
    std::fs::write(dir.join("finished"), "").unwrap();
    std::thread::sleep(std::time::Duration::from_secs(60));
}

fn copy_dir(from: &std::path::Path, to: &std::path::Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap().flatten() {
        let to = to.join(e.file_name());
        if e.path().is_dir() {
            copy_dir(&e.path(), &to);
        } else {
            std::fs::copy(e.path(), to).unwrap();
        }
    }
}

/// Kill a server at `kills` moments spread over a move. Afterwards the move
/// has happened as a whole or not at all, and can be carried through.
async fn kill_moves(members: usize, kills: u32) {
    let g = generate(&GenConfig {
        seed: 21,
        members,
        corrupt: true,
    });
    let h = Harness::new().await;
    h.state.db.billing().freeze_clock(Some(AS_OF));
    let s = studio(&h, "crash").await;
    let answers = answers_for(&h, &s, &g, 2).await;
    preview(&h, &s, &g, &answers, true).await;
    let before = rows(&s).await;
    h.state.db.close().await;
    let (mut none, mut all) = (0, 0);
    // First let one run through, to know how long it takes.
    let mut whole = std::time::Duration::from_secs(60);
    for k in 0..=kills {
        let dir = tempfile::tempdir().unwrap();
        copy_dir(h.dir.path(), dir.path());
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["crash_child", "--exact"])
            .env(CHILD_DIR, dir.path())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let there = |f: &str| dir.path().join(f).exists();
        while !there("started") {
            assert!(
                child.try_wait().unwrap().is_none(),
                "the child stopped by itself"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let start = std::time::Instant::now();
        let until = if k == 0 { whole } else { whole * k / kills };
        while start.elapsed() < until && !there("finished") {
            std::thread::sleep(std::time::Duration::from_micros(200));
        }
        let finished = there("finished");
        if k == 0 {
            assert!(finished);
            whole = start.elapsed();
        }
        child.kill().unwrap();
        child.wait().unwrap();

        let state = studio::state::AppState::open(test_config(dir.path()))
            .await
            .unwrap();
        let app = studio::routes::app(state.clone());
        let h2 = Harness { state, app, dir };
        h2.state.db.billing().freeze_clock(Some(AS_OF));
        let s2 = Studio {
            slug: s.slug.clone(),
            host: s.host.clone(),
            db: h2.state.db.tenant(s.db.tenant_id()),
            owner: s.owner.clone(),
        };
        let mv = s2.db.move_latest().await.unwrap().unwrap();
        if mv.status == "applied" {
            all += 1;
        } else {
            none += 1;
            assert!(!finished);
            assert_eq!(before, rows(&s2).await, "half a move after {until:?}");
            studio::moving::apply(&h2.state, &s2.db, &mv.id, mv.digest.as_deref().unwrap())
                .await
                .unwrap();
        }
        let mut t = Totals::default();
        judge(&h2, &s2, &g, &mut t).await;
        t.assert_nothing_wrong();
    }
    println!(
        "killed {} times in a move of {whole:?}: {none} nothing, {all} everything",
        kills + 1
    );
    assert!(none > 0 && all > 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_killed_move_is_all_or_nothing() {
    kill_moves(150, 5).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "60 kills of a larger move: a minute or two"]
async fn a_move_killed_at_sixty_moments() {
    kill_moves(3_000, 60).await;
}
