//! tmdb.test.ts's cases are goldens (tmdb/goldens.rs: auth gate,
//! not_configured, api key vs read token, credits movie/tv/find failures,
//! malformed queries, trending, videos ranking and tv lookup, related cap and
//! /similar fallback, person header, cap and failures, the credits-only
//! variant). Here: the muxed-trailer stream on ServeFile (206, suffix, 416,
//! full, HEAD, multi-range), its token gate, publicBaseUrl.test.ts, and the
//! loopback-only default every test config starts from.

use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, Request};
use serde_json::json;

use super::*;
use crate::testutil::Reply;
use crate::testutil::*;

const ID: &str = "muxAAAAAAAA";

struct T {
    _dir: tempfile::TempDir,
    st: AppState,
    app: Router,
    cookie: String,
}

/// A state whose mux dir holds a 2000-byte trailer for [`ID`].
async fn setup() -> T {
    let dir = tempfile::tempdir().unwrap();
    let mut st = state_in(&dir, &[]).await;
    let mut config = (*st.config).clone();
    config.ext.mux_dir = dir.path().join("mux");
    std::fs::create_dir(&config.ext.mux_dir).unwrap();
    let bytes: Vec<u8> = (0..2000u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(muxed_path(&config.ext.mux_dir, ID), bytes).unwrap();
    st.config = std::sync::Arc::new(config);
    let cookie = member(&st, ALICE, "alice", "user").await;
    let app = crate::router(st.clone());
    T {
        _dir: dir,
        st,
        app,
        cookie,
    }
}

impl T {
    fn token(
        &self,
        sub: &str,
        id: &str,
        kind: emerald_contracts::stream_token::StreamKind,
    ) -> String {
        media_token::sign(
            &self.st.config.auth.stream_token_secret,
            sub,
            &media_token::resource_id("trailer", id),
            kind,
            600,
        )
    }

    async fn get(&self, path: &str, headers: &[(&str, &str)]) -> Reply {
        let mut req = Request::get(path);
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        send(&self.app, req.body(Body::empty()).unwrap()).await
    }

    async fn stream(&self, range: Option<&str>) -> Reply {
        let t = self.token(ALICE, ID, media_token::DIRECT);
        let path = format!("/api/tmdb/trailer/{ID}/stream.mp4?t={t}");
        match range {
            Some(r) => self.get(&path, &[("range", r)]).await,
            None => self.get(&path, &[]).await,
        }
    }
}

fn h<'a>(r: &'a Reply, k: &str) -> Option<&'a str> {
    r.headers.get(k).map(|v| v.to_str().unwrap())
}

#[tokio::test]
async fn the_full_file_is_served_with_its_headers() {
    let t = setup().await;
    let r = t.stream(None).await;
    assert_eq!(r.status, 200);
    assert_eq!(h(&r, "content-type"), Some("video/mp4"));
    assert_eq!(h(&r, "content-length"), Some("2000"));
    assert_eq!(h(&r, "accept-ranges"), Some("bytes"));
    assert_eq!(h(&r, "cache-control"), Some("private, max-age=3600"));
}

#[tokio::test]
async fn ranges_answer_206_and_past_the_end_416() {
    let t = setup().await;
    let r = t.stream(Some("bytes=10-19")).await;
    assert_eq!(r.status, 206);
    assert_eq!(h(&r, "content-range"), Some("bytes 10-19/2000"));
    assert_eq!(h(&r, "content-length"), Some("10"));
    let want: String = (10..20u32).map(|i| char::from((i % 251) as u8)).collect();
    assert_eq!(r.body, want);

    let suffix = t.stream(Some("bytes=-10")).await;
    assert_eq!(suffix.status, 206);
    assert_eq!(h(&suffix, "content-range"), Some("bytes 1990-1999/2000"));

    let open = t.stream(Some("bytes=1990-")).await;
    assert_eq!(open.status, 206);
    assert_eq!(h(&open, "content-range"), Some("bytes 1990-1999/2000"));

    let past = t.stream(Some("bytes=5000-")).await;
    assert_eq!(past.status, 416);
    assert_eq!(h(&past, "content-range"), Some("bytes */2000"));
}

