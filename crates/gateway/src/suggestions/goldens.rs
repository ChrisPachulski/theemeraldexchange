//! Replays suggestions-goldens.json (gen-suggestions-goldens.ts):
//!
//! * the title, genre-distribution, and genre-ID helpers against the TS text
//!   exactly, plus privacy/format checks on the coarse genre and pool blocks;
//! * every route scenario through [`crate::router`] against the Rust copy of
//!   the fake, each with a fresh state: per step the exact status,
//!   Content-Type, Server-Timing phase names, body JSON, non-provider upstream
//!   requests, usage.jsonl lines (minus ts), and rejections/feedback files;
//!   paid-provider calls are verified for envelope, settings, tool schema,
//!   call count, and outbound privacy bounds (initial and retry).
//!
//! Normalized on both sides: today's date and a principal Bearer. The Claude
//! deadline runs as 1.5 s and the transient-retry wait as 0, as in the
//! generator.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::Request;
use futures_util::future::join_all;
use regex::Regex;
use serde_json::{Value, json};
use tower::ServiceExt;

use super::fake::{Call, Fake, Route};
use super::prompt;
use super::{Item, LibItem, Suggestions, Timings};
use crate::AppState;
use crate::stores::Kind;
use crate::testutil::{add_member, config, cookie};

fn goldens() -> Value {
    serde_json::from_str(include_str!(
        "../../tests/fixtures/suggestions-goldens.json"
    ))
    .unwrap()
}

/// Numbers as JS numbers, so 10 and 10.0 compare equal.
fn norm(v: &Value) -> Value {
    match v {
        Value::Number(n) => serde_json::Number::from_f64(n.as_f64().unwrap())
            .map(Value::Number)
            .unwrap_or(Value::Null),
        Value::Array(a) => Value::Array(a.iter().map(norm).collect()),
        Value::Object(m) => Value::Object(m.iter().map(|(k, v)| (k.clone(), norm(v))).collect()),
        other => other.clone(),
    }
}

fn libs(v: &Value) -> Vec<LibItem> {
    v.as_array()
        .unwrap()
        .iter()
        .map(LibItem::from_value)
        .collect()
}

fn kind(v: &Value) -> Kind {
    Kind::parse(v.as_str().unwrap()).unwrap()
}

fn is_canonical_genre(k: Kind, label: &str) -> bool {
    super::tmdb::allowlisted_genre(k, label).is_some_and(|(_, canon)| canon == label)
}

fn check_genre_profile_block(k: Kind, text: &str) -> Result<(), String> {
    let prefix = "TARGET GENRE MIX (approximate coarse proportions across your picks): ";
    let rest = text
        .strip_prefix(prefix)
        .ok_or_else(|| format!("bad genre profile header: {text:?}"))?;
    let parts: Vec<&str> = rest.split(", ").collect();
    if parts.is_empty() || parts.len() > 5 {
        return Err(format!("genre profile length {}: {text:?}", parts.len()));
    }
    for part in parts {
        let Some((label, pct_s)) = part.rsplit_once(" ~") else {
            return Err(format!("malformed genre entry: {part:?}"));
        };
        if !is_canonical_genre(k, label) {
            return Err(format!("non-allowlisted genre {label:?} for {k:?}"));
        }
        let pct: u8 = pct_s
            .strip_suffix('%')
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| format!("bad genre pct: {part:?}"))?;
        if !matches!(pct, 10 | 20 | 30 | 40 | 50 | 60 | 70 | 80 | 90 | 100) {
            return Err(format!("unbucketed genre pct {pct} in {part:?}"));
        }
    }
    Ok(())
}

fn check_eq(failures: &mut Vec<String>, what: &str, got: Value, want: &Value) {
    if &got != want {
        failures.push(format!("{what}:\n  got  {got}\n  want {want}"));
    }
}

