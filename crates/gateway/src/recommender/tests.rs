//! Carried over from recommender.test.ts, recommenderCaller.test.ts,
//! recommenderEvents.test.ts and recommenderEvents.local.test.ts, against a
//! local fake sidecar.

use std::collections::HashMap;

use emerald_contracts::internal_principal::{DEFAULT_KID, InternalClaims, decrypt};
use serde_json::json;

use super::*;
use crate::testutil::*;

struct T {
    _dir: tempfile::TempDir,
    st: AppState,
    app: Router,
    rec: FakeRecommender,
}

async fn setup(local: bool) -> T {
    let rec = FakeRecommender::start().await;
    let dir = tempfile::tempdir().unwrap();
    let mut env = vec![
        ("RECOMMENDER_URL", rec.url.as_str()),
        ("RECOMMENDER_EVENT_SECRET", "rec-secret"),
    ];
    if local {
        env.push(("USE_LOCAL_RECOMMENDER", "1"));
    }
    let st = user_state(&dir, &env).await;
    let app = crate::router(st.clone());
    T {
        _dir: dir,
        st,
        app,
        rec,
    }
}

fn open(st: &AppState, token: &str) -> InternalClaims {
    let secret = st.config.auth.internal_principal_secret.as_deref().unwrap();
    let key = emerald_contracts::hkdf::derive_key(
        secret.as_bytes(),
        emerald_contracts::hkdf::INFO_INTERNAL_PRINCIPAL,
    );
    decrypt(&HashMap::from([(DEFAULT_KID.to_string(), key)]), token).unwrap()
}

async fn caller(st: &AppState, sub: &str, role: &str) -> Caller {
    add_member(st, sub, "u", role).await;
    let principal = auth::Principal {
        session: auth::session::Session {
            sub: sub.into(),
            username: "u".into(),
            role: auth::Role::parse(role).unwrap(),
            auth_mode: auth::AuthMode::parse(sub.split(':').next().unwrap()).unwrap(),
            plex_auth_token: None,
        },
        device: None,
        login_id: None,
    };
    Caller {
        principal,
        req_id: Some("req-42".into()),
    }
}

// --- the client ----------------------------------------------------------------------

#[tokio::test]
async fn score_posts_the_request_and_returns_the_body() {
    let t = setup(true).await;
    let req = json!({ "sub": ALICE, "kind": "movie", "n": 10, "exclude_recently_shown": true,
                      "library": [{ "tmdb_id": 550, "title": "Fight Club" }], "household_rejections": [9] });
    let out: Value = score_once(&t.st, &req, None).await.unwrap();
    assert_eq!(out, json!({}));
    let calls = t.rec.settle().await;
    assert_eq!(calls.len(), 1);
    assert_eq!(
        (calls[0].method.as_str(), calls[0].path.as_str()),
        ("POST", "/score")
    );
    assert_eq!(calls[0].body, req);
    assert_eq!(calls[0].secret.as_deref(), Some("rec-secret"));
    assert!(calls[0].bearer.is_none(), "no caller, no principal");
}

#[tokio::test]
async fn score_errors_carry_the_status_and_a_bounded_body() {
    let t = setup(true).await;
    t.rec.fail("/score", 503, "boom");
    let e = score_once::<Value>(&t.st, &json!({}), None)
        .await
        .unwrap_err();
    assert_eq!(e.status, Some(503));
    assert!(
        e.message.contains("recommender /score 503") && e.message.contains("boom"),
        "{}",
        e.message
    );

    t.rec.fail("/score", 500, &"x".repeat(1000));
    let e = score_once::<Value>(&t.st, &json!({}), None)
        .await
        .unwrap_err();
    assert!(e.message.len() < 300);

    let dead = tempfile::tempdir().unwrap();
    let st = user_state(&dead, &[("RECOMMENDER_URL", "http://127.0.0.1:1")]).await;
    let e = score_once::<Value>(&st, &json!({}), None)
        .await
        .unwrap_err();
    assert_eq!(e.status, None, "never reached: {}", e.message);
}

