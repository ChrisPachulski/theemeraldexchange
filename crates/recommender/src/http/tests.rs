use super::*;
use axum::body::Body as HttpBody;
use axum::http::Request;
use emerald_contracts::hkdf::INFO_INTERNAL_PRINCIPAL;
use emerald_contracts::internal_principal::{DEFAULT_KID, encrypt};
use tower::ServiceExt;

const EVENT: &str = "test-event-secret-xxxxxxxxxxxxxxxxxxxxxxxx";
const SECRET: &str = "test-internal-principal-secret-zzzzzzzzzzzzzzzzzzzz";
const SUB: &str = "plex:494190801";

fn config(pairs: &[(&str, &str)]) -> Config {
    let pairs: Vec<(String, String)> = pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    Config::from_lookup(move |k| pairs.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone()))
        .unwrap()
}

fn claims(sub: &str, now: i64, ttl: i64) -> InternalClaims {
    InternalClaims {
        iss: "eex".into(),
        sub: sub.into(),
        role: "user".into(),
        auth_mode: "plex".into(),
        server_id: "srv-uuid-1".into(),
        device_id: None,
        req_id: "req-test".into(),
        iat: now,
        exp: now + ttl,
    }
}

fn mint_with(secret: &str, sub: &str, ttl: i64, kid: &str) -> String {
    let key = emerald_contracts::derive_key(secret.as_bytes(), INFO_INTERNAL_PRINCIPAL);
    encrypt(&key, kid, &claims(sub, chrono::Utc::now().timestamp(), ttl))
}

fn mint(sub: &str) -> String {
    mint_with(SECRET, sub, 60, DEFAULT_KID)
}

fn auth(value: &str) -> HeaderMap {
    let mut h = HeaderMap::new();
    h.insert(header::AUTHORIZATION, value.parse().unwrap());
    h
}

fn mode(m: &str, secret: Option<&str>) -> Config {
    let mut pairs = vec![("RECOMMENDER_INTERNAL_PRINCIPAL_MODE", m)];
    if let Some(s) = secret {
        pairs.push(("INTERNAL_PRINCIPAL_SECRET", s));
    }
    config(&pairs)
}

fn status(r: Result<Option<InternalClaims>, ApiError>) -> u16 {
    match r {
        Err(ApiError::Detail(s, _)) => s.as_u16(),
        other => panic!("expected an HTTP error, got {other:?}"),
    }
}

// recommender/tests/test_internal_principal.py, case for case (the log-mode
// cases assert the outcome; their log lines are not captured here).
#[test]
fn off_mode_never_inspects_the_header() {
    let c = mode("off", None);
    assert!(principal(&c, &HeaderMap::new()).unwrap().is_none());
    assert!(principal(&c, &auth("Bearer not-a-jwe")).unwrap().is_none());
    let c = mode("off", Some(SECRET));
    assert!(
        principal(&c, &auth(&format!("Bearer {}", mint("plex:12345"))))
            .unwrap()
            .is_none()
    );
}

#[test]
fn log_mode_verifies_but_never_blocks() {
    let c = mode("log", Some(SECRET));
    let got = principal(&c, &auth(&format!("Bearer {}", mint("plex:12345"))))
        .unwrap()
        .unwrap();
    assert_eq!(
        (
            got.sub.as_str(),
            got.role.as_str(),
            got.auth_mode.as_str(),
            got.server_id.as_str()
        ),
        ("plex:12345", "user", "plex", "srv-uuid-1")
    );
    assert_eq!((got.device_id, got.iss.as_str()), (None, "eex"));
    assert!(principal(&c, &HeaderMap::new()).unwrap().is_none());
    assert!(
        principal(&c, &auth("Basic dXNlcjpwYXNz"))
            .unwrap()
            .is_none()
    );
    assert!(
        principal(&c, &auth("Bearer not.a.real.jwe.token"))
            .unwrap()
            .is_none()
    );
    let expired = mint_with(SECRET, "plex:12345", -300, DEFAULT_KID);
    assert!(
        principal(&c, &auth(&format!("Bearer {expired}")))
            .unwrap()
            .is_none()
    );
    let c = mode("log", None);
    assert!(
        principal(&c, &auth(&format!("Bearer {}", mint("plex:12345"))))
            .unwrap()
            .is_none()
    );
}

