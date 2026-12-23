//! The route against one local fake standing in for the recommender, Radarr,
//! Sonarr and TMDB.

use axum::Router;

use super::*;
use crate::suggestions::fake::{Call, Fake, Route};
use crate::testutil::*;

struct T {
    _dir: tempfile::TempDir,
    st: AppState,
    app: Router,
    fake: Fake,
}

async fn setup_with(extra: &[(&str, &str)], timeout: Duration) -> T {
    let fake = Fake::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (rec, radarr, sonarr) = (
        format!("{}/rec", fake.url),
        format!("{}/radarr", fake.url),
        format!("{}/sonarr", fake.url),
    );
    let mut env = vec![
        ("RECOMMENDER_URL", rec.as_str()),
        ("RECOMMENDER_EVENT_SECRET", "rec-secret"),
        ("USE_LOCAL_RECOMMENDER", "1"),
        ("PLAIN_SEARCH_ENABLED", "1"),
        ("RADARR_URL", radarr.as_str()),
        ("RADARR_API_KEY", "k"),
        ("SONARR_URL", sonarr.as_str()),
        ("SONARR_API_KEY", "k"),
        ("TMDB_API_KEY", "k"),
    ];
    env.extend_from_slice(extra);
    let mut st = user_state(&dir, &env).await;
    let mut config = (*st.config).clone();
    config.ext.tmdb_base = format!("{}/tmdb", fake.url);
    st.config = std::sync::Arc::new(config);
    st.plain_search = std::sync::Arc::new(PlainSearch {
        timeout,
        ..PlainSearch::default()
    });
    let app = crate::router(st.clone());
    T {
        _dir: dir,
        st,
        app,
        fake,
    }
}

async fn setup() -> T {
    let t = setup_with(&[], SCORE_TIMEOUT).await;
    t.fake.set_routes(routes(200, &answer()));
    t
}

fn hit(id: i64, title: &str, why: &[&str]) -> Value {
    json!({ "tmdb_id": id, "kind": "movie", "title": title, "year": 2001, "runtime": 88,
            "score": 0.5, "why": why })
}

/// 1 is in the library rated PG, 2 in the library rated R, 3 is TMDB's PG,
/// 4 TMDB's R, 5 nobody can rate.
fn answer() -> Value {
    json!({
        "results": [
            hit(1, "Owned PG", &["comedy", "88 min"]),
            hit(2, "Owned R", &["comedy"]),
            hit(3, "New PG", &["comedy"]),
            hit(4, "New R", &["comedy"]),
            hit(5, "Unrated", &["comedy"]),
        ],
        "parsed": { "runtime": { "min": null, "max": 89 }, "watched_by": ["sam"], "soft": "funny",
                    "not_understood": ["own"] },
        "diag": { "parse_ms": 1 },
    })
}

fn movie(cert: &str) -> Value {
    json!({ "poster_path": "/p.jpg", "release_dates": { "results": [
        { "iso_3166_1": "GB", "release_dates": [{ "certification": "U" }] },
        { "iso_3166_1": "US", "release_dates": [{ "certification": "" }, { "certification": cert }] },
    ] } })
}

fn routes(status: u16, answer: &Value) -> Vec<Route> {
    let library = json!([
        { "id": 11, "tmdbId": 1, "certification": "PG" },
        { "id": 12, "tmdbId": 2, "certification": "R" },
    ]);
    vec![
        Route::json("POST", "/rec/search", status, answer),
        Route::json("GET", "/radarr/api/v3/movie", 200, &library),
        Route::json("GET", "/sonarr/api/v3/series", 200, &json!([])),
        Route::json("GET", "/tmdb/movie/3", 200, &movie("PG")),
        Route::json("GET", "/tmdb/movie/4", 200, &movie("R")),
        Route::json(
            "GET",
            "/tmdb/movie/5",
            200,
            &json!({ "poster_path": "/u.jpg" }),
        ),
    ]
}

async fn ask(t: &T, cookie: &str, body: Value) -> (u16, Value) {
    let r = send(
        &t.app,
        json_req("POST", "/api/search/plain", Some(cookie), Some(&body)),
    )
    .await;
    (
        r.status.as_u16(),
        serde_json::from_str(&r.body).unwrap_or(Value::Null),
    )
}