#[tokio::test]
async fn mirrors_post_their_bodies_and_swallow_failures() {
    let t = setup(true).await;
    let c = caller(&t.st, ALICE, "user").await;
    post_feedback(&t.st, "u-1", Kind::Movie, 7, "like", None, Some(&c));
    post_rejection(&t.st, Kind::Tv, 42, None);
    post_shown(&t.st, ALICE, Kind::Movie, &[1, 2, 3], None);
    post_shown(&t.st, ALICE, Kind::Tv, &[], None);
    let item = Impression {
        tmdb_id: 1,
        rank: 1,
        score: 0.9,
        provenance: "personalized".into(),
        model_version: "v1".into(),
        arm: None,
    };
    post_impressions(
        &t.st,
        ALICE,
        Kind::Movie,
        std::slice::from_ref(&item),
        None,
        None,
    );
    post_impressions(&t.st, ALICE, Kind::Tv, &[], None, None);
    let mut calls: Vec<(String, Value)> = t
        .rec
        .settle()
        .await
        .into_iter()
        .map(|c| (c.path, c.body))
        .collect();
    calls.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        calls,
        vec![
            (
                "/events/feedback".into(),
                json!({ "sub": "u-1", "kind": "movie", "tmdb_id": 7, "signal": "like" })
            ),
            (
                "/events/impressions".into(),
                json!({ "sub": ALICE, "kind": "movie", "items": [
                { "tmdb_id": 1, "rank": 1, "score": 0.9, "provenance": "personalized", "model_version": "v1" }] })
            ),
            (
                "/events/rejection".into(),
                json!({ "kind": "tv", "tmdb_id": 42 })
            ),
            (
                "/events/shown".into(),
                json!({ "sub": ALICE, "kind": "movie", "tmdb_ids": [1, 2, 3] })
            ),
        ]
    );

    // A refusing or unreachable sidecar never reaches the caller; it is logged.
    capture_logs();
    t.rec.fail("/events/feedback", 500, "nope");
    mirror(
        &t.st,
        "/events/feedback",
        json!({}),
        "recommender.postFeedback",
        None,
    )
    .await;
    let dead = tempfile::tempdir().unwrap();
    let st = user_state(&dead, &[("RECOMMENDER_URL", "http://127.0.0.1:1")]).await;
    mirror(
        &st,
        "/events/rejection",
        json!({}),
        "recommender.postRejection",
        None,
    )
    .await;
    let logs = logs();
    assert!(
        logs.contains("mirror POST failed") && logs.contains("status=500"),
        "{logs}"
    );
    assert!(logs.contains("status=504"), "{logs}");
}

const IMP: &str = "0123456789abcdef0123456789abcdef";

#[test]
fn impression_ids_are_shape_checked() {
    assert!(is_impression_id(IMP));
    for bad in [
        "",
        "abc",
        "0123456789ABCDEF0123456789ABCDEF",
        "0123456789abcdef0123456789abcde",
        "0123456789abcdef0123456789abcdef0",
        "0123456789abcdef0123456789abcdeg",
        "0123456789abcdef 123456789abcdef",
    ] {
        assert!(!is_impression_id(bad), "{bad:?}");
    }
    assert_eq!(impression_id_field(None), Ok(None));
    assert_eq!(impression_id_field(Some(&Value::Null)), Ok(None));
    assert_eq!(impression_id_field(Some(&json!(IMP))), Ok(Some(IMP.into())));
    for bad in [json!("nope"), json!(7), json!([IMP]), json!({ "id": IMP })] {
        assert_eq!(
            impression_id_field(Some(&bad)),
            Err(BadImpressionId),
            "{bad}"
        );
    }

    // An add body gives its id up whether or not the id is any good.
    let mut body = json!({ "tmdbId": 5, "impressionId": IMP });
    assert_eq!(take_impression_id(&mut body), Some(IMP.into()));
    assert_eq!(body, json!({ "tmdbId": 5 }));
    let mut body = json!({ "tmdbId": 5, "impressionId": "<script>" });
    assert_eq!(take_impression_id(&mut body), None);
    assert_eq!(body, json!({ "tmdbId": 5 }));
    assert_eq!(take_impression_id(&mut json!([1])), None);
    assert_eq!(
        added_event(ALICE, Kind::Tv, &json!(9), None),
        json!({ "sub": ALICE, "kind": "tv", "tmdb_id": 9, "signal": "added" })
    );
    assert_eq!(
        added_event(ALICE, Kind::Tv, &json!(9), Some(IMP))["impression_id"],
        IMP
    );
}

