use axum::Router;
use axum::body::Body;
use axum::http::Request;
use serde_json::{Value, json};
use tempfile::TempDir;

use crate::AppState;
use crate::proxy::fake::{Fake, Route};
use crate::stores::Kind;
use crate::testutil::*;

const SECRET: &str = "gateway-test-internal-secret-0123456789ab";
const ALL: [&str; 6] = [
    "library:read",
    "library:write",
    "layout:read",
    "layout:write",
    "live:read",
    "live:write",
];

struct House {
    dir: TempDir,
    st: AppState,
    app: Router,
    admin: String,
}

async fn house_with(extra: &[(&str, &str)]) -> House {
    let dir = tempfile::tempdir().unwrap();
    let grabs = dir.path().join("grabs.jsonl").to_str().unwrap().to_string();
    let extra = [&[("GRAB_LOG_PATH", grabs.as_str())], extra].concat();
    let st = user_state(&dir, &extra).await;
    let admin = member(&st, ADMIN, "Chris", "admin").await;
    let app = crate::router(st.clone());
    House {
        dir,
        st,
        app,
        admin,
    }
}

async fn house() -> House {
    house_with(&[]).await
}

fn body(r: &Reply) -> Value {
    serde_json::from_str(&r.body).unwrap_or_else(|_| panic!("not JSON: {}", r.body))
}

impl House {
    async fn admin(&self, method: &str, path: &str, b: Option<Value>) -> (u16, Value) {
        let r = send(
            &self.app,
            json_req_from_here(method, path, &self.admin, b.as_ref()),
        )
        .await;
        (r.status.as_u16(), body(&r))
    }

    async fn token(&self, scopes: &[&str]) -> Value {
        self.token_with(json!({ "name": "Claude Code", "scopes": scopes }))
            .await
    }

    async fn token_with(&self, b: Value) -> Value {
        let (status, t) = self.admin("POST", "/api/agents/tokens", Some(b)).await;
        assert_eq!(status, 201, "{t}");
        t
    }

    async fn rpc(&self, token: &Value, method: &str, params: Value) -> (u16, Value) {
        let msg = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        let r = send(
            &self.app,
            mcp(token["token"].as_str(), &[], &msg.to_string()),
        )
        .await;
        (r.status.as_u16(), body(&r))
    }

