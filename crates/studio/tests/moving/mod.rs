//! Moving generated customers over HTTP and judging the result.
#![allow(dead_code)]

use crate::common::*;
use axum::http::{Method, StatusCode};
use serde_json::{Value, json};
use sqlx::Row as _;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Write;
use studio::billing::What;
use studio::db::{Link, Role, TenantDb, Want};
use studio_billing::{SubscriptionId, Timestamp};
use studio_mover::check::generate::{AS_OF, Generated};
use studio_mover::check::score::{Cat, Score, score};
use studio_mover::dates::{fmt_utc, parse_utc};
use studio_mover::ids::stable_id;
use studio_mover::model::*;
use studio_mover::report::{Code, Entity};
use studio_mover::{MemBundle, Options, run_move};

pub const DAY: i64 = 86_400;

pub struct Studio {
    pub slug: String,
    pub host: String,
    pub db: TenantDb,
    pub owner: Login,
}

pub async fn studio(h: &Harness, slug: &str) -> Studio {
    let t = h
        .state
        .db
        .platform()
        .create_tenant(slug, slug)
        .await
        .unwrap();
    let db = h.state.db.tenant(&t.id);
    let owner = db
        .create_user("owner@studio.test", "Owner", Role::Owner, None)
        .await
        .unwrap();
    Studio {
        slug: slug.into(),
        host: format!("{slug}.{BASE}"),
        owner: h.session_for(&t.id, &owner.id).await,
        db,
    }
}

pub fn zipped(files: &[(String, Vec<u8>)]) -> Vec<u8> {
    let mut w = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (name, body) in files {
        w.start_file(name.as_str(), zip::write::SimpleFileOptions::default())
            .unwrap();
        w.write_all(body).unwrap();
    }
    w.finish().unwrap().into_inner()
}

async fn call(h: &Harness, s: &Studio, m: Method, uri: &str, body: Value) -> Value {
    let r = h.json(m, &s.host, uri, Some(&s.owner), body).await;
    assert!(r.status.is_success(), "{uri}: {} {}", r.status, r.text());
    r.json()
}

/// A new move with the bundle's files, one by one or as one zip.
pub async fn upload(h: &Harness, s: &Studio, g: &Generated, zip: bool) -> String {
    upload_files(h, s, &g.bundle, zip).await
}

pub async fn upload_files(h: &Harness, s: &Studio, b: &MemBundle, zip: bool) -> String {
    let id = call(h, s, Method::POST, "/api/admin/move", json!({})).await["id"]
        .as_str()
        .unwrap()
        .to_string();
    let files: Vec<(String, Vec<u8>)> = b.0.clone().into_iter().collect();
    let files = if zip {
        vec![("export.zip".to_string(), zipped(&files))]
    } else {
        files
    };
    for (name, body) in files {
        let r = h
            .send(Req {
                method: Some(Method::PUT),
                host: s.host.clone(),
                uri: format!(
                    "/api/admin/move/{id}/files?name={}",
                    name.replace('%', "%25")
                        .replace(' ', "%20")
                        .replace('&', "%26")
                ),
                login: Some(s.owner.clone()),
                raw: Some((body, "application/octet-stream")),
                ..Default::default()
            })
            .await;
        assert_eq!(r.status, StatusCode::OK, "{name}: {}", r.text());
    }
    id
}

pub struct Previewed {
    pub id: String,
    pub digest: String,
    pub body: Value,
}

fn settings(g: &Options, answers: &Value, cut_over: bool) -> Value {
    json!({
        "customers_zone": g.customers_naive_tz.map(|z| z.name()),
        "transactions_zone": g.transactions_naive_tz.map(|z| z.name()),
        "cut_over": cut_over,
        "decisions": answers,
    })
}

pub async fn preview_move(
    h: &Harness,
    s: &Studio,
    id: String,
    g: &Generated,
    answers: &Value,
    cut_over: bool,
) -> Previewed {
    let uri = format!("/api/admin/move/{id}/preview");
    let body = call(
        h,
        s,
        Method::POST,
        &uri,
        settings(&g.options, answers, cut_over),
    )
    .await;
    Previewed {
        id,
        digest: body["digest"].as_str().unwrap().into(),
        body,
    }
}