#[test]
fn enforce_mode_rejects_every_failure() {
    let c = mode("enforce", Some(SECRET));
    assert_eq!(
        principal(&c, &auth(&format!("Bearer {}", mint("plex:12345"))))
            .unwrap()
            .unwrap()
            .sub,
        "plex:12345"
    );
    match principal(&c, &HeaderMap::new()) {
        Err(ApiError::Detail(s, d)) => assert!(s == 401 && d.contains("required"), "{d}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(status(principal(&c, &auth("Basic dXNlcjpwYXNz"))), 401);
    match principal(&c, &auth("Bearer not.a.real.jwe.token")) {
        Err(ApiError::Detail(s, d)) => assert!(s == 401 && d.contains("invalid"), "{d}"),
        other => panic!("{other:?}"),
    }
    let expired = mint_with(SECRET, "plex:12345", -300, DEFAULT_KID);
    assert_eq!(
        status(principal(&c, &auth(&format!("Bearer {expired}")))),
        401
    );
    // A kid outside the single-entry keymap (internal-v1).
    let v2 = mint_with(SECRET, "plex:12345", 60, "internal-v2");
    assert_eq!(status(principal(&c, &auth(&format!("Bearer {v2}")))), 401);
    let other = mint_with(
        "different-secret-also-32-chars-zzzzzzzzzzzz",
        "plex:12345",
        60,
        DEFAULT_KID,
    );
    assert_eq!(
        status(principal(&c, &auth(&format!("Bearer {other}")))),
        401
    );
    // Misconfigured: 503.
    let c = mode("enforce", None);
    assert_eq!(
        status(principal(
            &c,
            &auth(&format!("Bearer {}", mint("plex:12345")))
        )),
        503
    );
}

// recommender/tests/test_main_principal.py: the verified principal is
// authoritative over the body sub.
#[test]
fn authoritative_sub_by_mode() {
    let now = 0;
    let real = claims("plex:real", now, 0);
    assert_eq!(
        authoritative_sub(&mode("off", None), None, "plex:body").unwrap(),
        "plex:body"
    );
    assert_eq!(
        authoritative_sub(&mode("log", None), Some(&real), "plex:other").unwrap(),
        "plex:real"
    );
    match authoritative_sub(&mode("enforce", None), Some(&real), "plex:other") {
        Err(ApiError::Detail(s, _)) => assert_eq!(s, 403),
        other => panic!("{other:?}"),
    }
    assert_eq!(
        authoritative_sub(&mode("enforce", None), Some(&real), "plex:real").unwrap(),
        "plex:real"
    );
}

struct App {
    _dir: tempfile::TempDir,
    pool: SqlitePool,
    router: Router,
    db_path: String,
}

async fn app(pairs: &[(&str, &str)]) -> App {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("exchange.db");
    let db_s = db.display().to_string();
    let mut all = vec![("RECOMMENDER_DB_PATH", db_s.as_str())];
    all.extend_from_slice(pairs);
    let config = config(&all);
    let pool = crate::db::open(&config.db_path).await.unwrap();
    let search = Arc::new(crate::search::Service::new(
        pool.clone(),
        config.model_dir.clone(),
    ));
    let router = router(AppState {
        pool: pool.clone(),
        config: Arc::new(config),
        caches: Default::default(),
        search,
    });
    App {
        _dir: dir,
        pool,
        router,
        db_path: db_s,
    }
}

impl App {
    async fn send(&self, req: Request<HttpBody>) -> (u16, Value) {
        let res = self.router.clone().oneshot(req).await.unwrap();
        let status = res.status().as_u16();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&bytes).replace(&self.db_path, "<DB_PATH>");
        let body = if text.is_empty() {
            Value::Null
        } else {
            serde_json::from_str(&text).unwrap_or(Value::String(text))
        };
        (status, body)
    }

    async fn post(&self, path: &str, body: Value) -> (u16, Value) {
        let req = Request::post(path)
            .header("x-recommender-secret", EVENT)
            .header("content-type", "application/json")
            .body(HttpBody::from(body.to_string()))
            .unwrap();
        self.send(req).await
    }

    async fn signals(&self, tmdb_id: i64) -> Vec<String> {
        sqlx::query_scalar("SELECT signal FROM user_feedback WHERE tmdb_id = ? ORDER BY signal")
            .bind(tmdb_id)
            .fetch_all(&self.pool)
            .await
            .unwrap()
    }

    async fn count(&self, table: &str) -> i64 {
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {table}")))
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }
}

async fn events_app() -> App {
    app(&[("RECOMMENDER_EVENT_SECRET", EVENT)]).await
}

async fn post_signal(a: &App, signal: &str) {
    let (status, body) = a
        .post(
            "/events/feedback",
            json!({"sub": SUB, "kind": "movie", "tmdb_id": 555, "signal": signal}),
        )
        .await;
    assert_eq!((status, body), (200, json!({"ok": true})), "{signal}");
}

// recommender/tests/test_feedback_signals.py.
#[tokio::test]
async fn real_signals_are_stored() {
    for signal in ["like", "dislike", "reject", "clicked", "added", "watched"] {
        let a = events_app().await;
        post_signal(&a, signal).await;
        assert_eq!(a.signals(555).await, [signal]);
    }
}

#[tokio::test]
async fn reject_clears_all_opposing_signals() {
    let a = events_app().await;
    for s in ["like", "clicked", "added", "watched"] {
        post_signal(&a, s).await;
    }
    assert_eq!(
        a.signals(555).await,
        ["added", "clicked", "like", "watched"]
    );
    post_signal(&a, "reject").await;
    assert_eq!(a.signals(555).await, ["reject"]);
}

#[tokio::test]
async fn positive_clears_dislike_and_reject() {
    let a = events_app().await;
    for s in ["dislike", "reject", "like"] {
        post_signal(&a, s).await;
    }
    assert_eq!(a.signals(555).await, ["like"]);
}

/// The Python 'shown' signal wrote recently_shown only and had no caller: it
/// is a 422 now, and nothing is written.
#[tokio::test]
async fn shown_signal_is_gone() {
    let a = events_app().await;
    let (status, _) = a
        .post(
            "/events/feedback",
            json!({"sub": SUB, "kind": "movie", "tmdb_id": 555, "signal": "shown"}),
        )
        .await;
    assert_eq!(status, 422);
    assert_eq!(
        (
            a.count("user_feedback").await,
            a.count("recently_shown").await
        ),
        (0, 0)
    );
}

// test_watched_feedback.py: watched is stored and clears an opposing dislike.
#[tokio::test]
async fn watched_is_stored_and_clears_dislike() {
    let a = events_app().await;
    post_signal(&a, "dislike").await;
    assert_eq!(a.signals(555).await, ["dislike"]);
    post_signal(&a, "watched").await;
    assert_eq!(a.signals(555).await, ["watched"]);
    assert_eq!(a.count("rec_outcomes").await, 0);
}

// test_schema_positive_ids.py: every event endpoint 422s a non-positive id
// and writes nothing (library/sync is not ported: no caller).
#[tokio::test]
async fn event_endpoints_422_on_bad_ids_and_write_nothing() {
    let a = events_app().await;
    for bad in [json!(0), json!(-1), json!("42")] {
        let (status, body) = a
            .post(
                "/events/rejection",
                json!({"kind": "movie", "tmdb_id": bad}),
            )
            .await;
        assert_eq!(status, 422, "{body}");
    }
    assert_eq!(a.count("household_rejections").await, 0);
    let item = json!({"tmdb_id": 0, "rank": 0, "score": 0.1, "provenance": "discover", "model_version": "v0"});
    for (path, body) in [
        (
            "/events/feedback",
            json!({"sub": SUB, "kind": "movie", "tmdb_id": 0, "signal": "like"}),
        ),
        (
            "/events/feedback/clear",
            json!({"sub": SUB, "kind": "movie", "tmdb_id": -5}),
        ),
        (
            "/events/shown",
            json!({"sub": SUB, "kind": "movie", "tmdb_ids": [0]}),
        ),
        (
            "/events/impressions",
            json!({"sub": SUB, "kind": "movie", "items": [item]}),
        ),
    ] {
        let (status, got) = a.post(path, body).await;
        assert_eq!(status, 422, "{path}: {got}");
    }
    for t in ["user_feedback", "recently_shown", "rec_log"] {
        assert_eq!(a.count(t).await, 0, "{t}");
    }
}

#[tokio::test]
async fn library_sync_is_not_served() {
    let a = events_app().await;
    let (status, body) = a
        .post(
            "/events/library/sync",
            json!({"kind": "movie", "items": []}),
        )
        .await;
    assert_eq!((status, body), (404, json!({"detail": "Not Found"})));
}

// test_main_principal.py's /health cases.
#[tokio::test]
async fn health_gates_the_internal_fields() {
    let a = app(&[("RECOMMENDER_EVENT_SECRET", &"s".repeat(32))]).await;
    let get = |secret: Option<&str>| {
        let mut req = Request::get("/health");
        if let Some(s) = secret {
            req = req.header("X-Recommender-Secret", s);
        }
        req.body(HttpBody::empty()).unwrap()
    };
    for secret in [None, Some("wrong")] {
        let (status, body) = a.send(get(secret)).await;
        assert_eq!(status, 200);
        assert_eq!(body["ok"], true);
        assert!(body["db_path"].is_null() && body["internal_principal_mode"].is_null());
        assert!(body["tuner"].is_null());
    }
    let (_, body) = a.send(get(Some(&"s".repeat(32)))).await;
    assert_eq!(body["db_path"], "<DB_PATH>");
    assert_eq!(body["internal_principal_mode"], "off");
    assert_eq!(body["tuner"], json!({"status": "never_ran", "at": null}));
}

#[tokio::test]
async fn retention_sweep_keeps_attributed_and_recent_rows() {
    let a = events_app().await;
    sqlx::raw_sql(
        "INSERT INTO rec_log(id, sub, kind, tmdb_id, rank, score, provenance, model_version, ts) VALUES
           (1, 'plex:1', 'movie', 1, 0, 0.5, 'discover', 'v', datetime('now', '-100 days')),
           (2, 'plex:1', 'movie', 2, 0, 0.5, 'discover', 'v', datetime('now', '-100 days')),
           (3, 'plex:1', 'movie', 3, 0, 0.5, 'discover', 'v', datetime('now', '-1 days'));
         INSERT INTO rec_outcomes(rec_id, outcome, ts) VALUES (2, 'added', datetime('now', '-99 days'));
         INSERT INTO recently_shown(sub, kind, tmdb_id, ts) VALUES
           ('plex:1', 'movie', 1, datetime('now', '-31 days')),
           ('plex:1', 'movie', 2, datetime('now', '-29 days'));",
    )
    .execute(&a.pool)
    .await
    .unwrap();
    events::sweep_retention_once(&a.pool, 90).await.unwrap();
    let ids: Vec<i64> = sqlx::query_scalar("SELECT id FROM rec_log ORDER BY id")
        .fetch_all(&a.pool)
        .await
        .unwrap();
    assert_eq!(ids, [2, 3]);
    let shown: Vec<i64> = sqlx::query_scalar("SELECT tmdb_id FROM recently_shown")
        .fetch_all(&a.pool)
        .await
        .unwrap();
    assert_eq!(shown, [2]);
}

/// The suggestion log is kept forever unless someone sets a window.
#[tokio::test]
async fn the_suggestion_log_is_never_pruned_by_default() {
    let a = events_app().await;
    sqlx::raw_sql(
        "INSERT INTO rec_log(id, sub, kind, tmdb_id, rank, score, provenance, model_version, ts) VALUES
           (1, 'plex:1', 'movie', 1, 0, 0.5, 'discover', 'v', datetime('now', '-200 days'));
         INSERT INTO recently_shown(sub, kind, tmdb_id, ts) VALUES
           ('plex:1', 'movie', 1, datetime('now', '-31 days'));",
    )
    .execute(&a.pool)
    .await
    .unwrap();
    let default = Config::from_lookup(|_| None)
        .unwrap()
        .rec_log_retention_days;
    for days in [default, -1] {
        events::sweep_retention_once(&a.pool, days).await.unwrap();
        assert_eq!(a.count("rec_log").await, 1, "{days}");
    }
    assert_eq!(a.count("recently_shown").await, 0);
    events::sweep_retention_once(&a.pool, 90).await.unwrap();
    assert_eq!(a.count("rec_log").await, 0);
}

// ---- Python goldens --------------------------------------------------------

/// Deltas from the Python app the goldens were recorded on, applied to both
/// sides before comparing:
/// - json_invalid: Python's decoder message and character offset are its own;
///   only type, msg and loc[0] are compared.
/// - /events/feedback no longer accepts 'shown', so its literal_error lists
///   one signal fewer.
/// - /metrics/funnel grew per-model_version and per-arm splits, a veto rate
///   and caveats that describe the window; the Python keys (window_days,
///   impressions and the four first rates) are compared and must not move.
fn normalize(path: &str, body: &Value) -> Value {
    let mut body = body.clone();
    if path.starts_with("/metrics/funnel")
        && let Some(o) = body.as_object_mut().filter(|o| o.contains_key("metrics"))
    {
        o.retain(|k, _| ["window_days", "impressions", "metrics"].contains(&k.as_str()));
        if let Some(m) = o["metrics"].as_object_mut() {
            m.remove("veto_rate");
        }
    }
    if let Some(details) = body.get_mut("detail").and_then(Value::as_array_mut) {
        for d in details {
            if d["type"] == "json_invalid" {
                *d = json!({ "type": d["type"], "msg": d["msg"], "loc0": d["loc"][0] });
            }
            if path == "/events/feedback"
                && d["type"] == "literal_error"
                && d["loc"] == json!(["body", "signal"])
            {
                for key in ["msg", "/ctx/expected"] {
                    let slot = if key == "msg" {
                        d.get_mut("msg")
                    } else {
                        d.pointer_mut(key)
                    };
                    if let Some(Value::String(s)) = slot {
                        *s = s.replace("'shown', ", "");
                    }
                }
            }
        }
    }
    body
}

fn golden_bearer(spec: &Value, principal_secret: &str) -> String {
    if let Some(raw) = spec.as_str() {
        return format!("Bearer {raw}");
    }
    let secret = spec["secret"].as_str().unwrap_or(principal_secret);
    let ttl = if spec["expired"] == true { -300 } else { 60 };
    let token = mint_with(
        secret,
        spec["sub"].as_str().unwrap(),
        ttl,
        spec["kid"].as_str().unwrap_or(DEFAULT_KID),
    );
    let scheme = spec["scheme"].as_str().unwrap_or("Bearer");
    let pad = spec["pad"].as_str();
    format!("{scheme}{}{token}{}", pad.unwrap_or(" "), pad.unwrap_or(""))
}

async fn dump(pool: &SqlitePool, sql: &Value) -> Value {
    let mut out = serde_json::Map::new();
    for (table, q) in sql.as_object().unwrap() {
        let text: String = sqlx::query_scalar(sqlx::AssertSqlSafe(q.as_str().unwrap().to_string()))
            .fetch_one(pool)
            .await
            .unwrap();
        out.insert(table.clone(), serde_json::from_str(&text).unwrap());
    }
    Value::Object(out)
}

/// Replays tests/fixtures/http-goldens.json (recorded from the untouched
/// FastAPI app by gen_http_goldens.py): status, body and household tables
/// after every step.
#[tokio::test]
async fn python_goldens() {
    let g: Value =
        serde_json::from_str(include_str!("../../tests/fixtures/http-goldens.json")).unwrap();
    let principal_secret = g["principal_secret"].as_str().unwrap();
    let mut steps_run = 0;
    for sc in g["scenarios"].as_array().unwrap() {
        let name = sc["name"].as_str().unwrap();
        let c = &sc["config"];
        let mut pairs = vec![(
            "RECOMMENDER_INTERNAL_PRINCIPAL_MODE",
            c["mode"].as_str().unwrap(),
        )];
        if let Some(s) = c["event_secret"].as_str() {
            pairs.push(("RECOMMENDER_EVENT_SECRET", s));
        }
        if let Some(s) = c["principal_secret"].as_str() {
            pairs.push(("INTERNAL_PRINCIPAL_SECRET", s));
        }
        let a = app(&pairs).await;
        sqlx::raw_sql(sqlx::AssertSqlSafe(
            g["seed_sql"].as_str().unwrap().to_string(),
        ))
        .execute(&a.pool)
        .await
        .unwrap();
        let mut tables = dump(&a.pool, &g["dump_sql"]).await;
        assert_eq!(tables, g["seed_tables"], "{name}: seed");
        for (i, step) in sc["steps"].as_array().unwrap().iter().enumerate() {
            let expect = &step["expect"];
            let path = step["path"].as_str().unwrap_or("");
            let ctx = format!(
                "{name}#{i} {} {path}",
                step["method"].as_str().unwrap_or("sweep")
            );
            if step["sweep"] == true {
                events::sweep_retention_once(&a.pool, 90).await.unwrap();
            } else {
                let mut req = Request::builder()
                    .method(step["method"].as_str().unwrap())
                    .uri(path);
                for (k, v) in step["headers"].as_object().unwrap() {
                    req = req.header(k.as_str(), v.as_str().unwrap());
                }
                if let Some(spec) = step.get("bearer") {
                    req = req.header("authorization", golden_bearer(spec, principal_secret));
                }
                let body = step["raw"]
                    .as_str()
                    .map_or(HttpBody::empty(), |r| HttpBody::from(r.to_string()));
                let (status, got) = a.send(req.body(body).unwrap()).await;
                assert_eq!(
                    status,
                    expect["status"].as_u64().unwrap() as u16,
                    "{ctx}: {got}"
                );
                assert_eq!(
                    normalize(path, &got),
                    normalize(path, &expect["body"]),
                    "{ctx}"
                );
            }
            if let Some(t) = expect.get("tables") {
                tables = t.clone();
            }
            assert_eq!(dump(&a.pool, &g["dump_sql"]).await, tables, "{ctx}: tables");
            steps_run += 1;
        }
    }
    assert!(steps_run > 200, "{steps_run}");
}

// ---- /score ----------------------------------------------------------------

// test_main_principal.py test_score_enforce_rejects_body_sub_mismatch: /score
// binds the verified principal like the writers do.
#[tokio::test]
async fn score_enforce_rejects_body_sub_mismatch() {
    let a = app(&[
        ("RECOMMENDER_EVENT_SECRET", EVENT),
        ("RECOMMENDER_INTERNAL_PRINCIPAL_MODE", "enforce"),
        ("INTERNAL_PRINCIPAL_SECRET", SECRET),
    ])
    .await;
    let send = |sub: &str| {
        Request::post("/score")
            .header("x-recommender-secret", EVENT)
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {}", mint("plex:1001")))
            .body(HttpBody::from(
                json!({"sub": sub, "kind": "movie", "n": 5}).to_string(),
            ))
            .unwrap()
    };
    let (status, body) = a.send(send("plex:2002")).await;
    assert_eq!(status, 403, "{body}");
    let (status, body) = a.send(send("plex:1001")).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["recipe"], "cold_start_trending");
}