/// The one request the recommender got.
async fn sent(t: &T) -> Call {
    let mut calls: Vec<Call> = t
        .fake
        .settle()
        .await
        .into_iter()
        .filter(|c| c.path == "/rec/search")
        .collect();
    assert_eq!(calls.len(), 1);
    calls.remove(0)
}

fn titles(body: &Value) -> Vec<&str> {
    body["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["title"].as_str().unwrap())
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
async fn off_or_signed_out_never_reaches_the_recommender() {
    let t = setup().await;
    let r = send(
        &t.app,
        json_req(
            "POST",
            "/api/search/plain",
            None,
            Some(&json!({ "query": "funny" })),
        ),
    )
    .await;
    assert_eq!(r.status, 401);
    assert!(t.fake.settle().await.is_empty());

    for off in [("PLAIN_SEARCH_ENABLED", ""), ("USE_LOCAL_RECOMMENDER", "0")] {
        let t = setup_with(&[off], SCORE_TIMEOUT).await;
        let c = member(&t.st, ALICE, "a", "user").await;
        assert_eq!(
            ask(&t, &c, json!({ "query": "funny" })).await,
            (503, json!({ "error": "plain_search_disabled" }))
        );
        assert!(t.fake.settle().await.is_empty());
    }
}

#[tokio::test]
async fn an_uncapped_member_gets_every_result_with_art_and_reasons() {
    let t = setup().await;
    let c = member(&t.st, ALICE, "a", "user").await;
    let (status, body) = ask(&t, &c, json!({ "query": " funny under 90 minutes " })).await;
    assert_eq!(status, 200);
    assert_eq!(
        titles(&body),
        ["Owned PG", "Owned R", "New PG", "New R", "Unrated"]
    );
    assert_eq!(body["scope"], "you");
    // Only the listed fields: no member names, no diagnostics.
    assert_eq!(
        body["parsed"],
        json!({ "runtime": { "min": null, "max": 89 }, "not_understood": ["own"] })
    );
    assert!(body.get("diag").is_none());
    assert_eq!(
        body["results"][2],
        json!({ "tmdbId": 3, "kind": "movie", "title": "New PG", "year": 2001, "runtime": 88,
                "posterPath": "/p.jpg", "certification": "PG", "why": ["comedy"] })
    );
    let call = sent(&t).await;
    assert_eq!(
        call.body,
        json!({ "query": "funny under 90 minutes", "members": [ALICE],
                "caps": { ALICE: null }, "k": RESULTS })
    );
    assert_eq!(call.secret.as_deref(), Some("rec-secret"));
    assert!(call.authorization.is_some(), "names the caller");
}

#[tokio::test]
async fn the_client_cannot_name_a_member_or_a_cap() {
    let t = setup().await;
    let c = member(&t.st, ALICE, "a", "user").await;
    add_member(&t.st, BOB, "b", "user").await;
    cap(&t.st, ALICE, json!({ "maxContentRating": "PG" })).await;
    let spoof = json!({ "query": "funny", "member": BOB, "members": [BOB], "sub": BOB,
                        "caps": { ALICE: null, BOB: null }, "k": 100, "role": "admin" });
    let (status, body) = ask(&t, &c, spoof).await;
    assert_eq!(status, 200);
    let call = sent(&t).await;
    assert_eq!(
        call.body,
        json!({ "query": "funny", "members": [ALICE], "caps": { ALICE: "PG" }, "k": RESULTS_UNDER_CAP })
    );
    // The fake ignored the cap; the second barrier did not. Unrated is out.
    assert_eq!(titles(&body), ["Owned PG", "New PG"]);
}

#[tokio::test]
async fn a_kid_profile_is_held_to_pg_and_an_admin_to_nothing() {
    let t = setup().await;
    let kid = member(&t.st, ALICE, "a", "user").await;
    cap(&t.st, ALICE, json!({ "kid": true })).await;
    let (_, body) = ask(&t, &kid, json!({ "query": "funny" })).await;
    assert_eq!(titles(&body), ["Owned PG", "New PG"]);
    assert_eq!(sent(&t).await.body["caps"], json!({ ALICE: "PG" }));

    let admin = member(&t.st, ADMIN, "o", "admin").await;
    cap(&t.st, ADMIN, json!({ "maxContentRating": "G" })).await;
    let (_, body) = ask(&t, &admin, json!({ "query": "funny" })).await;
    assert_eq!(titles(&body).len(), 5);
    assert_eq!(sent(&t).await.body["caps"], json!({ ADMIN: null }));
}

#[tokio::test]
async fn under_a_cap_a_title_tmdb_cannot_rate_is_dropped() {
    let t = setup().await;
    let c = member(&t.st, ALICE, "a", "user").await;
    cap(&t.st, ALICE, json!({ "maxContentRating": "NC-17" })).await;
    let mut down = routes(200, &answer());
    down.retain(|r| !r.path.starts_with("/tmdb"));
    down.push(Route::json("GET", "/tmdb/movie/3", 500, &json!({})));
    down.push(Route::json("GET", "/tmdb/movie/4", 500, &json!({})));
    down.push(Route::json("GET", "/tmdb/movie/5", 500, &json!({})));
    t.fake.set_routes(down);
    let (_, body) = ask(&t, &c, json!({ "query": "funny" })).await;
    assert_eq!(titles(&body), ["Owned PG", "Owned R"]);
    // A failed lookup is not remembered.
    t.fake.set_routes(routes(200, &answer()));
    let (_, body) = ask(&t, &c, json!({ "query": "funny" })).await;
    assert_eq!(titles(&body), ["Owned PG", "Owned R", "New PG", "New R"]);
}

#[tokio::test]
async fn a_capped_answer_is_filled_from_further_down_the_list() {
    let t = setup().await;
    let c = member(&t.st, ALICE, "a", "user").await;
    cap(&t.st, ALICE, json!({ "maxContentRating": "PG" })).await;
    // 20 titles the cap blocks ahead of 28 it allows, all in the library.
    let ids = 101..=148;
    let results: Vec<Value> = ids.clone().map(|i| hit(i, &format!("T{i}"), &[])).collect();
    let library: Vec<Value> = ids
        .map(|i| json!({ "tmdbId": i, "certification": if i <= 120 { "R" } else { "PG" } }))
        .collect();
    t.fake.set_routes(vec![
        Route::json(
            "POST",
            "/rec/search",
            200,
            &json!({ "results": results, "parsed": {} }),
        ),
        Route::json("GET", "/radarr/api/v3/movie", 200, &json!(library)),
        Route::json("GET", "/sonarr/api/v3/series", 200, &json!([])),
    ]);
    let (_, body) = ask(&t, &c, json!({ "query": "funny" })).await;
    let got = titles(&body);
    assert_eq!(got.len(), RESULTS);
    // In order, starting at the first allowed one.
    assert_eq!((got[0], got[RESULTS - 1]), ("T121", "T136"));
}

#[tokio::test]
async fn we_means_every_active_member_under_the_strictest_cap() {
    let t = setup().await;
    let c = member(&t.st, ALICE, "a", "user").await;
    add_member(&t.st, BOB, "b", "user").await;
    add_member(&t.st, CAROL, "c", "user").await;
    add_member(&t.st, ADMIN, "o", "admin").await;
    sqlx::query("UPDATE members SET revoked_at = joined_at WHERE sub = ?")
        .bind(CAROL)
        .execute(&t.st.auth.pool)
        .await
        .unwrap();
    cap(&t.st, BOB, json!({ "maxContentRating": "PG" })).await;
    cap(&t.st, CAROL, json!({ "maxContentRating": "G" })).await;
    let mut a = answer();
    a["results"] = json!([
        hit(
            1,
            "Owned PG",
            &[
                &format!("not watched by {ALICE}"),
                &format!("not watched by {BOB}"),
                "keyword: heist",
            ]
        ),
        hit(2, "Owned R", &[])
    ]);
    t.fake.set_routes(routes(200, &a));
    let (_, body) = ask(
        &t,
        &c,
        json!({ "query": "something we haven\u{2019}t seen" }),
    )
    .await;
    let call = sent(&t).await;
    let members = call.body["members"].as_array().unwrap();
    assert_eq!(members[0], ALICE, "the asker first");
    assert_eq!(members.len(), 3);
    assert_eq!(
        call.body["caps"],
        json!({ ALICE: null, BOB: "PG", ADMIN: null })
    );
    assert_eq!(body["scope"], "household");
    assert_eq!(titles(&body), ["Owned PG"]);
    assert_eq!(
        body["results"][0]["why"],
        json!(["nobody here has seen it", "heist"])
    );
    assert!(!body.to_string().contains(BOB), "no account ids");
}

#[test]
fn we_and_us_are_the_household_but_titles_are_not() {
    for q in [
        "something we haven't seen",
        "We\u{2019}ve seen everything",
        "a movie for us tonight",
        "comedy the two of us would like",
        "good for all of us",
        "our kind of thriller",
    ] {
        assert!(asks_for_household(q), "{q}");
    }
    for q in [
        "something i haven't seen",
        "the last of us",
        "The Last of Us",
        "US crime shows",
        "us",
        "western",
        "",
    ] {
        assert!(!asks_for_household(q), "{q}");
    }
}

#[test]
fn reasons_never_carry_an_account_id() {
    let why = |w: &str| vec![w.to_string()];
    assert_eq!(
        reasons(why("not watched by apple:1"), false),
        ["you haven't seen it"]
    );
    assert_eq!(
        reasons(why("watched by apple:1"), false),
        ["you've seen it"]
    );
    assert_eq!(
        reasons(why("watched by google:2"), true),
        ["seen here before"]
    );
}

#[tokio::test]
async fn a_recommender_that_is_loading_slow_or_broken_is_an_error() {
    let t = setup_with(&[], Duration::from_millis(200)).await;
    let c = member(&t.st, ALICE, "a", "user").await;
    let q = json!({ "query": "funny" });
    t.fake
        .set_routes(routes(503, &json!({ "detail": "loading" })));
    assert_eq!(
        ask(&t, &c, q.clone()).await,
        (503, json!({ "error": "plain_search_not_ready" }))
    );
    let mut slow = routes(200, &answer());
    slow[0].delay_ms = 5_000;
    t.fake.set_routes(slow);
    let start = Instant::now();
    assert_eq!(
        ask(&t, &c, q.clone()).await,
        (502, json!({ "error": "plain_search_unavailable" }))
    );
    assert!(start.elapsed() < Duration::from_secs(3));
    for broken in [
        routes(500, &json!({})),
        routes(200, &json!({ "nope": true })),
    ] {
        t.fake.set_routes(broken);
        assert_eq!(ask(&t, &c, q.clone()).await.0, 502);
    }
    // The title search is a route of its own and still answers.
    let mut lookup = routes(503, &json!({}));
    lookup.push(Route::json(
        "GET",
        "/radarr/api/v3/movie/lookup",
        200,
        &json!([{ "tmdbId": 9, "title": "Funny" }]),
    ));
    t.fake.set_routes(lookup);
    let r = send(
        &t.app,
        json_req(
            "GET",
            "/api/radarr/api/v3/movie/lookup?term=funny",
            Some(&c),
            None,
        ),
    )
    .await;
    assert_eq!(r.status, 200);
    assert!(r.body.contains("Funny"));
}

#[tokio::test]
async fn bad_queries_and_floods_are_refused() {
    let t = setup().await;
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
    let (_, body) = ask(&t, &c, json!({ "query": "x".repeat(500) })).await;
    assert_eq!(titles(&body).len(), 5);
    for _ in 0..55 {
        ask(&t, &c, json!({})).await;
    }
    let (status, body) = ask(&t, &c, json!({ "query": "funny" })).await;
    assert_eq!(
        (status, body["error"].as_str()),
        (429, Some("rate_limited"))
    );
    // Another member has a bucket of their own.
    let bob = member(&t.st, BOB, "b", "user").await;
    assert_eq!(ask(&t, &bob, json!({ "query": "funny" })).await.0, 200);
}

#[test]
fn the_strictest_us_rating_counts() {
    let body = json!({ "release_dates": { "results": [{ "iso_3166_1": "US", "release_dates": [
        { "certification": "PG-13" }, { "certification": "NR" }, { "certification": "R" }] }] } });
    assert_eq!(
        details_of(Kind::Movie, &body).certification.as_deref(),
        Some("R")
    );
    let tv = json!({ "content_ratings": { "results": [
        { "iso_3166_1": "DE", "rating": "16" }, { "iso_3166_1": "US", "rating": "TV-14" }] } });
    assert_eq!(
        details_of(Kind::Tv, &tv).certification.as_deref(),
        Some("TV-14")
    );
}