/// Preview the move that is open.
pub async fn preview(
    h: &Harness,
    s: &Studio,
    g: &Generated,
    answers: &Value,
    cut_over: bool,
) -> Previewed {
    let id = call_get(h, s, "/api/admin/move").await["move"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    preview_move(h, s, id, g, answers, cut_over).await
}

pub async fn call_get(h: &Harness, s: &Studio, uri: &str) -> Value {
    let r = h.get(&s.host, uri, Some(&s.owner)).await;
    assert_eq!(r.status, StatusCode::OK, "{uri}: {}", r.text());
    r.json()
}

pub async fn apply(h: &Harness, s: &Studio, p: &Previewed) -> Value {
    call(
        h,
        s,
        Method::POST,
        &format!("/api/admin/move/{}/apply", p.id),
        json!({"digest": p.digest, "date_order_confirmed": true, "time_zone_confirmed": true}),
    )
    .await["result"]
        .clone()
}

/// Upload, preview, and answer what the preview asks: coupon values (made up
/// from the code), and one film for every one-off product.
pub async fn answers_for(h: &Harness, s: &Studio, g: &Generated, seed: u64) -> Value {
    let id = upload(h, s, g, seed.is_multiple_of(2)).await;
    let p = preview_move(h, s, id, g, &json!({}), true).await;
    let mut coupons = serde_json::Map::new();
    let mut titles = serde_json::Map::new();
    let film = p.body["summary"]["titles"][0]["id"].clone();
    let mut prices = serde_json::Map::new();
    let tenant = s.db.tenant_id().as_str();
    for q in p.body["summary"]["would"]["questions"].as_array().unwrap() {
        // An owner knows what they charge; not every one says so.
        if q["ask"] == "price" && !seed.is_multiple_of(3) {
            let known = g.truth.prices.iter().find(|p| {
                let key = format!("{}/{}", p.product, p.interval);
                q["plan"] == stable_id("pln", tenant, "plan", &key)
            });
            if let Some(p) = known {
                let price = json!({"cents": p.cents, "currency": p.currency});
                prices.insert(q["plan"].as_str().unwrap().into(), price);
            }
        }
        if q["ask"] == "coupon" {
            let code = q["code"].as_str().unwrap();
            coupons.insert(code.into(), coupon_term(code));
        }
        if q["ask"] == "titles" && !film.is_null() {
            titles.insert(q["product"].as_str().unwrap().into(), json!([film]));
        }
    }
    json!({"coupons": coupons, "titles": titles, "prices": prices})
}

fn digits(code: &str) -> i64 {
    code.chars()
        .filter(char::is_ascii_digit)
        .collect::<String>()
        .parse()
        .unwrap_or(0)
}

fn coupon_term(code: &str) -> Value {
    let n = digits(code);
    match n % 3 {
        0 => json!({"percent_bps": 100 * (n % 60 + 1)}),
        1 => json!({"amount_cents": n, "once": true}),
        _ => json!({}),
    }
}

/// What a member with this coupon pays first, worked out by hand.
fn discounted(price: i64, code: Option<&str>) -> i64 {
    let Some(code) = code else { return price };
    let n = digits(code);
    match n % 3 {
        0 => price - (price * 100 * (n % 60 + 1) * 2 + 10_000) / 20_000,
        1 => price - n,
        _ => price,
    }
}

/// Everything the tenant has except the move's own bookkeeping.
pub async fn rows(s: &Studio) -> Vec<(&'static str, Vec<String>)> {
    s.db.debug_dump()
        .await
        .unwrap()
        .into_iter()
        .filter(|(t, _)| !matches!(*t, "moves" | "move_files" | "sessions"))
        .collect()
}

#[derive(Default)]
pub struct Totals {
    pub bundles: u64,
    pub score: Score,
    pub first_charges: u64,
    pub members: u64,
    pub charged_wrong: Vec<String>,
    /// Bundles with something wrong in the database, and what.
    pub bad: Vec<String>,
}

impl Totals {
    pub fn add(&mut self, o: Totals) {
        self.bundles += o.bundles;
        self.score.add(&o.score);
        self.first_charges += o.first_charges;
        self.members += o.members;
        self.charged_wrong.extend(o.charged_wrong);
        self.bad.extend(o.bad);
    }

    pub fn wrong(&self) -> u64 {
        self.score.failures() + self.charged_wrong.len() as u64
    }

    pub fn assert_nothing_wrong(&self) {
        assert!(
            self.wrong() == 0,
            "silently wrong: {} in the database, {} at the first charge\n{:#?}\n{:#?}",
            self.score.failures(),
            self.charged_wrong.len(),
            self.bad,
            &self.charged_wrong[..self.charged_wrong.len().min(20)]
        );
    }
}

impl std::fmt::Display for Totals {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(
            f,
            "{} bundles, {} members, {} first charges checked, {} silently wrong",
            self.bundles,
            self.members,
            self.first_charges,
            self.wrong()
        )?;
        let s = &self.score;
        for (name, c) in [
            ("videos", &s.videos),
            ("collections", &s.collections),
            ("prices", &s.prices),
            ("members", &s.members),
            ("subscriptions, rentals", &s.renewals),
            ("purchases", &s.purchases),
        ] {
            let Cat {
                total,
                exact,
                flagged_expected,
                flagged_allowed,
                over_flagged,
                unexpected_exact,
                wrong,
                ..
            } = c;
            writeln!(
                f,
                "  {name:24} {total:7} true  {:7} live and exact  {:6} held (unreadable)  {over_flagged:6} held (server or question)  {wrong} wrong",
                exact + unexpected_exact,
                flagged_expected + flagged_allowed,
            )?;
        }
        Ok(())
    }
}