#[test]
fn prompt_builders_and_helpers_match_goldens() {
    let g = goldens();
    let p = &g["prompts"];
    let mut failures = vec![];
    for c in p["genre_distribution"].as_array().unwrap() {
        let n = c["n"].as_u64().unwrap() as usize;
        check_eq(
            &mut failures,
            "genre_distribution",
            json!(prompt::compute_genre_distribution(&libs(&c["library"]), n)),
            &c["out"],
        );
    }
    for c in p["library_block"].as_array().unwrap() {
        let k = kind(&c["kind"]);
        let profile = prompt::build_coarse_genre_profile(k, &libs(&c["library"]));
        let block = prompt::build_genre_profile_block(&profile);
        if profile.is_empty() {
            if !block.is_empty() {
                failures.push(format!(
                    "genre_profile_block non-empty for empty profile: {block:?}"
                ));
            }
        } else if let Err(e) = check_genre_profile_block(k, &block) {
            failures.push(format!("genre_profile_block: {e}"));
        }
    }
    for c in p["pool_block"].as_array().unwrap() {
        let items: Vec<Item> = c["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| Item {
                id: v["id"].as_i64().unwrap(),
                title: v["title"].as_str().unwrap().into(),
                year: v["year"].as_i64(),
                ..Item::default()
            })
            .collect();
        let got = prompt::build_candidate_pool_block(&items);
        if c["out"].as_str().unwrap().is_empty() {
            check_eq(&mut failures, "pool_block_empty", got.into(), &c["out"]);
        } else if !got.starts_with("CANDIDATE POOL \u{2014} ")
            || got.contains("HOUSEHOLD")
            || got.contains("NEVER SUGGEST")
        {
            failures.push(format!("pool_block privacy/format violation: {got:?}"));
        }
    }
    for c in p["titles"].as_array().unwrap() {
        let t = c["title"].as_str().unwrap();
        let got = json!({ "title": t, "normalized": super::normalize_title(t), "base": super::normalize_title_base(t) });
        check_eq(&mut failures, "titles", got, c);
    }
    for c in p["title_matches"].as_array().unwrap() {
        let set_titles: Vec<&str> = c["set"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s.as_str().unwrap())
            .collect();
        let set = super::title_set(set_titles, c["include_base"].as_bool().unwrap());
        let pick = c["pick"].as_str().unwrap();
        check_eq(
            &mut failures,
            &format!("title_matches {pick:?} in {}", c["set"]),
            super::title_matches(pick, &set).into(),
            &c["out"],
        );
    }
    for c in p["top_genres"].as_array().unwrap() {
        check_eq(
            &mut failures,
            "top_genres",
            json!(super::tmdb::top_genre_names(&libs(&c["library"]), 5)),
            &c["out"],
        );
    }
    for c in p["genre_ids"].as_array().unwrap() {
        let names: Vec<String> = c["names"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s.as_str().unwrap().into())
            .collect();
        check_eq(
            &mut failures,
            "genre_ids",
            json!(super::tmdb::genre_ids(kind(&c["kind"]), &names)),
            &c["out"],
        );
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

const FORBIDDEN_OUTBOUND: &[&str] = &[
    "household library",
    "already owned",
    "never suggest",
    "recently shown",
    "priority taste",
    "user likes",
    "tmdb lookup failed",
    "tmdb top match",
    "duplicate of an earlier pick",
];

fn collect_titles(arr: Option<&[Value]>, out: &mut Vec<String>) {
    if let Some(items) = arr {
        for it in items {
            if let Some(t) = it
                .get("title")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                out.push(t.to_string());
            }
        }
    }
}

fn step_private_titles(
    sc: &Value,
    step: &Value,
    subs: &HashMap<String, String>,
    k: Kind,
) -> HashSet<String> {
    let mut raw = vec![];
    let ks = k.as_str();
    collect_titles(
        sc.get("rejections")
            .and_then(|r| r.get(ks))
            .and_then(Value::as_array)
            .map(Vec::as_slice),
        &mut raw,
    );
    collect_titles(
        step["stores"]["rejections"]
            .get(ks)
            .and_then(Value::as_array)
            .map(Vec::as_slice),
        &mut raw,
    );
    if let Some(who) = step["as"].as_str() {
        for field in ["liked", "disliked"] {
            collect_titles(
                sc.get("feedback")
                    .and_then(|f| f.get(who))
                    .and_then(|u| u.get(ks))
                    .and_then(|l| l.get(field))
                    .and_then(Value::as_array)
                    .map(Vec::as_slice),
                &mut raw,
            );
            if let Some(sub) = subs.get(who) {
                collect_titles(
                    step["stores"]["feedback"]
                        .get(sub)
                        .and_then(|u| u.get(ks))
                        .and_then(|l| l.get(field))
                        .and_then(Value::as_array)
                        .map(Vec::as_slice),
                    &mut raw,
                );
            }
        }
    }
    super::title_set(raw.iter().map(String::as_str), false)
}

