//! The route against a media.db and one local fake standing in for media-core,
//! Radarr and Sonarr.

use sqlx::ConnectOptions;
use sqlx::sqlite::SqliteConnectOptions;

use super::*;
use crate::proxy::fake::{Call, Fake, Route};
use crate::testutil::*;

struct T {
    _dir: tempfile::TempDir,
    st: AppState,
    app: Router,
    fake: Fake,
}

const SECRET: &str = "gateway-test-internal-secret-0123456789ab";

async fn setup_with(extra: &[(&str, &str)]) -> T {
    let fake = Fake::start(SECRET).await;
    let dir = tempfile::tempdir().unwrap();
    let media = dir.path().join("media.db");
    let mut c = SqliteConnectOptions::new()
        .filename(&media)
        .create_if_missing(true)
        .connect()
        .await
        .unwrap();
    for sql in [
        "CREATE TABLE movies (id INTEGER PRIMARY KEY, tmdb_id INTEGER)",
        "CREATE TABLE shows (id INTEGER PRIMARY KEY, tvdb_id INTEGER)",
        "CREATE TABLE episodes (id INTEGER PRIMARY KEY, show_id INTEGER)",
        "INSERT INTO movies VALUES (1, 551), (2, 550), (3, 552)",
        "INSERT INTO shows VALUES (10, 1), (11, 2)",
        "INSERT INTO episodes VALUES (100, 10), (110, 11)",
    ] {
        sqlx::query(sql).execute(&mut c).await.unwrap();
    }
    let (mc, radarr, sonarr, media) = (
        format!("{}/mc", fake.url),
        format!("{}/radarr", fake.url),
        format!("{}/sonarr", fake.url),
        media.to_string_lossy().into_owned(),
    );
    let mut env = vec![
        ("USE_MEDIA_CORE", "1"),
        ("MOMENTS_ENABLED", "1"),
        ("MEDIA_CORE_URL", mc.as_str()),
        ("MEDIA_DB_PATH", media.as_str()),
        ("PLEX_SERVER_ID", "srv-1"),
        ("RADARR_URL", radarr.as_str()),
        ("RADARR_API_KEY", "k"),
        ("SONARR_URL", sonarr.as_str()),
        ("SONARR_API_KEY", "k"),
    ];
    env.extend_from_slice(extra);
    let st = user_state(&dir, &env).await;
    let app = crate::router(st.clone());
    fake.set_routes(routes(200, answer()));
    T {
        _dir: dir,
        st,
        app,
        fake,
    }
}

fn moment(kind: &str, id: i64, title: &str) -> Value {
    json!({ "kind": kind, "id": id, "title": title, "year": 2001, "season": null, "episode": null,
            "episode_title": null, "line": format!("A line of {title}"), "start_secs": 62,
            "fidelity": "exact", "score": 1.0 })
}

/// Films 1 PG, 2 R, 3 unrated; episodes 100 TV-Y, 110 TV-MA.
fn answer() -> Value {
    json!({ "moments": [
        moment("movie", 2, "Grown Up"), moment("movie", 1, "Family Film"),
        moment("movie", 3, "Unrated"), moment("episode", 110, "Late Show"),
        moment("episode", 100, "Morning Show"), moment("movie", 2, "Grown Up"),
    ] })
}

fn routes(status: u16, answer: Value) -> Vec<Route> {
    vec![
        Route::json("POST", "/mc/api/media/moments/search", status, answer),
        Route::json(
            "GET",
            "/radarr/api/v3/movie",
            200,
            json!([{ "tmdbId": 550, "certification": "R" }, { "tmdbId": 551, "certification": "PG" },
                   { "tmdbId": 552 }]),
        ),
        Route::json(
            "GET",
            "/sonarr/api/v3/series",
            200,
            json!([{ "tvdbId": 1, "certification": "TV-Y" }, { "tvdbId": 2, "certification": "TV-MA" }]),
        ),
    ]
}

async fn ask(t: &T, cookie: &str, body: Value) -> (u16, Value) {
    let r = send(
        &t.app,
        json_req("POST", "/api/search/moments", Some(cookie), Some(&body)),
    )
    .await;
    (
        r.status.as_u16(),
        serde_json::from_str(&r.body).unwrap_or(Value::Null),
    )
}

async fn asked(t: &T) -> Vec<Call> {
    t.fake
        .settle()
        .await
        .into_iter()
        .filter(|c| c.path.starts_with("/mc/"))
        .collect()
}

