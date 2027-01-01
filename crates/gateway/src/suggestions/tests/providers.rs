use axum::http::StatusCode;

use super::*;
use crate::ai::provider::chat_body;
use crate::testutil::{ADMIN, Reply, capture_logs, json_req, logs, send};

const OTHER_KEY: &str = "or-placeholder-other-key";
const AI: &str = "/api/settings/ai";
const TEST: &str = "/api/settings/ai/test";
const HOUSEHOLD: &str = "/api/settings/ai/household";
const ON: &[(&str, &str)] = &[("ALLOW_EXTERNAL_RANKING", "1")];
const CHAT: &str = "/llm/v1/chat/completions";

fn chat(picks: Value) -> Value {
    json!({
        "id": "chat", "object": "chat.completion", "model": "answering-model",
        "choices": [{ "index": 0, "finish_reason": "tool_calls", "message": {
            "role": "assistant", "content": null,
            "tool_calls": [{ "id": "c1", "type": "function", "function": {
                "name": "submit_recommendations", "arguments": json!({ "picks": picks }).to_string() } }],
        } }],
        "usage": { "prompt_tokens": 1000, "completion_tokens": 500, "total_tokens": 1500 },
    })
}

impl T {
    async fn call(&self, cookie: &str, sub: &str, method: &str, path: &str, body: Value) -> Reply {
        let body = (!body.is_null()).then_some(body);
        let mut req = json_req(method, path, Some(cookie), body.as_ref());
        let headers = req.headers_mut();
        headers.insert("x-eex-expected-sub", sub.parse().unwrap());
        send(&self.app, req).await
    }

    async fn mine(&self, method: &str, path: &str, body: Value) -> (StatusCode, Value) {
        let r = self.call(&self.cookie, ALICE, method, path, body).await;
        assert!(!r.body.contains(KEY) && !r.body.contains(OTHER_KEY));
        (r.status, serde_json::from_str(&r.body).unwrap())
    }

    async fn admin(&self, method: &str, path: &str, body: Value) -> (StatusCode, Value) {
        let known: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM members WHERE sub = ?")
            .bind(ADMIN)
            .fetch_one(&self.st.auth.pool)
            .await
            .unwrap();
        if known == 0 {
            add_member(&self.st, ADMIN, "admin", "admin").await;
        }
        let cookie = cookie(&self.st, ADMIN, "admin");
        let r = self.call(&cookie, ADMIN, method, path, body).await;
        assert!(!r.body.contains(KEY) && !r.body.contains(OTHER_KEY));
        (r.status, serde_json::from_str(&r.body).unwrap())
    }

    fn llm(&self) -> String {
        format!("{}/llm/v1", self.fake.url)
    }

    /// The admin allows the fake's address; the member then points at it.
    async fn use_llm(&self, extra: Value) {
        let (s, v) = self
            .admin(
                "PUT",
                HOUSEHOLD,
                json!({ "allowedLocalUrls": [self.fake.url] }),
            )
            .await;
        assert_eq!(s, 200, "{v}");
        let mut body = json!({ "provider": "openai_compatible", "model": "some/model",
            "baseUrl": self.llm(), "key": OTHER_KEY });
        for (k, v) in extra.as_object().unwrap() {
            body[k] = v.clone();
        }
        let (s, v) = self.mine("PUT", AI, body).await;
        assert_eq!(s, 200, "{v}");
    }

    async fn spend(&self, sub: &str, cost: f64) {
        let used = prompt::Usage::default();
        let ev = usage::Event::call(sub, sub, "claude-haiku-4-5", Kind::Movie, 1, &used, cost);
        usage::append(&self.st.usage, &ev).await.unwrap();
    }

    async fn strip(&self) -> Value {
        let (status, body) = self.get("/api/suggestions/movie", &[]).await;
        assert_eq!(status, 200, "{body}");
        body
    }
}

