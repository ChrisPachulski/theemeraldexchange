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

pub(crate) const SECRET: &str = "gateway-test-internal-secret-0123456789ab";
const BOB: &str = "plex:777";

/// A media-core with an empty library, listening on loopback.
async fn media_core(data: &std::path::Path) -> String {
    let (listener, url) = listen().await;
    serve_media_core(listener, data, None).await;
    url
}

pub(crate) async fn listen() -> (tokio::net::TcpListener, String) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    (listener, url)
}

pub(super) async fn serve_media_core(
    listener: tokio::net::TcpListener,
    data: &std::path::Path,
    transcoder_url: Option<String>,
) -> media_core::db::Db {
    let db = media_core::db::Db::connect_memory().await.unwrap();
    serve_media_core_over(listener, data, transcoder_url, db.clone(), ":memory:");
    db
}

/// [`serve_media_core`] over the library database `db`, which is at `db_path`.
pub(crate) fn serve_media_core_over(
    listener: tokio::net::TcpListener,
    data: &std::path::Path,
    transcoder_url: Option<String>,
    db: media_core::db::Db,
    db_path: &str,
) {
    let config = Config {
        host: "127.0.0.1".into(),
        port: 0,
        db_path: db_path.into(),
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
        transcoder_url,
        opensubtitles_api_key: None,
        whisper_bin: None,
        whisper_model: None,
        subtitles_dir: data.join("subtitles"),
        artwork_dir: data.join("artwork"),
        images_dir: data.join("images"),
        themes_dir: data.join("themes"),
        room_dir: data.join("room"),
        image_cache_bytes: DEFAULT_IMAGE_CACHE_MB,
        moments_enabled: false,
        tmdb_image_base: "http://127.0.0.1:9".into(),
    };
    let state = media_core::AppState {
        db,
        artwork: Arc::new(media_core::artwork::Store::open(
            config.images_dir.clone(),
            config.image_cache_bytes,
        )),
        config: Arc::new(config),
        tmdb: media_core::tmdb::TmdbClient::new(None),
        scanning: Arc::new(AtomicBool::new(false)),
        stream_semaphore: Arc::new(tokio::sync::Semaphore::new(1)),
        moments: None,
    };
    tokio::spawn(async move {
        axum::serve(listener, media_core::build_router(state))
            .await
            .unwrap()
    });
}

async fn gateway(dir: &tempfile::TempDir, media_core: &str) -> AppState {
    state_in(
        dir,
        &[
            ("USE_MEDIA_CORE", "1"),
            ("ROOM_CORRECTION_ENABLED", "1"),
            ("MEDIA_CORE_URL", media_core),
        ],
    )
    .await
}

pub(super) fn recording(uri: &str, cookie: Option<&str>, body: Body) -> Request<Body> {
    let mut req = Request::post(uri).header("content-type", "audio/wav");
    if let Some(c) = cookie {
        req = req.header("cookie", c);
    }
    req.body(body).unwrap()
}

/// 48 kHz mono float32 WAV.
pub(super) fn wav(samples: &[f32]) -> Vec<u8> {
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
    for (path, status) in [
        ("/api/media/room/profiles/1".to_string(), 404),
        (format!("/api/media/room/sessions/{id}"), 403),
    ] {
        let r = send(&app, json_req("DELETE", &path, Some(&bob), None)).await;
        assert_eq!(r.status, status, "{path}");
    }
    let r = send(
        &app,
        json_req(
            "DELETE",
            &format!("/api/media/room/sessions/{id}"),
            Some(&alice),
            None,
        ),
    )
    .await;
    assert_eq!(r.status, 204);
}