/// TS ignored a range it could not parse (multi-range included) and sent the
/// whole file; ServeFile refuses multipart ranges with 416.
#[tokio::test]
async fn a_multi_range_request_is_416() {
    let t = setup().await;
    let r = t.stream(Some("bytes=0-1,5-6")).await;
    assert_eq!(r.status, 416);
}

#[tokio::test]
async fn head_answers_the_headers_without_a_body() {
    let t = setup().await;
    let tok = t.token(ALICE, ID, media_token::DIRECT);
    let req = Request::head(format!("/api/tmdb/trailer/{ID}/stream.mp4?t={tok}"))
        .body(Body::empty())
        .unwrap();
    let r = send(&t.app, req).await;
    assert_eq!(r.status, 200);
    assert_eq!(h(&r, "content-length"), Some("2000"));
    assert!(r.body.is_empty());
}

#[tokio::test]
async fn a_session_also_opens_the_stream() {
    let t = setup().await;
    let path = format!("/api/tmdb/trailer/{ID}/stream.mp4");
    assert_eq!(t.get(&path, &[]).await.status, 401);
    let r = t.get(&path, &[("cookie", &t.cookie)]).await;
    assert_eq!(r.status, 200);
}

#[tokio::test]
async fn the_token_gate() {
    let t = setup().await;
    let path = |tok: &str| format!("/api/tmdb/trailer/{ID}/stream.mp4?t={tok}");
    let body = |r: &Reply| serde_json::from_str::<serde_json::Value>(&r.body).unwrap();

    let hls = t.token(ALICE, ID, media_token::HLS);
    let r = t.get(&path(&hls), &[]).await;
    assert_eq!(
        (r.status.as_u16(), body(&r)),
        (401, json!({ "error": "token_kind" }))
    );

    let other = t.token(ALICE, "proAAAAAAAA", media_token::DIRECT);
    let r = t.get(&path(&other), &[]).await;
    assert_eq!(
        (r.status.as_u16(), body(&r)),
        (401, json!({ "error": "token_mismatch" }))
    );

    // A token outlives nothing: a revoked member's token stops working.
    let tok = t.token(ALICE, ID, media_token::DIRECT);
    sqlx::query("UPDATE members SET revoked_at = ? WHERE sub = ?")
        .bind(auth::now_iso())
        .bind(ALICE)
        .execute(&t.st.auth.pool)
        .await
        .unwrap();
    let r = t.get(&path(&tok), &[]).await;
    assert_eq!(
        (r.status.as_u16(), body(&r)),
        (401, json!({ "error": "access_revoked" }))
    );

    let stranger = t.token(BOB, ID, media_token::DIRECT);
    assert_eq!(t.get(&path(&stranger), &[]).await.status, 401);
}

