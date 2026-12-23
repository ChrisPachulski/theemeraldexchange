//! Room correction through the gateway: the real media-core router behind it
//! for the measuring calls, the fake one for what a playback grant forwards.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use axum::body::Body;
use axum::http::Request;
use futures_util::StreamExt as _;
use media_core::config::{Config, DEFAULT_IMAGE_CACHE_MB, PrincipalMode};
use media_core::routes::CAPTURE_BODY_LIMIT;
use serde_json::{Value, json};

use super::fake::{Fake, Route};
use crate::AppState;
use crate::testutil::{ALICE, json_req, member, send, state_in};

const SECRET: &str = "gateway-test-internal-secret-0123456789ab";
const BOB: &str = "plex:777";

/// A media-core with an empty library, listening on loopback.
async fn media_core(data: &std::path::Path) -> String {
    let config = Config {
        host: "127.0.0.1".into(),
        port: 0,
        db_path: ":memory:".into(),
        library_roots: Vec::new(),
        music_roots: Vec::new(),
        photo_roots: Vec::new(),
        audiobook_roots: Vec::new(),
        youtube_roots: Vec::new(),
        internal_principal_secret: Some(SECRET.into()),
        principal_mode: PrincipalMode::Enforce,
        server_id: "srv".into(),
        tmdb_api_key: None,
        scan_interval_secs: 0,
        boot_scan: false,
        transcoder_url: None,
        opensubtitles_api_key: None,
        whisper_bin: None,
        whisper_model: None,
        subtitles_dir: data.join("subtitles"),
        artwork_dir: data.join("artwork"),
        images_dir: data.join("images"),
        themes_dir: data.join("themes"),
        room_dir: data.join("room"),
        image_cache_bytes: DEFAULT_IMAGE_CACHE_MB,
        tmdb_image_base: "http://127.0.0.1:9".into(),
    };
    let state = media_core::AppState {
        db: media_core::db::Db::connect_memory().await.unwrap(),
        artwork: Arc::new(media_core::artwork::Store::open(
            config.images_dir.clone(),
            config.image_cache_bytes,
        )),
        config: Arc::new(config),
        tmdb: media_core::tmdb::TmdbClient::new(None),
        scanning: Arc::new(AtomicBool::new(false)),
        stream_semaphore: Arc::new(tokio::sync::Semaphore::new(1)),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(listener, media_core::build_router(state))
            .await
            .unwrap()
    });
    url
}

async fn gateway(dir: &tempfile::TempDir, media_core: &str) -> AppState {
    state_in(
        dir,
        &[("USE_MEDIA_CORE", "1"), ("MEDIA_CORE_URL", media_core)],
    )
    .await
}

fn recording(uri: &str, cookie: Option<&str>, body: Body) -> Request<Body> {
    let mut req = Request::post(uri).header("content-type", "audio/wav");
    if let Some(c) = cookie {
        req = req.header("cookie", c);
    }
    req.body(body).unwrap()
}

/// 48 kHz mono float32 WAV.
fn wav(samples: &[f32]) -> Vec<u8> {
    media_core::room::float_wav(1, samples)
}

