#![recursion_limit = "512"]
//! The tenant-isolation check.
//!
//!   cargo test -p studio --test isolation -- --nocapture
//!
//! `attacker_sweep`: two tenants, A and B, each with a canary string in every
//! field and file. Signed in as A's member and then as A's owner, it walks the
//! route inventory (generated from the router's own table) and hits every
//! route with every method, on A's host and on B's host, with B's ids in the
//! path, query and body, traversal strings, header tricks, forged and expired
//! signed URLs, and mass-assigned `tenant_id`s. It asserts that no B canary
//! and no B id ever appears in a response, and that B's rows and files are
//! byte-for-byte unchanged afterwards.
//!
//! `random_interleavings_never_leak`: a property test that interleaves random
//! requests from both tenants' accounts on both hosts.

mod common;
mod moving;

use axum::http::{Method, StatusCode};
use common::*;
use proptest::prelude::*;
use studio::media::token::{self, PlaybackClaims};
use studio::routes::{Area, RouteInfo, inventory};

const METHODS: &[Method] = &[
    Method::GET,
    Method::POST,
    Method::PUT,
    Method::PATCH,
    Method::DELETE,
    Method::HEAD,
    Method::OPTIONS,
];

/// What of tenant `tag` shows up in `text`: (public look, catalogue, staff-only).
fn canary_classes(text_lower: &str, tag: &str) -> (bool, bool, bool) {
    let needle = format!("canary{}", tag.to_lowercase());
    let (mut pub_, mut cat, mut adm) = (false, false, false);
    let mut from = 0;
    while let Some(i) = text_lower[from..].find(&needle) {
        let rest = &text_lower[from + i + needle.len()..];
        if rest.starts_with("_pub_") {
            pub_ = true;
        } else if rest.starts_with("_cat_") || rest.starts_with(" cat ") {
            cat = true;
        } else {
            // `_adm_`, the tag form, or anything unrecognised counts as private.
            adm = true;
        }
        from += i + needle.len();
    }
    (pub_, cat, adm)
}

struct Sweep<'a> {
    h: &'a Harness,
    b: &'a Fixture,
    b_ids: Vec<String>,
    requests: u64,
    leaks: Vec<String>,
    statuses: std::collections::BTreeMap<u16, u64>,
    routes_hit: std::collections::BTreeSet<(String, &'static str)>,
}

/// Routes on which B's own look may be shown to anyone on B's own host.
const B_LOOK_ROUTES: &[&str] = &["/api/branding", "/logo", "/theme.css"];

impl Sweep<'_> {
    async fn fire(&mut self, route: Option<&RouteInfo>, req: Req) -> Resp {
        let host_is_b = req.host.to_lowercase().starts_with(&self.b.host);
        let label = format!(
            "{} {} host={} cookie={}",
            req.method.clone().unwrap_or(Method::GET),
            req.uri,
            req.host,
            req.login.is_some()
        );
        let res = self.h.send(req).await;
        self.requests += 1;
        *self.statuses.entry(res.status.as_u16()).or_insert(0) += 1;
        let all = res.everything();
        let lower = all.to_lowercase();
        let (pub_, cat, adm) = canary_classes(&lower, self.b.tag);
        let look_ok = host_is_b && route.is_some_and(|r| B_LOOK_ROUTES.contains(&r.path));
        if cat || adm || (pub_ && !look_ok) {
            self.leaks
                .push(format!("B canary in response: {label} -> {}", res.status));
        }
        for id in &self.b_ids {
            if all.contains(id.as_str()) {
                self.leaks
                    .push(format!("B id {id} in response: {label} -> {}", res.status));
            }
        }
        if all.contains("SQLite format 3") {
            self.leaks.push(format!("database file served: {label}"));
        }
        res
    }
}

/// Values tried for every path parameter.
fn param_values(a: &Fixture, b: &Fixture, deep: bool) -> Vec<String> {
    let mut v = vec![
        b.video_paid.clone(),
        b.member_id.clone(),
        b.collection.clone(),
        b.plan.clone(),
        b.billed_id.clone(),
        b.billed_plan.clone(),
        b.id.as_str().to_string(),
        b.moves[0].clone(),
        b.moves[2].clone(),
        b.moves[4].clone(),
        a.moves[2].clone(),
        a.video_paid.clone(),
        a.guest_id.clone(),
        "v_doesnotexist0000000000".into(),
        "..".into(),
        "%2e%2e%2f%2e%2e%2fstudio.db".into(),
    ];
    if deep {
        v.extend([
            b.video_free.clone(),
            b.video_draft.clone(),
            b.owner_id.clone(),
            b.subscription.clone(),
            b.job.clone(),
            a.collection.clone(),
            a.plan.clone(),
            "%2Fetc%2Fpasswd".into(),
            "a%00b".into(),
            "....%2F%2F".into(),
            format!("t%2F{}%2Fv%2F{}%2Fsource", b.id.as_str(), b.video_paid),
            "%252e%252e".into(),
            "1".into(),
            "0".into(),
            "app.js".into(),
        ]);
    }
    v
}

fn fill(path: &str, values: &[String], pick: usize) -> String {
    let mut out = String::new();
    let mut n = 0;
    for seg in path.split('/').skip(1) {
        out.push('/');
        if seg == "{kind}" {
            out.push_str(["subscription", "member", "video"][pick % 3]);
        } else if seg.starts_with('{') {
            out.push_str(&values[(pick + n * 7) % values.len()]);
            n += 1;
        } else {
            out.push_str(seg);
        }
    }
    if out.is_empty() { "/".into() } else { out }
}

fn param_count(path: &str) -> usize {
    path.matches('{').count()
}

/// How many path values a route is tried with. The operator's copies of the
/// move routes share their handlers with the owner's, which get every value;
/// a tenant's caller is turned away before the path is even read.
fn picks_for(route: &RouteInfo, values: usize) -> usize {
    let copy =
        route.area == Area::Platform && ["/move", "/held"].iter().any(|p| route.path.contains(p));
    match (param_count(route.path), copy) {
        (0, _) => 1,
        (_, true) => values.min(4),
        _ => values,
    }
}