fn check_provider_call(
    got: &Call,
    want: &Value,
    k: Kind,
    salt: &Regex,
    year_suffix: &Regex,
    private_titles: &HashSet<String>,
) -> Vec<String> {
    let mut diffs = vec![];
    if got.method != want["method"].as_str().unwrap_or_default()
        || got.path != want["path"].as_str().unwrap_or_default()
        || got.query != want["query"].as_str().unwrap_or_default()
        || got.key.as_deref() != want["key"].as_str()
        || got.authorization.as_deref() != want["authorization"].as_str()
        || got.secret.as_deref() != want["secret"].as_str()
    {
        diffs.push(format!(
            "provider envelope mismatch: got {got:?} want {want}"
        ));
    }
    let (gb, wb) = (&got.body, &want["body"]);
    for field in ["model", "max_tokens", "temperature", "tool_choice"] {
        if norm(&gb[field]) != norm(&wb[field]) {
            diffs.push(format!(
                "provider {field}: got {} want {}",
                gb[field], wb[field]
            ));
        }
    }
    let (gt, wt) = (gb["tools"].as_array(), wb["tools"].as_array());
    match (gt, wt) {
        (Some(gt), Some(wt)) if gt.len() == 1 && wt.len() == 1 => {
            if gt[0]["name"] != wt[0]["name"]
                || gt[0]["input_schema"]["type"] != wt[0]["input_schema"]["type"]
                || gt[0]["input_schema"]["required"] != wt[0]["input_schema"]["required"]
                || gt[0]["input_schema"]["additionalProperties"] != json!(false)
                || gt[0]["input_schema"]["properties"]["picks"]["items"]["required"]
                    != json!(["title"])
                || gt[0]["input_schema"]["properties"]["picks"]["items"]["additionalProperties"]
                    != json!(false)
            {
                diffs.push(format!("provider tool schema mismatch: {}", gt[0]));
            }
        }
        _ => diffs.push(format!("provider tools missing/wrong len: {}", gb["tools"])),
    }
    let mut pool_entries: HashSet<String> = HashSet::new();
    match gb["system"].as_array() {
        Some(sys) if !sys.is_empty() => {
            if sys[0]["type"] != "text" || sys[0]["cache_control"] != json!({ "type": "ephemeral" })
            {
                diffs.push(format!("provider system[0] cache_control: {}", sys[0]));
            }
            for (idx, b) in sys.iter().enumerate() {
                let text = b["text"].as_str().unwrap_or_default();
                if idx == 0 {
                    continue;
                }
                if text.starts_with("TARGET GENRE MIX") {
                    if let Err(e) = check_genre_profile_block(k, text) {
                        diffs.push(format!("provider genre block: {e}"));
                    }
                } else if text.starts_with("CANDIDATE POOL \u{2014} ") {
                    let list = text.split_once("\n\n").map_or("", |(_, l)| l);
                    for (i, line) in list.lines().enumerate() {
                        let prefix = format!("{}. ", i + 1);
                        let Some(rest) = line.strip_prefix(&prefix) else {
                            diffs.push(format!("provider pool numbering: {line:?}"));
                            continue;
                        };
                        pool_entries.insert(rest.to_string());
                        let title = year_suffix.replace(rest, "");
                        if super::title_matches(title.as_ref(), private_titles) {
                            diffs.push(format!("provider pool leaked private title: {line:?}"));
                        }
                    }
                } else {
                    diffs.push(format!("unexpected provider system block: {text:?}"));
                }
            }
        }
        _ => diffs.push(format!("provider system missing: {}", gb["system"])),
    }
    let (gm, wm) = (gb["messages"].as_array(), wb["messages"].as_array());
    match (gm, wm) {
        (Some(gm), Some(wm)) if gm.len() == wm.len() && !gm.is_empty() => {
            let ask = gm[0]["content"].as_str().unwrap_or_default();
            if gm[0]["role"] != "user"
                || !salt.is_match(ask)
                || !ask.contains("30")
                || !ask.contains("submit_recommendations")
            {
                diffs.push(format!("provider messages[0] contract: {ask:?}"));
            }
            if let Some((_, tail)) = ask.split_once("GENRE FOCUS this call: ")
                && let Some((focus, _)) = tail.split_once('.')
            {
                for g in focus.split(" and ") {
                    if !is_canonical_genre(k, g) {
                        diffs.push(format!("provider non-allowlisted focus genre: {g:?}"));
                    }
                }
            }
            if gm.len() == 3 {
                let tu = gm[1]["content"].as_array().and_then(|a| a.first());
                let tr = gm[2]["content"].as_array().and_then(|a| a.first());
                if let (Some(tu), Some(tr)) = (tu, tr)
                    && gm[1]["role"] == "assistant"
                    && gm[2]["role"] == "user"
                {
                    if tu["type"] != "tool_use"
                        || tu["name"] != "submit_recommendations"
                        || tu["id"] != "toolu_retry_1"
                        || tr["type"] != "tool_result"
                        || tr["tool_use_id"] != "toolu_retry_1"
                    {
                        diffs.push(format!("provider retry tool link: {tu} / {tr}"));
                    }
                    let bad_input = tu["input"]
                        .as_object()
                        .is_none_or(|m| m.len() != 1 || !m.contains_key("picks"))
                        || tu["input"]["picks"].as_array().is_none_or(|picks| {
                            picks.iter().any(|p| {
                                p.as_object().is_none_or(|o| {
                                    let Some(title) = o.get("title").and_then(Value::as_str) else {
                                        return true;
                                    };
                                    if o.keys().any(|k| k != "title" && k != "year") {
                                        return true;
                                    }
                                    let entry = match o.get("year").and_then(Value::as_i64) {
                                        Some(y) => format!("{title} ({y})"),
                                        None => title.to_string(),
                                    };
                                    !pool_entries.contains(&entry)
                                })
                            })
                        });
                    if bad_input {
                        diffs.push(format!(
                            "provider retry prior input not bounded to round-1 pool: {}",
                            tu["input"]
                        ));
                    }
                    let tr_text = tr["content"].as_str().unwrap_or_default();
                    let tr_lower = tr_text.to_lowercase();
                    for bad in [
                        "library",
                        "owned",
                        "rejected",
                        "tmdb",
                        "misspelled",
                        "duplicate",
                        "household",
                    ] {
                        if tr_lower.contains(bad) {
                            diffs.push(format!(
                                "provider retry tool_result leaked {bad:?}: {tr_text:?}"
                            ));
                        }
                    }
                } else {
                    diffs.push(format!("provider retry shape: {}", gb["messages"]));
                }
            }
        }
        _ => diffs.push(format!(
            "provider messages len mismatch: got {} want {}",
            gb["messages"], wb["messages"]
        )),
    }
    let full_lower = gb.to_string().to_lowercase();
    for bad in FORBIDDEN_OUTBOUND {
        if full_lower.contains(bad) {
            diffs.push(format!(
                "provider outbound contained forbidden phrase {bad:?}"
            ));
        }
    }
    diffs
}

