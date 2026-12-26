//! Two browsers signed in to one account are two devices to the services:
//! the principal the gateway mints names each cookie's sign-in, and a film
//! each of them plays gets a transcode session of its own. The second test
//! runs the real media-core, transcoder and ffmpeg.

use std::collections::HashMap;
use std::process::Command;
use std::sync::Arc;

use axum::http::HeaderMap;
use emerald_contracts::hkdf::{INFO_INTERNAL_PRINCIPAL, INFO_SESSION, derive_key};
use emerald_contracts::internal_principal::{DEFAULT_KID, decrypt};
use emerald_contracts::jwe;
use media_core::config::PrincipalMode;
use serde_json::{Value, json};
use transcoder::args::HwEncoder;
use transcoder::concurrency::{Caps, Limiter};
use transcoder::session::SessionManager;

use super::gate::{Who, session};
use super::policy::Actor;
use super::room_test::{SECRET, listen, serve_media_core};
use crate::AppState;
use crate::testutil::{ALICE, SESSION_SECRET, add_member, cookie, json_req, send, state_in};

/// A cookie as every one was minted before sign-ins were named: the same
/// claims, and no `login_id`.
fn unnamed_cookie(sub: &str) -> String {
    let now = chrono::Utc::now().timestamp();
    let claims = json!({ "sub": sub, "username": "alice", "role": "user",
                         "auth_mode": sub.split(':').next(), "iat": now, "exp": now + 3600 });
    let key = derive_key(SESSION_SECRET.as_bytes(), INFO_SESSION);
    let token = jwe::encrypt(&key, auth::session::KID, claims.to_string().as_bytes());
    format!("eex.session={token}")
}

fn header(name: &'static str, value: &str) -> HeaderMap {
    let mut h = HeaderMap::new();
    h.insert(name, value.parse().unwrap());
    h
}

/// Who the gate takes the request for, and the device its principal names.
async fn told(st: &AppState, headers: &HeaderMap) -> (Actor, Option<String>) {
    let Ok(Who::Member(actor)) = session(st, headers).await else {
        panic!("not a member");
    };
    let token = crate::principal::mint(Some(SECRET), &actor.caller(), "srv", None).unwrap();
    let key = derive_key(SECRET.as_bytes(), INFO_INTERNAL_PRINCIPAL);
    let claims = decrypt(&HashMap::from([(DEFAULT_KID.to_string(), key)]), &token).unwrap();
    (actor, claims.device_id)
}

#[tokio::test]
async fn a_browser_is_the_device_of_its_sign_in_and_a_paired_device_stays_its_own() {
    let dir = tempfile::tempdir().unwrap();
    let st = state_in(&dir, &[]).await;
    add_member(&st, ALICE, "alice", "user").await;
    let laptop = header("cookie", &cookie(&st, ALICE, "alice"));
    let desktop = header("cookie", &cookie(&st, ALICE, "alice"));

    let (who, on_laptop) = told(&st, &laptop).await;
    let (_, on_desktop) = told(&st, &desktop).await;
    let (on_laptop, on_desktop) = (on_laptop.unwrap(), on_desktop.unwrap());
    assert!(on_laptop.starts_with("login:"), "{on_laptop}");
    assert!(on_desktop.starts_with("login:"), "{on_desktop}");
    assert_ne!(on_laptop, on_desktop, "two sign-ins of one account");
    assert_eq!(told(&st, &laptop).await.1, Some(on_laptop), "one browser");
    // Still a member in a browser to the policy, not a linked device.
    assert_eq!((who.session.sub.as_str(), who.device_id), (ALICE, None));

    // A cookie from before sign-ins were named is no device, as it was.
    let old = header("cookie", &unnamed_cookie(ALICE));
    assert_eq!(told(&st, &old).await.1, None);

    // A paired device is named by the id it paired under, as it was.
    let tv = auth::device_tokens::mint(
        &st.auth.pool,
        st.auth.device_keys.as_deref().unwrap(),
        &auth::device_tokens::MintInput {
            sub: ALICE,
            role: auth::Role::User,
            admin_allowed: true,
            auth_mode: auth::AuthMode::Apple,
            device_id: "01J0000000000000000000000A",
            device_platform: "tvos",
            device_name: "Apple TV",
            username: Some("alice"),
            server_id: "srv",
        },
    )
    .await
    .unwrap();
    let (who, on_tv) = told(&st, &header("authorization", &format!("Bearer {tv}"))).await;
    assert_eq!(on_tv.as_deref(), Some("01J0000000000000000000000A"));
    assert_eq!(who.device_id, on_tv);
    assert_eq!(who.login_id, None);
}