#[tokio::test]
async fn mirrors_carry_the_impression_id_when_there_is_one() {
    let t = setup(true).await;
    post_feedback(&t.st, ALICE, Kind::Movie, 7, "added", Some(IMP), None);
    let item = Impression {
        tmdb_id: 7,
        rank: 0,
        score: 0.5,
        provenance: "discover".into(),
        model_version: "v2".into(),
        arm: Some("b".into()),
    };
    post_impressions(&t.st, ALICE, Kind::Movie, &[item], Some(IMP), None);
    post_seen(&t.st, ALICE, Kind::Tv, IMP, &[3, 4], None);
    post_seen(&t.st, ALICE, Kind::Tv, IMP, &[], None);
    let mut calls: Vec<(String, Value)> = t
        .rec
        .settle()
        .await
        .into_iter()
        .map(|c| (c.path, c.body))
        .collect();
    calls.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        calls,
        vec![
            (
                "/events/feedback".into(),
                json!({ "sub": ALICE, "kind": "movie", "tmdb_id": 7, "signal": "added", "impression_id": IMP })
            ),
            (
                "/events/impressions".into(),
                json!({ "sub": ALICE, "kind": "movie", "impression_id": IMP, "items": [
                { "tmdb_id": 7, "rank": 0, "score": 0.5, "provenance": "discover", "model_version": "v2", "arm": "b" }] })
            ),
            (
                "/events/impressions/seen".into(),
                json!({ "sub": ALICE, "kind": "tv", "impression_id": IMP, "tmdb_ids": [3, 4] })
            ),
        ]
    );
}

#[tokio::test]
async fn the_principal_names_the_caller_and_the_server() {
    let t = setup(true).await;
    let c = caller(&t.st, ALICE, "admin").await;
    post_rejection(&t.st, Kind::Movie, 1, Some(&c));
    post_rejection(&t.st, Kind::Movie, 2, Some(&c));
    let calls = t.rec.settle().await;
    let server_id = auth::ensure_server_id(&t.st.auth.pool).await.unwrap();
    for call in &calls {
        let claims = open(&t.st, call.bearer.as_deref().unwrap());
        assert_eq!(
            (
                claims.sub.as_str(),
                claims.role.as_str(),
                claims.auth_mode.as_str(),
                claims.req_id.as_str()
            ),
            (ALICE, "admin", "apple", "req-42")
        );
        assert_eq!(claims.server_id, server_id);
    }
    assert_eq!(t.st.server_id.get(), Some(&server_id), "memoized");
}

#[tokio::test]
async fn a_server_id_failure_degrades_to_no_bearer_and_retries() {
    let t = setup(true).await;
    let c = caller(&t.st, ALICE, "user").await;
    sqlx::query("DROP TABLE server_state")
        .execute(&t.st.auth.pool)
        .await
        .unwrap();
    post_rejection(&t.st, Kind::Movie, 1, Some(&c));
    let calls = t.rec.settle().await;
    assert!(calls[0].bearer.is_none());
    assert_eq!(calls[0].secret.as_deref(), Some("rec-secret"));
    sqlx::query(
        "CREATE TABLE server_state (key TEXT PRIMARY KEY, value TEXT NOT NULL, ts TEXT NOT NULL)",
    )
    .execute(&t.st.auth.pool)
    .await
    .unwrap();
    post_rejection(&t.st, Kind::Movie, 1, Some(&c));
    assert!(t.rec.settle().await[0].bearer.is_some(), "recovered");
}