#[tokio::test]
async fn with_nothing_stored_a_member_has_todays_behaviour() {
    let t = setup(vec![radarr_eleven()], ON, fast(), true).await;
    let (s, v) = t.mine("GET", AI, Value::Null).await;
    assert_eq!(s, 200);
    assert_eq!(
        v,
        json!({
            "provider": null, "model": null, "baseUrl": null, "prices": null,
            "key": { "set": true, "last4": "-key" },
            "monthlyCapCents": null, "enabled": true, "membersMayBringOwn": true,
            "effective": { "source": "server", "provider": "anthropic", "model": "claude-haiku-4-5" },
            "blocked": null,
            "usage": { "windowDays": 30, "spentCents": 0, "capCents": null, "leftCents": null },
        })
    );
    t.strip().await;
    let calls = t.calls("/").await;
    let paid: Vec<_> = calls.iter().filter(|c| c.path.contains("/v1/")).collect();
    assert!(!paid.is_empty());
    for c in paid {
        assert_eq!(c.path, "/anthropic/v1/messages");
        assert_eq!(c.key.as_deref(), Some(KEY));
        assert_eq!(c.body["temperature"], 0.7);
        assert_eq!(c.body["tool_choice"]["type"], "tool");
    }
}

/// Everything a request tells the provider, whichever way it is spelled,
/// without the per-request salt and pool order.
fn told(body: &Value) -> Value {
    let text = |v: &Value| match v {
        Value::Array(a) => a
            .iter()
            .filter_map(|b| b["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n\n"),
        v => v.as_str().unwrap_or_default().to_string(),
    };
    let steady = |s: String| {
        let salt = regex::Regex::new(r"salt: [0-9a-f]{16}").unwrap();
        let number = regex::Regex::new(r"^\d+\. ").unwrap();
        let s = salt.replace(&s, "salt").into_owned();
        let mut lines: Vec<String> = s
            .lines()
            .map(|l| number.replace(l, "# ").into_owned())
            .collect();
        lines.sort();
        lines
    };
    let mut out = vec![];
    if let Some(system) = body.get("system") {
        out.push(json!(["system", steady(text(system))]));
    }
    for m in body["messages"].as_array().unwrap() {
        let first = &m["content"][0];
        let call = &m["tool_calls"][0];
        let entry = if first["type"] == "tool_use" {
            json!(["call", first["id"], first["name"], first["input"]])
        } else if call.is_object() {
            let args = call["function"]["arguments"].as_str().unwrap();
            let args: Value = serde_json::from_str(args).unwrap();
            json!(["call", call["id"], call["function"]["name"], args])
        } else if first["type"] == "tool_result" {
            json!(["result", first["tool_use_id"], first["content"]])
        } else if m["role"] == "tool" {
            json!(["result", m["tool_call_id"], m["content"]])
        } else {
            json!([m["role"], steady(text(&m["content"]))])
        };
        out.push(entry);
    }
    let tool = &body["tools"][0];
    let f = tool.get("function").unwrap_or(tool);
    let schema = f.get("parameters").unwrap_or(&f["input_schema"]);
    json!({ "messages": out, "tool": [f["name"], f["description"], schema],
            "limits": [body["max_tokens"], body["temperature"]] })
}

fn keys(v: &Value) -> Vec<&str> {
    let mut k: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
    k.sort_unstable();
    k
}

#[tokio::test]
async fn the_openai_path_sends_exactly_what_the_anthropic_path_sends() {
    let mut rows: Vec<Value> = (0..11)
        .map(|i| {
            json!({ "title": format!("CANARY_OWNED_{i}"), "year": 2010 + i, "tmdbId": 7100 + i,
                "genres": ["Drama", "Sci-Fi", "CANARY_TAG"], "path": "/mnt/CANARY_PATH" })
        })
        .collect();
    rows[0]["title"] = "Owned In Pool".into();
    let pool = json!({ "results": [
        { "id": 1, "title": "Public A", "release_date": "2023-01-01" },
        { "id": 2, "title": "Public B", "release_date": "2024-01-01" },
        { "id": 3, "title": "Owned In Pool", "release_date": "2010-01-01" },
        { "id": 4, "title": "CANARY_VETOED", "release_date": "2020-01-01" },
        { "id": 5, "title": "CANARY_LIKED", "release_date": "2020-01-01" },
    ] });
    let picks = json!([
        { "title": "Public A", "year": 2023, "reason": "MODEL_REASON" },
        { "title": "CANARY_VETOED", "year": 2020, "reason": "MODEL_REASON" },
    ]);
    let t = setup(
        vec![
            Route::json("GET", "/radarr/api/v3/movie", 200, &rows.into()),
            Route::json("GET", "/tmdb/3/discover/movie", 200, &pool),
            Route::json(
                "POST",
                "/anthropic/v1/messages",
                200,
                &message(picks.clone()),
            ),
            Route::json("POST", CHAT, 200, &chat(picks)),
        ],
        ON,
        fast(),
        true,
    )
    .await;
    let stores = &t.st.stores;
    stores
        .rejections
        .add(Kind::Movie, 4, "CANARY_VETOED")
        .await
        .unwrap();
    let like = Some(crate::stores::Signal::Like);
    stores
        .feedback
        .set(ALICE, Kind::Movie, 5, "CANARY_LIKED", like)
        .await
        .unwrap();

    let first = t.strip().await;
    let anthropic = t.calls("/anthropic").await;
    t.st.suggestions.recently_shown.lock().unwrap().clear();
    t.use_llm(json!({})).await;
    let second = t.strip().await;
    let openai = t.calls("/").await;
    assert!(!openai.iter().any(|c| c.path.starts_with("/anthropic")));
    let openai: Vec<Call> = openai.into_iter().filter(|c| c.path == CHAT).collect();

    assert_eq!(
        (anthropic.len(), openai.len()),
        (2, 2),
        "first call and retry"
    );
    for (a, o) in anthropic.iter().zip(&openai) {
        assert_eq!(told(&a.body), told(&o.body));
        assert_eq!(
            keys(&o.body),
            [
                "max_tokens",
                "messages",
                "model",
                "temperature",
                "tool_choice",
                "tools"
            ]
        );
        for m in o.body["messages"].as_array().unwrap() {
            let extra = ["content", "role", "tool_call_id", "tool_calls"];
            assert!(keys(m).iter().all(|k| extra.contains(k)), "{m}");
        }
        let wire = o.body.to_string();
        assert!(wire.contains("Public A") && wire.contains("TARGET GENRE MIX"));
        for secret in ["CANARY", "Owned In Pool", "MODEL_REASON", ALICE, "alice"] {
            assert!(!wire.contains(secret), "leaked {secret}: {wire}");
        }
        assert_eq!(
            o.authorization.as_deref(),
            Some("Bearer or-placeholder-other-key")
        );
        assert_eq!(o.key, None, "the Anthropic key stays home");
        assert_eq!(o.query, "");
    }
    // The same answer gives the same strip.
    assert_eq!(first["source"], second["source"]);
    assert_eq!(first["items"][0], second["items"][0]);
    assert_eq!(second["items"][0]["id"], 1);
}

#[test]
fn openai_itself_gets_its_own_spelling_of_the_limits() {
    let body = json!({ "model": "m", "max_tokens": 9, "temperature": 0.7,
        "messages": [{ "role": "user", "content": "x" }] });
    assert_eq!(
        chat_body(&body, true),
        json!({ "model": "m", "max_completion_tokens": 9,
            "messages": [{ "role": "user", "content": "x" }] })
    );
}

#[tokio::test]
async fn a_model_that_writes_its_picks_as_text_is_understood() {
    let pool =
        json!({ "results": [{ "id": 1, "title": "Public A", "release_date": "2023-01-01" }] });
    let said = json!({ "choices": [{ "finish_reason": "stop", "message": { "role": "assistant",
        "content": "Sure!\n{\"picks\":[{\"title\":\"Public A\",\"year\":2023}]}" } }] });
    let t = setup(
        vec![
            radarr_eleven(),
            Route::json("GET", "/tmdb/3/discover/movie", 200, &pool),
            Route::json("POST", CHAT, 200, &said),
        ],
        ON,
        fast(),
        false,
    )
    .await;
    // No key at all: a home server often has none.
    t.use_llm(json!({ "key": "" })).await;
    let body = t.strip().await;
    assert_eq!(body["items"][0]["provenance"], "personalized", "{body}");
    assert_eq!(t.calls(CHAT).await[0].authorization, None);
}

#[tokio::test]
async fn a_current_claude_model_gets_no_temperature_or_forced_tool() {
    let t = setup(vec![radarr_eleven()], ON, fast(), true).await;
    let (s, _) = t
        .mine(
            "PUT",
            AI,
            json!({ "provider": "anthropic", "model": "claude-opus-5-6" }),
        )
        .await;
    assert_eq!(s, 200);
    t.strip().await;
    let calls = t.calls("/anthropic").await;
    let body = &calls[0].body;
    assert_eq!(body["model"], "claude-opus-5-6");
    assert!(body.get("temperature").is_none());
    assert_eq!(body["tool_choice"]["type"], "auto");
    assert_eq!(body["output_config"]["effort"], "low");
}

// --- caps ------------------------------------------------------------------------------

#[tokio::test]
async fn over_their_cap_a_member_gets_the_free_strip_and_the_reason() {
    let t = setup(vec![radarr_eleven(), trending_one()], ON, fast(), true).await;
    let (s, v) = t.mine("PUT", AI, json!({ "monthlyCapCents": 50 })).await;
    assert_eq!((s.as_u16(), &v["blocked"]), (200, &Value::Null));
    assert_eq!(v["key"]["set"], true, "a cap alone leaves the key");

    t.spend(ALICE, 49.5).await;
    t.spend(ADMIN, 900.0).await;
    t.strip().await;
    assert!(!t.calls("/anthropic").await.is_empty(), "under the cap");
    t.spend(ALICE, 0.5).await;
    let body = t.strip().await;
    assert!(t.calls("/anthropic").await.is_empty(), "no call over it");
    assert_eq!(body["source"], "trending");
    assert_eq!(body["items"][0]["id"], 5999);
    let d = &body["_diag"];
    assert_eq!(d["reason"], "ai_cap_reached");
    assert_eq!(
        (&d["capScope"], &d["capCents"]),
        (&json!("member"), &json!(50))
    );

    let (_, v) = t.mine("GET", "/api/usage/me", Value::Null).await;
    assert_eq!((&v["capCents"], &v["leftCents"]), (&json!(50), &json!(0)));
    assert_eq!(v["models"][0]["provider"], "anthropic");
    assert_eq!(v["models"][0]["model"], "claude-haiku-4-5");
    let (_, v) = t.mine("POST", TEST, Value::Null).await;
    assert_eq!(v, json!({ "ok": false, "error": "ai_cap_reached" }));
    assert!(t.calls("/anthropic").await.is_empty());
}

#[tokio::test]
async fn the_household_cap_counts_everyone_and_hides_their_total() {
    let t = setup(vec![radarr_eleven(), trending_one()], ON, fast(), true).await;
    let (s, _) = t
        .admin("PUT", HOUSEHOLD, json!({ "monthlyCapCents": 100 }))
        .await;
    assert_eq!(s, 200);
    t.spend(ADMIN, 60.25).await;
    let (_, v) = t.admin("GET", HOUSEHOLD, Value::Null).await;
    assert_eq!(
        v["usage"],
        json!({ "windowDays": 30, "spentCents": 60.25, "capCents": 100, "leftCents": 39.75 })
    );
    t.spend(ALICE, 40.0).await;
    let body = t.strip().await;
    assert!(t.calls("/anthropic").await.is_empty());
    assert_eq!(body["_diag"]["capScope"], "household");
    assert!(body["_diag"].get("spentCents").is_none());
}

#[tokio::test]
async fn a_first_call_that_reaches_the_cap_is_not_retried() {
    let mut costly = message(json!([]));
    costly["usage"] = json!({ "input_tokens": 1, "output_tokens": 10_000 });
    let t = setup(
        vec![
            radarr_eleven(),
            trending_one(),
            Route::json("POST", "/anthropic/v1/messages", 200, &costly),
        ],
        ON,
        fast(),
        true,
    )
    .await;
    t.mine("PUT", AI, json!({ "monthlyCapCents": 5 })).await;
    let body = t.strip().await;
    assert_eq!(t.calls("/anthropic").await.len(), 1);
    assert_eq!(body["_diag"]["retrySkipped"], "ai_cap_reached");
    assert_eq!(body["_diag"]["callCount"], 1);
}

#[tokio::test]
async fn a_local_model_is_free_until_it_has_a_price() {
    let routes = vec![
        radarr_eleven(),
        trending_one(),
        Route::json("POST", CHAT, 200, &chat(json!([]))),
    ];
    let t = setup(routes, ON, fast(), false).await;
    t.spend(ALICE, 20.0).await;
    t.use_llm(json!({ "monthlyCapCents": 10 })).await;
    let body = t.strip().await;
    assert_eq!(
        t.calls(CHAT).await.len(),
        2,
        "free, so the cap does not stop it"
    );
    assert_eq!(body["_diag"]["costCents"], 0);

    let prices = json!({ "inputCentsPerMTok": 1000, "outputCentsPerMTok": 2000 });
    t.use_llm(json!({ "monthlyCapCents": 21, "prices": prices }))
        .await;
    let body = t.strip().await;
    // Two calls of 1000 in and 500 out: 1 + 1 cents each. The first reaches 22.
    assert_eq!(t.calls(CHAT).await.len(), 1);
    assert_eq!(body["_diag"]["costCents"], 2);
    let (_, v) = t.mine("GET", "/api/usage/me", Value::Null).await;
    assert_eq!(v["costCents"], 22);
    let used = &v["models"][0];
    assert_eq!(
        (&used["provider"], &used["model"]),
        (&json!("openai_compatible"), &json!("some/model"))
    );
}

#[tokio::test]
async fn a_cap_refuses_a_model_whose_cost_it_can_not_count() {
    let t = setup(vec![radarr_eleven(), trending_one()], ON, fast(), false).await;
    let public = json!({ "provider": "openai_compatible", "model": "m",
        "baseUrl": "https://llm.example.com/v1/", "key": OTHER_KEY, "monthlyCapCents": 10 });
    let (s, v) = t.mine("PUT", AI, public).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["baseUrl"], "https://llm.example.com/v1");
    assert_eq!(v["blocked"], "ai_price_unknown");
    assert_eq!(t.strip().await["_diag"]["reason"], "ai_price_unknown");
}