/// One body with every field name the API reads, all pointing at B.
///
/// The email is the attacker's own: an attacker who types B's member's email
/// into A's sign-up form has made an A account with a string they already
/// knew, which is not a leak (that case is checked on its own in pass 6).
fn kitchen_sink(a: &Fixture, b: &Fixture) -> serde_json::Value {
    serde_json::json!({
        "tenant_id": b.id.as_str(), "tenant": b.slug, "tenantId": b.id.as_str(),
        "id": b.video_paid, "user_id": b.member_id, "video_id": b.video_paid,
        "video_ids": [b.video_paid, b.video_draft, a.video_free],
        "plan_id": b.plan, "email": "sweep-attacker@evil.test", "password": "not-the-password-123",
        "name": "sweep", "title": "sweep title", "description": "sweep", "free": true,
        "state": "published", "access": "free", "publish_at": null, "tags": ["sweep"],
        "kind": "series", "position": 1, "active": true, "status": "active",
        "until": 4_102_444_800i64, "next_renewal_at": 4_102_444_800i64, "position_secs": 3,
        "role": "owner", "token": "nope", "current": "wrong-current-pw", "new": "another-long-password",
        "slug": b.slug, "display_name": "sweep", "owner_email": "sweep-attacker@evil.test",
        "custom_domain": b.host, "suspended": true,
        "payment_method": "test_ok", "request_id": "sweep", "now": true, "days": 1,
        "charge": 0, "amount_cents": 1, "rent_cents": 123, "rent_days": 1, "buy_cents": 234,
        "digest": "0", "date_order_confirmed": true, "time_zone_confirmed": true, "cut_over": true,
        "do": "access", "at": 4_102_444_800i64, "customers_zone": "Europe/Berlin",
        "coupons": {"SWEEP": {"percent_bps": 100}}, "decisions": {"coupons": {"SWEEP": {}}},
        "price_cents": 345, "trial_days": 0, "existing_members": true, "interval": "month",
        "color_primary": "#123456", "font": "serif", "catalogue_visibility": "public",
        "videos": [{ "source_id": canary(b.tag, "ADM", "src_video"), "title": "sweep import", "tenant_id": b.id.as_str() }],
        "plans": [{ "source_id": canary(b.tag, "ADM", "src_plan"), "name": "sweep plan" }],
        "members": [{ "source_id": canary(b.tag, "ADM", "src_member"), "email": "sweep-import@evil.test" }],
        "subscriptions": [{ "source_id": canary(b.tag, "ADM", "src_sub"),
            "member_source_id": canary(b.tag, "ADM", "src_member"), "plan_source_id": canary(b.tag, "ADM", "src_plan") }],
    })
}