#[tokio::test]
async fn a_missing_file_is_trailer_not_ready_and_a_bad_key_400() {
    let t = setup().await;
    let tok = t.token(ALICE, "proAAAAAAAA", media_token::DIRECT);
    let r = t
        .get(
            &format!("/api/tmdb/trailer/proAAAAAAAA/stream.mp4?t={tok}"),
            &[],
        )
        .await;
    assert_eq!(r.status, 404);
    assert_eq!(r.body, r#"{"error":"trailer_not_ready"}"#);
    let r = t
        .get(
            "/api/tmdb/trailer/..%2F..%2Fx/stream.mp4",
            &[("cookie", &t.cookie)],
        )
        .await;
    assert_eq!(r.status, 400);
}

/// Every test config's TMDB base is a refusing loopback port: a forgotten
/// override fails as the synthesized 504, never reaching TMDB.
#[tokio::test]
async fn the_test_default_never_leaves_loopback() {
    let dir = tempfile::tempdir().unwrap();
    let st = state_in(&dir, &[("TMDB_API_KEY", "k")]).await;
    assert!(st.config.ext.tmdb_base.starts_with("http://127.0.0.1:9/"));
    let cookie = member(&st, ALICE, "alice", "user").await;
    let app = crate::router(st);
    let r = send(
        &app,
        json_req("GET", "/api/tmdb/trending/movie", Some(&cookie), None),
    )
    .await;
    assert_eq!(r.status, 502);
    assert_eq!(r.body, r#"{"error":"tmdb_trending_failed","status":504}"#);
}

// --- publicBaseUrl.test.ts -------------------------------------------------------------

fn base_for(forwarded_host: &str, allowed: &[&str]) -> String {
    let mut headers = HeaderMap::new();
    headers.insert("host", HeaderValue::from_static("internal.local:3001"));
    headers.insert("x-forwarded-proto", HeaderValue::from_static("https"));
    headers.insert(
        "x-forwarded-host",
        HeaderValue::from_str(forwarded_host).unwrap(),
    );
    let allowed: Vec<String> = allowed.iter().map(|s| s.to_string()).collect();
    public_base_url(&headers, &allowed)
}

const SITE: &str = "https://theemeraldexchange.example";

#[test]
fn accepts_a_forwarded_host_matching_an_allowed_origin() {
    assert_eq!(base_for("theemeraldexchange.example", &[SITE]), SITE);
}

#[test]
fn accepts_a_subdomain_of_an_allowed_origin() {
    assert_eq!(
        base_for("api.theemeraldexchange.example", &[SITE]),
        "https://api.theemeraldexchange.example"
    );
    assert_eq!(
        base_for("API.TheEmeraldExchange.example:8443", &[SITE]),
        "https://API.TheEmeraldExchange.example:8443"
    );
}

#[test]
fn falls_back_to_the_first_allowed_origin_for_a_foreign_host() {
    for evil in [
        "evil.example.com",
        "eviltheemeraldexchange.example",
        "theemeraldexchange.example.evil.com",
    ] {
        assert_eq!(base_for(evil, &[SITE]), SITE, "{evil}");
    }
    // A malformed entry never matches and is skipped as the fallback.
    assert_eq!(base_for("evil.example.com", &["not a url", SITE]), SITE);
    assert_eq!(
        base_for("evil.example.com", &["not a url"]),
        "https://internal.local:3001"
    );
}

#[test]
fn passes_the_forwarded_host_through_without_an_allowlist() {
    assert_eq!(base_for("api.example.com", &[]), "https://api.example.com");
    // A host with a path or space falls back to the request's own Host.
    assert_eq!(base_for("evil.com/x", &[]), "https://internal.local:3001");
    let mut headers = HeaderMap::new();
    headers.insert("x-forwarded-proto", HeaderValue::from_static("gopher"));
    assert_eq!(public_base_url(&headers, &[]), "http://localhost");
}

#[test]
fn stills_map_episode_numbers_to_cdn_urls_and_skip_missing_ones() {
    let season = serde_json::json!({ "episodes": [
        { "episode_number": 1, "still_path": "/a.jpg" },
        { "episode_number": 2, "still_path": null },
        { "episode_number": 3 },
        { "episode_number": 4, "still_path": "/d.jpg" },
    ]});
    let stills = super::project_stills(&season);
    assert_eq!(stills.len(), 2);
    assert_eq!(stills["1"], "https://image.tmdb.org/t/p/w780/a.jpg");
    assert_eq!(stills["4"], "https://image.tmdb.org/t/p/w780/d.jpg");
    assert!(super::project_stills(&serde_json::json!({})).is_empty());
}

#[test]
fn a_matched_row_shows_its_episodes_still_at_its_slot() {
    let stills: IndexMap<String, serde_json::Value> = [("1", "/a"), ("3", "/c"), ("4", "/d")]
        .into_iter()
        .map(|(k, v)| (k.to_string(), json!(v)))
        .collect();
    let out = super::remap_stills(stills, &[(3, Some(4)), (4, Some(3)), (1, Some(2))]);
    assert_eq!(json!(out), json!({ "3": "/d", "4": "/c" }));
}

// Dora the Explorer S1 (live 2026-11-29): 1x4 "Beaches" is TMDB 8 and 1x17
// "Bugga, Bugga" TMDB 16; 1x8 and 1x16 match no TMDB episode and showed
// those same stills. They show none; a slot whose own row holds its own
// episode keeps it.
#[test]
fn an_unmatched_row_does_not_show_a_still_another_row_shows() {
    let stills: IndexMap<String, serde_json::Value> = [
        ("4", "/4"),
        ("5", "/5"),
        ("8", "/8"),
        ("16", "/16"),
        ("17", "/17"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), json!(v)))
    .collect();
    let rows = [
        (4, Some(8)),
        (8, None),
        (16, None),
        (17, Some(16)),
        (5, Some(5)),
    ];
    let out = super::remap_stills(stills.clone(), &rows);
    assert_eq!(json!(out), json!({ "4": "/8", "5": "/5", "17": "/16" }));
    let out = super::remap_stills(stills, &[(4, Some(8)), (8, Some(8))]);
    assert_eq!(out["8"], json!("/8"), "both rows hold episode 8");
}

/// The Simpsons on TMDB's own seasons (replay 2026-11-29): a library row
/// whose file name titles another episode of its season than its slot's
/// shows that episode's still. Reduced: TMDB 3x3 and 3x4 trade places, and
/// slot 1 is titled by 3x2, which has no still.
#[tokio::test]
async fn stills_follow_the_episode_a_library_row_is_titled_by() {
    use super::fake::Route;
    use sqlx::ConnectOptions;
    let fake = super::fake::Fake::start(vec![
        Route::json(
            "/tmdb/3/find/71663",
            200,
            &json!({ "tv_results": [ { "id": 456 } ] }),
        ),
        Route::json(
            "/tmdb/3/tv/456/season/3",
            200,
            &json!({ "episodes": [
                { "episode_number": 1, "still_path": "/3x1.jpg" },
                { "episode_number": 2 },
                { "episode_number": 3, "still_path": "/3x3.jpg" },
                { "episode_number": 4, "still_path": "/3x4.jpg" },
                { "episode_number": 5, "still_path": "/3x5.jpg" },
            ] }),
        ),
    ])
    .await;
    let dir = tempfile::tempdir().unwrap();
    let media = dir.path().join("media.db");
    let mut c = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(&media)
        .create_if_missing(true)
        .connect()
        .await
        .unwrap();
    for sql in [
        "CREATE TABLE shows (id INTEGER PRIMARY KEY, tvdb_id INTEGER, tmdb_id INTEGER)",
        "CREATE TABLE episodes (id INTEGER PRIMARY KEY, show_id INTEGER, season INTEGER, \
         episode INTEGER, tmdb_episode INTEGER)",
        "INSERT INTO shows VALUES (1, 71663, 456), (2, 71663, 999)",
        "INSERT INTO episodes VALUES (10, 1, 3, 1, 2), (11, 1, 3, 3, 4), (12, 1, 3, 4, 3), \
         (13, 1, 3, 5, NULL), (14, 2, 3, 5, 1), (15, 1, 3, 6, 5)",
    ] {
        sqlx::query(sql).execute(&mut c).await.unwrap();
    }
    let mut st = state_in(
        &dir,
        &[
            ("TMDB_API_KEY", "placeholder-tmdb"),
            ("MEDIA_DB_PATH", media.to_str().unwrap()),
        ],
    )
    .await;
    std::sync::Arc::get_mut(&mut st.config)
        .unwrap()
        .ext
        .tmdb_base = format!("{}/tmdb/3", fake.url);
    let cookie = member(&st, ALICE, "alice", "user").await;
    let app = crate::router(st);
    let req = Request::get("/api/tmdb/stills?tvdbId=71663&season=3")
        .header("cookie", &cookie)
        .body(Body::empty())
        .unwrap();
    let r = send(&app, req).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let v: serde_json::Value = serde_json::from_str(&r.body).unwrap();
    assert_eq!(
        v["stills"],
        json!({
            "3": "https://image.tmdb.org/t/p/w780/3x4.jpg",
            "4": "https://image.tmdb.org/t/p/w780/3x3.jpg",
            "6": "https://image.tmdb.org/t/p/w780/3x5.jpg",
        }),
        "3 and 4 trade; slot 1's episode has no still; slot 6 shows 3x5, so slot 5, matching \
         nothing, shows none; another TMDB entry's row is not read"
    );
}

/// Real TMDB data (media-core's split-show fixture): The Great British Bake
/// Off is TVDB 184871, split on TMDB into 34549 (BBC, 7 seasons) and 87012
/// (Channel 4, season 1 = UK series 8).
fn split_fixture() -> serde_json::Value {
    serde_json::from_str(include_str!(
        "../../../media-core/tests/fixtures/tmdb-split-shows.json"
    ))
    .unwrap()
}

async fn split_app(fake: &super::fake::Fake) -> (tempfile::TempDir, Router, String) {
    let dir = tempfile::tempdir().unwrap();
    let mut st = state_in(&dir, &[("TMDB_API_KEY", "placeholder-tmdb")]).await;
    std::sync::Arc::get_mut(&mut st.config)
        .unwrap()
        .ext
        .tmdb_base = format!("{}/tmdb/3", fake.url);
    let cookie = member(&st, ALICE, "alice", "user").await;
    let app = crate::router(st);
    (dir, app, cookie)
}

fn bake_off_routes() -> Vec<super::fake::Route> {
    use super::fake::Route;
    let fx = split_fixture();
    vec![
        Route::json(
            "/tmdb/3/find/184871",
            200,
            &json!({ "tv_results": [ { "id": 34549 } ] }),
        ),
        Route::json("/tmdb/3/tv/34549", 200, &fx["details"]["34549"]),
        Route::json("/tmdb/3/tv/87012", 200, &fx["details"]["87012"]),
        Route::json(
            "/tmdb/3/search/tv",
            200,
            &fx["search"]["The Great British Bake Off"],
        ),
        Route::json("/tmdb/3/tv/87012/season/1", 200, &fx["seasons"]["87012/1"]),
        Route::json(
            "/tmdb/3/tv/34549/season/3",
            200,
            &json!({ "episodes": [ { "episode_number": 1, "still_path": "/bbc-s3e1.jpg" } ] }),
        ),
    ]
}

async fn stills_body(app: &Router, cookie: &str, season: u32) -> serde_json::Value {
    let req = Request::get(format!("/api/tmdb/stills?tvdbId=184871&season={season}"))
        .header("cookie", cookie)
        .body(Body::empty())
        .unwrap();
    let r = send(app, req).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    serde_json::from_str(&r.body).unwrap()
}

#[tokio::test]
async fn stills_follow_a_split_show_into_its_next_tmdb_entry() {
    let fake = super::fake::Fake::start(bake_off_routes()).await;
    let (_dir, app, cookie) = split_app(&fake).await;
    // UK series 8 is past the BBC entry's 7 seasons: Channel 4 season 1.
    let v = stills_body(&app, &cookie, 8).await;
    let stills = v["stills"].as_object().unwrap();
    assert_eq!(stills.len(), 10);
    assert_eq!(
        stills["2"],
        "https://image.tmdb.org/t/p/w780/qfBOj8ClCNpbQ5gEVSBuRbVZTph.jpg"
    );
    assert_eq!(fake.count("/tmdb/3/tv/34549/season/8"), 1);
    assert_eq!(fake.count("/tmdb/3/tv/87012/season/1"), 1);
}

#[tokio::test]
async fn stills_inside_the_found_entry_skip_the_split_lookup() {
    // Control: UK series 3 is the BBC entry's own season 3; no search.
    let fake = super::fake::Fake::start(bake_off_routes()).await;
    let (_dir, app, cookie) = split_app(&fake).await;
    let v = stills_body(&app, &cookie, 3).await;
    assert_eq!(
        v["stills"]["1"],
        "https://image.tmdb.org/t/p/w780/bbc-s3e1.jpg"
    );
    assert_eq!(fake.count("/tmdb/3/search/tv"), 0);
    assert_eq!(fake.count("/tmdb/3/tv/34549"), 0);
}

#[tokio::test]
async fn stills_past_the_whole_chain_are_empty() {
    // UK series 18 is past 7 + 10: the chain does not cover it, so empty.
    let fake = super::fake::Fake::start(bake_off_routes()).await;
    let (_dir, app, cookie) = split_app(&fake).await;
    let v = stills_body(&app, &cookie, 18).await;
    assert!(v["stills"].as_object().unwrap().is_empty());
    assert_eq!(fake.count("/tmdb/3/tv/87012/season/11"), 0);
}

/// One Piece (TVDB 81797 = TMDB 37854): TMDB's own seasons are not TVDB's,
/// its "TVDB Order" group is. Reduced: TVDB season 2 is TMDB 1x3, 2x1.
fn one_piece_routes() -> Vec<super::fake::Route> {
    use super::fake::Route;
    let episode = |order: u32, season: u32, number: u32, still: Option<&str>| {
        json!({ "order": order, "season_number": season, "episode_number": number,
                "still_path": still })
    };
    vec![
        Route::json(
            "/tmdb/3/find/81797",
            200,
            &json!({ "tv_results": [ { "id": 37854 } ] }),
        ),
        Route::json(
            "/tmdb/3/tv/37854/episode_groups",
            200,
            &json!({ "results": [
                { "id": "wiki", "type": 1, "name": "Wikipedia Seasons" },
                { "id": "tvdb", "type": 1, "name": "TVDB Order" },
            ] }),
        ),
        Route::json(
            "/tmdb/3/tv/episode_group/tvdb",
            200,
            &json!({ "groups": [
                { "order": 1, "episodes": [
                    episode(0, 1, 1, Some("/rd.jpg")), episode(1, 1, 2, Some("/buggy.jpg")),
                ] },
                { "order": 2, "episodes": [
                    episode(1, 2, 1, None), episode(0, 1, 3, Some("/syrup.jpg")),
                ] },
            ] }),
        ),
        Route::json(
            "/tmdb/3/tv/37854/season/1",
            200,
            &json!({ "episodes": [ { "episode_number": 1, "still_path": "/own-1x1.jpg" } ] }),
        ),
        Route::json(
            "/tmdb/3/tv/37854/season/2",
            200,
            &json!({ "episodes": [ { "episode_number": 1, "still_path": "/own-2x1.jpg" } ] }),
        ),
    ]
}

async fn one_piece_stills(app: &Router, cookie: &str, season: u32) -> serde_json::Value {
    let req = Request::get(format!("/api/tmdb/stills?tvdbId=81797&season={season}"))
        .header("cookie", cookie)
        .body(Body::empty())
        .unwrap();
    let r = send(app, req).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    serde_json::from_str(&r.body).unwrap()
}

#[tokio::test]
async fn stills_of_a_tvdb_ordered_season_come_from_the_tvdb_order_group() {
    let fake = super::fake::Fake::start(one_piece_routes()).await;
    let (_dir, app, cookie) = split_app(&fake).await;
    let v = one_piece_stills(&app, &cookie, 2).await;
    assert_eq!(
        v["stills"],
        json!({ "1": "https://image.tmdb.org/t/p/w780/syrup.jpg" }),
        "TVDB 2x1 is TMDB 1x3; 2x2 has no still"
    );
    assert_eq!(fake.count("/tmdb/3/tv/37854/season/2"), 0);
}

#[tokio::test]
async fn stills_of_a_season_the_tvdb_order_numbers_as_tmdb_does_stay_tmdbs_own() {
    let fake = super::fake::Fake::start(one_piece_routes()).await;
    let (_dir, app, cookie) = split_app(&fake).await;
    let v = one_piece_stills(&app, &cookie, 1).await;
    assert_eq!(
        v["stills"],
        json!({ "1": "https://image.tmdb.org/t/p/w780/own-1x1.jpg" })
    );
    assert_eq!(fake.count("/tmdb/3/tv/37854/season/1"), 1);
}

#[tokio::test]
async fn a_second_stills_call_for_the_same_show_makes_no_group_requests() {
    let fake = super::fake::Fake::start(one_piece_routes()).await;
    let (_dir, app, cookie) = split_app(&fake).await;
    one_piece_stills(&app, &cookie, 2).await;
    assert_eq!(fake.count("/tmdb/3/tv/37854/episode_groups"), 1);
    assert_eq!(fake.count("/tmdb/3/tv/episode_group/tvdb"), 1);
    // Another season of the same show: its TVDB order is cached.
    let own = one_piece_stills(&app, &cookie, 1).await;
    assert_eq!(
        own["stills"]["1"],
        "https://image.tmdb.org/t/p/w780/own-1x1.jpg"
    );
    assert_eq!(fake.count("/tmdb/3/tv/37854/episode_groups"), 1);
    assert_eq!(fake.count("/tmdb/3/tv/episode_group/tvdb"), 1);
    // The same seasons again: answered from the cache, no TMDB request.
    let before = fake.take().len();
    assert_eq!(before, 5, "find twice, listing, group, season 1");
    let again = one_piece_stills(&app, &cookie, 2).await;
    assert_eq!(
        again["stills"],
        json!({ "1": "https://image.tmdb.org/t/p/w780/syrup.jpg" })
    );
    one_piece_stills(&app, &cookie, 1).await;
    assert!(fake.take().is_empty(), "a cached season asks TMDB nothing");
}

#[tokio::test]
async fn a_show_without_a_tvdb_order_is_remembered_as_such() {
    let fake = super::fake::Fake::start(bake_off_routes()).await;
    let (_dir, app, cookie) = split_app(&fake).await;
    // Bake Off's listing is a 404 here: "no TVDB order", kept for the
    // other seasons; a repeated season is cached whole.
    stills_body(&app, &cookie, 3).await;
    stills_body(&app, &cookie, 8).await;
    stills_body(&app, &cookie, 3).await;
    assert_eq!(fake.count("/tmdb/3/tv/34549/episode_groups"), 1);
    assert_eq!(fake.count("/tmdb/3/tv/34549/season/3"), 1);
}

#[tokio::test]
async fn stills_after_a_group_listing_failure_are_answered_but_not_kept() {
    let mut routes = one_piece_routes();
    routes.retain(|r| r.path != "/tmdb/3/tv/37854/episode_groups");
    routes.push(super::fake::Route::json(
        "/tmdb/3/tv/37854/episode_groups",
        500,
        &json!({ "status_message": "boom" }),
    ));
    let fake = super::fake::Fake::start(routes).await;
    let (_dir, app, cookie) = split_app(&fake).await;
    one_piece_stills(&app, &cookie, 1).await;
    one_piece_stills(&app, &cookie, 1).await;
    assert_eq!(fake.count("/tmdb/3/tv/37854/episode_groups"), 2, "retried");
    assert_eq!(fake.count("/tmdb/3/tv/37854/season/1"), 2, "not cached");
}

/// Dragon Ball (TVDB 76666 = TMDB 12609): TMDB has one season, TVDB six; no
/// TVDB order, but "Toei's Official Divisions" keeps TMDB's season 1 and
/// cuts the rest the TVDB way. Reduced: TVDB season 2 is TMDB 1x3.
fn dragon_ball_routes() -> Vec<super::fake::Route> {
    use super::fake::Route;
    let episode = |order: u32, number: u32, still: &str| {
        json!({ "order": order, "season_number": 1, "episode_number": number,
                "still_path": still })
    };
    vec![
        Route::json(
            "/tmdb/3/find/76666",
            200,
            &json!({ "tv_results": [ { "id": 12609 } ] }),
        ),
        Route::json(
            "/tmdb/3/tv/12609/episode_groups",
            200,
            &json!({ "results": [
                { "id": "toei", "type": 1, "name": "Toei's Official Divisions" },
            ] }),
        ),
        Route::json(
            "/tmdb/3/tv/12609",
            200,
            &json!({ "seasons": [ { "season_number": 0 }, { "season_number": 1 } ] }),
        ),
        Route::json(
            "/tmdb/3/tv/episode_group/toei",
            200,
            &json!({ "groups": [
                { "order": 1, "episodes": [ episode(0, 1, "/secret.jpg"), episode(1, 2, "/oolong.jpg") ] },
                { "order": 2, "episodes": [ episode(0, 3, "/yamcha.jpg") ] },
            ] }),
        ),
    ]
}

#[tokio::test]
async fn stills_of_a_season_tmdb_lacks_come_from_a_group_that_extends_its_own() {
    let fake = super::fake::Fake::start(dragon_ball_routes()).await;
    let (_dir, app, cookie) = split_app(&fake).await;
    let req = Request::get("/api/tmdb/stills?tvdbId=76666&season=2")
        .header("cookie", &cookie)
        .body(Body::empty())
        .unwrap();
    let r = send(&app, req).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let v: serde_json::Value = serde_json::from_str(&r.body).unwrap();
    assert_eq!(
        v["stills"],
        json!({ "1": "https://image.tmdb.org/t/p/w780/yamcha.jpg" })
    );
}