#[tokio::test]
async fn replays_the_ts_suggestions_goldens() {
    let g = goldens();
    let fake = Fake::start().await;
    let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
    let salt = Regex::new(r"^\[Request salt: [0-9a-f]{16}\]").unwrap();
    let year_suffix = Regex::new(r" \(-?\d+\)$").unwrap();
    let iso = Regex::new(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}Z$").unwrap();
    let norm_text = |s: &str| s.replace(&fake.url, "{FAKE}").replace(&today, "<today>");
    let norm_call = |c: &Call| -> String {
        let auth = c.authorization.as_deref().map(|a| {
            if a.starts_with("Bearer ey") {
                "Bearer <principal>".to_string()
            } else {
                a.to_string()
            }
        });
        let c = json!({
            "method": c.method, "path": c.path, "query": norm_text(&c.query), "body": c.body,
            "key": c.key, "authorization": auth, "secret": c.secret,
        });
        norm(&c).to_string()
    };
    let mut failures = vec![];

    for sc in g["scenarios"].as_array().unwrap() {
        let name = sc["name"].as_str().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = |f: &str| dir.path().join(f).to_str().unwrap().to_string();
        let media_db = path("media.db");
        {
            let opts = sqlx::sqlite::SqliteConnectOptions::new()
                .filename(&media_db)
                .create_if_missing(true);
            let pool = sqlx::SqlitePool::connect_with(opts).await.unwrap();
            for t in ["movies", "shows"] {
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "CREATE TABLE {t} (id INTEGER PRIMARY KEY AUTOINCREMENT, tmdb_id INTEGER UNIQUE, title TEXT NOT NULL, year INTEGER)"
                )))
                .execute(&pool)
                .await
                .unwrap();
                for r in g["media_db"][t].as_array().unwrap() {
                    sqlx::query(sqlx::AssertSqlSafe(format!(
                        "INSERT INTO {t} (tmdb_id, title, year) VALUES (?, ?, ?)"
                    )))
                    .bind(r["tmdb_id"].as_i64())
                    .bind(r["title"].as_str())
                    .bind(r["year"].as_i64())
                    .execute(&pool)
                    .await
                    .unwrap();
                }
            }
            pool.close().await;
        }
        let mut env: Vec<(String, String)> = g["env"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_string()))
            .collect();
        for (k, f) in [
            ("SERVER_DB_PATH", "server.db"),
            ("USER_FEEDBACK_PATH", "feedback.json"),
            ("REJECTIONS_PATH", "rejections.json"),
            ("USER_WATCHLIST_PATH", "watchlist.json"),
            ("USER_POLICIES_PATH", "policies.json"),
            ("USAGE_LOG_PATH", "usage.jsonl"),
        ] {
            env.push((k.into(), path(f)));
        }
        env.push(("MEDIA_DB_PATH".into(), media_db.clone()));
        for (k, p) in [
            ("SONARR_URL", "sonarr"),
            ("RADARR_URL", "radarr"),
            ("RECOMMENDER_URL", "rec"),
            ("IPTV_SERVICE_URL", "iptv"),
        ] {
            env.push((k.into(), format!("{}/{p}", fake.url)));
        }
        if sc["recommender"] == true {
            env.push(("USE_LOCAL_RECOMMENDER".into(), "1".into()));
        } else {
            // Frozen TS goldens exercise the external ranking path. Opt in per
            // scenario here without enabling it in general defaults.
            env.push(("ALLOW_EXTERNAL_RANKING".into(), "1".into()));
        }
        match sc["tmdb"].as_str().unwrap_or("key") {
            "key" => env.push((
                "TMDB_API_KEY".into(),
                g["tmdb_key"].as_str().unwrap().into(),
            )),
            "token" => env.push((
                "TMDB_READ_ACCESS_TOKEN".into(),
                g["tmdb_token"].as_str().unwrap().into(),
            )),
            _ => {}
        }
        let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        let mut cfg = config(&env);
        cfg.ext.tmdb_base = format!("{}/tmdb/3", fake.url);
        cfg.ext.anthropic_base = format!("{}/anthropic", fake.url);
        let pool = auth::db::open(&cfg.auth.server_db_path).await.unwrap();
        let mut st = AppState::new(pool, cfg);
        st.suggestions = Arc::new(Suggestions::new(Timings {
            claude_timeout: Duration::from_millis(1500),
            anthropic_retry_delay: Duration::ZERO,
            ..Timings::default()
        }));
        let mut cookies = HashMap::new();
        let mut subs = HashMap::new();
        for (who, m) in g["members"].as_object().unwrap() {
            let (sub, user) = (m["sub"].as_str().unwrap(), m["username"].as_str().unwrap());
            add_member(&st, sub, user, m["role"].as_str().unwrap()).await;
            cookies.insert(who.clone(), cookie(&st, sub, user));
            subs.insert(who.clone(), sub.to_string());
        }
        if let Some(r) = sc.get("rejections") {
            let file = json!({ "movie": r.get("movie").cloned().unwrap_or(json!([])), "tv": r.get("tv").cloned().unwrap_or(json!([])) });
            std::fs::write(path("rejections.json"), file.to_string()).unwrap();
        }
        if let Some(f) = sc.get("feedback") {
            let file: serde_json::Map<String, Value> = f
                .as_object()
                .unwrap()
                .iter()
                .map(|(who, v)| (subs[who].clone(), v.clone()))
                .collect();
            std::fs::write(path("feedback.json"), Value::Object(file).to_string()).unwrap();
        }
        let keys: Vec<String> = match sc.get("keys") {
            Some(k) => k
                .as_array()
                .unwrap()
                .iter()
                .map(|w| w.as_str().unwrap().into())
                .collect(),
            None => vec!["alice".into()],
        };
        for who in keys {
            let key = g["anthropic_key"].as_str().unwrap().replace("0001", &who);
            crate::stores::set_api_key(
                &st.auth.pool,
                &st.config.auth.session_secret,
                &subs[&who],
                &key,
            )
            .await
            .unwrap();
        }
        let routes: Vec<Route> = serde_json::from_value(sc["upstream"].clone()).unwrap();
        fake.set_routes(routes);
        fake.settle().await;
        let suggestions = st.suggestions.clone();
        let app = crate::router(st);
        let mut usage_seen = 0;

        for step in sc["steps"].as_array().unwrap() {
            let sname = step["name"].as_str().unwrap();
            if step["reset_library_cache"] == true {
                suggestions.drop_library_ttl();
            }
            let n = step["concurrent"].as_u64().unwrap_or(1) as usize;
            let reqs = (0..n).map(|_| {
                let mut req = Request::get(step["path"].as_str().unwrap());
                if let Some(who) = step["as"].as_str() {
                    req = req.header("cookie", &cookies[who]);
                }
                if let Some(o) = step["origin"].as_str() {
                    req = req.header("origin", o);
                }
                app.clone().oneshot(req.body(Body::empty()).unwrap())
            });
            let mut replies = vec![];
            for res in join_all(reqs).await {
                let res = res.unwrap();
                let header = |k: &str| {
                    res.headers()
                        .get(k)
                        .map(|v| v.to_str().unwrap().to_string())
                };
                let timing = header("server-timing").map(|h| {
                    h.split(", ")
                        .map(|e| e.split(';').next().unwrap().to_string())
                        .collect::<Vec<_>>()
                });
                let status = res.status().as_u16();
                let ct = header("content-type");
                let body = axum::body::to_bytes(res.into_body(), usize::MAX)
                    .await
                    .unwrap();
                replies.push((
                    status,
                    ct,
                    timing,
                    norm_text(&String::from_utf8_lossy(&body)),
                ));
            }
            let got_calls = fake.settle().await;

            let mut diffs = vec![];
            for (i, want) in step["replies"].as_array().unwrap().iter().enumerate() {
                let (status, ct, timing, body) = &replies[i];
                if *status != want["status"].as_u64().unwrap() as u16 {
                    diffs.push(format!("status {status} != {}", want["status"]));
                }
                if ct.as_deref() != want["content_type"].as_str() {
                    diffs.push(format!("content-type {ct:?} != {}", want["content_type"]));
                }
                if json!(timing) != want["server_timing"] {
                    diffs.push(format!(
                        "server-timing {timing:?} != {}",
                        want["server_timing"]
                    ));
                }
                let (w, b) = (want["body"].as_str().unwrap(), body.as_str());
                let same = match (
                    serde_json::from_str::<Value>(w),
                    serde_json::from_str::<Value>(b),
                ) {
                    (Ok(a), Ok(b)) => norm(&a) == norm(&b),
                    _ => w == b,
                };
                if !same {
                    diffs.push(format!("body\n    got  {b}\n    want {w}"));
                }
            }
            let mut want_non_provider: Vec<String> = vec![];
            let mut want_provider: Vec<&Value> = vec![];
            for c in step["calls"].as_array().unwrap() {
                if c["path"]
                    .as_str()
                    .unwrap_or_default()
                    .starts_with("/anthropic")
                {
                    want_provider.push(c);
                } else {
                    want_non_provider.push(norm(c).to_string());
                }
            }
            let mut got_non_provider: Vec<String> = vec![];
            let mut got_provider: Vec<&Call> = vec![];
            for c in &got_calls {
                if c.path.starts_with("/anthropic") {
                    got_provider.push(c);
                } else {
                    got_non_provider.push(norm_call(c));
                }
            }
            want_non_provider.sort();
            got_non_provider.sort();
            if got_non_provider != want_non_provider {
                let missing: Vec<&String> = want_non_provider
                    .iter()
                    .filter(|c| !got_non_provider.contains(c))
                    .collect();
                let extra: Vec<&String> = got_non_provider
                    .iter()
                    .filter(|c| !want_non_provider.contains(c))
                    .collect();
                diffs.push(format!(
                    "non-provider calls ({} vs {} want)\n    missing {missing:#?}\n    extra {extra:#?}",
                    got_non_provider.len(),
                    want_non_provider.len()
                ));
            }
            if got_provider.len() != want_provider.len() {
                diffs.push(format!(
                    "provider call count {} != {}",
                    got_provider.len(),
                    want_provider.len()
                ));
            } else if !got_provider.is_empty() {
                let step_kind = if step["path"].as_str().unwrap_or_default().contains("/tv") {
                    Kind::Tv
                } else {
                    Kind::Movie
                };
                let private_titles = step_private_titles(sc, step, &subs, step_kind);
                got_provider.sort_by_key(|c| {
                    (
                        c.key.clone(),
                        c.body["messages"].as_array().map_or(0, Vec::len),
                    )
                });
                want_provider.sort_by_key(|c| {
                    (
                        c["key"].as_str().map(str::to_string),
                        c["body"]["messages"].as_array().map_or(0, Vec::len),
                    )
                });
                for (gc, wc) in got_provider.into_iter().zip(want_provider) {
                    diffs.extend(check_provider_call(
                        gc,
                        wc,
                        step_kind,
                        &salt,
                        &year_suffix,
                        &private_titles,
                    ));
                }
            }
            let lines: Vec<String> = std::fs::read_to_string(path("usage.jsonl"))
                .unwrap_or_default()
                .lines()
                .map(String::from)
                .collect();
            let fresh: Vec<Value> = lines[usage_seen..]
                .iter()
                .map(|l| {
                    let mut v: Value = serde_json::from_str(l).unwrap();
                    let ts = v.as_object_mut().unwrap().remove("ts").unwrap();
                    assert!(iso.is_match(ts.as_str().unwrap()), "usage ts {ts}");
                    norm(&v)
                })
                .collect();
            usage_seen = lines.len();
            if json!(fresh) != norm(&step["usage"]) {
                diffs.push(format!("usage {} != {}", json!(fresh), step["usage"]));
            }
            for (store, file) in [
                ("rejections", "rejections.json"),
                ("feedback", "feedback.json"),
            ] {
                let got = std::fs::read_to_string(path(file))
                    .ok()
                    .map_or(Value::Null, |t| serde_json::from_str(&t).unwrap());
                if norm(&got) != norm(&step["stores"][store]) {
                    diffs.push(format!("{store} store {got} != {}", step["stores"][store]));
                }
            }
            if !diffs.is_empty() {
                failures.push(format!("[{name}] {sname}:\n  {}", diffs.join("\n  ")));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} failing steps:\n{}",
        failures.len(),
        failures.join("\n")
    );
}