/// The held list as the owner sees it: every page of it.
async fn held(h: &Harness, s: &Studio) -> HashMap<(String, String), Value> {
    let mut all = HashMap::new();
    let mut after = String::new();
    loop {
        let r = call_get(h, s, &format!("/api/admin/held?after={after}")).await;
        for i in r["held"].as_array().unwrap() {
            let key = (
                i["kind"].as_str().unwrap().to_string(),
                i["id"].as_str().unwrap().to_string(),
            );
            assert!(
                i["why"].as_array().is_some_and(|w| !w.is_empty()),
                "held without a reason: {i}"
            );
            for w in i["why"].as_array().unwrap() {
                let says = w["says"].as_str().unwrap();
                assert!(
                    says.ends_with('.') || says.contains("Billing"),
                    "no words for {w}"
                );
            }
            assert!(all.insert(key, i.clone()).is_none(), "listed twice: {i}");
        }
        match r["next"].as_str() {
            Some(n) => after = n.to_string(),
            None => return all,
        }
    }
}

/// Read the customer back out of the database and compare with the truth.
pub async fn judge(h: &Harness, s: &Studio, g: &Generated, t: &mut Totals) {
    let tenant = s.db.tenant_id().as_str().to_string();
    let pool = sqlx::SqlitePool::connect_with(
        sqlx::sqlite::SqliteConnectOptions::new()
            .filename(h.dir.path().join("studio.db"))
            .read_only(true),
    )
    .await
    .unwrap();
    macro_rules! select {
        ($sql:literal) => {
            sqlx::query($sql)
                .bind(&tenant)
                .fetch_all(&pool)
                .await
                .unwrap()
        };
    }
    // What the mover says about this bundle for this tenant: the plan is only
    // used for fields the server has no place for.
    let opts = Options {
        tenant: tenant.clone(),
        as_of: None,
        ..g.options.clone()
    };
    let (docs, mut rep) = run_move(&g.bundle, &opts).unwrap();
    let held = held(h, s).await;
    let is_held = |k: &str, id: &str| held.contains_key(&(k.to_string(), id.to_string()));
    let flags = |k: &str, id: &str| -> Vec<String> {
        if is_held(k, id) {
            vec!["held".into()]
        } else {
            vec![]
        }
    };
    // Being in the list the owner sees is being reported.
    for ((kind, id), i) in &held {
        let source = match kind.as_str() {
            "video" => docs
                .videos
                .iter()
                .find(|v| v.id == *id)
                .map(|v| &v.source_id),
            "collection" => docs
                .collections
                .iter()
                .find(|v| v.id == *id)
                .map(|v| &v.source_id),
            _ => None,
        };
        let name = source.map_or(i["name"].as_str().unwrap(), |s| s.as_str());
        rep.add(
            Entity::Row,
            Code::StatusUnknown,
            None,
            None,
            None,
            Some(name),
            "",
        );
    }
    let mut db = ImportPlan {
        tenant: tenant.clone(),
        complete: docs.complete,
        ..ImportPlan::default()
    };

    let mut film: HashMap<String, String> = HashMap::new(); // server id -> mover id
    let mut live: HashMap<String, sqlx::sqlite::SqliteRow> = HashMap::new();
    for r in select!("SELECT * FROM videos WHERE tenant_id = ?1") {
        assert_eq!(r.get::<String, _>("state"), "draft", "live without a file");
        film.insert(r.get("id"), r.get("source_id"));
        live.insert(r.get("source_id"), r);
    }
    for d in &docs.videos {
        let mut v = d.clone();
        v.needs_human = flags("video", &d.id);
        match live.get(&d.id) {
            Some(r) => {
                v.title = Some(r.get("title"));
                v.description = Some(r.get::<String, _>("description")).filter(|x| !x.is_empty());
                // Written with other white space here; compare the words.
                if words(&v.description) == words(&d.description) {
                    v.description = d.description.clone();
                }
                if words(&v.title) == words(&d.title) {
                    v.title = d.title.clone();
                }
                v.access = r.get("access");
            }
            None => assert!(is_held("video", &d.id), "video {} vanished", d.source_id),
        }
        db.videos.push(v);
    }
    assert_eq!(
        live.len(),
        db.videos
            .iter()
            .filter(|v| v.needs_human.is_empty())
            .count()
    );

    let mut order: HashMap<String, Vec<String>> = HashMap::new();
    for r in select!(
        "SELECT c.source_id, i.video_id FROM collections c LEFT JOIN collection_items i ON i.tenant_id = c.tenant_id AND i.collection_id = c.id \
         WHERE c.tenant_id = ?1 ORDER BY c.id, i.position"
    ) {
        let list = order.entry(r.get("source_id")).or_default();
        if let Some(v) = r.get::<Option<String>, _>("video_id") {
            list.push(film[&v].clone());
        }
    }
    for d in &docs.collections {
        let mut c = d.clone();
        c.needs_human = flags("collection", &d.id);
        match order.remove(&d.id) {
            Some(here) => {
                // The films of the list come from the database, in its order;
                // gaps are only allowed for films that are themselves held.
                let mut here = here.into_iter();
                let mut items = Vec::new();
                for i in &d.items {
                    let mut i = i.clone();
                    if i.kind == "video" && live.contains_key(&i.id) {
                        let id = here.next().unwrap_or_default();
                        let v = docs.videos.iter().find(|v| v.id == id);
                        i.source_id = v.map(|v| v.source_id.clone()).unwrap_or_default();
                    }
                    items.push(i);
                }
                assert_eq!(
                    here.next(),
                    None,
                    "collection {} has extra films",
                    d.source_id
                );
                c.items = items;
            }
            None => assert!(is_held("collection", &d.id), "collection vanished"),
        }
        db.collections.push(c);
    }

    let mut plans: HashMap<String, (Option<String>, i64)> = HashMap::new(); // server id
    let mut priced: HashMap<String, sqlx::sqlite::SqliteRow> = HashMap::new();
    for r in select!("SELECT * FROM plans WHERE tenant_id = ?1") {
        plans.insert(r.get("id"), (r.get("source_id"), r.get("price_cents")));
        priced.insert(r.get("source_id"), r);
    }
    for d in &docs.products {
        let mut p = d.clone();
        p.needs_human = flags("product", &d.id);
        db.products.push(p);
    }
    for d in &docs.plans {
        let mut p = d.clone();
        p.needs_human = flags("plan", &d.id);
        if let Some(r) = priced.get(&d.id) {
            p.price_cents = Some(r.get("price_cents"));
            p.currency = Some(r.get("currency"));
            p.interval = r.get("interval");
        } else if matches!(d.interval.as_str(), "month" | "year") {
            assert!(is_held("plan", &d.id), "plan vanished");
        }
        db.plans.push(p);
    }

    let mut users: HashMap<String, sqlx::sqlite::SqliteRow> = HashMap::new();
    let mut email_of: HashMap<String, String> = HashMap::new();
    for r in select!("SELECT * FROM users WHERE tenant_id = ?1 AND role = 'member'") {
        email_of.insert(r.get("id"), r.get("email"));
        users.insert(r.get("source_id"), r);
    }
    for d in &docs.members {
        let mut m = d.clone();
        m.needs_human = flags("member", &d.id);
        match users.get(&d.id) {
            Some(r) => {
                m.email = r.get("email");
                let name: String = r.get("name");
                if words(&Some(name.clone())) != words(&d.full_name) {
                    m.first_name = Some(format!("{name} (in the database)"));
                }
            }
            None => assert!(is_held("member", &d.id), "member {} vanished", d.email),
        }
        db.members.push(m);
    }
    assert_eq!(
        users.len(),
        db.members
            .iter()
            .filter(|m| m.needs_human.is_empty())
            .count()
    );

    // Subscriptions: what the engine will do, or what access was given.
    let w =
        s.db.billing_read(&Want {
            everything: true,
            ..Want::default()
        })
        .await
        .unwrap();
    let mut subs: HashMap<String, sqlx::sqlite::SqliteRow> = HashMap::new();
    for r in select!("SELECT * FROM subscriptions WHERE tenant_id = ?1") {
        subs.insert(r.get("source_id"), r);
    }
    for d in &docs.subscriptions {
        let mut x = d.clone();
        x.needs_human = flags("subscription", &d.id);
        let Some(r) = subs.remove(&d.id) else {
            assert!(
                is_held("subscription", &d.id),
                "subscription of {} vanished",
                d.member_email
            );
            db.subscriptions.push(x);
            continue;
        };
        x.member_email = email_of[&r.get::<String, _>("user_id")].clone();
        let (row, billed): (String, bool) = (r.get("id"), r.get::<i64, _>("billed") == 1);
        let (plan, _) = &plans[&r.get::<String, _>("plan_id")];
        let mut plan = plan.clone().filter(|p| p != "move-access");
        let until: Option<i64> = r.get("next_renewal_at");
        let ongoing = matches!(d.status.as_str(), "active" | "trialing");
        if billed {
            let sub = w
                .engine
                .subscription(SubscriptionId(w.link(Link::Import, &row).expect("linked")))
                .unwrap();
            assert!(sub.is_live() && sub.imported_pending && !sub.import_held);
            assert_eq!(sub.next_job.map(|j| j.0), Some(sub.current_end));
            if !ongoing || d.billing_platform != "stripe" {
                x.status = format!("{} but charged here", d.status);
            }
            x.member_email = email_of[w.key_of(Link::User, sub.member.0).unwrap()].clone();
            x.next_renewal_at = Some(fmt_utc(sub.current_end.0));
            x.access_until = x.next_renewal_at.clone();
            plan = plans[w.key_of(Link::Plan, sub.plan.0).unwrap()].0.clone();
        } else {
            x.access_until = until.map(fmt_utc);
            let over = r.get::<String, _>("status") == "canceled";
            if over != matches!(d.status.as_str(), "expired" | "refunded") {
                x.status = format!("{} but over={over}", d.status);
            }
            // Access that renews elsewhere, or is only shown to a person.
            x.next_renewal_at = ongoing.then(|| x.access_until.clone()).flatten();
        }
        if plan.is_some() || x.plan_id.as_ref().is_none_or(|p| !is_held("plan", p)) {
            x.plan_id = plan;
        }
        db.subscriptions.push(x);
    }
    assert!(subs.is_empty(), "subscriptions out of nowhere");

    // Purchases: until when the film is open to the member.
    let mut rentals: HashMap<(String, String), i64> = HashMap::new();
    for r in select!("SELECT * FROM rentals WHERE tenant_id = ?1") {
        rentals.insert(
            (
                email_of[&r.get::<String, _>("user_id")].clone(),
                film[&r.get::<String, _>("video_id")].clone(),
            ),
            r.get("until"),
        );
    }
    let first = docs
        .videos
        .first()
        .map(|v| v.id.clone())
        .unwrap_or_default();
    let mut longest: HashMap<&str, i64> = HashMap::new();
    for d in &docs.purchases {
        let until = d
            .expires_at
            .as_deref()
            .and_then(parse_utc)
            .unwrap_or(studio::db::FOREVER);
        if !is_held("purchase", &d.id) {
            let e = longest.entry(&d.member_email).or_insert(until);
            *e = until.max(*e);
        }
    }
    for d in &docs.purchases {
        let mut x = d.clone();
        x.needs_human = flags("purchase", &d.id);
        if x.needs_human.is_empty() {
            let here = rentals
                .get(&(d.member_email.clone(), first.clone()))
                .copied();
            if here != Some(longest[d.member_email.as_str()]) {
                x.expires_at = Some(format!("{here:?} in the database"));
            }
        }
        db.purchases.push(x);
    }
    assert_eq!(rentals.len(), longest.len(), "access out of nowhere");
    let sc = score(&g.truth, &db, &rep);
    if sc.failures() > 0 {
        let wrong = |c: &&PlanPlan| c.needs_human.is_empty();
        t.bad.push(format!(
            "{}: {:?}\nlive prices {:?}\ntrue prices {:?}",
            s.slug,
            sc.notes,
            db.plans.iter().filter(wrong).collect::<Vec<_>>(),
            g.truth.prices
        ));
    }
    t.score.add(&sc);
    t.members += g.truth.members.len() as u64;
    t.bundles += 1;
    pool.close().await;
}

