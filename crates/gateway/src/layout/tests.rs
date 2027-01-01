use axum::http::Request;
use serde_json::json;

use super::*;
use crate::testutil::{ADMIN, ALICE, Reply, json_req, member, send, state_in};

fn wire_example() -> Value {
    json!({
        "schema": 1,
        "tabs": [{ "id": "home", "visible": true }, { "id": "music", "visible": false }],
        "home": { "rows": [{ "id": "continue", "visible": true, "title": "Keep watching" }] },
        "movies": { "rows": [] }, "tv": { "rows": [] },
        "theme": { "accent": "emerald" },
    })
}

fn titled(title: &str) -> Value {
    json!({ "schema": 1, "home": { "rows": [{ "id": "continue", "title": title }] } })
}

fn body(r: &Reply) -> Value {
    serde_json::from_str(&r.body).unwrap_or_else(|e| panic!("{e}: {}", r.body))
}

fn code(doc: &Value) -> &'static str {
    validate(doc).map_or_else(|e| e.code(), |_| "ok")
}

struct House {
    st: AppState,
    app: axum::Router,
    admin: String,
    alice: String,
    _dir: tempfile::TempDir,
}

async fn house() -> House {
    let dir = tempfile::tempdir().unwrap();
    let st = state_in(&dir, &[]).await;
    let admin = member(&st, ADMIN, "Dad", "admin").await;
    let alice = member(&st, ALICE, "Alice", "user").await;
    let app = crate::router(st.clone());
    House {
        st,
        app,
        admin,
        alice,
        _dir: dir,
    }
}

impl House {
    async fn call(&self, method: &str, path: &str, cookie: &str, doc: Option<&Value>) -> Reply {
        let mut req = json_req(method, path, Some(cookie), doc);
        let headers = req.headers_mut();
        headers.insert("host", "eex.test".parse().unwrap());
        headers.insert("origin", "http://eex.test".parse().unwrap());
        send(&self.app, req).await
    }

    async fn bearer(&self, sub: &str, method: &str, admin_allowed: bool) -> Reply {
        let token = auth::device_tokens::mint(
            &self.st.auth.pool,
            self.st.auth.device_keys.as_deref().unwrap(),
            &auth::device_tokens::MintInput {
                sub,
                role: auth::Role::User,
                admin_allowed,
                auth_mode: auth::AuthMode::parse(sub.split(':').next().unwrap()).unwrap(),
                device_id: &ulid::Ulid::generate().to_string(),
                device_platform: "tvos",
                device_name: "Apple TV",
                username: Some("u"),
                server_id: &auth::ensure_server_id(&self.st.auth.pool).await.unwrap(),
            },
        )
        .await
        .unwrap();
        let req = Request::builder()
            .method(method)
            .uri("/api/layout")
            .header("authorization", format!("Bearer {token}"))
            .body(Body::from(wire_example().to_string()))
            .unwrap();
        send(&self.app, req).await
    }
}

#[test]
fn the_wire_example_and_the_empty_document_are_valid() {
    for doc in [
        wire_example(),
        json!({ "schema": 1 }),
        json!({ "schema": 1, "tabs": [], "home": {}, "theme": {} }),
        // The account tab can be moved, and an id nobody knows is not an error.
        json!({ "schema": 1, "tabs": [{ "id": "account" }, { "id": "x.y_z-9" }] }),
        json!({ "schema": 1, "tabs": [{ "id": "account", "visible": true }] }),
        // The same row may appear on two pages.
        json!({ "schema": 1, "movies": { "rows": [{ "id": "new" }] }, "tv": { "rows": [{ "id": "new" }] } }),
        titled(&"é".repeat(60)),
    ] {
        let stored = validate(&doc).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&stored).unwrap(), doc);
    }
}

#[test]
fn a_wrong_schema_is_refused() {
    for doc in [
        json!({}),
        json!({ "schema": 2 }),
        json!({ "schema": 0 }),
        json!({ "schema": "1" }),
        // Judged by its version first, whatever else it holds.
        json!({ "schema": 2, "sidebar": [] }),
    ] {
        assert_eq!(code(&doc), "unsupported_schema", "{doc}");
    }
}