#[test]
fn windows_clamp() {
    assert_eq!(clamp_window(30.0), 30);
    assert_eq!(clamp_window(0.0), 1);
    assert_eq!(clamp_window(1000.0), 365);
    assert_eq!(clamp_window(7.9), 7);
    assert_eq!(clamp_window(f64::NAN), 30);
}

// --- /api/recommender/event ------------------------------------------------------------

async fn click(t: &T, cookie: Option<&str>, body: Value) -> Reply {
    send(
        &t.app,
        json_req("POST", "/api/recommender/event", cookie, Some(&body)),
    )
    .await
}

#[tokio::test]
async fn event_validation() {
    let t = setup(false).await;
    assert_eq!(
        click(
            &t,
            None,
            json!({ "kind": "movie", "tmdbId": 1, "signal": "clicked" })
        )
        .await
        .status,
        401
    );
    let c = member(&t.st, ALICE, "guest", "user").await;
    for (body, code) in [
        (
            json!({ "kind": "audio", "tmdbId": 1, "signal": "clicked" }),
            "invalid_kind",
        ),
        (
            json!({ "kind": "movie", "tmdbId": 1.5, "signal": "clicked" }),
            "invalid_tmdbId",
        ),
        (
            json!({ "kind": "movie", "tmdbId": 0, "signal": "clicked" }),
            "invalid_tmdbId",
        ),
        (
            json!({ "kind": "movie", "tmdbId": -42, "signal": "clicked" }),
            "invalid_tmdbId",
        ),
        (
            json!({ "kind": "movie", "tmdbId": "123", "signal": "clicked" }),
            "invalid_tmdbId",
        ),
        (
            json!({ "kind": "movie", "tmdbId": null, "signal": "clicked" }),
            "invalid_tmdbId",
        ),
        (
            json!({ "kind": "movie", "tmdbId": 1, "signal": "like" }),
            "invalid_signal",
        ),
        (json!(false), "invalid_body"),
    ] {
        let r = click(&t, Some(&c), body.clone()).await;
        assert_eq!(
            (r.status.as_u16(), r.body),
            (400, format!(r#"{{"error":"{code}"}}"#)),
            "{body}"
        );
    }
    let r = send(
        &t.app,
        axum::http::Request::post("/api/recommender/event")
            .header("cookie", &c)
            .body(Body::from("not json"))
            .unwrap(),
    )
    .await;
    assert_eq!(r.body, r#"{"error":"invalid_body"}"#);
}

#[tokio::test]
async fn event_mirrors_a_click_only_with_the_local_recommender() {
    let off = setup(false).await;
    let c = member(&off.st, ALICE, "guest", "user").await;
    let body = json!({ "kind": "movie", "tmdbId": 12345, "signal": "clicked" });
    let r = click(&off, Some(&c), body.clone()).await;
    assert_eq!(
        (r.status.as_u16(), r.body.as_str()),
        (200, r#"{"ok":true}"#)
    );
    assert!(off.rec.settle().await.is_empty());

    let on = setup(true).await;
    let c = member(&on.st, ALICE, "guest", "user").await;
    assert_eq!(click(&on, Some(&c), body).await.status, 200);
    let calls = on.rec.settle().await;
    assert_eq!(calls.len(), 1);
    assert_eq!(
        (calls[0].method.as_str(), calls[0].path.as_str()),
        ("POST", "/events/feedback")
    );
    assert_eq!(
        calls[0].body,
        json!({ "sub": ALICE, "kind": "movie", "tmdb_id": 12345, "signal": "clicked" })
    );

    // Validation runs before the gate.
    click(
        &on,
        Some(&c),
        json!({ "kind": "movie", "tmdbId": 1.5, "signal": "clicked" }),
    )
    .await;
    assert!(on.rec.settle().await.is_empty());
}

// --- /api/recommender/metrics ------------------------------------------------------------

#[tokio::test]
async fn metrics_is_admin_only_and_adds_the_tonight_share_to_the_funnel() {
    let off = setup(false).await;
    assert_eq!(
        send(
            &off.app,
            json_req("GET", "/api/recommender/metrics", None, None)
        )
        .await
        .status,
        401
    );
    let user = member(&off.st, ALICE, "guest", "user").await;
    assert_eq!(
        send(
            &off.app,
            json_req("GET", "/api/recommender/metrics", Some(&user), None)
        )
        .await
        .status,
        403
    );
    let admin = member(&off.st, ADMIN, "admin", "admin").await;
    let r = send(
        &off.app,
        json_req("GET", "/api/recommender/metrics", Some(&admin), None),
    )
    .await;
    assert_eq!(
        (r.status.as_u16(), r.body.as_str()),
        (503, r#"{"error":"recommender_disabled"}"#)
    );

    let t = setup(true).await;
    let admin = member(&t.st, ADMIN, "admin", "admin").await;
    for (query, wd) in [
        ("", 30),
        ("?windowDays=7.9", 7),
        ("?windowDays=1000", 365),
        ("?windowDays=abc", 30),
        ("?windowDays=", 1),
    ] {
        let r = send(
            &t.app,
            json_req(
                "GET",
                &format!("/api/recommender/metrics{query}"),
                Some(&admin),
                None,
            ),
        )
        .await;
        assert_eq!(r.status, 200, "{query}");
        assert_eq!(
            r.body,
            format!(
                r#"{{"window_days":{wd},"impressions":10,"rates":{{"added":0.25,"clicked":0.5}},"tonight":{{"window_days":{wd},"evening_sessions":0,"started_from_row":0,"share":null,"lo":null,"hi":null}}}}"#
            )
        );
        assert_eq!(r.headers["content-type"], "application/json");
    }
    let calls = t.rec.settle().await;
    assert_eq!(calls[0].path, "/metrics/funnel?window_days=30");
    assert_eq!(calls[0].method, "GET");
    assert_eq!(
        open(&t.st, calls[0].bearer.as_deref().unwrap()).role,
        "admin"
    );

    t.rec.fail("/metrics/funnel", 500, "boom");
    let r = send(
        &t.app,
        json_req("GET", "/api/recommender/metrics", Some(&admin), None),
    )
    .await;
    assert_eq!(
        (r.status.as_u16(), r.body.as_str()),
        (
            502,
            r#"{"error":"metrics_unavailable","detail":"funnel metrics 500: boom"}"#
        )
    );
}

#[tokio::test]
async fn a_click_forwards_its_impression_id_and_refuses_a_malformed_one() {
    let t = setup(true).await;
    let c = member(&t.st, ALICE, "guest", "user").await;
    let click_with = |id: Value| json!({ "kind": "movie", "tmdbId": 12345, "signal": "clicked", "impressionId": id });
    assert_eq!(
        click(&t, Some(&c), click_with(json!(IMP))).await.status,
        200
    );
    // null is an old client's "none".
    assert_eq!(
        click(&t, Some(&c), click_with(Value::Null)).await.status,
        200
    );
    let bodies: Vec<Value> = t.rec.settle().await.into_iter().map(|c| c.body).collect();
    assert_eq!(
        bodies,
        vec![
            json!({ "sub": ALICE, "kind": "movie", "tmdb_id": 12345, "signal": "clicked", "impression_id": IMP }),
            json!({ "sub": ALICE, "kind": "movie", "tmdb_id": 12345, "signal": "clicked" }),
        ]
    );
    for bad in [
        json!("abc"),
        json!(IMP.to_uppercase()),
        json!(5),
        json!({ "$ne": 1 }),
    ] {
        let r = click(&t, Some(&c), click_with(bad.clone())).await;
        assert_eq!(
            (r.status.as_u16(), r.body.as_str()),
            (400, r#"{"error":"invalid_impressionId"}"#),
            "{bad}"
        );
    }
    assert!(t.rec.settle().await.is_empty());
}

// --- /api/recommender/seen ---------------------------------------------------------------

async fn seen_req(t: &T, cookie: Option<&str>, body: Value) -> Reply {
    send(
        &t.app,
        json_req("POST", "/api/recommender/seen", cookie, Some(&body)),
    )
    .await
}

#[tokio::test]
async fn seen_validation() {
    let t = setup(true).await;
    let ok_body = json!({ "kind": "movie", "impressionId": IMP, "tmdbIds": [1] });
    assert_eq!(seen_req(&t, None, ok_body.clone()).await.status, 401);
    let c = member(&t.st, ALICE, "guest", "user").await;
    let too_many: Vec<u64> = (1..=201).collect();
    for (body, code) in [
        (json!(false), "invalid_body"),
        (
            json!({ "kind": "audio", "impressionId": IMP, "tmdbIds": [1] }),
            "invalid_kind",
        ),
        (
            json!({ "kind": "movie", "tmdbIds": [1] }),
            "invalid_impressionId",
        ),
        (
            json!({ "kind": "movie", "impressionId": null, "tmdbIds": [1] }),
            "invalid_impressionId",
        ),
        (
            json!({ "kind": "movie", "impressionId": "0123", "tmdbIds": [1] }),
            "invalid_impressionId",
        ),
        (
            json!({ "kind": "movie", "impressionId": IMP }),
            "invalid_tmdbIds",
        ),
        (
            json!({ "kind": "movie", "impressionId": IMP, "tmdbIds": "1" }),
            "invalid_tmdbIds",
        ),
        (
            json!({ "kind": "movie", "impressionId": IMP, "tmdbIds": [1, 0] }),
            "invalid_tmdbIds",
        ),
        (
            json!({ "kind": "movie", "impressionId": IMP, "tmdbIds": [1, 2.5] }),
            "invalid_tmdbIds",
        ),
        (
            json!({ "kind": "movie", "impressionId": IMP, "tmdbIds": [1, "2"] }),
            "invalid_tmdbIds",
        ),
        (
            json!({ "kind": "movie", "impressionId": IMP, "tmdbIds": too_many }),
            "invalid_tmdbIds",
        ),
    ] {
        let r = seen_req(&t, Some(&c), body.clone()).await;
        assert_eq!(
            (r.status.as_u16(), r.body),
            (400, format!(r#"{{"error":"{code}"}}"#)),
            "{body}"
        );
    }
    assert!(
        t.rec.settle().await.is_empty(),
        "nothing invalid is mirrored"
    );
}

#[tokio::test]
async fn seen_mirrors_the_members_own_report_only_with_the_local_recommender() {
    let body = json!({ "kind": "tv", "impressionId": IMP, "tmdbIds": [9, 3, 9] });
    let off = setup(false).await;
    let c = member(&off.st, ALICE, "guest", "user").await;
    let r = seen_req(&off, Some(&c), body.clone()).await;
    assert_eq!(
        (r.status.as_u16(), r.body.as_str()),
        (200, r#"{"ok":true}"#)
    );
    assert!(off.rec.settle().await.is_empty());

    let on = setup(true).await;
    let c = member(&on.st, ALICE, "guest", "user").await;
    assert_eq!(seen_req(&on, Some(&c), body).await.status, 200);
    // An empty batch is a no-op, not an error.
    let none = json!({ "kind": "tv", "impressionId": IMP, "tmdbIds": [] });
    assert_eq!(seen_req(&on, Some(&c), none).await.status, 200);
    let calls = on.rec.settle().await;
    assert_eq!(calls.len(), 1);
    assert_eq!(
        (calls[0].method.as_str(), calls[0].path.as_str()),
        ("POST", "/events/impressions/seen")
    );
    // The sub is the session's, never the body's; ids are deduped.
    assert_eq!(
        calls[0].body,
        json!({ "sub": ALICE, "kind": "tv", "impression_id": IMP, "tmdb_ids": [3, 9] })
    );
    assert_eq!(open(&on.st, calls[0].bearer.as_deref().unwrap()).sub, ALICE);
}