#[tokio::test]
async fn measuring_works_through_the_gateway() {
    let dir = tempfile::tempdir().unwrap();
    let url = media_core(dir.path()).await;
    let st = gateway(&dir, &url).await;
    let alice = member(&st, ALICE, "alice", "user").await;
    let bob = member(&st, BOB, "bob", "user").await;
    let app = crate::router(st);
    let json = |r: &crate::testutil::Reply| -> Value { serde_json::from_str(&r.body).unwrap() };

    let r = send(
        &app,
        json_req(
            "POST",
            "/api/media/room/sessions",
            Some(&alice),
            Some(&json!({ "name": "Living room", "layout": "2.0" })),
        ),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let session = json(&r);
    let id = session["id"].as_str().unwrap();
    let r = send(
        &app,
        json_req("GET", "/api/media/room/sessions", Some(&bob), None),
    )
    .await;
    assert_eq!(json(&r), json!({ "sessions": [session] }));

    // The longest recording the programme asks for: past the 1 MiB control limit, and the
    // analysis (not the proxy) says what is wrong with silence.
    let uri = format!("/api/media/room/sessions/{id}/captures?seat=1&spot=2");
    let silence = wav(&vec![0.0; 48_000 * 60]);
    assert!(silence.len() > 10 * 1024 * 1024);
    let r = send(&app, recording(&uri, Some(&alice), silence.into())).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let answer = json(&r);
    assert_eq!(
        (answer["seat"].clone(), answer["spot"].clone()),
        (json!(1), json!(2))
    );
    assert_eq!(answer["accepted"], false);
    assert!(answer["problem"].is_string(), "{answer}");

    let r = send(
        &app,
        json_req(
            "POST",
            &format!("/api/media/room/sessions/{id}/solve"),
            Some(&alice),
            Some(&json!({})),
        ),
    )
    .await;
    assert_eq!(r.status, 400, "{}", r.body);
    let r = send(
        &app,
        json_req("GET", "/api/media/room/profiles", Some(&bob), None),
    )
    .await;
    assert_eq!(json(&r), json!({ "profiles": [] }));
    let r = send(
        &app,
        json_req("DELETE", "/api/media/room/profiles/1", Some(&bob), None),
    )
    .await;
    assert_eq!(r.status, 404);
}

#[tokio::test]
async fn the_test_programme_is_served_in_ranges() {
    if std::process::Command::new("ffmpeg")
        .arg("-version")
        .output()
        .is_err()
    {
        eprintln!("SKIP: no ffmpeg");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let url = media_core(dir.path()).await;
    let st = gateway(&dir, &url).await;
    let alice = member(&st, ALICE, "alice", "user").await;
    let app = crate::router(st);
    let r = send(
        &app,
        json_req(
            "POST",
            "/api/media/room/sessions",
            Some(&alice),
            Some(&json!({ "name": "r", "layout": "2.0" })),
        ),
    )
    .await;
    let session: Value = serde_json::from_str(&r.body).unwrap();
    let req = Request::get(session["signal_url"].as_str().unwrap())
        .header("cookie", &alice)
        .header("range", "bytes=0-7")
        .body(Body::empty())
        .unwrap();
    let r = send(&app, req).await;
    assert_eq!(r.status, 206, "{}", r.body);
    assert_eq!(r.headers["content-type"], "audio/mp4");
    assert!(r.body.ends_with("ftyp"), "{:?}", r.body);
}

#[tokio::test]
async fn only_a_signed_in_recording_may_be_large() {
    let dir = tempfile::tempdir().unwrap();
    let url = media_core(dir.path()).await;
    let st = gateway(&dir, &url).await;
    let alice = member(&st, ALICE, "alice", "user").await;
    let app = crate::router(st);
    let uri = "/api/media/room/sessions/1/captures?seat=1&spot=1";

    // No session: refused without reading a byte of the body.
    let read = Arc::new(AtomicBool::new(false));
    let seen = read.clone();
    let body = Body::from_stream(futures_util::stream::once(async move {
        seen.store(true, std::sync::atomic::Ordering::Relaxed);
        Ok::<_, std::io::Error>(vec![0u8; 16])
    }));
    let r = send(&app, recording(uri, None, body)).await;
    assert_eq!(r.status, 401);
    assert!(!read.load(std::sync::atomic::Ordering::Relaxed));

    let too_big = CAPTURE_BODY_LIMIT + 1;
    let declared = Request::post(uri)
        .header("cookie", &alice)
        .header("content-length", too_big)
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(&app, declared).await.status, 413);
    let chunks = too_big.div_ceil(1 << 20);
    let chunked = Body::from_stream(
        futures_util::stream::iter(0..chunks).map(|_| Ok::<_, std::io::Error>(vec![0u8; 1 << 20])),
    );
    let r = send(&app, recording(uri, Some(&alice), chunked)).await;
    assert_eq!(r.status, 413, "{}", r.body);

    // Every other media call keeps the 1 MiB limit.
    for other in [
        "/api/media/room/sessions",
        "/api/media/room/sessions/1/solve",
        "/api/media/room/sessions/x/captures",
        "/api/media/watch",
    ] {
        let r = send(
            &app,
            recording(other, Some(&alice), vec![0u8; 2 << 20].into()),
        )
        .await;
        assert_eq!(r.status, 413, "{other}");
    }
}

#[tokio::test]
async fn playback_forwards_the_room_profile_and_nothing_when_there_is_none() {
    let fake = Fake::start(SECRET).await;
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
            json!({ "sessionId": "s9", "manifestUrl": "/api/transcode/session/s9/index.m3u8" }),
        ),
        Route {
            body: "#EXTM3U\n#EXTINF:3,\nseg_00000.ts\n".into(),
            ..Route::json(
                "GET",
                "/tc/api/transcode/session/s9/index.m3u8",
                200,
                Value::Null,
            )
        },
    ]);
    let dir = tempfile::tempdir().unwrap();
    let st = state_in(
        &dir,
        &[
            ("USE_MEDIA_CORE", "1"),
            ("MEDIA_CORE_URL", &format!("{}/mc", fake.url)),
            ("MEDIA_TRANSCODER_URL", &format!("{}/tc", fake.url)),
        ],
    )
    .await;
    let alice = member(&st, ALICE, "alice", "user").await;
    let app = crate::router(st);
    for body in [
        json!({ "native_hls": true }),
        json!({ "native_hls": true, "room_profile": null }),
        json!({ "native_hls": true, "room_profile": "3" }),
    ] {
        let r = send(
            &app,
            json_req(
                "POST",
                "/api/media/playback/movie/7",
                Some(&alice),
                Some(&body),
            ),
        )
        .await;
        assert_eq!(r.status, 200, "{}", r.body);
    }
    let calls = fake.settle().await;
    let grants: Vec<Value> = calls
        .iter()
        .filter(|c| c.method == "POST")
        .map(|c| serde_json::from_slice(&c.body).unwrap())
        .collect();
    let queries: Vec<&str> = calls
        .iter()
        .filter(|c| c.path.ends_with("/stream/movie/7"))
        .map(|c| c.query.trim_start_matches('?'))
        .collect();
    let plain = json!({
        "containers": ["mp4"], "video_codecs": ["h264"], "max_height": 2160,
        "hdr": false, "audio_codecs": ["aac"], "aac_max_channels": 2,
        "hls_fmp4_hevc": false, "dolby_vision": false,
    });
    assert_eq!(grants[..2], [plain.clone(), plain.clone()]);
    let mut with = plain;
    with["room_profile"] = json!("3");
    with["native_hls"] = json!(true);
    assert_eq!(grants[2], with);
    let base = "containers=mp4&video_codecs=h264&max_height=2160&hdr=false&audio_codecs=aac\
                &aac_max_channels=2&hls_fmp4_hevc=false&native_hls=true";
    assert_eq!(
        queries,
        [base, base, format!("{base}&room_profile=3").as_str()]
    );
}