fn splitmix(mut state: u64) -> impl FnMut() -> u64 {
    move || {
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}

/// gen_score_goldens.py's embedding(): every value is k/256, exact in f32.
fn golden_embedding(kind: &str, tmdb_id: u64, cluster: u64) -> Vec<f32> {
    let mut c = splitmix(1000 + cluster);
    let mut r = splitmix(tmdb_id * 2 + u64::from(kind == "tv"));
    (0..crate::db::EMBED_DIM)
        .map(|_| {
            let v = (c() >> 56) as i64 - 128 + 2 * ((r() >> 58) as i64 - 32);
            v as f32 / 256.0
        })
        .collect()
}

pub(crate) async fn seed_score_golden(pool: &SqlitePool, g: &Value) {
    for r in g["catalog"].as_array().unwrap() {
        let (kind, id) = (r["kind"].as_str().unwrap(), r["tmdb_id"].as_i64().unwrap());
        sqlx::query(
            "INSERT INTO titles(tmdb_id, kind, title, year, release_date, overview, poster_path,
                                vote_average, vote_count, popularity, status, adult, fetched_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 0, '2026-01-01')",
        )
        .bind(id)
        .bind(kind)
        .bind(r["title"].as_str())
        .bind(r["year"].as_i64())
        .bind(r["release_date"].as_str())
        .bind(r["overview"].as_str())
        .bind(r["poster_path"].as_str())
        .bind(r["vote_average"].as_f64())
        .bind(r["vote_count"].as_i64())
        .bind(r["popularity"].as_f64())
        .bind(r["status"].as_str())
        .execute(pool)
        .await
        .unwrap();
        for genre in r["genres"].as_array().unwrap() {
            sqlx::query("INSERT INTO title_genres VALUES (?, ?, ?)")
                .bind(id)
                .bind(kind)
                .bind(genre.as_i64())
                .execute(pool)
                .await
                .unwrap();
        }
        let blob = crate::db::serialize_f32(&golden_embedding(
            kind,
            id as u64,
            r["cluster"].as_u64().unwrap(),
        ));
        if r["features"] == true {
            sqlx::query("INSERT INTO title_features VALUES (?, ?, '{}', ?, 384, '2026-01-01')")
                .bind(id)
                .bind(kind)
                .bind(&blob)
                .execute(pool)
                .await
                .unwrap();
        }
        if r["vec"] == true {
            sqlx::query("INSERT INTO title_vec(rowid, kind, embedding) VALUES (?, ?, ?)")
                .bind(crate::db::encode_vec_rowid(kind, id).unwrap())
                .bind(kind)
                .bind(&blob)
                .execute(pool)
                .await
                .unwrap();
        }
    }
    let h = &g["household"];
    let rows = |t: &str| h[t].as_array().unwrap().clone();
    for r in rows("library_items") {
        sqlx::query("INSERT INTO library_items VALUES (?, ?, 'radarr', '2026-01-01')")
            .bind(r[0].as_str())
            .bind(r[1].as_i64())
            .execute(pool)
            .await
            .unwrap();
    }
    for r in rows("user_feedback") {
        sqlx::query("INSERT INTO user_feedback VALUES (?, ?, ?, ?, '2026-01-01')")
            .bind(r[0].as_str())
            .bind(r[1].as_str())
            .bind(r[2].as_i64())
            .bind(r[3].as_str())
            .execute(pool)
            .await
            .unwrap();
    }
    for r in rows("household_rejections") {
        sqlx::query("INSERT INTO household_rejections VALUES (?, ?, '2026-01-01')")
            .bind(r[0].as_str())
            .bind(r[1].as_i64())
            .execute(pool)
            .await
            .unwrap();
    }
    for r in rows("recently_shown") {
        sqlx::query(
            "INSERT INTO recently_shown VALUES (?, ?, ?, strftime('%Y-%m-%dT%H:%M:%f+00:00', 'now', ?))",
        )
        .bind(r[0].as_str())
        .bind(r[1].as_str())
        .bind(r[2].as_i64())
        .bind(format!("-{} minutes", r[3]))
        .execute(pool)
        .await
        .unwrap();
    }
}