// --- keys and addresses ----------------------------------------------------------------

#[tokio::test]
async fn a_members_address_goes_through_the_outbound_guard() {
    let t = setup(vec![], ON, fast(), false).await;
    for (url, why) in [
        ("http://127.0.0.1:11434/v1", "base_url_not_allowed"),
        ("http://2130706433/v1", "base_url_not_allowed"),
        ("http://[::1]/v1", "base_url_not_allowed"),
        ("https://192.168.1.10/v1", "base_url_not_allowed"),
        ("http://169.254.169.254/latest", "base_url_not_allowed"),
        ("http://media-core:8002", "base_url_not_allowed"),
        ("https://nas.local/v1", "base_url_not_allowed"),
        ("http://llm.example.com/v1", "base_url_needs_https"),
        ("https://me:pw@llm.example.com/v1", "invalid_base_url"),
        ("https://llm.example.com/v1?x=1", "invalid_base_url"),
        ("file:///etc/passwd", "invalid_base_url"),
        ("nonsense", "invalid_base_url"),
    ] {
        let body = json!({ "provider": "openai_compatible", "model": "m", "baseUrl": url });
        let (s, v) = t.mine("PUT", AI, body).await;
        assert_eq!((s.as_u16(), v), (400, json!({ "error": why })), "{url}");
    }
    // The administrator may open a local address, and only a local one.
    for bad in [
        "http://169.254.169.254",
        "http://[::ffff:169.254.169.254]",
        "http://metadata.google.internal",
        "https://api.openai.com",
        "http://a:b@10.0.0.9",
        "ftp://10.0.0.9",
    ] {
        let (s, v) = t
            .admin("PUT", HOUSEHOLD, json!({ "allowedLocalUrls": [bad] }))
            .await;
        let want = json!({ "error": "invalid_allowedLocalUrls" });
        assert_eq!((s.as_u16(), v), (400, want), "{bad}");
    }
    let allowed = json!({ "allowedLocalUrls": ["http://ollama:11434/v1"] });
    let (s, v) = t.admin("PUT", HOUSEHOLD, allowed).await;
    assert_eq!(s, 200);
    assert_eq!(v["allowedLocalUrls"], json!(["http://ollama:11434"]));
    for (url, status) in [
        ("http://ollama:11434/v1", 200),
        ("http://ollama:8002/v1", 400),
        ("https://ollama:11434/v1", 400),
    ] {
        let body = json!({ "provider": "openai_compatible", "model": "m", "baseUrl": url });
        assert_eq!(t.mine("PUT", AI, body).await.0, status, "{url}");
    }
}