#[tokio::test(flavor = "multi_thread")]
async fn two_browsers_of_one_account_each_play_a_film_in_a_session_of_their_own() {
    // 2026-12-26: a cookie named no device, so every browser of an account
    // was one device to the transcoder: the second browser to open a film
    // joined the first one's session, or replaced it at another offset.
    if Command::new("ffmpeg").arg("-version").output().is_err() {
        eprintln!("SKIP: no ffmpeg");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (tc_listener, tc_url) = listen().await;
    let (mc_listener, mc_url) = listen().await;
    let db = serve_media_core(mc_listener, dir.path(), Some(tc_url.clone())).await;
    let limits = Caps {
        max_total: 4,
        max_cpu: 4,
    };
    let sessions = SessionManager::new(
        Limiter::new(limits),
        "ffmpeg".into(),
        dir.path().join("scratch"),
        HwEncoder::Cpu,
    );
    let transcoder = transcoder::AppState {
        sessions: sessions.clone(),
        principal_mode: PrincipalMode::Enforce,
        internal_principal_secret: Some(Arc::new(SECRET.into())),
        langid: Default::default(),
        subtext: transcoder::subtext::Subtext::new("ffmpeg", f64::INFINITY),
        subtitle_tools: Default::default(),
    };
    tokio::spawn(async move {
        axum::serve(tc_listener, transcoder::build_router(transcoder))
            .await
            .unwrap()
    });

    let film = dir.path().join("film.mp4").to_string_lossy().into_owned();
    let made = Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
        .arg("testsrc=size=160x120:rate=24:duration=8")
        .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=8"])
        .args(["-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt"])
        .args(["yuv420p", "-g", "48", "-c:a", "aac", &film])
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&made.stderr);
    assert!(made.status.success(), "{said}");
    let file: i64 = sqlx::query_scalar(
        "INSERT INTO media_files (path, size_bytes, mtime, container, duration_secs, video_codec, \
         video_height, video_profile, audio_tracks_json, subtitle_tracks_json, scanned_at) \
         VALUES (?, 1000000, 't', 'mp4', 8, 'h264', 120, 'High', ?, '[]', 't') RETURNING id",
    )
    .bind(&film)
    .bind(r#"[{"index":1,"codec":"aac","channels":1}]"#)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    let movie: i64 = sqlx::query_scalar(
        "INSERT INTO movies (title, year, added_at, file_id) VALUES ('T', 2020, 't', ?) \
         RETURNING id",
    )
    .bind(file)
    .fetch_one(&db.pool)
    .await
    .unwrap();

    let st = state_in(
        &dir,
        &[
            ("USE_MEDIA_CORE", "1"),
            ("MEDIA_CORE_URL", &mc_url),
            ("MEDIA_TRANSCODER_URL", &tc_url),
        ],
    )
    .await;
    add_member(&st, ALICE, "alice", "user").await;
    let (laptop, desktop) = (cookie(&st, ALICE, "alice"), cookie(&st, ALICE, "alice"));
    let app = crate::router(st);
    // The session a browser is handed for the film, from its start.
    let play = async |cookie: &str| -> String {
        let path = format!("/api/media/playback/movie/{movie}");
        let caps = json!({ "native_hls": true, "force_hls": true });
        let r = send(&app, json_req("POST", &path, Some(cookie), Some(&caps))).await;
        assert_eq!(r.status, 200, "{}", r.body);
        let played: Value = serde_json::from_str(&r.body).unwrap();
        assert_eq!(played["delivery"], "hls", "{played}");
        played["sessionId"].as_str().unwrap().to_string()
    };

    let on_laptop = play(&laptop).await;
    let on_desktop = play(&desktop).await;
    assert_ne!(on_laptop, on_desktop, "the second browser joined the first");
    assert_eq!(sessions.len().await, 2, "and the first one's film plays on");
    // One browser asking again is still handed the session it has.
    assert_eq!(play(&laptop).await, on_laptop);
    assert_eq!(play(&desktop).await, on_desktop);
    assert_eq!(sessions.len().await, 2);

    // Cookies from before sign-ins were named share one session, as they did.
    let (old, older) = (unnamed_cookie(ALICE), unnamed_cookie(ALICE));
    let shared = play(&old).await;
    assert_eq!(play(&older).await, shared);
    assert!(shared != on_laptop && shared != on_desktop);
    assert_eq!(sessions.len().await, 3);
}