/// Replays tests/fixtures/score-goldens.json (recorded from the untouched
/// FastAPI /score by gen_score_goldens.py over a synthetic catalog): item ids
/// and order exactly, scores within 1e-5, every other item field, and the
/// diag block except elapsed_ms (its key must still be there).
#[tokio::test]
async fn score_goldens() {
    let g: Value =
        serde_json::from_str(include_str!("../../tests/fixtures/score-goldens.json")).unwrap();
    let event = g["event_secret"].as_str().unwrap();
    let a = app(&[]).await;
    seed_score_golden(&a.pool, &g).await;
    let mut scored = 0;
    for sc in g["scenarios"].as_array().unwrap() {
        let name = sc["name"].as_str().unwrap();
        sqlx::query("DELETE FROM model_config")
            .execute(&a.pool)
            .await
            .unwrap();
        for r in sc["model_config"].as_array().unwrap() {
            sqlx::query(
                "INSERT INTO model_config(version, recipe, params_json, active, created_at)
                 VALUES (?, ?, ?, ?, '2026-01-01')",
            )
            .bind(r[0].as_str())
            .bind(r[1].as_str())
            .bind(r[2].as_str())
            .bind(r[3].as_i64())
            .execute(&a.pool)
            .await
            .unwrap();
        }
        let c = &sc["config"];
        let threshold = c["cold_start_threshold"].as_i64().unwrap_or(10).to_string();
        let recipe = c["default_recipe"].as_str().unwrap_or("mmr_diverse");
        let cfg = config(&[
            ("RECOMMENDER_DB_PATH", a.db_path.as_str()),
            ("RECOMMENDER_EVENT_SECRET", event),
            ("RECOMMENDER_INTERNAL_PRINCIPAL_MODE", "off"),
            ("RECOMMENDER_COLD_START_THRESHOLD", threshold.as_str()),
            ("RECOMMENDER_DEFAULT_RECIPE", recipe),
        ]);
        let search = Arc::new(crate::search::Service::new(
            a.pool.clone(),
            cfg.model_dir.clone(),
        ));
        let r = router(AppState {
            pool: a.pool.clone(),
            config: Arc::new(cfg),
            caches: Default::default(),
            search,
        });
        let mut req =
            Request::post("/score").header("x-recommender-secret", sc["secret"].as_str().unwrap());
        let body = match sc["raw"].as_str() {
            Some(raw) => {
                req = req.header("content-type", "application/json");
                HttpBody::from(raw.to_string())
            }
            None => HttpBody::empty(),
        };
        let res = r.oneshot(req.body(body).unwrap()).await.unwrap();
        let status = res.status().as_u16();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let got: Value = serde_json::from_slice(&bytes).unwrap();
        let expect = &sc["expect"];
        assert_eq!(
            status as u64,
            expect["status"].as_u64().unwrap(),
            "{name}: {got}"
        );
        let want = &expect["body"];
        if status != 200 {
            assert_eq!(
                normalize("/score", &got),
                normalize("/score", want),
                "{name}"
            );
            continue;
        }
        scored += 1;
        for key in ["model_version", "recipe"] {
            assert_eq!(got[key], want[key], "{name}: {key}");
        }
        let (gi, wi) = (
            got["items"].as_array().unwrap(),
            want["items"].as_array().unwrap(),
        );
        let ids = |v: &Vec<Value>| {
            v.iter()
                .map(|i| i["tmdb_id"].as_i64().unwrap())
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(gi), ids(wi), "{name}: ids");
        for (x, y) in gi.iter().zip(wi) {
            let (sx, sy) = (x["score"].as_f64().unwrap(), y["score"].as_f64().unwrap());
            assert!(
                (sx - sy).abs() <= 1e-5,
                "{name} {}: score {sx} vs {sy}",
                y["tmdb_id"]
            );
            // impression_id is this port's own addition: the response's id.
            assert_eq!(x["impression_id"], got["impression_id"], "{name}");
            let strip = |v: &Value| {
                let mut v = v.clone();
                v.as_object_mut().unwrap().remove("score");
                v.as_object_mut().unwrap().remove("impression_id");
                v
            };
            assert_eq!(strip(x), strip(y), "{name}: item");
        }
        assert!(
            validate::is_impression_id(got["impression_id"].as_str().unwrap()),
            "{name}: impression_id"
        );
        let mut gd = got["diag"].as_object().unwrap().clone();
        let mut wd = want["diag"].as_object().unwrap().clone();
        assert!(
            gd.remove("elapsed_ms").is_some_and(|v| v.is_f64()),
            "{name}: elapsed_ms"
        );
        wd.remove("elapsed_ms");
        assert_eq!(gd, wd, "{name}: diag");
    }
    assert!(scored >= 25, "{scored}");
}

