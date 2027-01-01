//! Edge cases the goldens do not reach. Carried over from
//! app.logRedaction.test.ts, app.onError.test.ts, app.security.test.ts,
//! app.limits-*.test.ts, app.media-gate.test.ts, app.iptv-disabled.test.ts,
//! notConfigured.test.ts and routes/version.test.ts.

use axum::body::Body;
use axum::http::Request;
use axum::routing::get;
use serde_json::{Value, json};

use super::*;
use crate::testutil::*;

#[test]
fn redacts_secret_query_values() {
    for (line, want) in [
        (
            "<-- GET /api/iptv/stream/segment?u=eyJhbGciOiJIUzI1NiJ9.SECRET.sig",
            "<-- GET /api/iptv/stream/segment?u=[redacted]",
        ),
        (
            "--> GET /api/iptv/stream/live/42.ts?t=TOPSECRET 200 5ms",
            "--> GET /api/iptv/stream/live/42.ts?t=[redacted] 200 5ms",
        ),
        (
            "<-- GET /api/media/stream?rid=media:9&t=ABC.def.ghi&x=1",
            "<-- GET /api/media/stream?rid=media:9&t=[redacted]&x=1",
        ),
        (
            "<-- POST /api/auth/x?pinId=987654321&inviteCode=INVITE-SECRET&safe=1",
            "<-- POST /api/auth/x?pinId=[redacted]&inviteCode=[redacted]&safe=1",
        ),
        (
            "<-- GET /api/auth/workos/start?invite=INVITE-SECRET&intent=web",
            "<-- GET /api/auth/workos/start?invite=[redacted]&intent=web",
        ),
        (
            "<-- GET /api/auth/workos/callback?code=01JAUTHCODE&state=n0nce",
            "<-- GET /api/auth/workos/callback?code=[redacted]&state=n0nce",
        ),
        (
            "<-- GET /api/x?TOKEN=a&ID_TOKEN=b",
            "<-- GET /api/x?TOKEN=[redacted]&ID_TOKEN=[redacted]",
        ),
        ("--> GET /api/health 200 1ms", "--> GET /api/health 200 1ms"),
        (
            "<-- GET /api/iptv/epg/grid?type=full",
            "<-- GET /api/iptv/epg/grid?type=full",
        ),
    ] {
        assert_eq!(redact_request_secrets(line), want);
    }
}

/// The edge layers around one extra route.
async fn edge_with(route: Router) -> (tempfile::TempDir, Router) {
    let dir = tempfile::tempdir().unwrap();
    let st = state_in(&dir, &[("ALLOWED_ORIGINS", "https://app.example")]).await;
    let app = edge(route, &st);
    (dir, app)
}

async fn boom() -> &'static str {
    panic!("boom-secret-detail")
}