#[test]
fn a_bad_id_or_shape_is_refused() {
    let long = "a".repeat(65);
    for id in ["", "Home", "a b", "a/b", "é", "home\n", &long] {
        for doc in [
            json!({ "schema": 1, "tabs": [{ "id": id }] }),
            json!({ "schema": 1, "tv": { "rows": [{ "id": id }] } }),
            json!({ "schema": 1, "theme": { "accent": id } }),
        ] {
            assert_eq!(code(&doc), "invalid_layout", "{doc}");
        }
    }
    let ok = "a".repeat(64);
    assert_eq!(code(&json!({ "schema": 1, "tabs": [{ "id": ok }] })), "ok");

    for doc in [
        json!([]),
        json!("layout"),
        json!({ "schema": 1, "tab": [] }),
        json!({ "schema": 1, "tabs": {} }),
        json!({ "schema": 1, "tabs": [{ "visible": true }] }),
        json!({ "schema": 1, "tabs": [{ "id": "home", "visible": "no" }] }),
        json!({ "schema": 1, "tabs": [{ "id": "home", "title": "Start" }] }),
        json!({ "schema": 1, "tabs": [{ "id": "home" }, { "id": "home" }] }),
        json!({ "schema": 1, "home": { "columns": [] } }),
        json!({ "schema": 1, "theme": { "accent": 7 } }),
        titled(""),
        titled("  "),
        titled("two\nlines"),
        titled(&"é".repeat(61)),
    ] {
        assert_eq!(code(&doc), "invalid_layout", "{doc}");
    }
    let typo = validate(&json!({ "schema": 1, "tab": [] })).unwrap_err();
    assert!(typo.to_string().contains("unknown field `tab`"), "{typo}");
}

#[test]
fn too_many_entries_or_bytes_are_refused() {
    let rows = |n: usize, title: &str| -> Value {
        (0..n)
            .map(|i| json!({ "id": format!("r{i}"), "title": title }))
            .collect()
    };
    let page = |n| json!({ "schema": 1, "home": { "rows": rows(n, "x") } });
    assert_eq!(code(&page(200)), "ok");
    assert_eq!(code(&page(201)), "invalid_layout");
    let tabs: Vec<Value> = (0..201).map(|i| json!({ "id": format!("t{i}") })).collect();
    assert_eq!(
        code(&json!({ "schema": 1, "tabs": tabs })),
        "invalid_layout"
    );
    // Every array within its bound, the whole over 64 KB.
    let wide = json!({ "rows": rows(200, &"語".repeat(60)) });
    let doc = json!({ "schema": 1, "home": wide, "movies": wide, "tv": wide });
    assert_eq!(code(&doc), "body_too_large");
}

#[test]
fn the_account_tab_cannot_be_hidden() {
    let doc =
        json!({ "schema": 1, "tabs": [{ "id": "home" }, { "id": "account", "visible": false }] });
    assert_eq!(code(&doc), "account_tab_hidden");
}