// ---- impression ids, visibility and interleaving -----------------------------

const IMP: &str = "0123456789abcdef0123456789abcdef";
const IMP2: &str = "fedcba9876543210fedcba9876543210";
const OTHER: &str = "plex:777";

impl App {
    async fn get(&self, path: &str) -> (u16, Value) {
        let req = Request::get(path)
            .header("x-recommender-secret", EVENT)
            .body(HttpBody::empty())
            .unwrap();
        self.send(req).await
    }

    /// Log one served pick of tmdb 555 the way the gateway does.
    async fn serve(
        &self,
        sub: &str,
        impression_id: Option<&str>,
        version: &str,
        arm: Option<&str>,
    ) {
        let mut body = json!({"sub": sub, "kind": "movie", "items": [
            {"tmdb_id": 555, "rank": 0, "score": 0.5, "provenance": "personalized",
             "model_version": version}]});
        if let Some(id) = impression_id {
            body["impression_id"] = id.into();
        }
        if let Some(arm) = arm {
            body["items"][0]["arm"] = arm.into();
        }
        assert_eq!(self.post("/events/impressions", body).await.0, 200);
    }

    /// (rec_log.model_version, outcome, via_impression) of every outcome.
    async fn outcomes(&self) -> Vec<(String, String, i64)> {
        sqlx::query_as(
            "SELECT r.model_version, o.outcome, o.via_impression
               FROM rec_outcomes o JOIN rec_log r ON r.id = o.rec_id
               ORDER BY r.id, o.outcome",
        )
        .fetch_all(&self.pool)
        .await
        .unwrap()
    }