fn words(s: &Option<String>) -> String {
    s.as_deref()
        .unwrap_or("")
        .split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

pub async fn everything(s: &Studio) -> studio::db::Work {
    s.db.billing_read(&Want {
        everything: true,
        ..Want::default()
    })
    .await
    .unwrap()
}

/// Members' addresses by their id here.
pub async fn emails(h: &Harness, s: &Studio) -> HashMap<String, String> {
    let pool = sqlx::SqlitePool::connect_with(
        sqlx::sqlite::SqliteConnectOptions::new()
            .filename(h.dir.path().join("studio.db"))
            .read_only(true),
    )
    .await
    .unwrap();
    let rows = sqlx::query("SELECT id, email FROM users WHERE tenant_id = ?1 AND role = 'member'")
        .bind(s.db.tenant_id().as_str())
        .fetch_all(&pool)
        .await
        .unwrap();
    pool.close().await;
    rows.iter().map(|r| (r.get("id"), r.get("email"))).collect()
}

/// Everybody has a card; a year passes. Whoever is charged must be somebody
/// the truth says is charged, first at the true instant, the true amount;
/// and everybody set up to renew is.
pub async fn charges(h: &Harness, moved: &[(Studio, Generated, Value)], t: &mut Totals) {
    let run = |s: &Studio, key: String, what: What| {
        let (billing, db) = (h.state.billing.clone(), s.db.clone());
        async move { billing.run(&db, &key, what).await.unwrap() }
    };
    let mut people = Vec::new();
    let mut expected = Vec::new();
    for (s, ..) in moved {
        let w = everything(s).await;
        assert_eq!(w.engine.charges().len(), 0, "the move charged somebody");
        let renewing: BTreeSet<String> = w
            .engine
            .subscriptions()
            .iter()
            .filter(|x| x.is_live())
            .map(|x| w.engine.member(x.member).unwrap().reference.clone())
            .collect();
        expected.push(renewing);
        let who = emails(h, s).await;
        for u in who.keys() {
            let token = h.state.billing.payments().unwrap();
            let token = token.accept("test_ok", Timestamp(AS_OF)).unwrap();
            let user = u.clone();
            run(s, format!("card-{u}"), What::SetCard { user, token }).await;
        }
        people.push(who);
    }
    let mut stopped: Vec<BTreeSet<String>> = vec![BTreeSet::new(); moved.len()];
    for month in 1..=13 {
        let now = AS_OF + month * 31 * DAY;
        h.state.db.billing().freeze_clock(Some(now));
        h.state.billing.tick(&h.state.db).await.unwrap();
        for (n, (s, ..)) in moved.iter().enumerate() {
            let w = everything(s).await;
            for c in w.engine.charges() {
                let user = w.engine.member(c.member).unwrap().reference.clone();
                if stopped[n].insert(user.clone()) {
                    // The first charge is what is being checked. A year of
                    // the monthly ones would only take time.
                    let key = format!("stop-{user}");
                    run(s, key, What::Cancel { user, now: true }).await;
                }
            }
        }
    }
    for (n, (s, g, _)) in moved.iter().enumerate() {
        let mut truth: BTreeMap<&str, Vec<(i64, i64)>> = BTreeMap::new();
        for x in &g.truth.subs {
            let price = g
                .truth
                .prices
                .iter()
                .find(|p| p.product == x.product && p.interval == x.interval);
            if x.kind == "subscription"
                && matches!(x.status, "active" | "trialing")
                && x.billing == "stripe"
                && let (Some(p), Some(at)) = (price, x.date)
            {
                truth
                    .entry(&x.email)
                    .or_default()
                    .push((at, discounted(p.cents, x.coupon.as_deref())));
            }
        }
        if stopped[n] != expected[n] {
            t.charged_wrong.push(format!(
                "{}: charged {} members, set up to renew {}",
                s.slug,
                stopped[n].len(),
                expected[n].len()
            ));
        }
        let w = everything(s).await;
        let mut first = BTreeSet::new();
        for c in w.engine.charges() {
            if !first.insert(c.member) {
                continue;
            }
            t.first_charges += 1;
            let who = &people[n][&w.engine.member(c.member).unwrap().reference];
            let ok = truth
                .get(who.as_str())
                .is_some_and(|v| v.contains(&(c.at.0, c.amount)));
            if !ok {
                t.charged_wrong.push(format!(
                    "{} {who}: charged {} at {}, true: {:?}",
                    s.slug,
                    c.amount,
                    fmt_utc(c.at.0),
                    truth.get(who.as_str())
                ));
            }
        }
    }
}

pub fn memory_mb(field: &str) -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .unwrap_or_default()
        .lines()
        .find(|l| l.starts_with(field))
        .and_then(|l| l.split_whitespace().nth(1)?.parse::<u64>().ok())
        .unwrap_or(0)
        / 1024
}