#[tokio::test]
async fn a_handler_panic_is_a_generic_500_with_the_request_id() {
    capture_logs();
    let (_dir, app) = edge_with(Router::new().route("/api/boom", get(boom))).await;
    let r = send(
        &app,
        Request::get("/api/boom")
            .header("x-request-id", "panic-1")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(r.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(r.body, r#"{"error":"internal"}"#);
    assert_eq!(r.headers["x-request-id"], "panic-1");
    assert_eq!(r.headers["x-frame-options"], "DENY");
    let logs = logs();
    assert!(
        logs.contains("unhandled error") && logs.contains("panic-1"),
        "{logs}"
    );
    assert!(
        logs.contains("boom-secret-detail"),
        "the detail is logged, not answered"
    );
    assert!(logs.contains("--> GET /api/boom 500"), "{logs}");
}

#[tokio::test]
async fn health_is_503_when_server_db_is_down() {
    let dir = tempfile::tempdir().unwrap();
    let st = state_in(&dir, &[]).await;
    let app = router(st.clone());
    assert_eq!(
        send(&app, get_req("/api/health")).await.body,
        r#"{"ok":true}"#
    );
    st.auth.pool.close().await;
    let r = send(&app, get_req("/api/health")).await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(r.body, r#"{"ok":false,"reason":"db_unavailable"}"#);
}

#[tokio::test]
async fn control_bodies_under_the_limit_reach_the_route() {
    let (_dir, app) = edge_with(Router::new().route(
        "/api/media/echo",
        axum::routing::post(|body: String| async move { body.len().to_string() }),
    ))
    .await;
    let post = |body: Body| {
        Request::post("/api/media/echo")
            .header("origin", "https://app.example")
            .body(body)
            .unwrap()
    };
    let r = send(
        &app,
        post(Body::from(vec![b'x'; SIDECAR_CONTROL_BODY_LIMIT])),
    )
    .await;
    assert_eq!((r.status, r.body.as_str()), (StatusCode::OK, "1048576"));
    let r = send(
        &app,
        post(Body::from(vec![b'x'; SIDECAR_CONTROL_BODY_LIMIT + 1])),
    )
    .await;
    assert_eq!(r.status, StatusCode::PAYLOAD_TOO_LARGE);
    // Other prefixes are not limited here.
    let (_dir, app) = edge_with(Router::new().route(
        "/api/mediax",
        axum::routing::post(|body: String| async move { body.len().to_string() }),
    ))
    .await;
    let r = send(
        &app,
        Request::post("/api/mediax")
            .header("origin", "https://app.example")
            .body(Body::from(vec![b'x'; SIDECAR_CONTROL_BODY_LIMIT + 1]))
            .unwrap(),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
}

#[tokio::test]
async fn unknown_paths_and_wrong_methods_are_the_json_404() {
    let dir = tempfile::tempdir().unwrap();
    let app = router(state_in(&dir, &[]).await);
    for req in [
        get_req("/api/nope"),
        get_req("/settings"), // SPA off
        Request::post("/api/health").body(Body::empty()).unwrap(),
        Request::delete("/api/me").body(Body::empty()).unwrap(),
    ] {
        let r = send(&app, req).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND);
        assert_eq!(r.body, r#"{"error":"not_found"}"#);
    }
}

#[tokio::test]
async fn tmdb_art_redirects_to_the_cdn_without_media_core() {
    let dir = tempfile::tempdir().unwrap();
    let app = router(state_in(&dir, &[]).await);
    for (path, want) in [
        ("/api/media/images/tmdb/abc.jpg?w=342", "w342/abc.jpg"),
        ("/api/media/images/tmdb/abc.jpg?w=200", "w342/abc.jpg"),
        ("/api/media/images/tmdb/Ab9.png?w=92", "w92/Ab9.png"),
        ("/api/media/images/tmdb/abc.jpg?w=1280", "original/abc.jpg"),
        ("/api/media/images/tmdb/abc.jpg", "w500/abc.jpg"),
    ] {
        let r = send(&app, get_req(path)).await;
        assert_eq!(r.status, StatusCode::TEMPORARY_REDIRECT, "{path}");
        assert_eq!(
            r.headers[header::LOCATION],
            format!("https://image.tmdb.org/t/p/{want}"),
            "{path}"
        );
    }
    for path in [
        "/api/media/images/tmdb/a.gif",
        "/api/media/images/tmdb/a%2F..%2Fb.jpg",
        "/api/media/images/album/7",
        "/api/media/movies",
    ] {
        let r = send(&app, get_req(path)).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{path}");
    }
}

#[tokio::test]
async fn the_spa_never_answers_api_paths_or_writes() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("dist")).unwrap();
    std::fs::write(dir.path().join("dist/index.html"), "<!doctype html>").unwrap();
    let mut st = state_in(&dir, &[]).await;
    st.spa_dir = Some(dir.path().join("dist"));
    let app = router(st);
    assert_eq!(
        send(&app, get_req("/deep/link")).await.body,
        "<!doctype html>"
    );
    for req in [
        get_req("/api/definitely-not-a-route"),
        get_req("/apiary"), // Hono's startsWith('/api') rule
        Request::post("/deep/link").body(Body::empty()).unwrap(),
    ] {
        let r = send(&app, req).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND);
        assert_eq!(r.headers["content-type"], "application/json");
    }
}

#[tokio::test]
async fn pages_carry_the_script_policy_and_api_answers_do_not() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("dist")).unwrap();
    std::fs::write(dir.path().join("dist/index.html"), "<!doctype html>").unwrap();
    let mut st = state_in(&dir, &[]).await;
    st.spa_dir = Some(dir.path().join("dist"));
    let app = router(st);
    for path in ["/", "/deep/link"] {
        let r = send(&app, get_req(path)).await;
        // Watched, not enforced: only the framing rule can refuse anything.
        assert_eq!(
            r.headers["content-security-policy"], "frame-ancestors 'none'",
            "{path}"
        );
        assert_eq!(
            r.headers["content-security-policy-report-only"],
            include_str!("../csp.txt"),
            "{path}"
        );
    }
    let r = send(&app, get_req("/api/health")).await;
    assert_eq!(
        r.headers["content-security-policy"],
        "frame-ancestors 'none'"
    );
    assert!(
        !r.headers
            .contains_key("content-security-policy-report-only")
    );
}

