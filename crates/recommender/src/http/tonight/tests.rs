use std::sync::Arc;

use axum::body::Body as HttpBody;
use axum::http::Request;
use emerald_contracts::hkdf::INFO_INTERNAL_PRINCIPAL;
use emerald_contracts::internal_principal::{DEFAULT_KID, InternalClaims, encrypt};
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::config::Config;
use crate::http::{AppState, router};
use crate::recipes::tonight::tests::{ALEX, Db, NOW, SAM, db, feedback};

const EVENT: &str = "test-event-secret-xxxxxxxxxxxxxxxxxxxxxxxx";
const SECRET: &str = "test-internal-principal-secret-zzzzzzzzzzzzzzzzzzzz";

fn app(d: &Db, mode: &str) -> axum::Router {
    let pairs = [
        ("RECOMMENDER_EVENT_SECRET", EVENT),
        ("RECOMMENDER_INTERNAL_PRINCIPAL_MODE", mode),
        ("INTERNAL_PRINCIPAL_SECRET", SECRET),
    ];
    let config = Config::from_lookup(move |k| {
        pairs
            .iter()
            .find(|(n, _)| *n == k)
            .map(|(_, v)| v.to_string())
    })
    .unwrap();
    router(AppState {
        pool: d.pool.clone(),
        config: Arc::new(config),
        caches: d.caches.clone(),
        search: Arc::new(crate::search::Service::new(
            d.pool.clone(),
            "/nonexistent".into(),
        )),
    })
}

fn bearer(sub: &str) -> String {
    let now = chrono::Utc::now().timestamp();
    let claims = InternalClaims {
        iss: "eex".into(),
        sub: sub.into(),
        role: "user".into(),
        auth_mode: "plex".into(),
        server_id: "srv".into(),
        device_id: None,
        req_id: "req".into(),
        iat: now,
        exp: now + 60,
    };
    let key = emerald_contracts::derive_key(SECRET.as_bytes(), INFO_INTERNAL_PRINCIPAL);
    format!("Bearer {}", encrypt(&key, DEFAULT_KID, &claims))
}