    async fn signal(&self, sub: &str, signal: &str, impression_id: Option<&str>) -> (u16, Value) {
        let mut body = json!({"sub": sub, "kind": "movie", "tmdb_id": 555, "signal": signal});
        if let Some(id) = impression_id {
            body["impression_id"] = id.into();
        }
        self.post("/events/feedback", body).await
    }
}

fn outcome(version: &str, outcome: &str, via: i64) -> (String, String, i64) {
    (version.into(), outcome.into(), via)
}

#[tokio::test]
async fn impressions_store_the_id_and_arm_and_old_bodies_still_work() {
    let a = events_app().await;
    a.serve(SUB, None, "v0", None).await;
    a.serve(SUB, Some(IMP), "v1", Some("b")).await;
    type Logged = (String, Option<String>, Option<String>, Option<String>);
    let rows: Vec<Logged> = sqlx::query_as(
        "SELECT model_version, impression_id, arm, seen_at FROM rec_log ORDER BY id",
    )
    .fetch_all(&a.pool)
    .await
    .unwrap();
    assert_eq!(
        rows,
        [
            ("v0".into(), None, None, None),
            ("v1".into(), Some(IMP.into()), Some("b".into()), None),
        ]
    );
}

#[tokio::test]
async fn an_outcome_with_an_impression_id_credits_exactly_that_pick() {
    let a = events_app().await;
    // The same title served twice, by two model versions; last-touch would
    // always pick the newer v2 row.
    a.serve(SUB, Some(IMP), "v1", None).await;
    a.serve(SUB, Some(IMP2), "v2", None).await;

    assert_eq!(a.signal(SUB, "clicked", Some(IMP)).await.0, 200);
    assert_eq!(a.outcomes().await, [outcome("v1", "clicked", 1)]);

    // No id (an old client): the last-touch rule, flagged as such.
    assert_eq!(a.signal(SUB, "added", None).await.0, 200);
    assert_eq!(a.signal(SUB, "clicked", Some(IMP2)).await.0, 200);
    assert_eq!(
        a.outcomes().await,
        [
            outcome("v1", "clicked", 1),
            outcome("v2", "added", 0),
            outcome("v2", "clicked", 1),
        ]
    );

    // An exact match does not expire with the 10-minute last-touch window.
    sqlx::query("UPDATE rec_log SET ts = '2026-01-01T00:00:00.000000+00:00'")
        .execute(&a.pool)
        .await
        .unwrap();
    assert_eq!(a.signal(SUB, "like", Some(IMP)).await.0, 200);
    assert!(a.outcomes().await.contains(&outcome("v1", "liked", 1)));
    // ... while an event without one now finds nothing to credit.
    let before = a.outcomes().await;
    assert_eq!(a.signal(SUB, "clicked", None).await.0, 200);
    assert_eq!(a.outcomes().await, before);
}

#[tokio::test]
async fn an_impression_id_of_another_sub_or_title_falls_back_to_last_touch() {
    let a = events_app().await;
    a.serve(SUB, Some(IMP), "v1", None).await;
    // OTHER never saw IMP: nothing of theirs to credit, and SUB's row is untouched.
    assert_eq!(a.signal(OTHER, "clicked", Some(IMP)).await.0, 200);
    assert_eq!(a.outcomes().await, []);
    // With a recent row of their own, the fallback credits that one.
    a.serve(OTHER, Some(IMP2), "v2", None).await;
    assert_eq!(a.signal(OTHER, "clicked", Some(IMP)).await.0, 200);
    assert_eq!(a.outcomes().await, [outcome("v2", "clicked", 0)]);
    // A well-formed id that names nothing behaves the same.
    let unknown = "a".repeat(32);
    assert_eq!(a.signal(SUB, "added", Some(&unknown)).await.0, 200);
    assert!(a.outcomes().await.contains(&outcome("v1", "added", 0)));
}

