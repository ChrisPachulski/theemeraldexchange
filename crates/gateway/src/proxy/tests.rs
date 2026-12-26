//! Route tests carried from media.test.ts, transcode.test.ts, iptv.test.ts,
//! app.media-gate/iptv-disabled.test.ts, watchSignal.test.ts and
//! localMediaWatchSignal.test.ts that the goldens cannot express (the dev
//! posture, an unmounted proxy, the readiness wall clock, the gzip pass-through)
//! plus the pure helpers.

use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::Request;
use serde_json::{Value, json};

use super::fake::{Fake, Route};
use super::media::{WatchPoint, crossed_watch_threshold, resolve_watched, watch_qualified};
use super::transcode::append_token_to_manifest;
use super::*;
use crate::testutil::{ADMIN, ALICE, json_req, member, send, state_in};

const SECRET: &str = "gateway-test-internal-secret-0123456789ab";

async fn state(fake: &Fake, dir: &tempfile::TempDir, extra: &[(&str, &str)]) -> AppState {
    let urls = [
        ("USE_MEDIA_CORE", "1".to_string()),
        ("MEDIA_CORE_URL", format!("{}/mc", fake.url)),
        ("MEDIA_TRANSCODER_URL", format!("{}/tc", fake.url)),
        ("IPTV_SERVICE_URL", format!("{}/iptv", fake.url)),
        (
            "MEDIA_DB_PATH",
            dir.path().join("media.db").to_str().unwrap().to_string(),
        ),
        (
            "USER_POLICIES_PATH",
            dir.path()
                .join("policies.json")
                .to_str()
                .unwrap()
                .to_string(),
        ),
    ];
    let mut env: Vec<(&str, &str)> = urls.iter().map(|(k, v)| (*k, v.as_str())).collect();
    env.extend_from_slice(extra);
    state_in(dir, &env).await
}

// --- the manifest rewrite (appendTokenToManifest) --------------------------------------

#[test]
fn appends_the_token_to_relative_segment_lines_only() {
    let m = "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:6.0,\nseg_00000.ts\n\n#EXTINF:6.0,\nseg_00001.ts\n#EXT-X-ENDLIST";
    assert_eq!(
        append_token_to_manifest(m, "TOK"),
        "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:6.0,\nseg_00000.ts?t=TOK\n\n#EXTINF:6.0,\nseg_00001.ts?t=TOK\n#EXT-X-ENDLIST"
    );
}

#[test]
fn uses_an_ampersand_after_an_existing_query_and_leaves_absolute_urls() {
    assert_eq!(
        append_token_to_manifest("seg.ts?x=1", "TOK"),
        "seg.ts?x=1&t=TOK"
    );
    assert_eq!(
        append_token_to_manifest("https://cdn.example/seg.ts\nHTTP://CDN.EXAMPLE/b.ts", "TOK"),
        "https://cdn.example/seg.ts\nHTTP://CDN.EXAMPLE/b.ts"
    );
}

#[test]
fn tokenizes_the_fmp4_init_map() {
    let m = "#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:6.0,\nseg_00000.m4s";
    assert_eq!(
        append_token_to_manifest(m, "TOK"),
        "#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4?t=TOK\"\n#EXTINF:6.0,\nseg_00000.m4s?t=TOK"
    );
}

#[test]
fn tokenizes_both_renditions_of_a_trickplay_master() {
    let m = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=5000000\nmedia.m3u8\n#EXT-X-I-FRAME-STREAM-INF:BANDWIDTH=100000,URI=\"iframe.m3u8\"";
    assert_eq!(
        append_token_to_manifest(m, "TOK"),
        "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=5000000\nmedia.m3u8?t=TOK\n#EXT-X-I-FRAME-STREAM-INF:BANDWIDTH=100000,URI=\"iframe.m3u8?t=TOK\""
    );
}

#[test]
fn tokenizes_single_quoted_uris_and_leaves_an_absolute_one() {
    let m = "#EXT-X-MEDIA:TYPE=AUDIO,URI='a.m3u8',NAME=\"x\"\n#EXT-X-MAP:URI=\"https://cdn/i.mp4\"";
    assert_eq!(
        append_token_to_manifest(m, "TOK"),
        "#EXT-X-MEDIA:TYPE=AUDIO,URI='a.m3u8?t=TOK',NAME=\"x\"\n#EXT-X-MAP:URI=\"https://cdn/i.mp4\""
    );
}

// --- helpers --------------------------------------------------------------------------

#[test]
fn decodes_and_encodes_like_js() {
    assert_eq!(decode_uri_component("%6dovie").as_deref(), Some("movie"));
    assert_eq!(decode_uri_component("a%2Fb%20c").as_deref(), Some("a/b c"));
    assert_eq!(decode_uri_component("%E0%A4%A"), None, "truncated escape");
    assert_eq!(decode_uri_component("%zz"), None);
    assert_eq!(decode_uri_component("%C3%28"), None, "invalid UTF-8");
    assert_eq!(decode_uri_component("%ED%A0%80"), None, "a lone surrogate");
    assert_eq!(
        encode_uri_component("apple:000001.ab_c-d!~*'() /é"),
        "apple%3A000001.ab_c-d!~*'()%20%2F%C3%A9"
    );
}