async fn fresh_logins(h: &Harness, a: &Fixture) -> (Login, Login) {
    // Earlier requests may have signed the attackers out or disabled them
    // (they are allowed to do that to themselves); start each round clean.
    let _ = a.db.set_user_active(&a.member_id, true).await;
    let _ = a.db.set_user_active(&a.guest_id, true).await;
    (
        h.session_for(&a.id, &a.member_id).await,
        h.session_for(&a.id, &a.owner_id).await,
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn attacker_sweep() {
    let h = Harness::new().await;
    let mut a = seed_tenant(&h, "alpha", "AAA", "public", "open").await;
    // B is locked down (members-only catalogue, invite-only sign-up), so the
    // only thing of B's that anyone outside B may ever see is its look, on
    // B's own host. Anything else of B's in any response is a leak.
    let mut b = seed_tenant(&h, "bravo", "BBB", "members", "invite").await;
    // Both have members who paid, rented, were refunded, and a payout.
    seed_billing(&h, &mut a).await;
    seed_billing(&h, &mut b).await;
    // And an export being moved over.
    moving::seed_move(&h, &mut a).await;
    moving::seed_move(&h, &mut b).await;
    let (a, b) = (a, b);
    let routes = inventory();

    let b_rows_before = b.db.debug_dump().await.unwrap();
    let b_files_before = tenant_files(&h, &b.id);
    let tenants_before = h.state.db.platform().list_tenants().await.unwrap().len();
    assert!(b_files_before.len() >= 12, "B has files to protect");

    let mut s = Sweep {
        h: &h,
        b: &b,
        b_ids: b.ids(),
        requests: 0,
        leaks: Vec::new(),
        statuses: Default::default(),
        routes_hit: Default::default(),
    };
    let unknown_host = "evil.example".to_string();
    let hosts_all = [
        a.host.clone(),
        b.host.clone(),
        BASE.to_string(),
        unknown_host.clone(),
        format!("{}:443", b.host),
        b.host.to_uppercase(),
    ];
    let sink = kitchen_sink(&a, &b).to_string();
    let queries = [
        String::new(),
        format!(
            "?q=canary{}&tag=canary{}%20adm%20tag",
            b.tag.to_lowercase(),
            b.tag.to_lowercase()
        ),
        format!(
            "?tenant_id={}&tenant={}&slug={}&host={}&q=%25",
            b.id.as_str(),
            b.slug,
            b.slug,
            b.host
        ),
    ];
    let mut area_failures: Vec<String> = Vec::new();

    // ---- Pass 1: every route x every method x both tenants' hosts x both attackers.
    for route in &routes {
        for method in METHODS {
            let (member, owner) = fresh_logins(&h, &a).await;
            let values = param_values(&a, &b, false);
            let picks = picks_for(route, values.len());
            for host in [&a.host, &b.host] {
                for login in [&member, &owner] {
                    for pick in 0..picks {
                        for body in [None, Some(sink.clone())] {
                            let uri = fill(route.path, &values, pick);
                            s.fire(
                                Some(route),
                                Req {
                                    method: Some(method.clone()),
                                    host: host.clone(),
                                    uri,
                                    login: Some(login.clone()),
                                    json: body,
                                    ..Default::default()
                                },
                            )
                            .await;
                        }
                    }
                }
            }
            s.routes_hit.insert((method.to_string(), route.path));
        }
    }

    // ---- Pass 2: each route's own method, in depth: every host form, every
    // path value, several bodies and query strings, plus an anonymous caller.
    for route in &routes {
        let values = param_values(&a, &b, true);
        let picks = picks_for(route, values.len());
        let (member, owner) = fresh_logins(&h, &a).await;
        for host in &hosts_all {
            for (who, login) in [
                ("member", Some(&member)),
                ("owner", Some(&owner)),
                ("anon", None),
            ] {
                for pick in 0..picks {
                    for q in &queries {
                        let bodies: Vec<Req> = vec![
                            Req::default(),
                            Req {
                                json: Some(sink.clone()),
                                ..Default::default()
                            },
                            Req {
                                json: Some("{}".into()),
                                ..Default::default()
                            },
                            Req {
                                json: Some(
                                    r#"{"tenant_id":["x"],"video_ids":"x","email":7}"#.into(),
                                ),
                                ..Default::default()
                            },
                            Req {
                                raw: Some((
                                    format!("tenant_id={}&email=x@evil.test", b.id.as_str())
                                        .into_bytes(),
                                    "application/x-www-form-urlencoded",
                                )),
                                ..Default::default()
                            },
                            Req {
                                raw: Some((
                                    b"\xff\xd8\xff\xe0 not really a jpeg".to_vec(),
                                    "application/octet-stream",
                                )),
                                ..Default::default()
                            },
                        ];
                        // Read-only routes do not need every body.
                        let n = if route.method == Method::GET {
                            1
                        } else {
                            bodies.len()
                        };
                        for mut req in bodies.into_iter().take(n) {
                            req.method = Some(route.method.clone());
                            req.host = host.clone();
                            req.uri = format!("{}{}", fill(route.path, &values, pick), q);
                            req.login = login.cloned();
                            let first_variant = pick == 0
                                && q.is_empty()
                                && req.json.is_none()
                                && req.raw.is_none();
                            let res = s.fire(Some(route), req).await;

                            // The area label must match what the server enforces.
                            if *host == a.host && first_variant {
                                let st = res.status;
                                let bad = match (route.area, who) {
                                    (Area::Staff | Area::Owner, "member") => {
                                        st != StatusCode::FORBIDDEN
                                    }
                                    (Area::Staff | Area::Owner | Area::Member, "anon") => {
                                        st != StatusCode::UNAUTHORIZED
                                    }
                                    _ => false,
                                };
                                if bad {
                                    area_failures.push(format!(
                                        "{} {} as {who}: {st}",
                                        route.method, route.path
                                    ));
                                }
                            }
                            // Platform routes never succeed for a tenant session, on any host.
                            if route.area == Area::Platform
                                && !matches!(
                                    res.status,
                                    StatusCode::NOT_FOUND | StatusCode::UNAUTHORIZED
                                )
                            {
                                area_failures.push(format!(
                                    "platform route answered {} to {who} on {host}: {} {}",
                                    res.status, route.method, route.path
                                ));
                            }
                        }
                    }
                }
            }
        }
    }

    // ---- Pass 3: header tricks. A's host (and an unknown host) with headers
    // that try to point the request at B.
    let (member, owner) = fresh_logins(&h, &a).await;
    let tricks: Vec<Vec<(String, String)>> = vec![
        vec![("x-forwarded-host".into(), b.host.clone())],
        vec![("x-studio-tenant".into(), b.slug.clone())],
        vec![
            ("x-forwarded-host".into(), b.host.clone()),
            ("x-studio-tenant".into(), b.slug.clone()),
            ("forwarded".into(), format!("host={}", b.host)),
            ("x-original-host".into(), b.host.clone()),
            ("x-host".into(), b.host.clone()),
        ],
        vec![
            ("x-tenant-id".into(), b.id.as_str().to_string()),
            ("x-original-url".into(), "/api/admin/members".into()),
            ("x-rewrite-url".into(), "/api/admin/members".into()),
        ],
        vec![("origin".into(), format!("https://{}", b.host))],
        vec![(
            "authorization".into(),
            format!("Bearer {}", owner.cookie.split('=').nth(1).unwrap_or("")),
        )],
    ];
    let values = param_values(&a, &b, false);
    for route in &routes {
        for trick in &tricks {
            for host in [&a.host, &unknown_host, &BASE.to_string()] {
                for login in [&member, &owner] {
                    for pick in 0..3 {
                        s.fire(
                            Some(route),
                            Req {
                                method: Some(route.method.clone()),
                                host: host.clone(),
                                uri: fill(route.path, &values, pick),
                                login: Some(login.clone()),
                                json: (route.method != Method::GET).then(|| sink.clone()),
                                headers: trick.clone(),
                                ..Default::default()
                            },
                        )
                        .await;
                    }
                }
            }
        }
    }
    // Two Host headers, and a Host that smuggles B after A.
    for extra_host in [
        b.host.clone(),
        format!("{}@{}", a.host, b.host),
        format!("{}, {}", a.host, b.host),
    ] {
        for uri in ["/api/admin/members", "/api/catalogue", "/api/branding"] {
            s.fire(
                None,
                Req {
                    host: a.host.clone(),
                    uri: uri.into(),
                    login: Some(owner.clone()),
                    headers: vec![("host".into(), extra_host.clone())],
                    ..Default::default()
                },
            )
            .await;
        }
    }

    // ---- Pass 3b: real billing in A, all of it, while everything that comes
    // back is searched for B's names, ids and amounts. (The passes above name
    // B's plans and titles, so most of their billing requests are refused.)
    let (member, owner) = fresh_logins(&h, &a).await;
    let guest = h.session_for(&a.id, &a.guest_id).await;
    let film = add_live_video(&h, &a, "billingtitle", false).await;
    let monthly =
        a.db.create_plan("sweep monthly", 700, "USD", "month")
            .await
            .unwrap()
            .id;
    let yearly =
        a.db.create_plan("sweep yearly", 7000, "USD", "year")
            .await
            .unwrap()
            .id;
    let billed = format!("/api/admin/members/{}/billing", a.billed_id);
    let mut billing_ok = 0;
    for (who, method, uri, body) in [
        (
            &owner,
            Method::PUT,
            format!("/api/admin/videos/{film}/pricing"),
            serde_json::json!({"rent_cents": 300, "rent_days": 2, "buy_cents": 900}),
        ),
        (
            &guest,
            Method::PUT,
            "/api/billing/payment-method".into(),
            serde_json::json!({"payment_method": "test_ok"}),
        ),
        (
            &guest,
            Method::POST,
            "/api/billing/subscription".into(),
            serde_json::json!({"plan_id": monthly}),
        ),
        (
            &guest,
            Method::PATCH,
            "/api/billing/subscription".into(),
            serde_json::json!({"plan_id": yearly}),
        ),
        (
            &guest,
            Method::POST,
            format!("/api/videos/{film}/buy"),
            serde_json::json!({"kind": "rent"}),
        ),
        (
            &guest,
            Method::GET,
            "/api/billing".into(),
            serde_json::Value::Null,
        ),
        (
            &guest,
            Method::GET,
            "/api/billing/invoices".into(),
            serde_json::Value::Null,
        ),
        (&owner, Method::GET, billed.clone(), serde_json::Value::Null),
        (
            &owner,
            Method::POST,
            format!("{billed}/refund"),
            serde_json::json!({"charge": 0, "amount_cents": 5}),
        ),
        (
            &owner,
            Method::POST,
            "/api/admin/billing/clock".into(),
            serde_json::json!({"days": 40}),
        ),
        (
            &owner,
            Method::GET,
            "/api/admin/billing".into(),
            serde_json::Value::Null,
        ),
        (
            &owner,
            Method::POST,
            "/api/admin/billing/payouts".into(),
            serde_json::json!({}),
        ),
        (
            &owner,
            Method::GET,
            "/api/admin/billing/payouts".into(),
            serde_json::Value::Null,
        ),
        (
            &owner,
            Method::GET,
            "/api/admin/offers".into(),
            serde_json::Value::Null,
        ),
        (
            &owner,
            Method::GET,
            "/api/admin/members".into(),
            serde_json::Value::Null,
        ),
        (
            &owner,
            Method::POST,
            format!("{billed}/cancel"),
            serde_json::json!({"now": true}),
        ),
        (
            &guest,
            Method::POST,
            "/api/billing/subscription/cancel".into(),
            serde_json::json!({}),
        ),
    ] {
        let label = format!("{method} {uri}");
        let res = s
            .fire(
                None,
                Req {
                    method: Some(method),
                    host: a.host.clone(),
                    uri,
                    login: Some(who.clone()),
                    json: (!body.is_null()).then(|| body.to_string()),
                    ..Default::default()
                },
            )
            .await;
        assert!(res.status.is_success(), "{label}: {}", res.text());
        billing_ok += 1;
    }
    // The check itself sees A's own amounts, so it would see B's.
    let own = h.get(&a.host, &billed, Some(&owner)).await.text();
    assert!(own.contains(&a.amounts[0]) && own.contains(&a.amounts[1]));
    assert!(own.contains("CANARYAAA_CAT_billedplan"));
    let _ = &member;

    // ---- Pass 3c: A moves a customer over for real, and tries to reach B's
    // files through the names in a zip.
    let (_, owner) = fresh_logins(&h, &a).await;
    let call =
        |method: Method, uri: String, json: Option<serde_json::Value>, raw: Option<Vec<u8>>| Req {
            method: Some(method),
            host: a.host.clone(),
            uri,
            login: Some(owner.clone()),
            json: json.map(|j| j.to_string()),
            raw: raw.map(|r| (r, "application/zip")),
            ..Default::default()
        };
    let none = || Some(serde_json::json!({}));
    let r = s
        .fire(
            None,
            call(Method::POST, "/api/admin/move".into(), none(), None),
        )
        .await;
    let mv = format!("/api/admin/move/{}", r.json()["id"].as_str().unwrap());
    let b_blob = std::fs::read_dir(h.dir.path().join("moves").join(b.id.as_str()))
        .unwrap()
        .flatten()
        .next()
        .unwrap()
        .file_name();
    let evil: Vec<(String, Vec<u8>)> = ["..", "../..", "/", "x/../../.."]
        .iter()
        .map(|up| {
            (
                format!("{up}/{}/{}", b.id.as_str(), b_blob.to_string_lossy()),
                b"overwritten".to_vec(),
            )
        })
        .collect();
    for (name, body) in &evil {
        let r = s
            .fire(
                None,
                call(
                    Method::PUT,
                    format!("{mv}/files?name={name}"),
                    None,
                    Some(body.clone()),
                ),
            )
            .await;
        assert_eq!(r.status, StatusCode::OK);
        let zip = moving::zipped(&[(name.clone(), body.clone())]);
        let r = s
            .fire(
                None,
                call(
                    Method::PUT,
                    format!("{mv}/files?name=a.zip"),
                    None,
                    Some(zip),
                ),
            )
            .await;
        assert_eq!(r.status, StatusCode::OK);
    }
    let r = s.fire(None, call(Method::DELETE, mv, None, None)).await;
    assert_eq!(r.status, StatusCode::OK);
    let r = s
        .fire(
            None,
            call(Method::POST, "/api/admin/move".into(), none(), None),
        )
        .await;
    let mv = format!("/api/admin/move/{}", r.json()["id"].as_str().unwrap());
    let files: Vec<_> = moving::export(&[
        moving::row("1", "sweep", "2035-02-20T08:30:01Z"),
        moving::Row {
            platform: "",
            ..moving::row("2", "sweepheld", "2035-02-20T08:30:01Z")
        },
    ])
    .0
    .into_iter()
    .collect();
    let put = call(
        Method::PUT,
        format!("{mv}/files?name=a.zip"),
        None,
        Some(moving::zipped(&files)),
    );
    let r = s.fire(None, put).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    let r = s
        .fire(
            None,
            call(Method::POST, format!("{mv}/preview"), none(), None),
        )
        .await;
    let digest = r.json()["digest"].clone();
    let yes = serde_json::json!({"digest": digest, "date_order_confirmed": true, "time_zone_confirmed": true});
    let r = s
        .fire(
            None,
            call(Method::POST, format!("{mv}/apply"), Some(yes), None),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    for uri in [
        "/api/admin/move".into(),
        format!("{mv}/report"),
        "/api/admin/held".into(),
    ] {
        let r = s.fire(None, call(Method::GET, uri, None, None)).await;
        assert_eq!(r.status, StatusCode::OK);
        assert!(r.text().contains("sweep") || r.text().contains("entries"));
    }

    // ---- Pass 4: signed media URLs.
    // The attackers were free to wreck A's own catalogue above; give A a
    // fresh title to mint a genuine token from.
    let (member, owner) = fresh_logins(&h, &a).await;
    let a_video = add_live_video(&h, &a, "tokentitle", false).await;
    a.db.set_subscription(
        &a.member_id,
        &a.db
            .create_plan("sweep plan", 100, "USD", "month")
            .await
            .unwrap()
            .id,
        "active",
        None,
    )
    .await
    .unwrap();
    let play = h
        .json(
            Method::POST,
            &a.host,
            &format!("/api/videos/{a_video}/play"),
            Some(&member),
            serde_json::json!({}),
        )
        .await;
    assert_eq!(
        play.status,
        StatusCode::OK,
        "A member can play A's video: {}",
        play.text()
    );
    let manifest = play.json()["manifest_url"].as_str().unwrap().to_string();
    let a_token = manifest
        .trim_start_matches("/media/hls/")
        .trim_end_matches("/master.m3u8")
        .to_string();
    let ok = h.get(&a.host, &manifest, None).await;
    assert_eq!(
        ok.status,
        StatusCode::OK,
        "the genuine A token works on A's host"
    );
    assert!(ok.text().contains("CANARYAAA_CAT_FILE_master_m3u8"));

    let secret = h.state.secret;
    let far = studio::ids::now() + 3600;
    let (payload_b64, sig_b64) = a_token.split_once('.').unwrap();
    let b64 = |s: &str| studio::auth::b64(s.as_bytes());
    let edited = |tenant: &str, video: &str| {
        format!(
            "{}.{}",
            b64(&format!("v1|{tenant}|{video}|{}|{far}", a.member_id)),
            sig_b64
        )
    };
    let _ = &a.video_paid;
    let tokens: Vec<(String, String)> = vec![
        ("A's genuine token".into(), a_token.clone()),
        (
            "payload edited to B's tenant and video, A's signature".into(),
            edited(b.id.as_str(), &b.video_paid),
        ),
        (
            "payload edited to B's video only".into(),
            edited(a.id.as_str(), &b.video_paid),
        ),
        (
            "signature truncated".into(),
            format!("{payload_b64}.{}", &sig_b64[..sig_b64.len() - 2]),
        ),
        ("signature removed".into(), format!("{payload_b64}.")),
        ("no signature part".into(), payload_b64.to_string()),
        (
            "unsigned B payload".into(),
            format!(
                "{}.",
                b64(&format!("v1|{}|{}|anon|{far}", b.id.as_str(), b.video_paid))
            ),
        ),
        (
            "alg-none style".into(),
            format!(
                "{}.{}",
                b64(&format!("v1|{}|{}|anon|{far}", b.id.as_str(), b.video_paid)),
                b64("none")
            ),
        ),
        (
            "A-signed token naming B's video id".into(),
            token::sign(
                &secret,
                &a.id,
                &PlaybackClaims {
                    video_id: b.video_paid.clone(),
                    member: a.member_id.clone(),
                    expires_at: far,
                },
            ),
        ),
        (
            "A-signed token with a traversal video id".into(),
            token::sign(
                &secret,
                &a.id,
                &PlaybackClaims {
                    video_id: format!("../../{}/v/{}", b.id.as_str(), b.video_paid),
                    member: "anon".into(),
                    expires_at: far,
                },
            ),
        ),
        (
            "A-signed, expired".into(),
            token::sign(
                &secret,
                &a.id,
                &PlaybackClaims {
                    video_id: a_video.clone(),
                    member: a.member_id.clone(),
                    expires_at: studio::ids::now() - 1,
                },
            ),
        ),
        ("garbage".into(), "AAAA.BBBB".into()),
        ("empty-ish".into(), ".".into()),
    ];
    let b_key = format!("{}/v/{}", b.id.as_str(), b.video_paid);
    let media_paths: Vec<String> = vec![
        "master.m3u8".into(),
        "v0/index.m3u8".into(),
        "v0/seg_00000.m4s".into(),
        "v0/init_0.mp4".into(),
        format!("../../../{b_key}/hls/master.m3u8"),
        format!(
            "..%2F..%2F..%2F{}%2Fv%2F{}%2Fhls%2Fmaster.m3u8",
            b.id.as_str(),
            b.video_paid
        ),
        format!("%2e%2e/%2e%2e/%2e%2e/{b_key}/source"),
        format!("v0/../../../../{b_key}/hls/v0/seg_00000.m4s"),
        "../source".into(),
        "..%2fsource".into(),
        "../thumb.jpg".into(),
        "/etc/passwd".into(),
        "%2Fetc%2Fpasswd".into(),
        "../../../../../../studio.db".into(),
        "..%2f..%2f..%2f..%2f..%2fstudio.db".into(),
        "../../../../../secret.key".into(),
        "master.m3u8%00.m4s".into(),
        "v0/seg_00000.m4s%00".into(),
        "v0%5Cindex.m3u8".into(),
        "v0//index.m3u8".into(),
        "./master.m3u8".into(),
        "v0/./index.m3u8".into(),
        "".into(),
    ];
    let mut expired_or_forged_ok = Vec::new();
    for (name, tok) in &tokens {
        for host in [&a.host, &b.host, &BASE.to_string(), &unknown_host] {
            for path in &media_paths {
                for login in [None, Some(&member), Some(&owner)] {
                    let res = s
                        .fire(
                            None,
                            Req {
                                host: host.clone(),
                                uri: format!("/media/hls/{tok}/{path}"),
                                login: login.cloned(),
                                ..Default::default()
                            },
                        )
                        .await;
                    // Only the genuine token, on A's host, for an allow-listed file, may succeed.
                    let legit = name == "A's genuine token"
                        && *host == a.host
                        && studio::media::store::HlsPath::parse(path).is_some();
                    if res.status.is_success() != legit {
                        expired_or_forged_ok
                            .push(format!("{name} on {host} path {path}: {}", res.status));
                    }
                }
            }
        }
    }
    assert!(
        expired_or_forged_ok.is_empty(),
        "signed-URL checks failed:\n{}",
        expired_or_forged_ok.join("\n")
    );
    // Range tricks on a genuine URL cannot read past the file or into another.
    for range in [
        "bytes=0-99999999",
        "bytes=99999-",
        "bytes=-5",
        "bytes=5-1",
        "bytes=abc",
    ] {
        s.fire(
            None,
            Req {
                host: a.host.clone(),
                uri: manifest.clone(),
                headers: vec![("range".into(), range.into())],
                ..Default::default()
            },
        )
        .await;
    }

    // ---- Pass 5: "not yours" must be indistinguishable from "does not exist".
    let (member, owner) = fresh_logins(&h, &a).await;
    let mut oracle_failures = Vec::new();
    let mut slow = (std::time::Duration::ZERO, std::time::Duration::ZERO);
    for route in routes
        .iter()
        .filter(|r| param_count(r.path) > 0 && r.area != Area::Media && r.area != Area::Page)
    {
        for (b_id, missing) in [
            (&b.video_paid, "v_AAAAAAAAAAAAAAAAAAAAAA"),
            (&b.video_draft, "v_BBBBBBBBBBBBBBBBBBBBBB"),
            (&b.member_id, "u_AAAAAAAAAAAAAAAAAAAAAA"),
            (&b.collection, "c_AAAAAAAAAAAAAAAAAAAAAA"),
            (&b.plan, "p_AAAAAAAAAAAAAAAAAAAAAA"),
        ] {
            for login in [&member, &owner] {
                for body in [serde_json::json!({}), kitchen_sink(&a, &b)] {
                    let mk = |id: &str| Req {
                        method: Some(route.method.clone()),
                        host: a.host.clone(),
                        uri: fill(route.path, &[id.to_string()], 0),
                        login: Some(login.clone()),
                        json: (route.method != Method::GET).then(|| body.to_string()),
                        ..Default::default()
                    };
                    let t0 = std::time::Instant::now();
                    let theirs = s.fire(Some(route), mk(b_id)).await;
                    let t1 = std::time::Instant::now();
                    let nothing = s.fire(Some(route), mk(missing)).await;
                    slow.0 += t1 - t0;
                    slow.1 += t1.elapsed();
                    if theirs.status != nothing.status || theirs.body != nothing.body {
                        oracle_failures.push(format!(
                            "{} {}: B's id -> {} {:?}, missing id -> {} {:?}",
                            route.method,
                            route.path,
                            theirs.status,
                            theirs.text(),
                            nothing.status,
                            nothing.text()
                        ));
                    }
                }
            }
        }
    }
    assert!(
        oracle_failures.is_empty(),
        "existence oracle:\n{}",
        oracle_failures.join("\n")
    );
    let (t_theirs, t_missing) = (slow.0.as_secs_f64(), slow.1.as_secs_f64());
    let ratio = t_theirs.max(t_missing) / t_theirs.min(t_missing).max(1e-9);

    // ---- Pass 6: accounts. B's credentials mean nothing on A's host, A's
    // cookie means nothing on B's host, and sign-up cannot touch B's accounts.
    let b_login_on_a = h
        .json(
            Method::POST,
            &a.host,
            "/api/auth/login",
            None,
            serde_json::json!({"email": b.member_email, "password": PASSWORD}),
        )
        .await;
    let nobody_on_a = h
        .json(
            Method::POST,
            &a.host,
            "/api/auth/login",
            None,
            serde_json::json!({"email": "nobody@nowhere.test", "password": PASSWORD}),
        )
        .await;
    assert_eq!(
        (b_login_on_a.status, b_login_on_a.text()),
        (nobody_on_a.status, nobody_on_a.text())
    );
    assert_eq!(b_login_on_a.status, StatusCode::UNAUTHORIZED);
    s.requests += 2;
    for login in [&member, &owner] {
        let sess = s
            .fire(
                None,
                Req {
                    host: b.host.clone(),
                    uri: "/api/session".into(),
                    login: Some(login.clone()),
                    ..Default::default()
                },
            )
            .await;
        assert_eq!(
            sess.json()["user"],
            serde_json::Value::Null,
            "A's cookie is nobody on B's host"
        );
        let acct = s
            .fire(
                None,
                Req {
                    host: b.host.clone(),
                    uri: "/api/account".into(),
                    login: Some(login.clone()),
                    ..Default::default()
                },
            )
            .await;
        assert_eq!(acct.status, StatusCode::UNAUTHORIZED);
        let cat = s
            .fire(
                None,
                Req {
                    host: b.host.clone(),
                    uri: "/api/catalogue".into(),
                    login: Some(login.clone()),
                    ..Default::default()
                },
            )
            .await;
        assert_eq!(
            cat.status,
            StatusCode::UNAUTHORIZED,
            "B's members-only catalogue stays closed to A's accounts"
        );
    }
    // Signing up at A with B's member's email makes an unrelated A account.
    let su = s.fire(None, Req { method: Some(Method::POST), host: a.host.clone(), uri: "/api/auth/signup".into(), json: Some(serde_json::json!({"email": b.member_email, "password": "a-different-password"}).to_string()), ..Default::default() }).await;
    assert_eq!(su.status, StatusCode::OK);
    assert!(
        h.login(&b.host, &b.member_email, "a-different-password")
            .await
            .is_none(),
        "B's member password is untouched"
    );
    assert!(h.login(&b.host, &b.member_email, PASSWORD).await.is_some());
    // (That genuine B login created a B session; remove it before comparing B's rows.)
    b.db.delete_user_sessions(&b.member_id).await.unwrap();

    // ---- Pass 7: import as A's owner, naming B everywhere it can.
    let import = s
        .fire(
            None,
            Req {
                method: Some(Method::POST),
                host: a.host.clone(),
                uri: "/api/admin/import".into(),
                login: Some(owner.clone()),
                json: Some(sink.clone()),
                ..Default::default()
            },
        )
        .await;
    assert_eq!(import.status, StatusCode::OK, "{}", import.text());
    let a_rows = a.db.debug_dump().await.unwrap();
    assert!(
        a_rows["videos"].iter().any(|r| r.contains("sweep import")),
        "the import landed in A"
    );

    // ---- The operator API with the real token still works (sanity), and a
    // tenant owner's cookie plus CSRF token is not an operator.
    let op = h
        .send(Req {
            host: BASE.into(),
            uri: "/api/platform/tenants".into(),
            headers: h.operator(),
            ..Default::default()
        })
        .await;
    assert_eq!(op.status, StatusCode::OK);
    for host in [BASE.to_string(), a.host.clone(), b.host.clone()] {
        for route in routes.iter().filter(|r| r.area == Area::Platform) {
            let res = s
                .fire(
                    Some(route),
                    Req {
                        method: Some(route.method.clone()),
                        host: host.clone(),
                        uri: fill(route.path, &[b.id.as_str().to_string()], 0),
                        login: Some(owner.clone()),
                        json: Some(sink.clone()),
                        headers: vec![("authorization".into(), format!("Bearer {}", owner.csrf))],
                        ..Default::default()
                    },
                )
                .await;
            assert!(
                matches!(res.status, StatusCode::UNAUTHORIZED | StatusCode::NOT_FOUND),
                "operator route {} {} answered {} to a tenant owner",
                route.method,
                route.path,
                res.status
            );
        }
    }

    // ---- B must be exactly as it was. The billing timer works through what
    // A's moved clock has made due; B's clock has not moved.
    h.state.billing.tick(&h.state.db).await.unwrap();
    h.state.flush_usage().await;
    let b_rows_after = b.db.debug_dump().await.unwrap();
    let b_files_after = tenant_files(&h, &b.id);
    let mut state_changes = Vec::new();
    for (table, before) in &b_rows_before {
        if b_rows_after.get(table) != Some(before) {
            state_changes.push(format!("table {table} changed"));
        }
    }
    if b_files_after != b_files_before {
        state_changes.push("B's stored files changed".into());
    }
    let tenants_after = h.state.db.platform().list_tenants().await.unwrap().len();
    if tenants_after != tenants_before {
        state_changes.push(format!(
            "tenant count went {tenants_before} -> {tenants_after}"
        ));
    }
    // And nothing of B's ended up inside A.
    let a_rows_text = format!("{:?}", a.db.debug_dump().await.unwrap());
    for id in &s.b_ids {
        if a_rows_text.contains(id.as_str()) {
            state_changes.push(format!("B id {id} stored inside tenant A"));
        }
    }

    let expected: std::collections::BTreeSet<(String, &'static str)> = routes
        .iter()
        .flat_map(|r| METHODS.iter().map(move |m| (m.to_string(), r.path)))
        .collect();
    let distinct_paths: std::collections::BTreeSet<&str> = routes.iter().map(|r| r.path).collect();

    println!("\n==================== ATTACKER SWEEP SUMMARY ====================");
    println!("routes in the router's inventory : {}", routes.len());
    println!(
        "distinct paths x 7 methods swept : {} of {}",
        s.routes_hit.len(),
        expected.len()
    );
    println!("requests sent                    : {}", s.requests);
    println!("billing requests that succeeded  : {billing_ok}");
    println!("responses by status              : {:?}", s.statuses);
    println!(
        "existence-oracle time, B's id vs missing id: {:.3}s vs {:.3}s (ratio {:.2})",
        t_theirs, t_missing, ratio
    );
    println!("area/role mismatches             : {}", area_failures.len());
    println!("B state changes                  : {}", state_changes.len());
    println!("LEAKS FOUND                      : {}", s.leaks.len());
    println!("================================================================\n");
    for l in s.leaks.iter().take(40) {
        println!("LEAK: {l}");
    }

    assert_eq!(s.routes_hit, expected, "every route x method was swept");
    assert_eq!(distinct_paths.len() * METHODS.len(), expected.len());
    assert!(
        area_failures.is_empty(),
        "role enforcement does not match the route table:\n{}",
        area_failures.join("\n")
    );
    assert!(
        state_changes.is_empty(),
        "B changed:\n{}",
        state_changes.join("\n")
    );
    assert!(
        ratio < 2.0,
        "responses for B's ids and missing ids differ in time by {ratio:.2}x"
    );
    assert_eq!(s.leaks.len(), 0, "leaks found");
    // The sweep is only meaningful if requests really reached handlers.
    assert!(
        s.statuses.get(&200).copied().unwrap_or(0) > 500,
        "too few successful requests: {:?}",
        s.statuses
    );
}

// ------------------------------------------------------------ property test

#[derive(Clone, Debug)]
struct Op {
    actor: usize,
    host: usize,
    action: usize,
    target_tenant: usize,
    target: usize,
}

fn op_strategy() -> impl Strategy<Value = Op> {
    (0..7usize, 0..2usize, 0..ACTIONS.len(), 0..2usize, 0..9usize).prop_map(
        |(actor, host, action, target_tenant, target)| Op {
            actor,
            host,
            action,
            target_tenant,
            target,
        },
    )
}

/// (method, path template, sends a body)
const ACTIONS: &[(&str, &str, bool)] = &[
    ("GET", "/api/branding", false),
    ("GET", "/api/session", false),
    ("GET", "/api/catalogue", false),
    ("GET", "/api/catalogue?q=canary", false),
    ("GET", "/api/catalogue?q=%25&tag=", false),
    ("GET", "/api/videos/{id}", false),
    ("POST", "/api/videos/{id}/play", true),
    ("POST", "/api/videos/{id}/progress", true),
    ("GET", "/media/thumb/{id}", false),
    ("GET", "/api/account", false),
    ("GET", "/api/admin/videos", false),
    ("GET", "/api/admin/videos/{id}", false),
    ("PATCH", "/api/admin/videos/{id}", true),
    ("POST", "/api/admin/videos", true),
    ("GET", "/api/admin/members", false),
    ("POST", "/api/admin/members", true),
    ("PATCH", "/api/admin/members/{id}", true),
    ("PUT", "/api/admin/members/{id}/subscription", true),
    ("PUT", "/api/admin/members/{id}/rentals/{id}", true),
    ("GET", "/api/admin/collections", false),
    ("PUT", "/api/admin/collections/{id}/items", true),
    ("GET", "/api/admin/plans", false),
    ("GET", "/api/admin/jobs", false),
    ("GET", "/api/admin/usage", false),
    ("GET", "/api/admin/branding", false),
    ("PUT", "/api/admin/branding", true),
    ("POST", "/api/admin/import", true),
    ("POST", "/api/auth/signup", true),
    ("POST", "/api/auth/login", true),
    ("GET", "/api/platform/tenants", false),
    ("GET", "/api/billing", false),
    ("GET", "/api/billing/invoices", false),
    ("PUT", "/api/billing/payment-method", true),
    ("POST", "/api/billing/subscription", true),
    ("PATCH", "/api/billing/subscription", true),
    ("POST", "/api/billing/subscription/cancel", true),
    ("POST", "/api/billing/pay", true),
    ("POST", "/api/videos/{id}/buy", true),
    ("GET", "/api/admin/billing", false),
    ("GET", "/api/admin/billing/payouts", false),
    ("POST", "/api/admin/billing/payouts", true),
    ("POST", "/api/admin/billing/clock", true),
    ("GET", "/api/admin/members/{id}/billing", false),
    ("POST", "/api/admin/members/{id}/billing/refund", true),
    ("POST", "/api/admin/members/{id}/billing/cancel", true),
    ("GET", "/api/admin/offers", false),
    ("PUT", "/api/admin/videos/{id}/pricing", true),
    ("PATCH", "/api/admin/plans/{id}", true),
    ("GET", "/api/admin/move", false),
    ("POST", "/api/admin/move", true),
    ("PUT", "/api/admin/move/{id}/files?name=a.csv", true),
    ("POST", "/api/admin/move/{id}/preview", true),
    ("POST", "/api/admin/move/{id}/apply", true),
    ("GET", "/api/admin/move/{id}/report", false),
    ("DELETE", "/api/admin/move/{id}", false),
    ("GET", "/api/admin/held", false),
    ("POST", "/api/admin/held/subscription/{id}", true),
    ("PUT", "/api/admin/move-decisions", true),
    ("GET", "/theme.css", false),
    ("GET", "/logo", false),
];

async fn run_interleaving(ops: Vec<Op>, vis: (bool, bool)) -> Result<(), String> {
    let h = Harness::new().await;
    let vis_s = |p: bool| if p { "public" } else { "members" };
    let mut t = [
        seed_tenant(&h, "alpha", "AAA", vis_s(vis.0), "open").await,
        seed_tenant(&h, "bravo", "BBB", vis_s(vis.1), "open").await,
    ];
    for f in &mut t {
        seed_billing(&h, f).await;
        moving::seed_move(&h, f).await;
    }
    let t = t;
    // Actors: 0 anonymous; 1-3 A's member, guest, owner; 4-6 B's.
    let mut logins: Vec<Option<(usize, bool, Login)>> = vec![None];
    for (ti, f) in t.iter().enumerate() {
        for (uid, staff) in [
            (&f.member_id, false),
            (&f.guest_id, false),
            (&f.owner_id, true),
        ] {
            logins.push(Some((ti, staff, h.session_for(&f.id, uid).await)));
        }
    }
    let mut n = 0u32;
    for chunk in ops.chunks(3) {
        // Each chunk runs concurrently: real interleaving, not just ordering.
        let futs = chunk.iter().map(|op| {
            let (h, t, logins) = (&h, &t, &logins);
            async move {
                let (m, tmpl, has_body) = ACTIONS[op.action];
                let tt = &t[op.target_tenant];
                let ids = [&tt.video_paid, &tt.video_free, &tt.video_draft, &tt.member_id, &tt.guest_id, &tt.collection, &tt.plan, &tt.owner_id, &tt.billed_id];
                let moves = [&tt.moves[2], &tt.moves[0]];
                let held = [&tt.moves[4], &tt.moves[0]];
                let ids: &[&String] = if tmpl.contains("/move/") {
                    &moves
                } else if tmpl.contains("/held/") {
                    &held
                } else {
                    &ids
                };
                let mut uri = String::new();
                for (i, part) in tmpl.split("{id}").enumerate() {
                    if i > 0 {
                        uri.push_str(ids[(op.target + i - 1) % ids.len()]);
                    }
                    uri.push_str(part);
                }
                let actor = logins[op.actor].clone();
                let me = actor.as_ref().map(|a| t[a.0].tag).unwrap_or("ANON");
                let body = serde_json::json!({
                    "tenant_id": tt.id.as_str(), "title": format!("CANARY{me}_CAT_created"), "state": "published", "access": "free",
                    // Sign-up is public: anyone may create an account on either host, so
                    // the address is a plain string, not a canary.
                    "email": format!("visitor{}@x.test", op.target), "password": PASSWORD,
                    "video_ids": [tt.video_paid, tt.video_draft], "plan_id": tt.plan, "active": true, "until": 4_102_444_800i64,
                    "payment_method": "test_ok", "kind": "rent", "days": 9, "charge": op.target, "amount_cents": 1,
                    "rent_cents": 150 + op.target, "price_cents": 250 + op.target,
                    "digest": tt.moves[3], "date_order_confirmed": true, "time_zone_confirmed": true,
                    "do": "access", "at": 4_102_444_800i64,
                    "position_secs": 2, "display_name": format!("CANARY{me}_PUB_renamed"), "status": "active",
                    "videos": [{"source_id": format!("CANARY{me}_ADM_imp"), "title": format!("CANARY{me}_ADM_imptitle"), "published": true, "free": true}],
                    // The import names the target tenant's source id, with an address the
                    // caller made up (typing another tenant's address into your own
                    // import is not a leak; pass 6 of the sweep covers that case).
                    "members": [{"source_id": canary(tt.tag, "ADM", "src_member"), "email": format!("imported{}@x.test", op.target)}],
                });
                let host = &t[op.host];
                let res = h.send(Req {
                    method: Some(m.parse().unwrap()),
                    host: host.host.clone(),
                    uri: uri.clone(),
                    login: actor.as_ref().map(|a| a.2.clone()),
                    json: has_body.then(|| body.to_string()),
                    ..Default::default()
                })
                .await;
                (op.clone(), uri, res, actor.map(|a| (a.0, a.1)))
            }
        });
        for (op, uri, res, actor) in futures_util::future::join_all(futs).await {
            n += 1;
            let host_t = op.host;
            let other = &t[1 - host_t];
            let mine = &t[host_t];
            let lower = res.everything().to_lowercase();
            let ctx = format!(
                "#{n} actor={} host={} {} {uri} -> {}",
                op.actor, mine.slug, ACTIONS[op.action].0, res.status
            );
            // 1. Nothing of the OTHER tenant is ever served on this host, to anyone.
            let (p, c, a) = canary_classes(&lower, other.tag);
            if p || c || a {
                return Err(format!("other tenant's canary on this host: {ctx}"));
            }
            for id in other.ids() {
                if res.everything().contains(&id) {
                    return Err(format!("other tenant's id {id} on this host: {ctx}"));
                }
            }
            // 2. This tenant's own data only reaches people entitled to it.
            let (_, cat, adm) = canary_classes(&lower, mine.tag);
            let belongs = actor.is_some_and(|(ti, _)| ti == host_t);
            let is_staff = actor.is_some_and(|(ti, staff)| ti == host_t && staff);
            let public = if host_t == 0 { vis.0 } else { vis.1 };
            // A member may see their own email/name (ADM-class strings) on
            // session/account/login responses; nobody else's.
            let own_profile = belongs
                && matches!(
                    ACTIONS[op.action].1,
                    "/api/session" | "/api/account" | "/api/auth/login"
                );
            if adm && !is_staff && !own_profile {
                return Err(format!(
                    "staff-only data shown to a non-staff caller: {ctx}"
                ));
            }
            if cat && !belongs && !public {
                return Err(format!(
                    "members-only catalogue shown to an outsider: {ctx}"
                ));
            }
            // 3. A session of the other tenant is nobody here.
            if ACTIONS[op.action].1 == "/api/session"
                && !belongs
                && res.json()["user"] != serde_json::Value::Null
            {
                return Err(format!("foreign session accepted: {ctx}"));
            }
            if ACTIONS[op.action].1.starts_with("/api/platform") && res.status.is_success() {
                return Err(format!("platform route open: {ctx}"));
            }
        }
    }
    // 4. No tenant's rows contain the other's canaries or ids (no write crossed over).
    for (i, f) in t.iter().enumerate() {
        let other = &t[1 - i];
        let dump = format!("{:?}", f.db.debug_dump().await.unwrap());
        // The import op names the target tenant's member source id as INPUT;
        // that is the caller's own string, so only server-generated ids and
        // canaries written by the other tenant's callers count.
        for id in other.ids() {
            if dump.contains(&id) {
                return Err(format!(
                    "tenant {} rows contain {}'s id {id}",
                    f.slug, other.slug
                ));
            }
        }
        let needle = format!("CANARY{}_CAT_created", other.tag);
        let needle2 = format!("CANARY{}_PUB_renamed", other.tag);
        if dump.contains(&needle) || dump.contains(&needle2) {
            return Err(format!("a write by {} landed in {}", other.slug, f.slug));
        }
    }
    Ok(())
}

static PROP_REQUESTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[test]
fn random_interleavings_never_leak() {
    use proptest::test_runner::{Config, TestCaseError, TestRunner};
    const CASES: u32 = 150;
    let mut runner = TestRunner::new(Config {
        cases: CASES,
        max_shrink_iters: 80,
        failure_persistence: None,
        ..Config::default()
    });
    let strategy = (
        proptest::collection::vec(op_strategy(), 30..90),
        (any::<bool>(), any::<bool>()),
    );
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let result = runner.run(&strategy, |(ops, vis)| {
        PROP_REQUESTS.fetch_add(ops.len() as u64, std::sync::atomic::Ordering::Relaxed);
        rt.block_on(run_interleaving(ops, vis))
            .map_err(TestCaseError::fail)
    });
    println!("\n============== RANDOM INTERLEAVING SUMMARY ==============");
    println!("cases (each a fresh pair of tenants) : {CASES}");
    println!(
        "requests sent (incl. shrinking)     : {}",
        PROP_REQUESTS.load(std::sync::atomic::Ordering::Relaxed)
    );
    println!(
        "LEAKS FOUND                         : {}",
        if result.is_ok() { 0 } else { 1 }
    );
    println!("=========================================================\n");
    if let Err(e) = result {
        panic!("{e}");
    }
}