#[tokio::test]
async fn impression_ids_are_shape_checked_everywhere() {
    let a = events_app().await;
    a.serve(SUB, Some(IMP), "v1", None).await;
    let upper = IMP.to_uppercase();
    let long = format!("{IMP}0");
    let bad: Vec<Value> = vec![
        json!(""),
        json!("abc"),
        json!(upper),
        json!(long),
        json!(&IMP[1..]),
        json!("0123456789abcdef0123456789abcdeg"),
        json!("0123456789abcdef 123456789abcdef"),
        json!(12345),
        json!(["0123456789abcdef0123456789abcdef"]),
    ];
    for id in &bad {
        for (path, body) in [
            (
                "/events/feedback",
                json!({"sub": SUB, "kind": "movie", "tmdb_id": 555, "signal": "clicked",
                       "impression_id": id}),
            ),
            (
                "/events/impressions",
                json!({"sub": SUB, "kind": "movie", "impression_id": id, "items": [
                    {"tmdb_id": 9, "rank": 0, "score": 0.5, "provenance": "discover",
                     "model_version": "v"}]}),
            ),
            (
                "/events/impressions/seen",
                json!({"sub": SUB, "kind": "movie", "impression_id": id, "tmdb_ids": [555]}),
            ),
        ] {
            let (status, body) = a.post(path, body).await;
            assert_eq!(status, 422, "{path} {id}: {body}");
            assert_eq!(
                body["detail"][0]["loc"],
                json!(["body", "impression_id"]),
                "{path} {id}"
            );
        }
    }
    // Nothing was written by any of them.
    assert_eq!(a.count("rec_log").await, 1);
    assert_eq!(a.count("rec_outcomes").await, 0);
    assert_eq!(a.count("user_feedback").await, 0);
    let seen: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM rec_log WHERE seen_at IS NOT NULL")
        .fetch_one(&a.pool)
        .await
        .unwrap();
    assert_eq!(seen, 0);

    // null is "no id"; a bad arm is refused; seen needs its id.
    let (status, _) = a
        .post(
            "/events/feedback",
            json!({"sub": SUB, "kind": "movie", "tmdb_id": 555, "signal": "clicked",
                   "impression_id": null}),
        )
        .await;
    assert_eq!(status, 200);
    let (status, body) = a
        .post(
            "/events/impressions",
            json!({"sub": SUB, "kind": "movie", "items": [
                {"tmdb_id": 9, "rank": 0, "score": 0.5, "provenance": "discover",
                 "model_version": "v", "arm": "c"}]}),
        )
        .await;
    assert_eq!(status, 422, "{body}");
    let (status, body) = a
        .post(
            "/events/impressions/seen",
            json!({"sub": SUB, "kind": "movie", "tmdb_ids": [555]}),
        )
        .await;
    assert_eq!(status, 422, "{body}");
    assert_eq!(body["detail"][0]["type"], "missing");
}

#[tokio::test]
async fn seen_stamps_the_impressions_own_rows_once() {
    let a = events_app().await;
    a.serve(SUB, Some(IMP), "v1", None).await;
    a.serve(SUB, Some(IMP2), "v2", None).await;
    let seen_at = |pool: SqlitePool| async move {
        sqlx::query_scalar::<_, Option<String>>("SELECT seen_at FROM rec_log ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap()
    };
    let report = |sub: &'static str, id: &'static str, ids: Value| {
        a.post(
            "/events/impressions/seen",
            json!({"sub": sub, "kind": "movie", "impression_id": id, "tmdb_ids": ids}),
        )
    };
    // Someone else's sub, another kind's title, an empty batch: nothing.
    assert_eq!(
        report(OTHER, IMP, json!([555])).await,
        (200, json!({"count": 0}))
    );
    assert_eq!(
        report(SUB, IMP, json!([556])).await,
        (200, json!({"count": 0}))
    );
    assert_eq!(
        report(SUB, IMP, json!([])).await,
        (200, json!({"count": 0}))
    );
    assert_eq!(seen_at(a.pool.clone()).await, [None, None]);

    assert_eq!(
        report(SUB, IMP, json!([555, 556])).await,
        (200, json!({"count": 1}))
    );
    let first = seen_at(a.pool.clone()).await;
    assert!(first[0].is_some() && first[1].is_none(), "{first:?}");
    // A repeat keeps the first time.
    assert_eq!(
        report(SUB, IMP, json!([555])).await,
        (200, json!({"count": 0}))
    );
    assert_eq!(seen_at(a.pool.clone()).await, first);

    let (status, body) = report(SUB, IMP, json!([0])).await;
    assert_eq!(status, 422, "{body}");
}

#[tokio::test]
async fn funnel_splits_by_model_version_over_seen_impressions() {
    let a = events_app().await;
    // v1: two picks of one impression, one seen and clicked. v2: one pick
    // logged by an old gateway (no id), added by last-touch.
    let (status, _) = a
        .post(
            "/events/impressions",
            json!({"sub": SUB, "kind": "movie", "impression_id": IMP, "items": [
                {"tmdb_id": 555, "rank": 0, "score": 0.5, "provenance": "personalized",
                 "model_version": "v1"},
                {"tmdb_id": 556, "rank": 1, "score": 0.4, "provenance": "personalized",
                 "model_version": "v1"}]}),
        )
        .await;
    assert_eq!(status, 200);
    let (status, _) = a
        .post(
            "/events/impressions",
            json!({"sub": SUB, "kind": "movie", "items": [
                {"tmdb_id": 700, "rank": 0, "score": 0.5, "provenance": "discover",
                 "model_version": "v2"}]}),
        )
        .await;
    assert_eq!(status, 200);
    a.post(
        "/events/impressions/seen",
        json!({"sub": SUB, "kind": "movie", "impression_id": IMP, "tmdb_ids": [555]}),
    )
    .await;
    assert_eq!(a.signal(SUB, "clicked", Some(IMP)).await.0, 200);
    a.post(
        "/events/feedback",
        json!({"sub": SUB, "kind": "movie", "tmdb_id": 700, "signal": "added"}),
    )
    .await;

    let (status, f) = a.get("/metrics/funnel?window_days=7").await;
    assert_eq!(status, 200, "{f}");
    assert_eq!(
        (f["impressions"].as_i64(), f["seen"].as_i64()),
        (Some(3), Some(1))
    );
    let v = f["by_model_version"].as_array().unwrap();
    assert_eq!(v.len(), 2);
    assert_eq!(v[0]["model_version"], "v1");
    assert_eq!(v[0]["denominator"], "seen");
    assert_eq!(
        (v[0]["served"].as_i64(), v[0]["impressions"].as_i64()),
        (Some(2), Some(1))
    );
    assert_eq!(v[0]["metrics"]["click_rate"]["n"], 1);
    assert_eq!(v[0]["metrics"]["click_rate"]["d"], 1);
    assert_eq!(v[0]["legacy_attributed_outcomes"], 0);
    assert_eq!(v[1]["model_version"], "v2");
    assert_eq!(v[1]["denominator"], "served");
    assert_eq!(v[1]["metrics"]["added_rate"]["n"], 1);
    assert_eq!(v[1]["legacy_rows"], 1);
    assert_eq!(v[1]["legacy_attributed_outcomes"], 1);
    assert_eq!(
        f["attribution"],
        json!({"outcomes": 2, "by_impression_id": 1, "legacy_last_touch": 1,
               "rows_without_impression_id": 1})
    );
    assert_eq!(f["by_arm"], json!([]));
    assert_eq!(f["arm_comparison"], Value::Null);
}

/// The synthetic catalog of the /score goldens and one of its request bodies.
async fn scored_app() -> (App, Value) {
    let g: Value =
        serde_json::from_str(include_str!("../../tests/fixtures/score-goldens.json")).unwrap();
    let a = events_app().await;
    seed_score_golden(&a.pool, &g).await;
    let sc = g["scenarios"]
        .as_array()
        .unwrap()
        .iter()
        .find(|sc| sc["name"] == "mmr_default_movie")
        .unwrap();
    let body = serde_json::from_str(sc["raw"].as_str().unwrap()).unwrap();
    (a, body)
}

fn ids_of(items: &Value) -> Vec<i64> {
    items
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["tmdb_id"].as_i64().unwrap())
        .collect()
}