const HEADER: &str = "customer_id,email,first_name,last_name,city,state,country,product_id,product_name,action,action_type,status,frequency,platform,coupon_code,coupon_code_id,promotion_id,promotion_code,campaign,referrer,event_created_at,customer_created_at,expiration_date,marketing_opt_in,converted_to_paid,stripe_customer_id";

/// One line of the customers file.
pub struct Row<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub first: &'a str,
    pub status: &'a str,
    pub platform: &'a str,
    pub date: &'a str,
    pub promo: &'a str,
}

pub fn row<'a>(id: &'a str, name: &'a str, date: &'a str) -> Row<'a> {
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
pub fn export(rows: &[Row]) -> MemBundle {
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

/// Give a seeded tenant a customer moved over, with things waiting for the
/// owner, and a second export previewed but not applied; canaries throughout.
pub async fn seed_move(h: &Harness, f: &mut Fixture) {
    let low = f.tag.to_lowercase();
    let s = Studio {
        slug: f.slug.clone(),
        host: f.host.clone(),
        db: f.db.clone(),
        owner: h.session_for(&f.id, &f.owner_id).await,
    };
    let c = |n: &str| canary(f.tag, "ADM", n);
    let bundle = |date: &str, file: &str| {
        let (live, held) = (c("moved"), c("movedheld"));
        let mut b = export(&[
            row("1", &live, date),
            Row {
                status: "who knows",
                ..row("2", &held, date)
            },
        ]);
        for (name, body) in &mut b.0 {
            let text = String::from_utf8(body.clone()).unwrap();
            let text = text
                .replace("example.com,", &format!("{low}.test,"))
                .replace("\"Warm-up\"", &format!("\"{}\"", c("movedtitle")))
                .replace("Studio Pass", &canary(f.tag, "CAT", "movedplan"));
            *body = text.into_bytes();
            let _ = name;
        }
        b.0.insert(format!("{}.txt", c(file)), c("movefile").into_bytes());
        b
    };
    let mut ids = Vec::new();
    for (date, file, go) in [
        ("2035-02-20T08:30:01Z", "file1", true),
        ("2035-03-20T08:30:01Z", "file2", false),
    ] {
        let b = bundle(date, file);
        let id = upload_files(h, &s, &b, false).await;
        let g = Generated {
            bundle: b,
            truth: Default::default(),
            classes: vec![],
            options: Options::default(),
        };
        let p = preview_move(h, &s, id.clone(), &g, &json!({}), false).await;
        if go {
            apply(h, &s, &p).await;
        }
        ids.push(id);
        ids.push(p.digest);
    }
    ids.extend(held(h, &s).await.into_keys().map(|(_, id)| id));
    assert!(ids.len() >= 5);
    f.moves = ids;
}