fn titles(body: &Value) -> Vec<&str> {
    body["moments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["title"].as_str().unwrap())
        .collect()
}

async fn cap(st: &AppState, sub: &str, policy: Value) {
    st.stores
        .policies
        .set(sub, crate::stores::normalize_policy(&policy))
        .await
        .unwrap();
}

#[tokio::test]
async fn off_or_signed_out_never_reaches_media_core() {
    let t = setup_with(&[]).await;
    let q = json!({ "query": "a line of it" });
    let r = send(
        &t.app,
        json_req("POST", "/api/search/moments", None, Some(&q)),
    )
    .await;
    assert_eq!(r.status, 401);
    assert!(asked(&t).await.is_empty());
    for off in [("MOMENTS_ENABLED", ""), ("USE_MEDIA_CORE", "0")] {
        let t = setup_with(&[off]).await;
        let c = member(&t.st, ALICE, "a", "user").await;
        assert_eq!(
            ask(&t, &c, q.clone()).await,
            (503, json!({ "error": "moments_disabled" }))
        );
        assert!(asked(&t).await.is_empty());
    }
}

#[tokio::test]
async fn an_uncapped_member_gets_lines_with_where_they_are_said() {
    let t = setup_with(&[]).await;
    let c = member(&t.st, ALICE, "a", "user").await;
    let (status, body) = ask(&t, &c, json!({ "query": "  a line of it " })).await;
    assert_eq!(status, 200);
    assert_eq!(titles(&body).len(), 6);
    assert_eq!(
        body["moments"][1],
        json!({ "kind": "movie", "id": 1, "title": "Family Film", "year": 2001, "season": null,
                "episode": null, "episodeTitle": null, "line": "A line of Family Film",
                "startSecs": 62, "fidelity": "exact" })
    );
    let calls = asked(&t).await;
    assert_eq!(calls.len(), 1);
    assert_eq!(
        serde_json::from_slice::<Value>(&calls[0].body).unwrap(),
        json!({ "query": "a line of it", "limit": RESULTS })
    );
    // As the service, so that no member's own principal ever opens it.
    assert_eq!(calls[0].principal["role"], "service");
}

#[tokio::test]
async fn under_a_cap_neither_title_nor_line_nor_a_hint_gets_out() {
    let t = setup_with(&[]).await;
    let c = member(&t.st, ALICE, "a", "user").await;
    for policy in [json!({ "maxContentRating": "PG" }), json!({ "kid": true })] {
        cap(&t.st, ALICE, policy).await;
        // Naming a member, a role or a cap changes nothing.
        let spoof = json!({ "query": "a line of it", "sub": ADMIN, "role": "admin",
                            "cap": null, "limit": 100 });
        let (status, body) = ask(&t, &c, spoof).await;
        assert_eq!(status, 200);
        assert_eq!(titles(&body), ["Family Film", "Morning Show"]);
        assert_eq!(body.as_object().unwrap().len(), 1);
        for hidden in ["Grown Up", "Unrated", "Late Show"] {
            assert!(!body.to_string().contains(hidden));
        }
    }
    // More is asked for, so the hidden ones do not crowd out the rest.
    let body: Value = serde_json::from_slice(&asked(&t).await[0].body).unwrap();
    assert_eq!(body["limit"], CAPPED_ASK);
    // An admin is never capped.
    let admin = member(&t.st, ADMIN, "o", "admin").await;
    cap(&t.st, ADMIN, json!({ "maxContentRating": "G" })).await;
    let (_, body) = ask(&t, &admin, json!({ "query": "a line of it" })).await;
    assert_eq!(titles(&body).len(), 6);
}

#[tokio::test]
async fn under_a_cap_ratings_that_cannot_be_read_hide_everything() {
    let t = setup_with(&[]).await;
    let c = member(&t.st, ALICE, "a", "user").await;
    cap(&t.st, ALICE, json!({ "maxContentRating": "NC-17" })).await;
    let mut down = routes(200, answer());
    down.truncate(1);
    t.fake.set_routes(down);
    let (status, body) = ask(&t, &c, json!({ "query": "a line of it" })).await;
    assert_eq!((status, titles(&body).len()), (200, 0));
}

#[tokio::test]
async fn the_media_and_transcode_proxies_do_not_open_the_index() {
    let t = setup_with(&[]).await;
    let c = member(&t.st, ADMIN, "o", "admin").await;
    let q = json!({ "query": "a line of it" });
    for path in [
        "/api/media/moments/search",
        "/api/media/%6doments/search",
        "/api/media/x/../moments/search",
        "/api/media/moments%2Fsearch",
        "/api/transcode/subtext",
        "/api/transcode/%73ubtext",
    ] {
        let r = send(&t.app, json_req("POST", path, Some(&c), Some(&q))).await;
        assert_eq!(r.status, 404, "{path}");
    }
    assert!(t.fake.settle().await.is_empty());
}

#[tokio::test]
async fn a_failing_media_core_is_an_error_and_the_words_are_not_logged() {
    capture_logs();
    let t = setup_with(&[]).await;
    let c = member(&t.st, ALICE, "a", "user").await;
    let q = json!({ "query": "xylophone zebra quartz" });
    for broken in [
        routes(500, json!({})),
        routes(503, json!({ "error": "feature_disabled" })),
        routes(200, json!({ "nope": 1 })),
        vec![],
    ] {
        t.fake.set_routes(broken);
        assert_eq!(
            ask(&t, &c, q.clone()).await,
            (502, json!({ "error": "moments_unavailable" }))
        );
    }
    t.fake.set_routes(routes(200, answer()));
    assert_eq!(ask(&t, &c, q).await.0, 200);
    let logs = crate::testutil::logs();
    assert!(logs.contains("media-core search failed"));
    assert!(!logs.contains("xylophone") && !logs.contains("Family Film"));
}

#[tokio::test]
async fn bad_queries_and_floods_are_refused() {
    let t = setup_with(&[]).await;
    let c = member(&t.st, ALICE, "a", "user").await;
    for body in [
        json!({}),
        json!({ "query": 5 }),
        json!({ "query": "  " }),
        json!({ "query": "x".repeat(501) }),
    ] {
        assert_eq!(
            ask(&t, &c, body).await,
            (400, json!({ "error": "invalid_query" }))
        );
    }
    for _ in 0..60 {
        ask(&t, &c, json!({})).await;
    }
    let (status, _) = ask(&t, &c, json!({ "query": "a line of it" })).await;
    assert_eq!(status, 429);
}