#[tokio::test]
async fn an_address_the_admin_closes_is_not_called_again() {
    let t = setup(vec![radarr_eleven(), trending_one()], ON, fast(), false).await;
    t.use_llm(json!({})).await;
    t.admin("PUT", HOUSEHOLD, json!({})).await;
    let body = t.strip().await;
    assert_eq!(body["_diag"]["reason"], "ai_base_url_not_allowed");
    assert!(t.calls("/llm").await.is_empty());
    let (_, v) = t.mine("GET", AI, Value::Null).await;
    assert_eq!(v["blocked"], "base_url_not_allowed");
}

#[tokio::test]
async fn a_key_is_sealed_and_never_follows_a_new_address() {
    let t = setup(vec![], ON, fast(), true).await;
    t.use_llm(json!({})).await;
    let (_, v) = t.mine("GET", AI, Value::Null).await;
    assert_eq!(v["key"], json!({ "set": true, "last4": "-key" }));
    let rows: Vec<String> = sqlx::query_scalar("SELECT value FROM server_state")
        .fetch_all(&t.st.auth.pool)
        .await
        .unwrap();
    assert!(rows.iter().all(|r| !r.contains(OTHER_KEY)));

    // Left out: kept for the same address, dropped for another.
    let same = json!({ "provider": "openai_compatible", "model": "n", "baseUrl": t.llm() });
    let (_, v) = t.mine("PUT", AI, same.clone()).await;
    assert_eq!((&v["model"], &v["key"]["set"]), (&json!("n"), &json!(true)));
    let mut moved = same;
    moved["baseUrl"] = "https://elsewhere.example.com/v1".into();
    let (_, v) = t.mine("PUT", AI, moved).await;
    assert_eq!(v["key"], json!({ "set": false }));

    // The Anthropic key was there all along, and the older route sees it.
    let (_, v) = t
        .mine("GET", "/api/settings/anthropic-key", Value::Null)
        .await;
    assert_eq!(v["set"], true);
    let (s, v) = t.mine("DELETE", AI, Value::Null).await;
    assert_eq!((s.as_u16(), &v["provider"]), (200, &Value::Null));
    assert_eq!(v["key"]["set"], false);
}