#[test]
fn removes_dot_segments_as_the_url_parser_does() {
    use crate::app::remove_dot_segments as r;
    assert_eq!(r("/api/transcode/grant"), None);
    assert_eq!(
        r("/api/transcode/session/abc/../../warm").as_deref(),
        Some("/api/transcode/warm")
    );
    assert_eq!(
        r("/api/transcode/session/abc/%2e%2E/%2E./grant").as_deref(),
        Some("/api/transcode/grant")
    );
    assert_eq!(r("/a/./b/.").as_deref(), Some("/a/b/"));
    assert_eq!(r("/a/b/..").as_deref(), Some("/a/"));
    assert_eq!(r("/../../x").as_deref(), Some("/x"));
    assert_eq!(r("/a/...").as_deref(), None, "three dots is a name");
    // Backslashes are slashes to the URL parser: no gate may see them raw.
    assert_eq!(
        r("/api/transcode/session/x\\..\\..\\warm").as_deref(),
        Some("/api/transcode/warm")
    );
    assert_eq!(
        r("/api/media/stream/track/1\\..\\..\\movie\\7").as_deref(),
        Some("/api/media/stream/movie/7")
    );
    assert_eq!(
        r("/api/iptv/sessions\\..\\stream\\live\\1\\grant").as_deref(),
        Some("/api/iptv/stream/live/1/grant")
    );
    assert_eq!(r("/a\\b").as_deref(), Some("/a/b"));
}

#[test]
fn query_loses_every_t_and_reserializes_as_url_search_params() {
    let uri: axum::http::Uri = "/x?page=2&t=a&q=a+b%20c&t=b".parse().unwrap();
    assert_eq!(query_without_token(&uri), "?page=2&q=a+b+c");
    let uri: axum::http::Uri = "/x?t=only".parse().unwrap();
    assert_eq!(query_without_token(&uri), "");
}

// --- the watched signal (watchSignal.test.ts, localMediaWatchSignal.test.ts) ------------

fn point(position: f64, duration: Option<f64>, completed: bool) -> WatchPoint {
    WatchPoint {
        position_secs: position,
        duration_secs: duration,
        completed,
    }
}

#[test]
fn watch_qualifies_at_forty_percent_or_completion() {
    assert!(watch_qualified(&point(0.0, Some(100.0), true)));
    assert!(watch_qualified(&point(0.0, None, true)));
    assert!(watch_qualified(&point(40.0, Some(100.0), false)));
    assert!(watch_qualified(&point(90.0, Some(100.0), false)));
    assert!(!watch_qualified(&point(39.0, Some(100.0), false)));
    assert!(!watch_qualified(&point(5000.0, None, false)), "no duration");
    assert!(
        !watch_qualified(&point(5000.0, Some(0.0), false)),
        "no divide by zero"
    );
    assert_eq!(super::media::WATCH_QUALIFY_FRACTION, 0.4);
}

#[test]
fn the_signal_fires_once_on_the_crossing() {
    let under = point(10.0, Some(100.0), false);
    let over = point(50.0, Some(100.0), false);
    assert!(
        crossed_watch_threshold(None, &over),
        "first qualifying report"
    );
    assert!(!crossed_watch_threshold(None, &under));
    assert!(
        crossed_watch_threshold(Some(&under), &over),
        "under to qualified"
    );
    assert!(
        !crossed_watch_threshold(Some(&over), &point(60.0, Some(100.0), false)),
        "every tick after"
    );
    assert!(
        crossed_watch_threshold(Some(&point(0.0, Some(100.0), false)), &over),
        "a re-watch fires again"
    );
}

async fn media_db() -> sqlx::SqlitePool {
    let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
    for sql in [
        "CREATE TABLE movies (id INTEGER PRIMARY KEY, tmdb_id INTEGER, title TEXT)",
        "CREATE TABLE shows (id INTEGER PRIMARY KEY, tmdb_id INTEGER, title TEXT)",
        "CREATE TABLE episodes (id INTEGER PRIMARY KEY, show_id INTEGER)",
        "CREATE TABLE media_watch_state (sub TEXT, media_kind TEXT, media_id INTEGER, position_secs INTEGER, duration_secs INTEGER, completed INTEGER)",
        "INSERT INTO movies VALUES (1, 550, 'Fight Club'), (2, NULL, 'Home video')",
        "INSERT INTO shows VALUES (10, 1399, 'GoT')",
        "INSERT INTO episodes VALUES (100, 10), (101, 10)",
        "INSERT INTO media_watch_state VALUES ('u', 'episode', 101, 50, 100, 0)",
    ] {
        sqlx::query(sql).execute(&pool).await.unwrap();
    }
    pool
}

#[tokio::test]
async fn resolves_a_movie_crossing_to_its_tmdb_id() {
    let db = media_db().await;
    let body =
        json!({ "media_kind": "movie", "media_id": 1, "position_secs": 41, "duration_secs": 100 });
    assert_eq!(
        resolve_watched(&db, "u", &body).await,
        Some((crate::stores::Kind::Movie, 550))
    );
}

#[tokio::test]
async fn maps_an_episode_to_its_show_and_skips_an_existing_crossing() {
    let db = media_db().await;
    let ep = |id: u64| json!({ "media_kind": "episode", "media_id": id, "position_secs": 60, "duration_secs": 100 });
    assert_eq!(
        resolve_watched(&db, "u", &ep(100)).await,
        Some((crate::stores::Kind::Tv, 1399))
    );
    assert_eq!(
        resolve_watched(&db, "u", &ep(101)).await,
        None,
        "already qualified"
    );
    assert_eq!(
        resolve_watched(&db, "other", &ep(101)).await,
        Some((crate::stores::Kind::Tv, 1399)),
        "another member's row is not this member's"
    );
}