    /// A tool's result: whether it failed, and its structured content.
    async fn call(&self, token: &Value, tool: &str, args: Value) -> (bool, Value) {
        let params = json!({ "name": tool, "arguments": args });
        let (status, b) = self.rpc(token, "tools/call", params).await;
        assert_eq!(status, 200, "{b}");
        let r = &b["result"];
        let text = r["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("{b}"));
        assert_eq!(
            serde_json::from_str::<Value>(text).unwrap(),
            r["structuredContent"]
        );
        (r["isError"] == true, r["structuredContent"].clone())
    }

    async fn tools(&self, token: &Value) -> Vec<String> {
        let (_, b) = self.rpc(token, "tools/list", json!({})).await;
        b["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect()
    }

    async fn hidden(&self, id: u64) -> bool {
        let vetoes = &self.st.stores.rejections;
        vetoes.ids(Kind::Movie).await.unwrap().contains(&id)
    }

    /// The same data directory after `edit` to agents.json, as on a restart.
    async fn restarted(&mut self, edit: impl FnOnce(&mut Value)) {
        let path = self.dir.path().join("agents.json");
        let mut file: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        edit(&mut file);
        std::fs::write(&path, file.to_string()).unwrap();
        self.app = crate::router(self.st.clone());
    }
}

/// A cookie write from the server's own page.
fn json_req_from_here(method: &str, path: &str, cookie: &str, b: Option<&Value>) -> Request<Body> {
    let mut req = json_req(method, path, Some(cookie), b);
    req.headers_mut()
        .insert("host", "house.test".parse().unwrap());
    req.headers_mut()
        .insert("origin", "http://house.test".parse().unwrap());
    req
}

fn mcp(token: Option<&str>, headers: &[(&str, &str)], text: &str) -> Request<Body> {
    let mut b = Request::post("/api/mcp").header("content-type", "application/json");
    if let Some(t) = token {
        b = b.header("authorization", format!("Bearer {t}"));
    }
    for (k, v) in headers {
        b = b.header(*k, *v);
    }
    b.body(Body::from(text.to_string())).unwrap()
}

const LIST: &str = r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#;

fn hide(id: u64) -> Value {
    json!({ "kind": "suggestions.hide", "params": { "type": "movie", "tmdbId": id, "title": "Cats" } })
}

// --- tokens -----------------------------------------------------------------------

#[tokio::test]
async fn a_token_is_shown_once_and_kept_as_a_hash() {
    let h = house().await;
    let t = h
        .token_with(json!({
            "name": "Claude Code", "scopes": ["library:read", "library:read"],
            "expiresInDays": 7, "dailyChangeLimit": 3,
        }))
        .await;
    let secret = t["token"].as_str().unwrap();
    assert!(secret.starts_with("eexa_"), "{secret}");
    assert_eq!(t["scopes"], json!(["library:read"]));
    assert_eq!(t["dailyChangeLimit"], 3);
    assert_eq!(t["status"], "active");

    let (_, list) = h.admin("GET", "/api/agents/tokens", None).await;
    assert_eq!(list["tokens"][0]["id"], t["id"]);
    assert!(list["tokens"][0].get("token").is_none());
    assert!(list["tokens"][0].get("hash").is_none());

    let path = h.dir.path().join("agents.json");
    let on_disk = std::fs::read_to_string(&path).unwrap();
    assert!(!on_disk.contains(secret));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}

#[tokio::test]
async fn token_requests_are_checked() {
    let h = house().await;
    for (b, code) in [
        (json!([]), "invalid_body"),
        (
            json!({ "name": " ", "scopes": ["library:read"] }),
            "invalid_name",
        ),
        (
            json!({ "name": "x".repeat(61), "scopes": ["library:read"] }),
            "invalid_name",
        ),
        (json!({ "name": "a" }), "invalid_scopes"),
        (json!({ "name": "a", "scopes": [] }), "invalid_scopes"),
        (
            json!({ "name": "a", "scopes": ["admin"] }),
            "invalid_scopes",
        ),
        (
            json!({ "name": "a", "scopes": ["library:read"], "expiresInDays": 366 }),
            "invalid_expiresInDays",
        ),
        (
            json!({ "name": "a", "scopes": ["library:read"], "dailyChangeLimit": -1 }),
            "invalid_dailyChangeLimit",
        ),
    ] {
        let (status, r) = h.admin("POST", "/api/agents/tokens", Some(b.clone())).await;
        assert_eq!((status, &r["error"]), (400, &json!(code)), "{b}");
    }
}

#[tokio::test]
async fn only_an_admin_manages_agents_and_an_agent_token_is_no_session() {
    let h = house().await;
    let alice = member(&h.st, ALICE, "Alice", "user").await;
    let t = h.token(&ALL).await;
    let bearer = format!("Bearer {}", t["token"].as_str().unwrap());
    for (method, path) in [
        ("GET", "/api/agents/tokens"),
        ("POST", "/api/agents/tokens"),
        ("DELETE", "/api/agents/tokens/x"),
        ("GET", "/api/agents/changes"),
        ("POST", "/api/agents/changes/x/approve"),
        ("POST", "/api/agents/changes/x/reject"),
        ("POST", "/api/agents/changes/x/undo"),
        ("GET", "/api/agents/activity"),
    ] {
        let r = send(&h.app, json_req_from_here(method, path, &alice, None)).await;
        assert_eq!(r.status, 403, "{method} {path} as a member");
        let req = Request::builder()
            .method(method)
            .uri(path)
            .header("authorization", &bearer)
            .body(Body::empty())
            .unwrap();
        assert_eq!(send(&h.app, req).await.status, 401, "{method} {path}");
    }
}

#[tokio::test]
async fn mcp_needs_a_live_agent_token() {
    let mut h = house().await;
    let refused = async |h: &House, token: Option<&str>, reason: &str| {
        let r = send(&h.app, mcp(token, &[], LIST)).await;
        assert_eq!(r.status, 401, "{reason}");
        assert_eq!(r.headers["www-authenticate"], "Bearer");
        assert_eq!(
            body(&r),
            json!({ "error": "unauthenticated", "reason": reason })
        );
    };
    refused(&h, None, "agent_token_required").await;
    refused(&h, Some("eexa_x_y"), "invalid_token").await;
    // An admin's own cookie is not an agent token.
    let msg: Value = serde_json::from_str(LIST).unwrap();
    let r = send(
        &h.app,
        json_req_from_here("POST", "/api/mcp", &h.admin, Some(&msg)),
    )
    .await;
    assert_eq!(r.status, 401);

    let t = h.token(&["library:read"]).await;
    let secret = t["token"].as_str().unwrap().to_string();
    assert_eq!(
        send(&h.app, mcp(Some(&secret), &[], LIST)).await.status,
        200
    );
    let mut wrong = secret.clone();
    wrong.pop();
    refused(&h, Some(&wrong), "invalid_token").await;

    // Expiry.
    h.restarted(|f| f["tokens"][0]["expiresAt"] = "2026-01-01T00:00:00.000Z".into())
        .await;
    refused(&h, Some(&secret), "token_expired").await;
    let (_, list) = h.admin("GET", "/api/agents/tokens", None).await;
    assert_eq!(list["tokens"][0]["status"], "expired");

    // Revocation, at once; a second one changes nothing.
    let t = h.token(&["library:read"]).await;
    let path = format!("/api/agents/tokens/{}", t["id"].as_str().unwrap());
    for _ in 0..2 {
        assert_eq!(h.admin("DELETE", &path, None).await.0, 200);
    }
    refused(&h, t["token"].as_str(), "token_revoked").await;
    let (status, _) = h.admin("DELETE", "/api/agents/tokens/nope", None).await;
    assert_eq!(status, 404);
}

#[tokio::test]
async fn a_token_dies_with_its_admins_role() {
    let h = house().await;
    let t = h.token(&["library:read"]).await;
    sqlx::query("UPDATE members SET role = 'user' WHERE sub = ?")
        .bind(ADMIN)
        .execute(&h.st.auth.pool)
        .await
        .unwrap();
    let r = send(&h.app, mcp(t["token"].as_str(), &[], LIST)).await;
    assert_eq!(r.status, 401);
    assert_eq!(body(&r)["reason"], "owner_not_admin");
}

// --- the protocol -------------------------------------------------------------------

#[tokio::test]
async fn speaks_json_rpc_over_plain_http() {
    let h = house().await;
    let t = h.token(&["library:read"]).await;
    let (_, b) = h
        .rpc(&t, "initialize", json!({ "protocolVersion": "2025-06-18" }))
        .await;
    assert_eq!(b["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(b["result"]["capabilities"], json!({ "tools": {} }));
    assert_eq!(b["result"]["serverInfo"]["name"], "emerald-exchange");
    let (_, b) = h
        .rpc(&t, "initialize", json!({ "protocolVersion": "2099-01-01" }))
        .await;
    assert_eq!(b["result"]["protocolVersion"], "2025-11-25");
    assert_eq!(h.rpc(&t, "ping", json!({})).await.1["result"], json!({}));
    let (_, b) = h.rpc(&t, "resources/list", json!({})).await;
    assert_eq!(b["error"]["code"], -32601);

    let token = t["token"].as_str();
    let note = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
    let r = send(&h.app, mcp(token, &[], note)).await;
    assert_eq!((r.status.as_u16(), r.body.as_str()), (202, ""));
    for (text, code) in [("{", -32700), ("[]", -32600), (r#"{"id":1}"#, -32600)] {
        let r = send(&h.app, mcp(token, &[], text)).await;
        assert_eq!(r.status, 400);
        assert_eq!(body(&r)["error"]["code"], code, "{text}");
    }
    // A client of a later revision learns what to fall back to.
    let later = [("mcp-protocol-version", "2026-07-28")];
    let r = send(&h.app, mcp(token, &later, LIST)).await;
    assert_eq!(r.status, 400);
    let error = &body(&r)["error"];
    assert_eq!(error["code"], -32022);
    assert_eq!(error["data"]["supported"][0], "2025-11-25");
    let ours = [("mcp-protocol-version", "2025-11-25")];
    assert_eq!(send(&h.app, mcp(token, &ours, LIST)).await.status, 200);

    let r = send(&h.app, get_req("/api/mcp")).await;
    assert_eq!(r.status, 405);
}

#[tokio::test]
async fn lists_only_the_tools_a_token_may_use_and_refuses_the_rest() {
    let h = house().await;
    let reads = [
        "search_library",
        "get_title",
        "list_recent_activity",
        "list_changes",
    ];
    let writes = ["propose_change", "list_changes", "undo_change"];
    for (scopes, want) in [
        (&["library:read"][..], &reads[..]),
        (&["library:write"], &writes),
        (&["live:read"], &["list_live_channels"]),
        (&["layout:read"], &["get_layout", "list_changes"]),
        (&["layout:write"], &writes),
        // Nothing on this server takes this yet.
        (&["live:write"], &[]),
    ] {
        let t = h.token(scopes).await;
        assert_eq!(h.tools(&t).await, want, "{scopes:?}");
    }
    let t = h.token(&ALL).await;
    assert_eq!(h.tools(&t).await.len(), 8);

    let t = h.token(&["library:read"]).await;
    for tool in ["propose_change", "undo_change", "list_live_channels"] {
        let (_, b) = h
            .rpc(
                &t,
                "tools/call",
                json!({ "name": tool, "arguments": hide(5) }),
            )
            .await;
        assert_eq!(b["error"]["code"], -32003, "{b}");
        assert_eq!(b["error"]["data"]["error"], "scope_required");
    }
    assert!(!h.hidden(5).await);
    let (_, b) = h.rpc(&t, "tools/call", json!({ "name": "nope" })).await;
    assert_eq!(b["error"]["code"], -32602);
}

#[tokio::test]
async fn nothing_an_agent_reads_names_the_programs_behind_the_server() {
    let h = house().await;
    let t = h.token(&ALL).await;
    let (_, tools) = h.rpc(&t, "tools/list", json!({})).await;
    let (_, hello) = h.rpc(&t, "initialize", json!({})).await;
    h.st.arr.grabs.0
        .append(r#"{"ts":"2027-01-01T00:00:00.000Z","app":"radarr","type":"grab_started","title":"Heat","sub":"apple:1"}"#)
        .await
        .unwrap();
    let (failed, feed) = h.call(&t, "list_recent_activity", json!({})).await;
    assert!(!failed);
    assert_eq!(
        feed,
        json!({ "items": [{
            "at": "2027-01-01T00:00:00.000Z", "type": "movie", "event": "grab_started", "title": "Heat",
        }] })
    );
    let text = format!("{tools}{hello}{feed}").to_lowercase();
    for name in ["sonarr", "radarr", "sabnzbd"] {
        assert!(!text.contains(name), "{name}");
    }
}

// --- reading -------------------------------------------------------------------------

#[tokio::test]
async fn reads_the_library_and_the_channels_through_the_gateways_own_routes() {
    let fake = Fake::start(SECRET).await;
    let urls = [format!("{}/mc", fake.url), format!("{}/iptv", fake.url)];
    let h = house_with(&[
        ("USE_MEDIA_CORE", "1"),
        ("MEDIA_CORE_URL", &urls[0]),
        ("IPTV_SERVICE_URL", &urls[1]),
    ])
    .await;
    let heat = json!({ "id": 7, "tmdb_id": 949, "title": "Heat", "year": 1995 });
    let page = json!({ "items": [heat], "total": 1 });
    let none = json!({ "items": [], "total": 0 });
    let channels = json!({ "items": [{ "stream_id": 5, "name": "News" }], "total": 1, "limit": 50, "offset": 0 });
    fake.set_routes(vec![
        Route::json("GET", "/mc/api/media/movies", 200, page.clone()),
        Route::json("GET", "/mc/api/media/shows", 200, none.clone()),
        Route::json("GET", "/mc/api/media/movies/7", 200, heat.clone()),
        Route::json("GET", "/iptv/api/iptv/live", 200, channels.clone()),
    ]);
    let t = h.token(&ALL).await;

    let args = json!({ "query": "heat & co", "limit": 5 });
    let found = h.call(&t, "search_library", args).await;
    assert_eq!(found, (false, json!({ "movies": page, "shows": none })));
    let one = h
        .call(&t, "get_title", json!({ "type": "movie", "id": 7 }))
        .await;
    assert_eq!(one, (false, json!({ "type": "movie", "title": heat })));
    let live = h.call(&t, "list_live_channels", json!({})).await;
    assert_eq!(live, (false, channels));

    let calls = fake.settle().await;
    assert_eq!(calls[0].query, "limit=5&offset=0&q=heat+%26+co");
    for c in &calls {
        assert_eq!(c.principal["sub"], ADMIN, "as the admin it acts for");
    }

    let (failed, r) = h
        .call(&t, "get_title", json!({ "type": "movie", "id": 8 }))
        .await;
    assert_eq!((failed, &r["error"]), (true, &json!("not_found")));
    for (tool, args) in [
        ("get_title", json!({ "type": "movie", "id": "../shows" })),
        ("get_title", json!({ "type": "person", "id": 7 })),
        ("search_library", json!({ "limit": 500 })),
        ("search_library", json!({ "query": 5 })),
        ("list_live_channels", json!({ "offset": -1 })),
    ] {
        let (failed, r) = h.call(&t, tool, args).await;
        assert_eq!((failed, &r["error"]), (true, &json!("invalid_arguments")));
    }
    assert_eq!(fake.settle().await.len(), 1, "only the missing title");
}

#[tokio::test]
async fn says_so_when_a_part_of_the_server_is_off() {
    let h = house_with(&[("IPTV_DISABLED", "1")]).await;
    let t = h.token(&ALL).await;
    let (_, r) = h.call(&t, "search_library", json!({})).await;
    assert_eq!(r["error"], "library_unavailable");
    let (_, r) = h.call(&t, "list_live_channels", json!({})).await;
    assert_eq!(r["error"], "live_unavailable");
}

// --- changes -------------------------------------------------------------------------

#[tokio::test]
async fn an_agent_hides_a_title_and_undoes_it() {
    let h = house().await;
    let t = h.token(&["library:write"]).await;
    let (failed, r) = h.call(&t, "propose_change", hide(5)).await;
    assert!(!failed, "{r}");
    let c = &r["change"];
    assert_eq!(c["status"], "applied");
    assert_eq!(c["before"], json!({ "hidden": false }));
    assert_eq!(c["after"], json!({ "hidden": true }));
    assert_eq!(
        c["actor"],
        json!({ "type": "agent", "id": t["id"], "name": "Claude Code" })
    );
    assert!(h.hidden(5).await);
    let (failed, again) = h.call(&t, "propose_change", hide(5)).await;
    assert_eq!((failed, &again["error"]), (true, &json!("no_change")));

    // Another agent's change is not its to undo.
    let id = json!({ "id": c["id"] });
    let other = h.token(&["library:write"]).await;
    let (_, r) = h.call(&other, "undo_change", id.clone()).await;
    assert_eq!(r["error"], "not_yours");
    let (_, list) = h.call(&other, "list_changes", json!({})).await;
    assert_eq!(list["changes"][0]["mine"], false);

    let (failed, r) = h.call(&t, "undo_change", id.clone()).await;
    assert!(!failed, "{r}");
    assert_eq!(r["change"]["status"], "undone");
    assert!(!h.hidden(5).await);
    let (_, r) = h.call(&t, "undo_change", id).await;
    assert_eq!(r["error"], "not_applied");
}

#[tokio::test]
async fn a_destructive_change_waits_for_an_admin_and_can_be_undone() {
    let h = house().await;
    let vetoes = &h.st.stores.rejections;
    vetoes.add(Kind::Movie, 5, "Cats").await.unwrap();
    let t = h.token(&["library:write"]).await;
    let unhide =
        json!({ "kind": "suggestions.unhide", "params": { "type": "movie", "tmdbId": 5 } });
    let (failed, r) = h.call(&t, "propose_change", unhide.clone()).await;
    assert!(!failed, "{r}");
    assert_eq!(r["change"]["status"], "pending");
    assert!(h.hidden(5).await, "nothing happens yet");

    let (_, list) = h
        .admin("GET", "/api/agents/changes?status=pending", None)
        .await;
    assert_eq!(list["changes"].as_array().unwrap().len(), 1);
    let id = list["changes"][0]["id"].as_str().unwrap().to_string();
    let at = |verb: &str| format!("/api/agents/changes/{id}/{verb}");
    let (status, r) = h.admin("POST", &at("undo"), None).await;
    assert_eq!((status, &r["error"]), (409, &json!("not_applied")));

    let (status, r) = h.admin("POST", &at("approve"), None).await;
    assert_eq!(status, 200, "{r}");
    assert_eq!(r["change"]["status"], "applied");
    assert_eq!(r["change"]["decidedBy"]["id"], ADMIN);
    assert!(!h.hidden(5).await);
    let (status, _) = h.admin("POST", &at("approve"), None).await;
    assert_eq!(status, 409, "decided once");
    // The agent sees that it was decided, not by which account.
    let (_, seen) = h.call(&t, "list_changes", json!({})).await;
    assert_eq!(seen["changes"][0]["decidedBy"], json!({ "type": "admin" }));

    let (status, r) = h.admin("POST", &at("undo"), None).await;
    assert_eq!((status, &r["change"]["status"]), (200, &json!("undone")));
    let back = vetoes.get().await.unwrap();
    assert_eq!(back.movie[0].title, "Cats", "with its title");

    // Its own agent may undo an approved change, and still learns no account.
    let (_, r) = h.call(&t, "propose_change", unhide.clone()).await;
    let own = r["change"]["id"].as_str().unwrap();
    let path = format!("/api/agents/changes/{own}/approve");
    assert_eq!(h.admin("POST", &path, None).await.0, 200);
    let (failed, r) = h.call(&t, "undo_change", json!({ "id": own })).await;
    assert!(!failed, "{r}");
    assert_eq!(r["change"]["decidedBy"], json!({ "type": "admin" }));
    assert!(!r.to_string().contains(ADMIN));

    // A rejected one never applies.
    let (_, r) = h.call(&t, "propose_change", unhide).await;
    let id = r["change"]["id"].as_str().unwrap();
    let path = format!("/api/agents/changes/{id}/reject");
    let (status, r) = h.admin("POST", &path, None).await;
    assert_eq!((status, &r["change"]["status"]), (200, &json!("rejected")));
    assert!(h.hidden(5).await);
    let (status, _) = h.admin("POST", "/api/agents/changes/x/approve", None).await;
    assert_eq!(status, 404);
}

#[tokio::test]
async fn a_members_dislike_outranks_an_agent() {
    let h = house().await;
    let alice = member(&h.st, ALICE, "Alice", "user").await;
    let t = h.token(&["library:write"]).await;
    let (_, r) = h.call(&t, "propose_change", hide(5)).await;
    let id = r["change"]["id"].clone();
    let dislike = json!({ "type": "movie", "tmdbId": 5, "signal": "dislike", "title": "Cats" });
    let req = json_req_from_here("POST", "/api/feedback", &alice, Some(&dislike));
    assert_eq!(send(&h.app, req).await.status, 200);

    let (_, r) = h.call(&t, "undo_change", json!({ "id": id })).await;
    assert_eq!(r["error"], "member_dislikes");
    let unhide =
        json!({ "kind": "suggestions.unhide", "params": { "type": "movie", "tmdbId": 5 } });
    let (_, r) = h.call(&t, "propose_change", unhide).await;
    assert_eq!(r["error"], "member_dislikes");
    assert!(h.hidden(5).await);
}

#[tokio::test]
async fn the_daily_limit_counts_proposals_and_leaves_undo_free() {
    let mut h = house().await;
    let t = h
        .token_with(json!({ "name": "a", "scopes": ["library:write"], "dailyChangeLimit": 2 }))
        .await;
    let (_, first) = h.call(&t, "propose_change", hide(1)).await;
    assert!(!h.call(&t, "propose_change", hide(2)).await.0);
    let (failed, r) = h.call(&t, "propose_change", hide(3)).await;
    assert_eq!((failed, &r["error"]), (true, &json!("daily_limit")));
    assert!(!h.hidden(3).await);
    let undo = json!({ "id": first["change"]["id"] });
    assert!(!h.call(&t, "undo_change", undo).await.0);
    // A day later the two no longer count; the records survived the restart.
    h.restarted(|f| f["tokens"][0]["changeTimes"] = json!([1, 2]))
        .await;
    assert!(!h.call(&t, "propose_change", hide(3)).await.0);
    let (_, list) = h.admin("GET", "/api/agents/changes", None).await;
    assert_eq!(list["changes"].as_array().unwrap().len(), 3);
}

#[tokio::test]
async fn a_change_that_cannot_be_written_is_recorded_as_failed() {
    let h = house().await;
    let t = h.token(&["library:write"]).await;
    *h.st.stores.rejections.fail.lock().unwrap() = Some(Box::new(|| true));
    let (failed, r) = h.call(&t, "propose_change", hide(5)).await;
    assert_eq!((failed, &r["error"]), (true, &json!("internal")));
    let (_, list) = h.admin("GET", "/api/agents/changes", None).await;
    assert_eq!(list["changes"][0]["status"], "failed");
    assert!(!h.hidden(5).await);
}

// --- the layout ----------------------------------------------------------------------

fn lay_out(doc: &Value) -> Value {
    json!({ "kind": "layout.set", "params": { "doc": doc } })
}

fn titled(title: &str) -> Value {
    json!({ "schema": 1, "home": { "rows": [{ "id": "continue", "title": title }] } })
}

#[tokio::test]
async fn an_agent_sets_the_layout_and_undoes_it() {
    let h = house().await;
    let t = h.token(&["layout:read", "layout:write"]).await;
    let plain = json!({ "rev": 0, "doc": { "schema": 1 } });
    let seen = h.call(&t, "get_layout", json!({})).await;
    assert_eq!(seen, (false, plain.clone()));

    let (one, two) = (titled("One"), titled("Two"));
    let (failed, first) = h.call(&t, "propose_change", lay_out(&one)).await;
    assert!(!failed, "{first}");
    let c = &first["change"];
    assert_eq!(c["status"], "applied");
    assert_eq!(c["destructive"], false);
    assert_eq!(c["before"], plain);
    assert_eq!(c["after"], json!({ "rev": 1, "doc": one }));
    // The apps and the agent read the same.
    let now = h.admin("GET", "/api/layout", None).await;
    assert_eq!(now, (200, json!({ "rev": 1, "doc": one })));
    assert_eq!(h.call(&t, "get_layout", json!({})).await.1, now.1);

    let (_, second) = h.call(&t, "propose_change", lay_out(&two)).await;
    let id = |r: &Value| json!({ "id": r["change"]["id"] });
    // Not under a later change, and then one after the other.
    let (_, r) = h.call(&t, "undo_change", id(&first)).await;
    assert_eq!(r["error"], "changed_since");
    let (failed, r) = h.call(&t, "undo_change", id(&second)).await;
    assert!(!failed, "{r}");
    assert_eq!(r["change"]["status"], "undone");
    let now = h.admin("GET", "/api/layout", None).await.1;
    assert_eq!(now, json!({ "rev": 3, "doc": one }));
    let path = format!(
        "/api/agents/changes/{}/undo",
        first["change"]["id"].as_str().unwrap()
    );
    assert_eq!(h.admin("POST", &path, None).await.0, 200);
    let now = h.admin("GET", "/api/layout", None).await.1;
    assert_eq!(now, json!({ "rev": 4, "doc": { "schema": 1 } }));

    let (_, history) = h.admin("GET", "/api/layout/history", None).await;
    let actors: Vec<&Value> = history["revisions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| &r["actor"])
        .collect();
    let agent = json!({ "kind": "agent", "name": "Claude Code" });
    let admin = json!({ "kind": "member", "sub": ADMIN, "name": "Chris" });
    assert_eq!(actors, [&admin, &agent, &agent, &agent]);
}

#[tokio::test]
async fn an_agents_undo_keeps_what_a_person_changed_since() {
    let h = house().await;
    let t = h.token(&["layout:write"]).await;
    let (_, r) = h.call(&t, "propose_change", lay_out(&titled("One"))).await;
    let theirs = titled("Theirs");
    let put = h.admin("PUT", "/api/layout", Some(theirs.clone())).await;
    assert_eq!(put.0, 200);
    let undo = json!({ "id": r["change"]["id"] });
    let (failed, r) = h.call(&t, "undo_change", undo).await;
    assert_eq!((failed, &r["error"]), (true, &json!("changed_since")));
    let now = h.admin("GET", "/api/layout", None).await.1;
    assert_eq!(now["doc"], theirs);
}

#[tokio::test]
async fn a_wrong_layout_is_refused_and_not_charged() {
    let h = house().await;
    let t = h
        .token_with(json!({ "name": "a", "scopes": ["layout:write"], "dailyChangeLimit": 1 }))
        .await;
    for (doc, code) in [
        (json!({ "schema": 2 }), "unsupported_schema"),
        (json!({ "schema": 1, "sidebar": [] }), "invalid_layout"),
        (
            json!({ "schema": 1, "tabs": [{ "id": "account", "visible": false }] }),
            "account_tab_hidden",
        ),
        (json!([]), "invalid_params"),
    ] {
        let (failed, r) = h.call(&t, "propose_change", lay_out(&doc)).await;
        assert_eq!((failed, &r["error"]), (true, &json!(code)), "{doc}");
        assert!(r["message"].is_string());
    }
    let (_, list) = h.admin("GET", "/api/agents/changes", None).await;
    assert_eq!(list["changes"], json!([]));
    assert_eq!(h.admin("GET", "/api/layout", None).await.1["rev"], 0);
    assert!(
        !h.call(&t, "propose_change", lay_out(&titled("One")))
            .await
            .0
    );
}

#[tokio::test]
async fn the_layout_needs_its_own_scopes() {
    let h = house().await;
    let library = h.token(&["library:read", "library:write"]).await;
    let (_, tools) = h.rpc(&library, "tools/list", json!({})).await;
    assert!(!tools.to_string().contains("layout"), "{tools}");
    let (failed, r) = h
        .call(&library, "propose_change", lay_out(&titled("One")))
        .await;
    assert_eq!((failed, &r["error"]), (true, &json!("scope_required")));

    let reader = h.token(&["layout:read"]).await;
    for (t, tool, args) in [
        (&library, "get_layout", json!({})),
        (&reader, "propose_change", lay_out(&titled("One"))),
    ] {
        let params = json!({ "name": tool, "arguments": args });
        let (_, b) = h.rpc(t, "tools/call", params).await;
        assert_eq!(b["error"]["code"], -32003, "{b}");
    }
    assert_eq!(h.admin("GET", "/api/layout", None).await.1["rev"], 0);
}

// --- the activity log ------------------------------------------------------------------

#[tokio::test]
async fn logs_one_line_per_tool_call_and_per_change() {
    let h = house().await;
    let t = h.token(&["library:write"]).await;
    let (_, r) = h.call(&t, "propose_change", hide(5)).await;
    let id = r["change"]["id"].as_str().unwrap();
    h.rpc(&t, "tools/call", json!({ "name": "search_library" }))
        .await;
    h.admin("POST", &format!("/api/agents/changes/{id}/undo"), None)
        .await;
    let (_, log) = h.admin("GET", "/api/agents/activity", None).await;
    let lines = log["activity"].as_array().unwrap();
    let brief: Vec<Value> = lines
        .iter()
        .map(|l| {
            json!([
                l["event"],
                l["actor"]["type"],
                l["tool"],
                l["action"],
                l["error"]
            ])
        })
        .collect();
    assert_eq!(
        brief,
        [
            json!(["change", "admin", null, "undone", null]),
            json!(["tool", "agent", "search_library", null, "scope_required"]),
            json!(["tool", "agent", "propose_change", null, null]),
            json!(["change", "agent", null, "applied", null]),
        ]
    );
    assert_eq!(lines[3]["changeId"], id);
    let (_, one) = h.admin("GET", "/api/agents/activity?limit=1", None).await;
    assert_eq!(one["activity"].as_array().unwrap().len(), 1);
    assert!(!log.to_string().contains(t["token"].as_str().unwrap()));
}