async fn post(
    app: &axum::Router,
    path: &str,
    secret: Option<&str>,
    auth: Option<&str>,
    body: &Value,
) -> (u16, Value) {
    let mut req = Request::post(path).header("content-type", "application/json");
    if let Some(s) = secret {
        req = req.header("x-recommender-secret", s);
    }
    if let Some(a) = auth {
        req = req.header("authorization", a);
    }
    let res = app
        .clone()
        .oneshot(req.body(HttpBody::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let status = res.status().as_u16();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn room(members: &[&str]) -> Value {
    json!({
        "members": members,
        "local_hour": 20,
        "weekday": 1,
        "now": NOW,
        "n": 5,
        "candidates": [
            { "tmdb_id": 11, "kind": "movie", "added_at": NOW - 86_400, "runtime_min": 101 },
            { "tmdb_id": 12, "kind": "movie",
              "members": { ALEX: { "watched": true } } },
            { "tmdb_id": 3, "kind": "tv", "runtime_min": 42,
              "members": { ALEX: { "started": true, "season": 1, "episode": 2,
                                   "last_played": NOW - 3600 } } },
        ],
    })
}

#[tokio::test]
async fn tonight_ranks_a_room_behind_the_secret() {
    let d = db(40, 10).await;
    let a = app(&d, "off");
    let (status, _) = post(&a, "/tonight", None, None, &room(&[ALEX])).await;
    assert_eq!(status, 401);
    let (status, body) = post(&a, "/tonight", Some(EVENT), None, &room(&[ALEX])).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["recipe"], "tonight");
    let items = body["items"].as_array().unwrap();
    assert_eq!(items.len(), 2, "the finished movie is gone: {body}");
    assert_eq!(items[0]["kind"], "tv");
    assert_eq!(items[0]["reason"], "next up · S1 E2");
    assert_eq!(items[1]["tmdb_id"], 11);
    assert!(items[1]["score"].is_number() && items[1]["reason"].is_string());
    assert!(body["diag"]["elapsed_ms"].is_number());
}

#[tokio::test]
async fn tonight_rejects_bad_bodies() {
    let d = db(4, 0).await;
    let a = app(&d, "off");
    for body in [
        json!({}),
        json!({ "members": [], "candidates": [], "local_hour": 20, "weekday": 1 }),
        json!({ "members": ["nobody"], "candidates": [], "local_hour": 20, "weekday": 1 }),
        json!({ "members": [ALEX], "candidates": [], "local_hour": 25, "weekday": 1 }),
        json!({ "members": [ALEX], "candidates": [{ "tmdb_id": 1, "kind": "music" }],
                "local_hour": 20, "weekday": 1 }),
    ] {
        let (status, got) = post(&a, "/tonight", Some(EVENT), None, &body).await;
        assert_eq!(status, 422, "{body} -> {got}");
        assert!(got["detail"].is_array());
    }
    // An empty library is an empty row, not an error.
    let empty = json!({ "members": [ALEX], "candidates": [], "local_hour": 20, "weekday": 1 });
    let (status, got) = post(&a, "/tonight", Some(EVENT), None, &empty).await;
    assert_eq!((status, got["items"].as_array().unwrap().len()), (200, 0));
}

#[tokio::test]
async fn in_enforce_the_caller_must_be_in_the_room() {
    let d = db(40, 10).await;
    let a = app(&d, "enforce");
    let (status, _) = post(&a, "/tonight", Some(EVENT), None, &room(&[ALEX])).await;
    assert_eq!(status, 401);
    let sam = bearer(SAM);
    let (status, _) = post(&a, "/tonight", Some(EVENT), Some(&sam), &room(&[ALEX])).await;
    assert_eq!(status, 403);
    let (status, _) = post(&a, "/tonight", Some(EVENT), Some(&sam), &room(&[ALEX, SAM])).await;
    assert_eq!(status, 200);
}

async fn signals(d: &Db, sub: &str) -> Vec<(String, i64, String, String)> {
    sqlx::query_as(
        "SELECT kind, tmdb_id, signal, ts FROM user_feedback WHERE sub = ?
         ORDER BY kind, tmdb_id, signal",
    )
    .bind(sub)
    .fetch_all(&d.pool)
    .await
    .unwrap()
}

/// (kind, tmdb id, ts) of the member's recorded old plays.
async fn history(d: &Db, sub: &str) -> Vec<(String, i64, String)> {
    sqlx::query_as(
        "SELECT kind, tmdb_id, ts FROM watch_history WHERE sub = ? ORDER BY kind, tmdb_id",
    )
    .bind(sub)
    .fetch_all(&d.pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn the_backfill_records_plays_without_touching_judgments() {
    let d = db(40, 10).await;
    let a = app(&d, "enforce");
    feedback(&d.pool, ALEX, "movie", 5, "dislike").await;
    feedback(&d.pool, ALEX, "movie", 6, "watched").await;
    let batch = json!({ "sub": ALEX, "items": [
        { "kind": "movie", "tmdb_id": 4, "ts": "2025-03-01T21:30:00Z" },
        { "kind": "movie", "tmdb_id": 5, "ts": "2025-03-02T21:30:00Z" },
        { "kind": "movie", "tmdb_id": 6, "ts": "2025-03-03T21:30:00Z" },
        { "kind": "tv", "tmdb_id": 2 },
    ] });
    // Another member's principal cannot write Alex's history.
    let (status, _) = post(
        &a,
        "/tonight/watched",
        Some(EVENT),
        Some(&bearer(SAM)),
        &batch,
    )
    .await;
    assert_eq!(status, 403);
    assert!(history(&d, ALEX).await.is_empty());
    let judged = signals(&d, ALEX).await;

    let alex = bearer(ALEX);
    let (status, body) = post(&a, "/tonight/watched", Some(EVENT), Some(&alex), &batch).await;
    assert_eq!((status, &body["inserted"]), (200, &json!(2)), "{body}");
    assert_eq!(signals(&d, ALEX).await, judged, "no judgment changed");
    let got = history(&d, ALEX).await;
    // Not 5, disliked after watching, nor 6, marked watched already.
    let brief: Vec<(&str, i64)> = got.iter().map(|(k, id, _)| (k.as_str(), *id)).collect();
    assert_eq!(brief, vec![("movie", 4), ("tv", 2)]);
    assert_eq!(got[0].2, "2025-03-01T21:30:00.000000+00:00");

    // Idempotent.
    let (status, body) = post(&a, "/tonight/watched", Some(EVENT), Some(&alex), &batch).await;
    assert_eq!((status, &body["inserted"]), (200, &json!(0)));

    let bad =
        json!({ "sub": ALEX, "items": [{ "kind": "movie", "tmdb_id": 4, "ts": "yesterday" }] });
    let (status, _) = post(&a, "/tonight/watched", Some(EVENT), Some(&alex), &bad).await;
    assert_eq!(status, 422);
}

#[tokio::test]
async fn backfilled_history_changes_the_next_row() {
    let d = db(200, 0).await;
    let a = app(&d, "off");
    let cands: Vec<Value> = (100..=200)
        .map(|id| json!({ "tmdb_id": id, "kind": "movie" }))
        .collect();
    let req = json!({ "members": [ALEX], "candidates": cands, "local_hour": 20,
                      "weekday": 1, "now": NOW, "n": 10 });
    let (_, before) = post(&a, "/tonight", Some(EVENT), None, &req).await;
    assert_eq!(before["diag"]["path"], "cold_start");
    let items: Vec<Value> = (8..=96)
        .step_by(8)
        .map(|id| json!({ "kind": "movie", "tmdb_id": id }))
        .collect();
    let (status, _) = post(
        &a,
        "/tonight/watched",
        Some(EVENT),
        None,
        &json!({ "sub": ALEX, "items": items }),
    )
    .await;
    assert_eq!(status, 200);
    let (_, after) = post(&a, "/tonight", Some(EVENT), None, &req).await;
    assert_eq!(after["diag"]["path"], "taste");
    assert_eq!(after["diag"]["taste_cache"], "cold");
    assert_ne!(before["items"], after["items"]);
    assert_eq!(after["items"][0]["tmdb_id"].as_i64().unwrap() % 8, 0);
}

/// Old plays reach the Tonight row and nothing else: the strip a household has
/// today is the same strip after its Plex history arrives.
#[tokio::test]
async fn backfilled_history_leaves_the_suggestion_strip_alone() {
    let d = db(200, 0).await;
    sqlx::query(
        "INSERT INTO model_config(version, recipe, params_json, active, created_at)
         VALUES ('v', 'ranker', '{}', 1, '2026-01-01')",
    )
    .execute(&d.pool)
    .await
    .unwrap();
    let a = app(&d, "off");
    // A library of one cluster; the old plays are of another.
    let library: Vec<Value> = (8..=96)
        .step_by(8)
        .map(|id| json!({ "tmdb_id": id, "title": format!("movie {id}") }))
        .collect();
    let req = json!({ "sub": ALEX, "kind": "movie", "n": 20, "library": library,
                      "feedback": [], "household_rejections": [] });
    let (status, before) = post(&a, "/score", Some(EVENT), None, &req).await;
    assert_eq!(
        (status, &before["recipe"]),
        (200, &json!("ranker")),
        "{before}"
    );
    assert!(!before["items"].as_array().unwrap().is_empty(), "{before}");
    let plays: Vec<Value> = (3..=195)
        .step_by(8)
        .map(|id| json!({ "kind": "movie", "tmdb_id": id }))
        .collect();
    let body = json!({ "sub": ALEX, "items": plays });
    let (status, got) = post(&a, "/tonight/watched", Some(EVENT), None, &body).await;
    assert_eq!((status, &got["inserted"]), (200, &json!(25)));
    let (_, after) = post(&a, "/score", Some(EVENT), None, &req).await;
    let strip = |r: &Value| -> Vec<(Value, Value)> {
        let items = r["items"].as_array().unwrap().iter();
        items
            .map(|i| (i["tmdb_id"].clone(), i["score"].clone()))
            .collect()
    };
    assert_eq!(strip(&before), strip(&after));
    assert_eq!(before["diag"]["user"], after["diag"]["user"]);
}

/// The body the gateway really sends (its own test asserts it builds exactly
/// this file) must parse, and the answer must carry what the gateway reads.
#[tokio::test]
async fn the_gateways_request_is_understood() {
    let d = db(600, 1500).await;
    let a = app(&d, "off");
    let mut body: Value =
        serde_json::from_str(include_str!("../../../tests/fixtures/tonight-request.json")).unwrap();
    (body["now"], body["local_hour"]) = (json!(NOW), json!(20));
    let (status, got) = post(&a, "/tonight", Some(EVENT), None, &body).await;
    assert_eq!(status, 200, "{got}");
    let items = got["items"].as_array().unwrap();
    // The movie its second member finished comes last, as a fill.
    assert_eq!(items.len(), 4, "{got}");
    assert_eq!(items[3]["tier"], "partly_watched");
    for it in items {
        assert!(it["tmdb_id"].is_i64() && it["score"].is_f64() && it["reason"].is_string());
        assert!(it["resume"].is_boolean());
        assert!(matches!(it["kind"].as_str(), Some("movie" | "tv")));
    }
    let show = items.iter().find(|i| i["kind"] == "tv").unwrap();
    // The room's episode is its furthest-behind member's.
    assert_eq!((&show["season"], &show["episode"]), (&json!(1), &json!(1)));
}