#[tokio::test]
async fn request_ids_follow_honos_rule() {
    let dir = tempfile::tempdir().unwrap();
    let app = router(state_in(&dir, &[]).await);
    let echo = |id: String| {
        let app = app.clone();
        async move {
            let r = send(
                &app,
                Request::get("/api/health")
                    .header("x-request-id", &id)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
            r.headers["x-request-id"].to_str().unwrap().to_string()
        }
    };
    let ok = "a".repeat(255);
    assert_eq!(echo(ok.clone()).await, ok);
    assert_eq!(echo("A_b-c=".into()).await, "A_b-c=");
    for bad in ["a".repeat(256), "a b".into(), "a.b".into(), "".into()] {
        let id = echo(bad.clone()).await;
        assert_ne!(id, bad);
        assert_eq!(id.len(), 36);
    }
}

#[tokio::test]
async fn cors_is_off_without_allowed_origins() {
    let dir = tempfile::tempdir().unwrap();
    let app = router(state_in(&dir, &[]).await);
    let r = send(
        &app,
        Request::get("/api/health")
            .header("origin", "https://app.example")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert!(r.headers.get("access-control-allow-origin").is_none());
}

#[tokio::test]
async fn packaged_app_origins_pair_or_carry_a_live_device_token() {
    const WRITES: &[(&str, &str)] = &[
        ("POST", "/api/setup/claim"),
        ("POST", "/api/auth/local/login"),
        ("POST", "/api/auth/plex/check"),
        ("POST", "/api/auth/logout"),
        ("POST", "/api/auth/device/link/claim"),
        ("DELETE", "/api/account/self"),
        ("PUT", "/api/watchlist/movie/1"),
    ];
    let sub = "google:1234567890";
    for origins in ["", "https://app.example"] {
        let dir = tempfile::tempdir().unwrap();
        let env = [("ALLOWED_ORIGINS", origins), ("ADMIN_SUBS", sub)];
        let st = state_in(&dir, &env).await;
        let device_id = "01J0000000000000000000000A";
        let token = auth::device_tokens::mint(
            &st.auth.pool,
            st.auth.device_keys.as_deref().unwrap(),
            &auth::device_tokens::MintInput {
                sub,
                role: auth::Role::Admin,
                auth_mode: auth::AuthMode::Google,
                device_id,
                device_platform: "tv",
                device_name: "TV",
                username: None,
                server_id: "s",
                admin_allowed: true,
            },
        )
        .await
        .unwrap();
        let app = router(st.clone());
        for origin in auth::csrf::PACKAGED_APP_ORIGINS {
            let call = async |method: &str, path: &str, extra: &[(&str, &str)]| {
                let mut req = Request::builder()
                    .method(method)
                    .uri(path)
                    .header("origin", *origin)
                    .header("content-type", "application/json");
                for (k, v) in extra {
                    req = req.header(*k, *v);
                }
                let r = send(&app, req.body(Body::from("{}")).unwrap()).await;
                assert!(r.headers.get("access-control-allow-credentials").is_none());
                let readable = r.headers.get("access-control-allow-origin").is_some();
                (r.status, readable)
            };
            let live = format!("Bearer {token}");
            let refused = [
                vec![],
                vec![("authorization", "Bearer junk")],
                vec![("authorization", "Bearer ")],
                vec![("authorization", live.as_str()), ("cookie", "a=b")],
            ];
            for headers in &refused {
                for (method, path) in WRITES {
                    let got = call(method, path, headers).await;
                    assert_eq!(got, (StatusCode::FORBIDDEN, false), "{method} {path}");
                }
                for path in ["/api/me", "/api/limits", "/api/version", "/nowhere"] {
                    assert!(!call("GET", path, headers).await.1, "{path}");
                }
            }
            let bearer = [("authorization", live.as_str())];
            assert_eq!(
                call("GET", "/api/me", &bearer).await,
                (StatusCode::OK, true)
            );
            let (status, readable) = call("POST", "/api/auth/device/link/claim", &bearer).await;
            assert!(status != StatusCode::FORBIDDEN && readable);

            let preflight = [("access-control-request-method", "GET")];
            let got = call("OPTIONS", "/api/me", &preflight).await;
            assert_eq!(got, (StatusCode::NO_CONTENT, true));
            for path in ["/api/auth/device/link/start", "/api/auth/device/link/poll"] {
                let (status, readable) = call("POST", path, &[]).await;
                assert!(status != StatusCode::FORBIDDEN && readable, "{path}");
                let got = call("POST", path, &[("cookie", "a=b")]).await;
                assert_eq!(got, (StatusCode::FORBIDDEN, false), "{path}");
            }
        }
        auth::device_tokens::cascade_revoke_for_sub(&st.auth.pool, sub, "test")
            .await
            .unwrap();
        for (method, path) in [("GET", "/api/me"), ("PUT", "/api/watchlist/movie/1")] {
            let req = Request::builder()
                .method(method)
                .uri(path)
                .header("origin", "null")
                .header("authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap();
            let r = send(&app, req).await;
            assert!(r.status == StatusCode::UNAUTHORIZED || r.status == StatusCode::FORBIDDEN);
            assert!(r.headers.get("access-control-allow-origin").is_none());
        }
        let other = Request::get("/api/me")
            .header("origin", "https://evil.example")
            .header("authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        let r = send(&app, other).await;
        assert!(r.headers.get("access-control-allow-origin").is_none());
    }
}

async fn limits_body(extra: &[(&str, &str)], cookie: bool) -> Value {
    let dir = tempfile::tempdir().unwrap();
    let st = state_in(&dir, extra).await;
    let mut req = Request::get("/api/limits");
    if cookie {
        let s = auth::session::Session {
            sub: "google:1234567890".into(),
            username: "G".into(),
            role: auth::Role::User,
            auth_mode: auth::AuthMode::Google,
            plex_auth_token: None,
        };
        let token = auth::session::mint(&st.auth.session_key, &s, chrono::Utc::now().timestamp());
        req = req.header("cookie", format!("eex.session={token}"));
    }
    let r = send(&router(st), req.body(Body::empty()).unwrap()).await;
    serde_json::from_str(&r.body).unwrap()
}

#[tokio::test]
async fn limits_flags_follow_the_config() {
    let b = limits_body(&[], false).await;
    assert_eq!(
        b,
        json!({
            "minFreeGb": 100, "maxMovieGb": 10, "maxTvGbPerEpisode": 5,
            "useLocalRecommender": false, "defaultProfileName": "choose me",
            "defaultSonarrRootFolderPath": null, "defaultRadarrRootFolderPath": null,
            "iptvEnabled": true, "mediaEnabled": false, "musicEnabled": false,
            "youtubeEnabled": false, "sonarrEnabled": false, "radarrEnabled": false,
            "sabEnabled": false, "accountDeletionEnabled": true, "dvrEnabled": false,
            "themeMusicEnabled": false, "plainSearchEnabled": false,
            "momentsEnabled": false, "layout": true, "agents": true,
        })
    );
    // Music and YouTube need the media proxy too.
    let b = limits_body(
        &[
            ("MUSIC_LIBRARY_PATHS", "/m"),
            ("YOUTUBE_LIBRARY_PATHS", "/y"),
        ],
        false,
    )
    .await;
    assert_eq!(
        (b["musicEnabled"].clone(), b["youtubeEnabled"].clone()),
        (json!(false), json!(false))
    );
    let b = limits_body(
        &[("USE_MEDIA_CORE", "1"), ("YOUTUBE_LIBRARY_PATHS", "/y")],
        false,
    )
    .await;
    assert_eq!(
        (
            b["mediaEnabled"].clone(),
            b["musicEnabled"].clone(),
            b["youtubeEnabled"].clone()
        ),
        (json!(true), json!(false), json!(true))
    );
    // Theme music follows the media proxy unless the install turns it off.
    assert_eq!(b["themeMusicEnabled"], json!(true));
    // Room correction is an opt-in, and lives in media-core.
    assert_eq!(b.get("roomCorrection"), None);
    let b = limits_body(&[("ROOM_CORRECTION_ENABLED", "1")], false).await;
    assert_eq!(b.get("roomCorrection"), None);
    let b = limits_body(
        &[("USE_MEDIA_CORE", "1"), ("ROOM_CORRECTION_ENABLED", "1")],
        false,
    )
    .await;
    assert_eq!(b["roomCorrection"], json!(true));
    let b = limits_body(
        &[("USE_MEDIA_CORE", "1"), ("THEME_MUSIC_DISABLED", "1")],
        false,
    )
    .await;
    assert_eq!(b["themeMusicEnabled"], json!(false));
    // Decoders are off, and absent, unless named; unknown names are dropped.
    let b = limits_body(&[], false).await;
    assert!(b.get("originalDecoders").is_none());
    let b = limits_body(
        &[(
            "ORIGINAL_DECODERS",
            " DolbyVision7, dts,dtsunpublished,other",
        )],
        false,
    )
    .await;
    assert_eq!(
        b["originalDecoders"],
        json!(["dts", "dtsUnpublished", "dolbyVision7"])
    );
    // Plain-language search needs the flag and the local recommender.
    let rec = [
        ("USE_LOCAL_RECOMMENDER", "1"),
        ("RECOMMENDER_EVENT_SECRET", "rec-secret"),
    ];
    for (env, on) in [
        (rec.to_vec(), false),
        (vec![("PLAIN_SEARCH_ENABLED", "1")], false),
        ([&rec[..], &[("PLAIN_SEARCH_ENABLED", "1")]].concat(), true),
    ] {
        assert_eq!(
            limits_body(&env, false).await["plainSearchEnabled"],
            json!(on),
            "{env:?}"
        );
    }
    // Remembered lines are media-core's.
    for (env, on) in [
        (vec![("USE_MEDIA_CORE", "1")], false),
        (vec![("MOMENTS_ENABLED", "1")], false),
        (
            vec![("USE_MEDIA_CORE", "1"), ("MOMENTS_ENABLED", "1")],
            true,
        ),
    ] {
        assert_eq!(
            limits_body(&env, false).await["momentsEnabled"],
            json!(on),
            "{env:?}"
        );
    }
    // DVR needs IPTV.
    let b = limits_body(&[("DVR_ENABLED", "1"), ("IPTV_DISABLED", "1")], false).await;
    assert_eq!(
        (b["iptvEnabled"].clone(), b["dvrEnabled"].clone()),
        (json!(false), json!(false))
    );
    let b = limits_body(&[("SAB_API_KEY", "k"), ("RADARR_API_KEY", "k")], false).await;
    assert_eq!(
        (b["sabEnabled"].clone(), b["radarrEnabled"].clone()),
        (json!(true), json!(true))
    );
}

#[tokio::test]
async fn limits_external_ranking_requires_explicit_opt_in_and_yields_to_local() {
    let b = limits_body(&[], false).await;
    assert_eq!(b.get("externalRankingEnabled"), None);
    assert_eq!(b["useLocalRecommender"], json!(false));

    let b = limits_body(&[("ALLOW_EXTERNAL_RANKING", "true")], false).await;
    assert_eq!(b.get("externalRankingEnabled"), None);
    assert_eq!(b["useLocalRecommender"], json!(false));

    let b = limits_body(&[("ALLOW_EXTERNAL_RANKING", "1")], false).await;
    assert_eq!(b["externalRankingEnabled"], json!(true));
    assert_eq!(b["useLocalRecommender"], json!(false));

    let b = limits_body(
        &[
            ("ALLOW_EXTERNAL_RANKING", "1"),
            ("USE_LOCAL_RECOMMENDER", "1"),
            ("RECOMMENDER_EVENT_SECRET", "rec-secret"),
        ],
        false,
    )
    .await;
    assert_eq!(b.get("externalRankingEnabled"), None);
    assert_eq!(b["useLocalRecommender"], json!(true));
}

#[tokio::test]
async fn root_folders_need_a_session() {
    let both = [
        ("DEFAULT_SONARR_ROOT_FOLDER_PATH", "/mnt/tv"),
        ("DEFAULT_RADARR_ROOT_FOLDER_PATH", "/mnt/movies"),
        ("DEFAULT_PROFILE_NAME", "Choose Me"),
    ];
    let b = limits_body(&both, true).await;
    assert_eq!(b["defaultSonarrRootFolderPath"], "/mnt/tv");
    assert_eq!(b["defaultRadarrRootFolderPath"], "/mnt/movies");
    assert_eq!(b["defaultProfileName"], "choose me");
    // Only the two path fields carry them.
    let mut rest = b.clone();
    rest["defaultSonarrRootFolderPath"] = Value::Null;
    rest["defaultRadarrRootFolderPath"] = Value::Null;
    assert!(!rest.to_string().contains("/mnt/"));
    let b = limits_body(&both, false).await;
    assert_eq!(b["defaultSonarrRootFolderPath"], Value::Null);
    assert_eq!(b["defaultRadarrRootFolderPath"], Value::Null);
    let b = limits_body(&[("DEFAULT_ROOT_FOLDER_PATH", "/data/media")], true).await;
    assert_eq!(b["defaultSonarrRootFolderPath"], "/data/media");
    assert_eq!(b["defaultRadarrRootFolderPath"], "/data/media");
    let b = limits_body(&[], true).await;
    assert_eq!(b["defaultSonarrRootFolderPath"], Value::Null);
}

#[test]
fn js_numbers_drop_the_fraction_only_when_whole() {
    assert_eq!(serde_json::to_string(&js_number(100.0)).unwrap(), "100");
    assert_eq!(serde_json::to_string(&js_number(12.5)).unwrap(), "12.5");
    assert_eq!(serde_json::to_string(&js_number(0.1)).unwrap(), "0.1");
}

#[tokio::test]
async fn version_schema_states() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("media.db");
    let missing = missing.to_str().unwrap();
    assert_eq!(
        schema_state(missing).await,
        SchemaState::Absent { present: false }
    );
    assert!(!dir.path().join("media.db").exists(), "never created");
    let junk = dir.path().join("junk.db");
    std::fs::write(&junk, "not a database, just text that is long enough").unwrap();
    assert_eq!(
        schema_state(junk.to_str().unwrap()).await,
        SchemaState::Absent { present: false }
    );
}

#[tokio::test]
async fn version_advertises_configured_sign_ins() {
    let dir = tempfile::tempdir().unwrap();
    let st = state_in(
        &dir,
        &[
            ("APPLE_CLIENT_ID", "com.example.app"),
            ("GOOGLE_CLIENT_ID", "a.apps.googleusercontent.com"),
            ("DEVICE_TOKEN_SECRET", ""),
        ],
    )
    .await;
    let r = send(&router(st), get_req("/api/version")).await;
    let b: Value = serde_json::from_str(&r.body).unwrap();
    assert_eq!(b["auth_modes"], json!(["apple", "google"]));
    assert_eq!(b["accepting_device_pairs"], false);
    assert_eq!(b["release"], "dev");
    assert_eq!(b["schemas"]["exchange"], json!({"present": false}));

    // Plex is listed first, and only when PLEX_CLIENT_ID is set.
    let dir = tempfile::tempdir().unwrap();
    let st = state_in(&dir, &[("PLEX_CLIENT_ID", "plex-client")]).await;
    let r = send(&router(st), get_req("/api/version")).await;
    let b: Value = serde_json::from_str(&r.body).unwrap();
    assert_eq!(b["auth_modes"], json!(["plex"]));
}

/// The path is normalized before a route is picked: otherwise a backslash or
/// dot-segment spelling selects one handler and is forwarded as another
/// (`/api/iptv/stream/..\playlist.m3u` would skip the playlist's gates).
#[tokio::test]
async fn routing_sees_the_normalized_path() {
    let dir = tempfile::tempdir().unwrap();
    let st = state_in(&dir, &[]).await;
    let app = router(st);
    let want = send(&app, get_req("/api/version")).await;
    for spelling in ["/api/health\\..\\version", "/api/health/../version"] {
        let r = send(&app, get_req(spelling)).await;
        assert_eq!((r.status, &r.body), (want.status, &want.body), "{spelling}");
    }
}

// ── First-run lock-down: an unclaimed server is health, the shell, the claim ──

/// A first-run server with a built SPA and its boot hook run.
async fn unclaimed_app(extra: &[(&str, &str)]) -> (tempfile::TempDir, crate::AppState, Router) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("dist/assets")).unwrap();
    std::fs::write(dir.path().join("dist/index.html"), "<!doctype html>").unwrap();
    std::fs::write(dir.path().join("dist/assets/app.js"), "shell()").unwrap();
    let mut st = unclaimed_state_in(&dir, extra).await;
    st.spa_dir = Some(dir.path().join("dist"));
    auth::claim::boot(&st.auth.pool, &st.auth.config)
        .await
        .unwrap();
    let app = router(st.clone());
    (dir, st, app)
}

fn same_origin_post(path: &str, body: Value) -> Request<Body> {
    Request::post(path)
        .header("host", "eex.test")
        .header("origin", "http://eex.test")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

fn claim_req(code: &str) -> Request<Body> {
    same_origin_post(
        "/api/setup/claim",
        json!({ "code": code, "username": "robin", "password": "correct horse battery" }),
    )
}

#[tokio::test]
async fn an_unclaimed_server_serves_only_health_the_shell_and_the_claim() {
    let (_dir, st, app) = unclaimed_app(&[]).await;

    // Open: liveness, the claim status, the static shell (deep links too).
    assert_eq!(
        send(&app, get_req("/api/health")).await.body,
        r#"{"ok":true}"#
    );
    assert_eq!(
        send(&app, get_req("/api/setup/status")).await.body,
        r#"{"claimed":false,"local":false}"#
    );
    assert_eq!(send(&app, get_req("/")).await.body, "<!doctype html>");
    assert_eq!(
        send(&app, get_req("/movies/42")).await.body,
        "<!doctype html>"
    );
    assert_eq!(send(&app, get_req("/assets/app.js")).await.body, "shell()");

    // Which build is serving, and nothing else about it.
    let version = send(&app, get_req("/api/version")).await;
    assert_eq!(version.status, StatusCode::OK);
    let version: serde_json::Value = serde_json::from_str(&version.body).unwrap();
    assert_eq!(version.as_object().unwrap().len(), 1, "{version}");
    assert!(version["release"].is_string());

    // Shut: identity, config, library, streams, admin, sign-in. Each is the
    // same 503 whether or not the route exists.
    for path in [
        "/api",
        "/api/me",
        "/api/version/",
        "/api/limits",
        "/api/auth/methods",
        "/api/auth/workos/start",
        "/api/auth/device/link/start",
        "/api/admin/invites",
        "/api/admin/members",
        "/api/media/movies",
        "/api/media/stream?rid=media:1",
        "/api/media/images/tmdb/abc.jpg",
        "/api/transcode/session/x/index.m3u8?t=token",
        "/api/iptv/channels",
        "/api/iptv/stream/live/1.ts",
        "/api/iptv/playlist.m3u",
        "/api/library/movies",
        "/api/watchlist",
        "/api/telemetry/tunnel",
        "/api/setup",
        "/api/setup/status/",
        "/api/setup/claim/x",
        "/api/health/..%2fme",
        "/api/definitely-not-a-route",
    ] {
        let r = send(&app, get_req(path)).await;
        assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{path}");
        assert_eq!(r.body, r#"{"error":"server_unclaimed"}"#, "{path}");
    }
    for path in [
        "/api/auth/local/login",
        "/api/auth/local/signup",
        "/api/auth/apple",
        "/api/auth/logout",
        "/api/admin/invites",
    ] {
        let r = send(&app, same_origin_post(path, json!({}))).await;
        assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{path}");
    }

    // A sealed session opens nothing: the lock-down runs before any handler
    // reads a credential.
    let cookie = auth::session::mint(
        &st.auth.session_key,
        &auth::session::Session {
            sub: "google:7".into(),
            username: "early".into(),
            role: auth::Role::User,
            auth_mode: auth::AuthMode::Google,
            plex_auth_token: None,
        },
        chrono::Utc::now().timestamp(),
    );
    let r = send(
        &app,
        Request::get("/api/me")
            .header("cookie", format!("eex.session={cookie}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn an_unclaimed_server_never_reaches_a_route_outside_the_allowlist() {
    let dir = tempfile::tempdir().unwrap();
    let st = unclaimed_state_in(&dir, &[]).await;
    let secret = || async { "library-bytes" };
    let app = edge(
        Router::new()
            .route("/api/secret", get(secret))
            .route("/playlist.m3u", get(secret))
            .route("/api/health", get(|| async { "up" })),
        &st,
    );
    assert_eq!(send(&app, get_req("/api/health")).await.body, "up");
    let api = send(&app, get_req("/api/secret")).await;
    assert_eq!(api.status, StatusCode::SERVICE_UNAVAILABLE);
    // Not under /api, so the static shell answers (none built here: the 404).
    let bare = send(&app, get_req("/playlist.m3u")).await;
    assert_eq!(bare.status, StatusCode::NOT_FOUND);
    assert!(!api.body.contains("library-bytes") && !bare.body.contains("library-bytes"));

    // The same routes answer once the server has an owner.
    mark_claimed(&st.auth.pool).await;
    assert_eq!(
        send(&app, get_req("/api/secret")).await.body,
        "library-bytes"
    );
    assert_eq!(
        send(&app, get_req("/playlist.m3u")).await.body,
        "library-bytes"
    );
}

#[tokio::test]
async fn claiming_opens_the_server_for_its_owner_and_closes_the_claim() {
    let (_dir, st, app) = unclaimed_app(&[("ALLOWED_ORIGINS", "https://app.example")]).await;
    let code = std::fs::read_to_string(auth::claim::code_path(&st.auth.config)).unwrap();
    let code = code.trim();

    // A cross-site page cannot drive the claim form.
    let forged = Request::post("/api/setup/claim")
        .header("host", "eex.test")
        .header("origin", "https://evil.example")
        .header("content-type", "application/json")
        .body(Body::from(
            json!({ "code": code, "username": "mallory", "password": "correct horse battery" })
                .to_string(),
        ))
        .unwrap();
    assert_eq!(send(&app, forged).await.status, StatusCode::FORBIDDEN);

    let wrong = if code == "0000-0000" {
        "1111-1111"
    } else {
        "0000-0000"
    };
    let r = send(&app, claim_req(wrong)).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert_eq!(
        send(&app, get_req("/api/me")).await.status,
        StatusCode::SERVICE_UNAVAILABLE
    );

    let r = send(&app, claim_req(code)).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let cookie = r.headers["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    let me = send(
        &app,
        Request::get("/api/me")
            .header("cookie", &cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(me.status, StatusCode::OK);
    let me: Value = serde_json::from_str(&me.body).unwrap();
    assert_eq!(me["user"]["role"], "admin");
    assert_eq!(me["user"]["auth_mode"], "local");

    // The rest of the API is back, and the claim is gone for good.
    assert_eq!(
        send(&app, get_req("/api/version")).await.status,
        StatusCode::OK
    );
    assert_eq!(
        send(&app, get_req("/api/me")).await.status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        send(&app, get_req("/api/setup/status")).await.body,
        r#"{"claimed":true,"local":true}"#
    );
    let again = send(&app, claim_req(code)).await;
    assert_eq!(again.status, StatusCode::GONE);
    assert_eq!(again.body, r#"{"error":"already_claimed"}"#);

    // The owner signs in from another browser with the password.
    let login = send(
        &app,
        same_origin_post(
            "/api/auth/local/login",
            json!({ "username": "robin", "password": "correct horse battery" }),
        ),
    )
    .await;
    assert_eq!(login.status, StatusCode::OK, "{}", login.body);
}

#[tokio::test]
async fn a_restart_keeps_a_claimed_server_claimed_and_an_unclaimed_one_locked() {
    let (dir, st, app) = unclaimed_app(&[]).await;
    let config = (*st.config).clone();
    let reopen = || async {
        let pool = auth::db::open(&config.auth.server_db_path).await.unwrap();
        let claimed = auth::claim::boot(&pool, &config.auth).await.unwrap();
        (claimed, router(crate::AppState::new(pool, config.clone())))
    };

    let (claimed, restarted) = reopen().await;
    assert!(!claimed);
    assert_eq!(
        send(&restarted, get_req("/api/limits")).await.status,
        StatusCode::SERVICE_UNAVAILABLE
    );

    let code = std::fs::read_to_string(dir.path().join("claim-code")).unwrap();
    assert_eq!(
        send(&restarted, claim_req(code.trim())).await.status,
        StatusCode::OK
    );
    // The process that was already running sees the claim too.
    assert_eq!(
        send(&app, get_req("/api/limits")).await.status,
        StatusCode::OK
    );

    let (claimed, restarted) = reopen().await;
    assert!(claimed);
    assert!(!dir.path().join("claim-code").exists());
    assert_eq!(
        send(&restarted, get_req("/api/limits")).await.status,
        StatusCode::OK
    );
    assert_eq!(
        send(&restarted, claim_req(code.trim())).await.status,
        StatusCode::GONE
    );
}

#[tokio::test]
async fn admin_subs_is_an_owner_so_nothing_is_locked_and_nothing_is_claimable() {
    let (dir, st, app) = unclaimed_app(&[("ADMIN_SUBS", "google:1")]).await;
    assert!(!dir.path().join("claim-code").exists());
    assert_eq!(
        send(&app, get_req("/api/limits")).await.status,
        StatusCode::OK
    );
    assert_eq!(
        send(&app, get_req("/api/me")).await.status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        send(&app, claim_req("0000-0000")).await.status,
        StatusCode::GONE
    );
    let members: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM members")
        .fetch_one(&st.auth.pool)
        .await
        .unwrap();
    assert_eq!(members, 0);
}