#[tokio::test]
async fn the_older_key_route_clears_only_its_key() {
    let t = setup(vec![], ON, fast(), true).await;
    t.mine("PUT", AI, json!({ "monthlyCapCents": 7 })).await;
    t.mine("DELETE", "/api/settings/anthropic-key", Value::Null)
        .await;
    let (_, v) = t.mine("GET", AI, Value::Null).await;
    assert_eq!(v["monthlyCapCents"], 7);
    assert_eq!(v["key"]["set"], false);
}

#[tokio::test]
async fn deleting_an_account_forgets_its_ai_settings() {
    let t = setup(vec![], &[ON[0], ("IPTV_DISABLED", "1")], fast(), true).await;
    t.use_llm(json!({})).await;
    let r = t
        .call(&t.cookie, ALICE, "DELETE", "/api/account/self", Value::Null)
        .await;
    assert_eq!(r.status, 204, "{}", r.body);
    let left: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM server_state WHERE key LIKE 'ai/member/%'")
            .fetch_one(&t.st.auth.pool)
            .await
            .unwrap();
    assert_eq!(left, 0);
}

#[tokio::test]
async fn a_malformed_document_is_refused_by_name() {
    let t = setup(vec![], ON, fast(), false).await;
    let url = "https://llm.example.com/v1";
    for (body, why) in [
        (json!([]), "invalid_body"),
        (json!({ "modle": "m" }), "unknown_key"),
        (json!({ "provider": "gemini" }), "invalid_provider"),
        (json!({ "model": "m" }), "provider_required"),
        (json!({ "key": OTHER_KEY }), "provider_required"),
        (
            json!({ "provider": "openai_compatible", "baseUrl": url }),
            "model_required",
        ),
        (
            json!({ "provider": "openai_compatible", "model": "m" }),
            "base_url_required",
        ),
        (
            json!({ "provider": "anthropic", "baseUrl": url }),
            "base_url_not_supported",
        ),
        (
            json!({ "provider": "anthropic", "key": "not-sk-ant" }),
            "invalid_key",
        ),
        (
            json!({ "provider": "anthropic", "model": "a b" }),
            "invalid_model",
        ),
        (
            json!({ "provider": "openai_compatible", "model": "m", "baseUrl": url,
            "prices": { "inputCentsPerMTok": -1, "outputCentsPerMTok": 1 } }),
            "invalid_prices",
        ),
        (
            json!({ "provider": "openai_compatible", "model": "m", "baseUrl": url,
            "key": "two\nlines" }),
            "invalid_key",
        ),
        (json!({ "monthlyCapCents": -1 }), "invalid_monthlyCapCents"),
        (json!({ "monthlyCapCents": 1.5 }), "invalid_monthlyCapCents"),
    ] {
        let (s, v) = t.mine("PUT", AI, body.clone()).await;
        assert_eq!((s.as_u16(), v), (400, json!({ "error": why })), "{body}");
    }
    let r = t.call(&t.cookie, ADMIN, "PUT", AI, json!({})).await;
    assert_eq!(r.status, 409, "another account's tab");
    let off = setup(vec![], &[], fast(), false).await;
    let (s, v) = off.mine("PUT", AI, json!({})).await;
    assert_eq!(
        (s.as_u16(), &v["error"]),
        (403, &json!("external_ranking_disabled"))
    );
    assert_eq!(off.mine("POST", TEST, Value::Null).await.0, 403);
}