#[tokio::test]
async fn ignores_under_threshold_and_titles_without_an_identity() {
    let db = media_db().await;
    for body in [
        json!({ "media_kind": "movie", "media_id": 1, "position_secs": 10, "duration_secs": 100 }),
        json!({ "media_kind": "movie", "media_id": 2, "completed": true }),
        json!({ "media_kind": "movie", "media_id": 99, "completed": true }),
        json!({ "media_kind": "movie", "media_id": "1", "completed": true }),
        json!({ "media_kind": "track", "media_id": 1, "completed": true }),
        json!({ "media_kind": "movie", "media_id": 1, "position_secs": "x", "completed": true }),
        json!([1]),
    ] {
        assert_eq!(resolve_watched(&db, "u", &body).await, None, "{body}");
    }
}

// A bulk mark is housekeeping, not a run of plays: only `POST /watch` earns the
// recommender's "watched" signal, so `/watch/bulk` and forgetting one title
// reach media-core and post no feedback, whatever their bodies carry.
#[tokio::test]
async fn only_a_single_watch_write_earns_the_watched_signal() {
    let fake = Fake::start(SECRET).await;
    fake.set_routes(vec![
        Route::json("POST", "/mc/api/media/watch", 200, json!({ "ok": true })),
        Route::json(
            "POST",
            "/mc/api/media/watch/bulk",
            200,
            json!({ "ok": true, "updated": 2 }),
        ),
        Route::json(
            "DELETE",
            "/mc/api/media/watch/episode/100",
            200,
            json!({ "ok": true }),
        ),
        Route::json("POST", "/rec/events/feedback", 200, json!({ "ok": true })),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let media = dir.path().join("media.db");
    let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}?mode=rwc", media.display()))
        .await
        .unwrap();
    for sql in [
        "CREATE TABLE movies (id INTEGER PRIMARY KEY, tmdb_id INTEGER, title TEXT)",
        "CREATE TABLE shows (id INTEGER PRIMARY KEY, tmdb_id INTEGER, title TEXT)",
        "CREATE TABLE episodes (id INTEGER PRIMARY KEY, show_id INTEGER)",
        "CREATE TABLE media_watch_state (sub TEXT, media_kind TEXT, media_id INTEGER, position_secs INTEGER, duration_secs INTEGER, completed INTEGER)",
        "INSERT INTO shows VALUES (10, 1399, 'GoT')",
        "INSERT INTO episodes VALUES (100, 10), (101, 10)",
    ] {
        sqlx::query(sql).execute(&pool).await.unwrap();
    }
    pool.close().await;
    let rec = format!("{}/rec", fake.url);
    let st = state(
        &fake,
        &dir,
        &[
            ("USE_LOCAL_RECOMMENDER", "1"),
            (
                "RECOMMENDER_EVENT_SECRET",
                "gateway-test-recommender-secret-0123456789",
            ),
            ("RECOMMENDER_URL", &rec),
        ],
    )
    .await;
    let cookie = member(&st, ALICE, "alice", "user").await;
    let app = crate::router(st);

    let marks = [
        json!({ "show_id": 10, "completed": true }),
        json!({ "show_id": 10, "season": 1, "completed": true, "media_kind": "episode", "media_id": 100 }),
    ];
    for body in &marks {
        let r = send(
            &app,
            json_req("POST", "/api/media/watch/bulk", Some(&cookie), Some(body)),
        )
        .await;
        assert_eq!(r.status, 200, "{}", r.body);
    }
    let r = send(
        &app,
        json_req(
            "DELETE",
            "/api/media/watch/episode/100",
            Some(&cookie),
            None,
        ),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let paths: Vec<String> = fake.settle().await.into_iter().map(|c| c.path).collect();
    assert_eq!(
        paths,
        [
            "/mc/api/media/watch/bulk",
            "/mc/api/media/watch/bulk",
            "/mc/api/media/watch/episode/100"
        ],
        "no recommender feedback"
    );

    // The single write it is modelled on still earns one.
    let finished =
        json!({ "media_kind": "episode", "media_id": 100, "position_secs": 0, "completed": true });
    let r = send(
        &app,
        json_req("POST", "/api/media/watch", Some(&cookie), Some(&finished)),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let paths: Vec<String> = fake.settle().await.into_iter().map(|c| c.path).collect();
    assert_eq!(paths, ["/mc/api/media/watch", "/rec/events/feedback"]);
}

// --- postures and mounts --------------------------------------------------------------

#[tokio::test]
async fn proxies_without_a_principal_in_the_dev_posture() {
    let fake = Fake::start(SECRET).await;
    fake.set_routes(vec![
        Route::json("GET", "/mc/api/media/movies", 200, json!([])),
        Route::json("GET", "/tc/api/transcode/sessions", 200, json!([])),
        Route::json("GET", "/iptv/api/iptv/categories", 200, json!([])),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let mut st = state(&fake, &dir, &[]).await;
    let mut config = (*st.config).clone();
    config.auth.internal_principal_secret = None;
    st.config = std::sync::Arc::new(config);
    let cookie = member(&st, ALICE, "alice", "user").await;
    let app = crate::router(st);
    for path in [
        "/api/media/movies",
        "/api/transcode/sessions",
        "/api/iptv/categories",
    ] {
        let r = send(&app, json_req("GET", path, Some(&cookie), None)).await;
        assert_eq!(r.status, 200, "{path}");
    }
    let calls = fake.settle().await;
    assert_eq!(calls.len(), 3);
    assert!(calls.iter().all(|c| c.principal.is_null()), "{calls:?}");
}

#[tokio::test]
async fn media_and_transcode_404_without_media_core() {
    let dir = tempfile::tempdir().unwrap();
    let st = state_in(&dir, &[]).await;
    let cookie = member(&st, ALICE, "alice", "user").await;
    let app = crate::router(st);
    for path in [
        "/api/media/movies",
        "/api/transcode/sessions",
        "/api/media/playback/movie/1",
    ] {
        let r = send(&app, json_req("GET", path, Some(&cookie), None)).await;
        assert_eq!(
            (r.status.as_u16(), r.body.as_str()),
            (404, r#"{"error":"not_found"}"#),
            "{path}"
        );
    }
}

/// Every /api/dvr route the iptv service mounts is enumerated here with its
/// gate: reads need a session, every mutation (and the rule preview) an
/// admin. Nothing listens upstream, so a request that clears its gate fails
/// at the forward instead.
#[tokio::test]
async fn dvr_series_routes_are_gated_reads_for_members_mutations_for_admins() {
    let dir = tempfile::tempdir().unwrap();
    let st = state_in(&dir, &[("DVR_ENABLED", "1")]).await;
    let user = member(&st, ALICE, "alice", "user").await;
    let app = crate::router(st);
    let reads = [
        "/api/dvr/conflicts",
        "/api/dvr/rules",
        "/api/dvr/rules/r1",
        "/api/dvr/rules/r1/upcoming",
    ];
    let writes = [
        ("PATCH", "/api/dvr/recordings/x"),
        ("POST", "/api/dvr/rules"),
        ("POST", "/api/dvr/rules/preview"),
        ("POST", "/api/dvr/rules/from-programme"),
        ("PATCH", "/api/dvr/rules/r1"),
        ("DELETE", "/api/dvr/rules/r1"),
    ];
    for path in reads {
        let r = send(&app, json_req("GET", path, None, None)).await;
        assert_eq!(r.status, 401, "{path}");
        let r = send(&app, json_req("GET", path, Some(&user), None)).await;
        assert!(
            ![401, 403, 404, 405].contains(&r.status.as_u16()),
            "{path}: {}",
            r.status
        );
    }
    let body = serde_json::json!({});
    for (method, path) in writes {
        let r = send(&app, json_req(method, path, None, Some(&body))).await;
        assert_eq!(r.status, 401, "{method} {path}");
        let r = send(&app, json_req(method, path, Some(&user), Some(&body))).await;
        assert_eq!(r.status, 403, "{method} {path}");
    }
    // Not enumerated: not routed.
    let r = send(
        &app,
        json_req("GET", "/api/dvr/rules/r1/other", Some(&user), None),
    )
    .await;
    assert_eq!(r.status, 404);
}

#[tokio::test]
async fn iptv_and_dvr_404_when_disabled_and_dvr_needs_its_flag() {
    let dir = tempfile::tempdir().unwrap();
    let st = state_in(&dir, &[("IPTV_DISABLED", "1"), ("DVR_ENABLED", "1")]).await;
    let cookie = member(&st, ALICE, "alice", "user").await;
    let app = crate::router(st);
    for path in [
        "/api/iptv/categories",
        "/api/iptv/playlist.m3u",
        "/api/dvr/recordings",
    ] {
        let r = send(&app, json_req("GET", path, Some(&cookie), None)).await;
        assert_eq!(r.status, 404, "{path}");
    }
    assert_eq!(
        send(&app, json_req("GET", "/api/health", None, None))
            .await
            .status,
        200
    );

    let dir = tempfile::tempdir().unwrap();
    let st = state_in(&dir, &[]).await;
    let cookie = member(&st, ALICE, "alice", "user").await;
    let app = crate::router(st);
    let r = send(
        &app,
        json_req("GET", "/api/dvr/recordings", Some(&cookie), None),
    )
    .await;
    assert_eq!(r.status, 404, "DVR off by default");
    let r = send(&app, json_req("GET", "/api/iptv/categories", None, None)).await;
    assert_eq!(r.status, 401, "IPTV on by default");
}

#[tokio::test]
async fn recording_markers_are_read_by_members_and_changed_by_admins() {
    let fake = Fake::start(SECRET).await;
    let base = "/iptv/api/dvr/recordings/r1/markers";
    let one = format!("{base}/7");
    fake.set_routes(vec![
        Route::json("GET", base, 200, json!({ "items": [] })),
        Route::json("PUT", base, 200, json!({ "ok": true })),
        Route::json("DELETE", &one, 200, json!({ "ok": true })),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let st = state(&fake, &dir, &[("DVR_ENABLED", "1")]).await;
    let user = member(&st, ALICE, "alice", "user").await;
    let admin = member(&st, ADMIN, "admin", "admin").await;
    let app = crate::router(st);
    let markers = "/api/dvr/recordings/r1/markers";
    let marker = "/api/dvr/recordings/r1/markers/7";
    for (method, path, cookie, status) in [
        ("GET", markers, None, 401),
        ("GET", markers, Some(&user), 200),
        ("PUT", markers, Some(&user), 403),
        ("DELETE", marker, Some(&user), 403),
        ("PUT", markers, Some(&admin), 200),
        ("DELETE", marker, Some(&admin), 200),
    ] {
        let r = send(
            &app,
            json_req(method, path, cookie.map(String::as_str), None),
        )
        .await;
        assert_eq!(r.status, status, "{method} {path}: {}", r.body);
    }
}

#[tokio::test]
async fn the_iptv_proxy_passes_a_gzipped_body_through_untouched() {
    let fake = Fake::start(SECRET).await;
    // A gzip-labelled body: the gateway must neither inflate nor re-encode it.
    let mut route = Route::json("GET", "/iptv/api/iptv/epg/grid", 200, json!(null))
        .header("content-encoding", "gzip")
        .header("connection", "keep-alive");
    route.body = "\u{1f}compressed-bytes-as-sent".into();
    let raw = route.body.clone().into_bytes();
    fake.set_routes(vec![route]);
    let dir = tempfile::tempdir().unwrap();
    let st = state(&fake, &dir, &[]).await;
    let cookie = member(&st, ALICE, "alice", "user").await;
    let app = crate::router(st);
    let req = Request::get("/api/iptv/epg/grid")
        .header("cookie", &cookie)
        .header("accept-encoding", "gzip")
        .body(Body::empty())
        .unwrap();
    let res = tower::ServiceExt::oneshot(app, req).await.unwrap();
    assert_eq!(res.status(), 200);
    assert_eq!(res.headers()["content-encoding"], "gzip");
    assert_eq!(
        res.headers()["content-length"],
        raw.len().to_string().as_str()
    );
    assert!(
        res.headers().get("connection").is_none(),
        "hop-by-hop stripped"
    );
    let body = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(
        body.as_ref(),
        raw.as_slice(),
        "the bytes as the service sent them"
    );
    let calls = fake.settle().await;
    assert_eq!(
        calls[0].headers.get("accept-encoding").map(String::as_str),
        Some("gzip")
    );
}

// A failed manifest check still returns the grant so the native player can
// retry. Neither the playlist nor optional previews may strand the request.
async fn playback_with_slow_probe(slow_path: Option<&str>) -> Vec<super::fake::Call> {
    let fake = Fake::start(SECRET).await;
    let asset = |name: &str, body: &str| Route {
        slow: slow_path == Some(name),
        body: body.into(),
        ..Route::json(
            "GET",
            &format!("/tc/api/transcode/session/s9/{name}"),
            200,
            Value::Null,
        )
    };
    let playlist = if slow_path == Some("iframe.m3u8") {
        "#EXTM3U\n#EXTINF:3,\nseg_00000.ts\n"
    } else {
        "#EXTM3U\n"
    };
    fake.set_routes(vec![
        Route::json(
            "POST",
            "/mc/api/media/play/movie/7/grant",
            200,
            json!({ "directPlay": false }),
        ),
        Route::json(
            "GET",
            "/mc/api/media/stream/movie/7",
            200,
            json!({ "sessionId": "s9", "manifestUrl": "/api/transcode/session/s9/index.m3u8", "videoCopied": true }),
        ),
        asset("index.m3u8", playlist),
        asset("iframe.m3u8", ""),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let mut st = state(&fake, &dir, &[]).await;
    let timings = Timings {
        ready_deadline: Duration::from_millis(400),
        ready_poll: Duration::from_millis(50),
    };
    st.proxy = std::sync::Arc::new(Proxy::new(timings, &st.config));
    let cookie = member(&st, ADMIN, "admin", "admin").await;
    let app = crate::router(st);
    let started = Instant::now();
    let req = json_req(
        "POST",
        "/api/media/playback/movie/7",
        Some(&cookie),
        Some(&json!({})),
    );
    let r = tokio::time::timeout(Duration::from_secs(3), send(&app, req))
        .await
        .expect("a slow probe exceeded the playback startup budget");
    let took = started.elapsed();
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(took < Duration::from_secs(3), "{took:?}");
    let b: Value = serde_json::from_str(&r.body).unwrap();
    assert_eq!(b["delivery"], "hls");
    assert_eq!(b["trickplayUrl"], Value::Null);
    assert_eq!(b["videoCopied"], true);
    fake.settle().await
}

#[tokio::test]
async fn repair_grant_requests_video_reencoding_and_keeps_the_requested_position() {
    let fake = Fake::start(SECRET).await;
    fake.set_routes(vec![
        Route::json(
            "POST",
            "/mc/api/media/play/movie/7/grant",
            200,
            json!({"directPlay": true}),
        ),
        Route::json(
            "GET",
            "/mc/api/media/stream/movie/7",
            200,
            json!({"sessionId":"s7","manifestUrl":"/api/transcode/session/s7/index.m3u8"}),
        ),
        Route {
            body: "#EXTM3U\n#EXTINF:2,\npart.ts\n".into(),
            ..Route::json(
                "GET",
                "/tc/api/transcode/session/s7/index.m3u8",
                200,
                Value::Null,
            )
        },
    ]);
    let dir = tempfile::tempdir().unwrap();
    let st = state(&fake, &dir, &[]).await;
    let cookie = member(&st, ADMIN, "admin", "admin").await;
    let r = send(
        &crate::router(st),
        json_req(
            "POST",
            "/api/media/playback/movie/7",
            Some(&cookie),
            Some(&json!({"force_reencode":true,"start_secs":82})),
        ),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let grant: Value = serde_json::from_str(&r.body).unwrap();
    assert_eq!(grant["delivery"], "hls");
    assert!(grant.get("videoCopied").is_none());
    let calls = fake.settle().await;
    let stream = calls
        .iter()
        .find(|c| c.path == "/mc/api/media/stream/movie/7")
        .unwrap();
    for parameter in [
        "start_secs=82",
        "force_transcode=true",
        "force_reencode=true",
    ] {
        assert!(stream.query.contains(parameter), "{}", stream.query);
    }
}

#[tokio::test]
async fn the_capability_deadline_reports_a_retryable_timeout_without_details() {
    let fake = Fake::start(SECRET).await;
    fake.set_routes(vec![Route::json(
        "POST",
        "/mc/api/media/play/movie/7/grant",
        504,
        json!({"error":"upstream_timeout","service":"media-core","message":"internal text"}),
    )]);
    let dir = tempfile::tempdir().unwrap();
    let st = state(&fake, &dir, &[]).await;
    let cookie = member(&st, ADMIN, "admin", "admin").await;
    let res = send(
        &crate::router(st),
        json_req(
            "POST",
            "/api/media/playback/movie/7",
            Some(&cookie),
            Some(&json!({})),
        ),
    )
    .await;
    assert_eq!(res.status, 504);
    assert_eq!(
        serde_json::from_str::<Value>(&res.body).unwrap(),
        json!({"error":"transcode_planning_timeout"})
    );
}

#[tokio::test]
async fn planning_errors_preserve_only_the_public_error_code() {
    for (upstream, code, want, public) in [
        (
            504,
            "transcode_planning_timeout",
            504,
            "transcode_planning_timeout",
        ),
        (
            415,
            "dolby_vision_unsupported",
            415,
            "dolby_vision_unsupported",
        ),
        (504, "upstream_timeout", 504, "transcode_planning_timeout"),
        (504, "upstream_unreachable", 502, "transcode_start_failed"),
        (502, "upstream_timeout", 502, "transcode_start_failed"),
        (415, "private_error", 502, "transcode_start_failed"),
        (503, "private_error", 503, "transcoder_unavailable"),
    ] {
        let fake = Fake::start(SECRET).await;
        fake.set_routes(vec![
            Route::json(
                "POST",
                "/mc/api/media/play/movie/7/grant",
                200,
                json!({"directPlay":false}),
            ),
            Route::json(
                "GET",
                "/mc/api/media/stream/movie/7",
                upstream,
                json!({"error":code,"detail":"internal test text"}),
            ),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let st = state(&fake, &dir, &[]).await;
        let cookie = member(&st, ADMIN, "admin", "admin").await;
        let r = send(
            &crate::router(st),
            json_req(
                "POST",
                "/api/media/playback/movie/7",
                Some(&cookie),
                Some(&json!({})),
            ),
        )
        .await;
        assert_eq!(r.status, want);
        let body: Value = serde_json::from_str(&r.body).unwrap();
        assert_eq!(body, json!({"error": public}));
    }
}

// Subtitles never stand between a viewer and a direct-play grant: it says
// where to ask for the tracks, and asks nothing itself.
#[tokio::test]
async fn a_direct_play_grant_looks_up_no_subtitles() {
    let fake = Fake::start(SECRET).await;
    fake.set_routes(vec![Route::json(
        "POST",
        "/mc/api/media/play/movie/7/grant",
        200,
        json!({ "directPlay": true, "file": { "duration_secs": 60 } }),
    )]);
    let dir = tempfile::tempdir().unwrap();
    let st = state(&fake, &dir, &[]).await;
    let cookie = member(&st, ADMIN, "admin", "admin").await;
    let r = send(
        &crate::router(st),
        json_req(
            "POST",
            "/api/media/playback/movie/7",
            Some(&cookie),
            Some(&json!({})),
        ),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let grant: Value = serde_json::from_str(&r.body).unwrap();
    assert_eq!(grant["subtitles"], json!([]));
    assert!(
        grant["subtitlesUrl"]
            .as_str()
            .unwrap()
            .starts_with("/api/media/stream/movie/7/subtitles?t=")
    );
    assert_eq!(fake.settle().await.len(), 1, "only the capability grant");
}

#[test]
fn a_subtitle_list_is_rebuilt_and_tokened() {
    use super::media::tokened_subtitle_list;
    let listed = json!({
        "subtitles": [
            { "key": "emb-2", "url": "/a/emb-2.vtt", "language": "eng", "forced": true,
              "source": "embedded", "path": "/lib/secret.mkv" },
            { "key": "gen-1", "url": "/a/gen-1.vtt?v=1", "source": "generated", "shifted": true },
            { "key": "emb 3", "url": "/a/x.vtt" },
            { "key": "emb-4", "url": "//evil.example/x.vtt" },
            { "key": "emb-5", "url": "relative.vtt" },
        ],
        "pending": true,
    });

    let out: Value =
        serde_json::from_str(&tokened_subtitle_list(listed.to_string().as_bytes(), "TOK").unwrap())
            .unwrap();

    assert_eq!(
        out,
        json!({
            "subtitles": [
                { "key": "emb-2", "url": "/a/emb-2.vtt?t=TOK", "language": "eng", "title": null,
                  "forced": true, "sdh": false, "source": "embedded", "shifted": false },
                { "key": "gen-1", "url": "/a/gen-1.vtt?v=1&t=TOK", "language": null, "title": null,
                  "forced": false, "sdh": false, "source": "generated", "shifted": true },
            ],
            "pending": true,
        })
    );
    assert!(tokened_subtitle_list(b"[]", "TOK").is_none());
    assert!(tokened_subtitle_list(b"{\"subtitles\":null}", "TOK").is_none());
}

#[tokio::test]
async fn the_readiness_poll_is_bounded_by_wall_clock() {
    let calls = playback_with_slow_probe(None).await;
    assert!(!calls.iter().any(|c| c.path.ends_with("iframe.m3u8")));
    let probes = calls
        .iter()
        .filter(|c| c.path.ends_with("index.m3u8"))
        .count();
    assert!((2..=10).contains(&probes), "{probes} probes");
}

#[tokio::test]
async fn readiness_deadline_includes_a_stalled_response_body() {
    let calls = playback_with_slow_probe(Some("index.m3u8")).await;
    assert!(calls.iter().any(|c| c.path.ends_with("index.m3u8")));
    assert!(!calls.iter().any(|c| c.path.ends_with("iframe.m3u8")));
}

#[tokio::test]
async fn a_stalling_preview_cannot_hold_up_ready_video() {
    let calls = playback_with_slow_probe(Some("iframe.m3u8")).await;
    assert!(calls.iter().any(|c| c.path.ends_with("iframe.m3u8")));
}

// --- an unreachable upstream never logs the stream token -------------------------------

#[tokio::test]
async fn an_unreachable_upstream_logs_no_url_or_token() {
    crate::testutil::capture_logs();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let origin = format!("http://127.0.0.1:{port}");
    let url = format!("{origin}/api/iptv/stream/1?t=SECRET-STREAM-TOKEN");
    let config = crate::testutil::config(&[("IPTV_SERVICE_URL", &origin)]);
    let r = Proxy::new(Timings::default(), &config)
        .dial(
            "iptv",
            Method::GET,
            &url,
            HeaderMap::new(),
            None::<reqwest::Body>,
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
    assert_eq!(r.status(), StatusCode::GATEWAY_TIMEOUT);
    let logs = crate::testutil::logs();
    assert!(logs.contains("iptv upstream_unreachable"), "{logs}");
    assert!(!logs.contains("SECRET-STREAM-TOKEN"), "{logs}");
    assert!(!logs.contains(&url), "{logs}");
}

// ---- append_token_to_manifest property (fix c1ff7c0) --------------------------------

mod token_props {
    use super::append_token_to_manifest;
    use proptest::prelude::*;

    fn tokenized(uri: &str, token: &str) -> String {
        let sep = if uri.contains('?') { '&' } else { '?' };
        format!("{uri}{sep}t={token}")
    }

    fn relative() -> impl Strategy<Value = String> {
        (
            "[a-z0-9_]{1,10}",
            prop::sample::select(vec![".ts", ".m4s", ".m3u8", ".mp4"]),
            prop::option::of("[a-z]{1,3}=[0-9]{1,3}"),
        )
            .prop_map(|(stem, ext, query)| match query {
                Some(q) => format!("{stem}{ext}?{q}"),
                None => format!("{stem}{ext}"),
            })
    }

    fn absolute() -> impl Strategy<Value = String> {
        (
            prop::sample::select(vec!["http://", "https://", "HTTPS://", "Http://"]),
            "[a-z]{1,8}\\.example/[a-z0-9_]{1,12}\\.(ts|m3u8)",
        )
            .prop_map(|(scheme, rest)| format!("{scheme}{rest}"))
    }

    /// A URI the manifest names, and what the proxy must turn it into.
    fn uri(token: String) -> impl Strategy<Value = (String, String)> {
        prop_oneof![
            relative().prop_map(move |u| {
                let t = tokenized(&u, &token);
                (u, t)
            }),
            absolute().prop_map(|u| (u.clone(), u)),
        ]
    }

    /// One manifest line and the line the proxy must emit for it.
    fn line(token: String) -> impl Strategy<Value = (String, String)> {
        let attr_tag = (
            prop::sample::select(vec![
                "#EXT-X-MAP:",
                "#EXT-X-I-FRAME-STREAM-INF:BANDWIDTH=90000,",
                "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"eng\",",
            ]),
            prop::collection::vec((uri(token.clone()), any::<bool>()), 1..3),
        )
            .prop_map(|(tag, uris)| {
                let (mut input, mut want) = (tag.to_string(), tag.to_string());
                for (i, ((u, t), double)) in uris.iter().enumerate() {
                    let q = if *double { '"' } else { '\'' };
                    let comma = if i == 0 { "" } else { "," };
                    input.push_str(&format!("{comma}URI={q}{u}{q}"));
                    want.push_str(&format!("{comma}URI={q}{t}{q}"));
                }
                (input, want)
            });
        prop_oneof![
            // Bare asset lines; the proxy trims them.
            (uri(token), "[ \t]{0,2}", "[ \t]{0,2}")
                .prop_map(|((u, t), a, b)| (format!("{a}{u}{b}"), t)),
            attr_tag,
            // Tags without a URI attribute and blank lines pass through.
            prop::sample::select(vec![
                "#EXTM3U",
                "#EXT-X-VERSION:7",
                "#EXT-X-TARGETDURATION:6",
                "#EXTINF:6.000000,",
                "#EXT-X-ENDLIST",
                "#EXT-X-STREAM-INF:BANDWIDTH=4000000,CODECS=\"avc1.640028\"",
                "",
            ])
            .prop_map(|s| (s.to_string(), s.to_string())),
        ]
    }

    fn manifest() -> impl Strategy<Value = (String, String, String)> {
        "[A-Za-z0-9_-]{1,24}".prop_flat_map(|token| {
            prop::collection::vec(line(token.clone()), 0..12).prop_map(move |lines| {
                let input: Vec<_> = lines.iter().map(|(i, _)| i.as_str()).collect();
                let want: Vec<_> = lines.iter().map(|(_, w)| w.as_str()).collect();
                (token.clone(), input.join("\n"), want.join("\n"))
            })
        })
    }

    proptest! {
        /// Fix c1ff7c0: the I-frame playlist's quoted URI= went out without the
        /// token and 401'd. Every relative URI a player fetches, bare or in a
        /// quoted URI= attribute of any tag, carries the token exactly once;
        /// absolute URIs, other tags and blank lines are left as they were, and
        /// the manifest keeps its line count.
        #[test]
        fn every_relative_uri_in_a_manifest_carries_the_token(
            (token, input, want) in manifest(),
        ) {
            let got = append_token_to_manifest(&input, &token);
            prop_assert_eq!(got.split('\n').count(), input.split('\n').count());
            prop_assert_eq!(got, want);
        }
    }
}

/// A packaged TV app reads media by its stream token alone, and nothing else.
#[tokio::test]
async fn packaged_apps_read_streams_the_server_served_on_their_token() {
    let fake = Fake::start(SECRET).await;
    let asset = |name: &str, status: u16, body: &str| Route {
        body: body.into(),
        ..Route::json(
            "GET",
            &format!("/tc/api/transcode/session/s1/{name}"),
            status,
            Value::Null,
        )
    };
    fake.set_routes(vec![
        asset("index.m3u8", 200, "#EXTM3U\n#EXTINF:3,\nseg_00000.ts\n"),
        asset("seg_00000.ts", 200, "bytes"),
        asset("sub_0.vtt", 200, "WEBVTT\n"),
        asset("gone.ts", 404, "{}"),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let st = state(&fake, &dir, &[("ALLOWED_ORIGINS", "https://app.example")]).await;
    let cookie = member(&st, ADMIN, "admin", "admin").await;
    let secret = st.config.auth.stream_token_secret.clone();
    let sign = |sid: &str| {
        crate::media_token::sign(
            &secret,
            ADMIN,
            &crate::media_token::session_resource_id(sid),
            crate::media_token::HLS,
            600,
        )
    };
    let (own, other) = (sign("s1"), sign("s2"));
    let app = crate::router(st.clone());
    let call = async |method: &str, path: String, origin: &str, extra: &[(&str, &str)]| {
        let mut req = Request::builder()
            .method(method)
            .uri(path)
            .header("origin", origin);
        for (k, v) in extra {
            req = req.header(*k, *v);
        }
        let r = send(&app, req.body(Body::empty()).unwrap()).await;
        let acao = r.headers.get("access-control-allow-origin");
        let readable = acao.map(|v| v.to_str().unwrap().to_string());
        (r.status.as_u16(), readable, r.headers)
    };
    let url = |file: &str, t: &str| format!("/api/transcode/session/s1/{file}?t={t}");
    for origin in auth::csrf::PACKAGED_APP_ORIGINS {
        for file in ["index.m3u8", "seg_00000.ts", "sub_0.vtt"] {
            let (status, readable, headers) = call("GET", url(file, &own), origin, &[]).await;
            assert_eq!(
                (status, readable.as_deref()),
                (200, Some(*origin)),
                "{file}"
            );
            assert!(headers.get("access-control-allow-credentials").is_none());
            for t in ["", "junk", other.as_str()] {
                let (status, readable, _) = call("GET", url(file, t), origin, &[]).await;
                assert_eq!((status, readable), (401, None), "{file} {t:?}");
            }
            let with_cookie = [("cookie", cookie.as_str())];
            let got = call("GET", url(file, &own), origin, &with_cookie).await;
            assert_eq!(got.1, None, "{file} with a cookie");
        }
        assert_eq!(call("GET", url("gone.ts", &own), origin, &[]).await.1, None);
        // The token opens its media, not the rest of the API, and never a write.
        for path in [
            "/api/me",
            "/api/limits",
            "/api/version",
            "/api/iptv/playlist.m3u",
        ] {
            let got = call("GET", format!("{path}?t={own}"), origin, &[]).await;
            assert_eq!(got.1, None, "{path}");
        }
        let got = call("POST", url("stop", &own), origin, &[]).await;
        assert_eq!((got.0, got.1), (403, None));
    }
    let got = call("GET", url("index.m3u8", &own), "https://evil.example", &[]).await;
    assert_eq!(got.1, None);
}