#[tokio::test]
async fn a_change_is_served_and_recorded() {
    let h = house().await;
    let r = h.call("GET", "/api/layout", &h.alice, None).await;
    assert_eq!(r.status, 200);
    assert_eq!(body(&r), json!({ "rev": 0, "doc": { "schema": 1 } }));
    let r = h.call("GET", "/api/layout/history", &h.admin, None).await;
    assert_eq!(body(&r), json!({ "revisions": [] }));

    let r = h
        .call("PUT", "/api/layout", &h.admin, Some(&wire_example()))
        .await;
    assert_eq!((r.status.as_u16(), r.body.as_str()), (200, r#"{"rev":1}"#));
    let r = h.call("GET", "/api/layout", &h.alice, None).await;
    assert_eq!(body(&r), json!({ "rev": 1, "doc": wire_example() }));

    let agent = Actor::Agent("kitchen-claude".into());
    let pool = &h.st.auth.pool;
    assert_eq!(set(pool, &agent, &titled("Resume")).await.unwrap(), 2);
    let r = h.call("GET", "/api/layout/history", &h.admin, None).await;
    let mut got = body(&r);
    for rev in got["revisions"].as_array_mut().unwrap() {
        let at = rev.as_object_mut().unwrap().remove("at").unwrap();
        chrono::DateTime::parse_from_rfc3339(at.as_str().unwrap()).unwrap();
    }
    assert_eq!(
        got,
        json!({ "revisions": [
            { "rev": 2, "actor": { "kind": "agent", "name": "kitchen-claude" } },
            { "rev": 1, "actor": { "kind": "member", "sub": ADMIN, "name": "Dad" } },
        ] })
    );
}

#[tokio::test]
async fn a_revert_is_a_new_revision() {
    let h = house().await;
    for title in ["one", "two"] {
        h.call("PUT", "/api/layout", &h.admin, Some(&titled(title)))
            .await;
    }
    let revert = async |rev: Value| {
        h.call(
            "POST",
            "/api/layout/revert",
            &h.admin,
            Some(&json!({ "rev": rev })),
        )
        .await
    };
    let r = revert(json!(1)).await;
    assert_eq!((r.status.as_u16(), r.body.as_str()), (200, r#"{"rev":3}"#));
    let now = get(&h.st.auth.pool).await.unwrap();
    assert_eq!((now.rev, now.doc), (3, titled("one")));
    // Undoing the very first change goes back to the apps' own arrangement.
    assert_eq!(revert(json!(0)).await.body, r#"{"rev":4}"#);
    let now = get(&h.st.auth.pool).await.unwrap();
    assert_eq!((now.rev, now.doc), (4, json!({ "schema": 1 })));

    let r = revert(json!(99)).await;
    assert_eq!(r.status, 404);
    assert_eq!(body(&r)["error"], "revision_not_found");
    for bad in [json!(-1), json!("1"), json!(1.5), json!(null)] {
        let r = revert(bad).await;
        assert_eq!(
            (r.status.as_u16(), r.body.as_str()),
            (400, r#"{"error":"invalid_rev"}"#)
        );
    }
    assert_eq!(get(&h.st.auth.pool).await.unwrap().rev, 4);
}

#[tokio::test]
async fn the_last_fifty_revisions_are_kept() {
    let h = house().await;
    let pool = &h.st.auth.pool;
    let actor = Actor::Member(ADMIN.into());
    for i in 1..=52 {
        let rev = set(pool, &actor, &titled(&format!("t{i}"))).await.unwrap();
        assert_eq!(rev, i);
    }
    let revs: Vec<i64> = history(pool).await.unwrap().iter().map(|r| r.rev).collect();
    assert_eq!(revs, (3..=52).rev().collect::<Vec<_>>());
    assert!(matches!(
        revert(pool, &actor, 2).await,
        Err(Error::NoSuchRevision(2))
    ));
    assert_eq!(revert(pool, &actor, 3).await.unwrap(), 53);
    assert_eq!(get(pool).await.unwrap().doc, titled("t3"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn changes_made_at_once_each_get_a_revision() {
    let h = house().await;
    let writes = (0..12).map(|i| {
        let pool = h.st.auth.pool.clone();
        tokio::spawn(async move {
            let doc = titled(&format!("t{i}"));
            set(&pool, &Actor::Agent(format!("a{i}")), &doc).await
        })
    });
    let mut revs = vec![];
    for w in futures_util::future::join_all(writes).await {
        revs.push(w.unwrap().unwrap());
    }
    revs.sort_unstable();
    assert_eq!(revs, (1..=12).collect::<Vec<_>>());
}

#[tokio::test]
async fn an_unchanged_layout_is_a_304() {
    let h = house().await;
    let read = async |tag: Option<&str>| {
        let mut req = json_req("GET", "/api/layout", Some(&h.alice), None);
        if let Some(t) = tag {
            req.headers_mut()
                .insert(header::IF_NONE_MATCH, t.parse().unwrap());
        }
        send(&h.app, req).await
    };
    let etag = |r: &Reply| r.headers["etag"].to_str().unwrap().to_string();

    let first = read(None).await;
    assert_eq!(first.headers["cache-control"], "private, no-cache");
    assert_eq!(first.headers["content-type"], "application/json");
    let tag = etag(&first);
    for sent in [
        tag.clone(),
        format!("W/{tag}"),
        format!("\"x\", {tag}"),
        "*".into(),
    ] {
        let r = read(Some(&sent)).await;
        assert_eq!((r.status.as_u16(), r.body.as_str()), (304, ""), "{sent}");
        assert_eq!(etag(&r), tag);
    }

    h.call("PUT", "/api/layout", &h.admin, Some(&wire_example()))
        .await;
    let changed = read(Some(&tag)).await;
    assert_eq!(changed.status, 200);
    assert_eq!(body(&changed)["rev"], 1);
    assert_ne!(etag(&changed), tag);
}

#[tokio::test]
async fn members_read_and_only_admins_write() {
    let h = house().await;
    let doc = wire_example();
    let back = json!({ "rev": 0 });
    for (method, path, sent, member_gets) in [
        ("GET", "/api/layout", None, 200),
        ("PUT", "/api/layout", Some(&doc), 403),
        ("GET", "/api/layout/history", None, 403),
        ("POST", "/api/layout/revert", Some(&back), 403),
    ] {
        let signed_out = h.call(method, path, "eex.session=junk", sent).await;
        assert_eq!(signed_out.status, 401, "{method} {path}");
        let r = h.call(method, path, &h.alice, sent).await;
        assert_eq!(r.status.as_u16(), member_gets, "{method} {path}");
    }
    assert_eq!(get(&h.st.auth.pool).await.unwrap().rev, 0);

    // The apps: a device bearer reads; it writes only where it was paired to
    // administer.
    assert_eq!(h.bearer(ALICE, "GET", true).await.status, 200);
    assert_eq!(h.bearer(ALICE, "PUT", true).await.status, 403);
    assert_eq!(h.bearer(ADMIN, "PUT", false).await.status, 403);
    assert_eq!(h.bearer(ADMIN, "PUT", true).await.body, r#"{"rev":1}"#);
}

#[tokio::test]
async fn a_refused_document_changes_nothing() {
    let h = house().await;
    let hidden = json!({ "schema": 1, "tabs": [{ "id": "account", "visible": false }] });
    let huge = json!({ "schema": 1, "pad": "x".repeat(MAX_BYTES) });
    for (doc, status, error) in [
        (json!({ "schema": 9 }), 400, "unsupported_schema"),
        (
            json!({ "schema": 1, "tabs": [{ "id": "A" }] }),
            400,
            "invalid_layout",
        ),
        (json!(null), 400, "invalid_json"),
        (hidden, 400, "account_tab_hidden"),
        (huge, 413, "body_too_large"),
    ] {
        let r = h.call("PUT", "/api/layout", &h.admin, Some(&doc)).await;
        assert_eq!(r.status.as_u16(), status, "{error}");
        assert_eq!(body(&r)["error"], error);
    }
    assert_eq!(get(&h.st.auth.pool).await.unwrap().rev, 0);
}

#[tokio::test]
async fn clients_are_told_the_server_has_layouts() {
    let h = house().await;
    let r = h.call("GET", "/api/limits", &h.alice, None).await;
    assert_eq!(body(&r)["layout"], true);
}

#[tokio::test]
async fn a_set_from_an_older_revision_changes_nothing() {
    let h = house().await;
    let pool = &h.st.auth.pool;
    let agent = Actor::Agent("a".into());
    let (one, two) = (titled("One"), titled("Two"));
    assert_eq!(set_from(pool, &agent, &one, Some(0)).await.unwrap(), 1);
    let late = set_from(pool, &agent, &two, Some(0)).await;
    assert_eq!(late.unwrap_err().code(), "changed_since");
    let now = get(pool).await.unwrap();
    assert_eq!((now.rev, now.doc), (1, one));
    assert_eq!(set_from(pool, &agent, &two, Some(1)).await.unwrap(), 2);
}