#[tokio::test]
async fn score_mints_one_impression_id_per_response() {
    let (a, body) = scored_app().await;
    let (status, first) = a.post("/score", body.clone()).await;
    assert_eq!(status, 200, "{first}");
    let id = first["impression_id"].as_str().unwrap();
    assert!(validate::is_impression_id(id), "{id}");
    let items = first["items"].as_array().unwrap();
    assert_eq!(items.len(), 20);
    for it in items {
        assert_eq!(it["impression_id"], id);
        // One ranker: no arm, and the version stays at the top level.
        assert!(it.get("arm").is_none() && it.get("model_version").is_none());
    }
    assert!(first["diag"].get("interleave").is_none());
    let (_, second) = a.post("/score", body).await;
    assert_ne!(second["impression_id"], first["impression_id"]);
    assert_eq!(ids_of(&second["items"]), ids_of(&first["items"]));
}

// /score is how the tuner learns the household's lists; the picks do not
// depend on the date it now accepts.
#[tokio::test]
async fn score_keeps_the_lists_for_the_tuner() {
    let (a, mut body) = scored_app().await;
    let (_, plain) = a.post("/score", body.clone()).await;
    let library = body["library"].as_array_mut().unwrap();
    for item in library.iter_mut() {
        item["added"] = json!("2030-01-02T03:04:05Z");
    }
    let id = library[0]["tmdb_id"].as_i64().unwrap();
    let sub = body["sub"].as_str().unwrap().to_string();
    let (status, dated) = a.post("/score", body).await;
    assert_eq!(status, 200, "{dated}");
    assert_eq!(ids_of(&dated["items"]), ids_of(&plain["items"]));
    // Written beside the request, not on it.
    for _ in 0..200 {
        if let Some(h) = crate::household::load(&a.pool, &sub).await.unwrap() {
            let mut rows = h.library["movie"].as_array().unwrap().iter();
            if rows.any(|r| r["tmdbId"] == id && r["added"] == "2030-01-02T03:04:05Z") {
                return;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("the library was not kept");
}

#[tokio::test]
async fn a_flagged_challenger_shares_the_strip_and_nothing_else_does() {
    let (a, body) = scored_app().await;
    sqlx::raw_sql(
        "INSERT INTO model_config(version, recipe, params_json, active, created_at) VALUES
           ('v-a', 'baseline_cosine', '{}', 1, '2026-01-01'),
           ('v-b', 'mmr_diverse', '{\"mmr_lambda\": 0.3}', 0, '2026-01-01')",
    )
    .execute(&a.pool)
    .await
    .unwrap();
    // An inactive config is not a challenger until someone flags it.
    let (_, alone) = a.post("/score", body.clone()).await;
    assert_eq!(alone["model_version"], "v-a");
    assert!(alone["diag"].get("interleave").is_none());
    assert!(alone["items"][0].get("arm").is_none());
    let a_ranking = ids_of(&alone["items"]);

    sqlx::query("UPDATE model_config SET challenger = 1 WHERE version = 'v-b'")
        .execute(&a.pool)
        .await
        .unwrap();
    let (status, both) = a.post("/score", body.clone()).await;
    assert_eq!(status, 200, "{both}");
    // The active config is still the active config.
    assert_eq!(
        (&both["model_version"], &both["recipe"]),
        (&json!("v-a"), &json!("baseline_cosine"))
    );
    let items = both["items"].as_array().unwrap();
    assert_eq!(items.len(), 20);
    let ids = ids_of(&both["items"]);
    let unique: std::collections::HashSet<i64> = ids.iter().copied().collect();
    assert_eq!(unique.len(), ids.len(), "no title twice");
    let of = |arm: &str| -> Vec<i64> {
        items
            .iter()
            .filter(|i| i["arm"] == arm)
            .map(|i| i["tmdb_id"].as_i64().unwrap())
            .collect()
    };
    let (picks_a, picks_b) = (of("a"), of("b"));
    assert_eq!(picks_a.len() + picks_b.len(), 20);
    assert!(
        picks_a.len().abs_diff(picks_b.len()) <= 1,
        "{picks_a:?} {picks_b:?}"
    );
    for it in items {
        assert_eq!(it["impression_id"], both["impression_id"]);
        let version = if it["arm"] == "a" { "v-a" } else { "v-b" };
        assert_eq!(it["model_version"], version);
    }
    // Arm a's picks are the active ranking's, in its order.
    let mut rest = a_ranking.iter();
    for id in &picks_a {
        assert!(
            rest.any(|r| r == id),
            "{id} out of the active ranking's order"
        );
    }
    assert_eq!(
        both["diag"]["interleave"],
        json!({"challenger_version": "v-b", "challenger_recipe": "mmr_diverse",
               "a": picks_a.len(), "b": picks_b.len()})
    );

    // A challenger that cannot score never costs the household its strip.
    sqlx::query("UPDATE model_config SET recipe = 'nope' WHERE version = 'v-b'")
        .execute(&a.pool)
        .await
        .unwrap();
    let (status, fallback) = a.post("/score", body).await;
    assert_eq!(status, 200);
    assert_eq!(ids_of(&fallback["items"]), a_ranking);
    assert!(fallback["items"][0].get("arm").is_none());
}

#[tokio::test]
async fn a_cold_start_household_is_never_interleaved() {
    let (a, _) = scored_app().await;
    sqlx::raw_sql(
        "INSERT INTO model_config(version, recipe, params_json, active, challenger, created_at)
           VALUES ('v-a', 'baseline_cosine', '{}', 1, 0, '2026-01-01'),
                  ('v-b', 'mmr_diverse', '{}', 0, 1, '2026-01-01')",
    )
    .execute(&a.pool)
    .await
    .unwrap();
    let (status, body) = a
        .post(
            "/score",
            json!({"sub": "google:12345", "kind": "movie", "n": 20, "library": [],
                   "feedback": [], "household_rejections": []}),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["recipe"], "cold_start_trending");
    assert!(body["diag"].get("interleave").is_none());
    assert!(body["items"][0].get("arm").is_none());
    assert!(validate::is_impression_id(
        body["impression_id"].as_str().unwrap()
    ));
}