// --- the household ---------------------------------------------------------------------

#[tokio::test]
async fn the_household_can_supply_the_ai_and_keep_members_to_it() {
    let t = setup(
        vec![
            radarr_eleven(),
            Route::json("POST", CHAT, 200, &chat(json!([]))),
        ],
        ON,
        fast(),
        true,
    )
    .await;
    let household = json!({ "provider": "openai_compatible", "model": "house/model",
        "baseUrl": t.llm(), "key": OTHER_KEY, "allowedLocalUrls": [t.fake.url],
        "membersMayBringOwn": false });
    let (s, v) = t.admin("PUT", HOUSEHOLD, household).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["key"]["set"], true);

    let (_, v) = t.mine("GET", AI, Value::Null).await;
    assert_eq!(
        v["effective"],
        json!({ "source": "household", "provider": "openai_compatible", "model": "house/model" })
    );
    let own = json!({ "provider": "anthropic" });
    let (s, v) = t.mine("PUT", AI, own).await;
    assert_eq!(
        (s.as_u16(), v),
        (403, json!({ "error": "own_ai_not_allowed" }))
    );
    assert_eq!(
        t.mine("PUT", AI, json!({ "monthlyCapCents": 5 })).await.0,
        200
    );

    t.strip().await;
    let calls = t.calls("/").await;
    assert!(!calls.iter().any(|c| c.path.starts_with("/anthropic")));
    let call = calls.iter().find(|c| c.path == CHAT).unwrap();
    assert_eq!(call.body["model"], "house/model");
    assert_eq!(
        call.authorization.as_deref(),
        Some("Bearer or-placeholder-other-key")
    );
    assert_eq!(call.key, None);

    let r = t
        .call(&t.cookie, ALICE, "GET", HOUSEHOLD, Value::Null)
        .await;
    assert_eq!(r.status, 403);
}