#[tokio::test]
async fn a_recording_of_the_served_programme_is_measured_and_solved() {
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

    // What a phone hears of it: both speakers, a few milliseconds apart, from
    // somewhere in the middle of the programme.
    let file = dir.path().join("room/programme_2.0.m4a");
    let seconds = session["record_seconds"].as_f64().unwrap() as usize;
    let out = std::process::Command::new("ffmpeg")
        .args(["-v", "error", "-ss", "7", "-i"])
        .arg(file)
        .args(["-t", &seconds.to_string(), "-f", "f32le", "-"])
        .output()
        .unwrap();
    let mut played: Vec<f32> = out
        .stdout
        .chunks_exact(4)
        .map(|b| f32::from_le_bytes(b.try_into().unwrap()))
        .collect();
    // Decoders differ on where the programme's last AAC frame ends, by less than
    // one frame. The phone hears silence for what this one left out.
    let whole = seconds * 48_000 * 2;
    assert!(
        played.len() + 2 * 1024 >= whole,
        "{} of {whole}",
        played.len()
    );
    played.resize(played.len().max(whole), 0.0);
    let id = session["id"].as_str().unwrap();
    for spot in 1..=3usize {
        let heard: Vec<f32> = (1000..seconds * 48_000)
            .map(|n| 0.4 * played[(n - 400) * 2] + 0.3 * played[(n - 400 - 40 * spot) * 2 + 1])
            .collect();
        let uri = format!("/api/media/room/sessions/{id}/captures?seat=1&spot={spot}");
        let r = send(&app, recording(&uri, Some(&alice), wav(&heard).into())).await;
        let answer: Value = serde_json::from_str(&r.body).unwrap();
        assert_eq!(answer["accepted"], true, "{answer}");
        assert_eq!(answer["speakers"][1]["channel"], "FR");
        assert!(answer["speakers"][1]["low_hz"].as_f64().unwrap() < 40.0);
        assert_eq!(answer["little_to_gain"], false);
    }
    let solve = format!("/api/media/room/sessions/{id}/solve");
    let r = send(
        &app,
        json_req("POST", &solve, Some(&alice), Some(&json!({}))),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let profile: Value = serde_json::from_str(&r.body).unwrap();
    assert!(profile["id"].is_string() && profile["corrects"].is_boolean());
    assert_eq!(profile["seats"][0]["seat"], 1);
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
    // Media-core reads a recording only for a session that exists.
    let new = json!({ "name": "r", "layout": "2.0" });
    let path = "/api/media/room/sessions";
    let r = send(&app, json_req("POST", path, Some(&alice), Some(&new))).await;
    let session: Value = serde_json::from_str(&r.body).unwrap();
    assert_eq!(session["id"], "1");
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
        "/api/media/room/sessions/1/captures/2",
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
            json!({ "sessionId": "s9", "manifestUrl": "/api/transcode/session/s9/index.m3u8",
                    "room_correction": "applied" }),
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
            ("ROOM_CORRECTION_ENABLED", "1"),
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
        let answer: Value = serde_json::from_str(&r.body).unwrap();
        let want = body["room_profile"].is_string().then(|| json!("applied"));
        assert_eq!(answer.get("room_correction"), want.as_ref());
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

#[tokio::test]
async fn direct_play_says_why_a_profile_was_not_applied() {
    let fake = Fake::start(SECRET).await;
    let dir = tempfile::tempdir().unwrap();
    let st = state_in(
        &dir,
        &[
            ("USE_MEDIA_CORE", "1"),
            ("ROOM_CORRECTION_ENABLED", "1"),
            ("MEDIA_CORE_URL", &format!("{}/mc", fake.url)),
        ],
    )
    .await;
    let alice = member(&st, ALICE, "alice", "user").await;
    let app = crate::router(st);
    for (grant, profile, want) in [
        (json!({ "directPlay": true }), Value::Null, None),
        (
            json!({ "directPlay": true, "room_correction": "unknown_profile" }),
            json!("99"),
            Some("unknown_profile"),
        ),
        // A media-core from before room correction.
        (
            json!({ "directPlay": true }),
            json!(99),
            Some("unavailable"),
        ),
    ] {
        fake.set_routes(vec![Route::json(
            "POST",
            "/mc/api/media/play/movie/7/grant",
            200,
            grant,
        )]);
        let body = json!({ "room_profile": profile });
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
        let answer: Value = serde_json::from_str(&r.body).unwrap();
        assert_eq!(answer["delivery"], "progressive");
        assert_eq!(answer.get("room_correction").and_then(Value::as_str), want);
    }
}

/// Switched off, which is the default: no room call reaches media-core, and a
/// play request that names a profile is an ordinary one.
#[tokio::test]
async fn without_the_switch_there_is_no_room_correction() {
    let fake = Fake::start(SECRET).await;
    fake.set_routes(vec![Route::json(
        "POST",
        "/mc/api/media/play/movie/7/grant",
        200,
        json!({ "directPlay": true }),
    )]);
    let dir = tempfile::tempdir().unwrap();
    let st = state_in(
        &dir,
        &[
            ("USE_MEDIA_CORE", "1"),
            ("MEDIA_CORE_URL", &format!("{}/mc", fake.url)),
        ],
    )
    .await;
    let alice = member(&st, ALICE, "alice", "user").await;
    let app = crate::router(st);
    for (method, path) in [
        ("GET", "/api/media/room/sessions"),
        ("POST", "/api/media/room/sessions"),
        ("DELETE", "/api/media/room/sessions/1"),
        ("GET", "/api/media/room/sessions/1/signal.m4a"),
        ("POST", "/api/media/room/sessions/1/captures?seat=1&spot=1"),
        ("POST", "/api/media/room/sessions/1/solve"),
        ("GET", "/api/media/room/profiles"),
        ("DELETE", "/api/media/room/profiles/1"),
    ] {
        let r = send(&app, json_req(method, path, Some(&alice), None)).await;
        assert_eq!(r.status, 404, "{method} {path}");
    }
    assert!(fake.settle().await.is_empty());

    let mut answers = Vec::new();
    for body in [json!({}), json!({ "room_profile": "3" })] {
        let path = "/api/media/playback/movie/7";
        let r = send(&app, json_req("POST", path, Some(&alice), Some(&body))).await;
        assert_eq!(r.status, 200, "{}", r.body);
        let answer: Value = serde_json::from_str(&r.body).unwrap();
        answers.push(
            answer
                .as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect::<Vec<_>>(),
        );
    }
    assert_eq!(answers[0], answers[1]);
    let calls = fake.settle().await;
    let grants: Vec<_> = calls.iter().filter(|c| c.method == "POST").collect();
    assert_eq!(grants.len(), 2);
    assert_eq!(grants[0].body, grants[1].body);
}