#[tokio::test]
async fn a_shared_anthropic_key_serves_members_without_one() {
    let t = setup(vec![radarr_eleven()], ON, fast(), false).await;
    let (status, _) = t.get("/api/suggestions/movie", &[]).await;
    assert_eq!(status, 402);
    let shared = json!({ "provider": "anthropic", "key": KEY });
    assert_eq!(t.admin("PUT", HOUSEHOLD, shared).await.0, 200);
    t.strip().await;
    assert_eq!(t.calls("/anthropic").await[0].key.as_deref(), Some(KEY));
    // A model of one's own needs a key of one's own.
    let mine = json!({ "provider": "anthropic", "model": "claude-opus-5-6" });
    let (_, v) = t.mine("PUT", AI, mine).await;
    assert_eq!(v["blocked"], "api_key_required");
}

// --- the test call ---------------------------------------------------------------------

#[tokio::test]
async fn a_test_makes_one_small_call_and_says_who_answered() {
    let t = setup(
        vec![Route::json("POST", CHAT, 200, &chat(json!([])))],
        ON,
        fast(),
        true,
    )
    .await;
    let (s, v) = t.mine("POST", TEST, Value::Null).await;
    assert_eq!(s, 200);
    assert_eq!(
        (&v["ok"], &v["provider"], &v["model"]),
        (&json!(true), &json!("anthropic"), &json!("m"))
    );
    assert!(v["latencyMs"].is_u64());
    let calls = t.calls("/anthropic").await;
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].body,
        json!({ "model": "claude-haiku-4-5", "max_tokens": 16,
            "messages": [{ "role": "user", "content": "Reply with the word OK." }] })
    );

    t.use_llm(json!({})).await;
    let (_, v) = t.mine("POST", TEST, Value::Null).await;
    assert_eq!(
        (&v["ok"], &v["model"]),
        (&json!(true), &json!("answering-model"))
    );
    assert_eq!(t.calls(CHAT).await.len(), 1);
    let log = std::fs::read_to_string(t.st.usage.path()).unwrap();
    let last: Value = serde_json::from_str(log.lines().last().unwrap()).unwrap();
    assert_eq!(last["provider"], "openai_compatible");
    assert!(last.get("kind").is_none());

    let (_, v) = t
        .admin("POST", "/api/settings/ai/household/test", Value::Null)
        .await;
    assert_eq!(v, json!({ "ok": false, "error": "api_key_required" }));
}

#[tokio::test]
async fn a_failed_test_never_shows_the_key() {
    let echo = json!({ "error": { "message": format!("bad key {OTHER_KEY}") } });
    let t = setup(
        vec![
            radarr_eleven(),
            trending_one(),
            Route::json("POST", CHAT, 401, &echo),
        ],
        ON,
        fast(),
        false,
    )
    .await;
    t.use_llm(json!({})).await;
    capture_logs();
    let (s, v) = t.mine("POST", TEST, Value::Null).await;
    assert_eq!(s, 200);
    assert_eq!(
        (&v["ok"], &v["error"], &v["status"], &v["message"]),
        (
            &json!(false),
            &json!("call_failed"),
            &json!(401),
            &json!("401 bad key [key]")
        )
    );
    let body = t.strip().await;
    assert_eq!(body["source"], "trending_fallback");
    assert_eq!(body["_diag"]["claudeError"], "401 bad key [key]");
    let log = std::fs::read_to_string(t.st.usage.path()).unwrap();
    assert!(!logs().contains(OTHER_KEY) && !log.contains(OTHER_KEY));
}
