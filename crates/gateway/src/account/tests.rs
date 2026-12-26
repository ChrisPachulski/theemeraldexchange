//! account.test.ts and the memberErasure step failures. The cookie path and
//! every erasure step's effect are goldens (proxy/goldens.rs); these cover the
//! device-token Bearer, the last-admin rules and the failure log.

use axum::body::Body;
use axum::http::Request;
use serde_json::json;

use super::*;
use crate::proxy::fake::{Fake, Route};
use crate::testutil::{ADMIN, ALICE, BOB, add_member, capture_logs, logs, send, state_in};

async fn state(dir: &tempfile::TempDir, fake: &Fake, extra: &[(&str, &str)]) -> AppState {
    let urls = [
        ("IPTV_SERVICE_URL", format!("{}/iptv", fake.url)),
        ("MEDIA_CORE_URL", format!("{}/mc", fake.url)),
        ("USE_MEDIA_CORE", "1".into()),
        (
            "USER_POLICIES_PATH",
            dir.path()
                .join("policies.json")
                .to_str()
                .unwrap()
                .to_string(),
        ),
        (
            "USER_FEEDBACK_PATH",
            dir.path()
                .join("feedback.json")
                .to_str()
                .unwrap()
                .to_string(),
        ),
        (
            "USER_WATCHLIST_PATH",
            dir.path()
                .join("watchlist.json")
                .to_str()
                .unwrap()
                .to_string(),
        ),
    ];
    let mut env: Vec<(&str, &str)> = urls.iter().map(|(k, v)| (*k, v.as_str())).collect();
    env.extend_from_slice(extra);
    state_in(dir, &env).await
}

async fn pair(st: &AppState, sub: &str, device_id: &str) -> String {
    let keys = st.auth.device_keys.as_deref().unwrap();
    let server_id = auth::ensure_server_id(&st.auth.pool).await.unwrap();
    auth::device_tokens::mint(
        &st.auth.pool,
        keys,
        &auth::device_tokens::MintInput {
            sub,
            role: auth::Role::User,
            admin_allowed: true,
            auth_mode: auth::AuthMode::parse(sub.split(':').next().unwrap()).unwrap(),
            device_id,
            device_platform: "tvos",
            device_name: "Apple TV",
            username: Some("u"),
            server_id: &server_id,
        },
    )
    .await
    .unwrap()
}

fn delete_self(token: Option<&str>) -> Request<Body> {
    let mut b = Request::delete("/api/account/self").header("origin", "https://app.example");
    if let Some(t) = token {
        b = b.header("authorization", format!("Bearer {t}"));
    }
    b.body(Body::empty()).unwrap()
}

async fn revoked_at(st: &AppState, sub: &str) -> Option<String> {
    sqlx::query_scalar("SELECT revoked_at FROM members WHERE sub = ?")
        .bind(sub)
        .fetch_one(&st.auth.pool)
        .await
        .unwrap()
}

const ORIGINS: (&str, &str) = ("ALLOWED_ORIGINS", "https://app.example");

#[tokio::test]
async fn a_device_token_deletes_its_own_account_and_dies_in_the_cascade() {
    let fake = Fake::start("gateway-test-internal-secret-0123456789ab").await;
    sidecars(&fake, 200, 200);
    let dir = tempfile::tempdir().unwrap();
    let st = state(&dir, &fake, &[ORIGINS]).await;
    add_member(&st, ALICE, "alice", "user").await;
    let token = pair(&st, ALICE, "01HABCDEFGHJKMNPQRSTVWXYZ0").await;
    let other = pair(&st, ALICE, "01HSECONDDEVICESECONDDEV00").await;
    let app = crate::router(st.clone());

    assert_eq!(send(&app, delete_self(None)).await.status, 401);
    assert_eq!(revoked_at(&st, ALICE).await, None);

    let r = send(&app, delete_self(Some(&token))).await;
    assert_eq!((r.status.as_u16(), r.body.as_str()), (204, ""));
    assert!(revoked_at(&st, ALICE).await.is_some());
    assert_eq!(
        send(&app, delete_self(Some(&token))).await.status,
        401,
        "the caller's token died"
    );
    let devices = Request::get("/api/devices/self")
        .header("authorization", format!("Bearer {other}"))
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        send(&app, devices).await.status,
        401,
        "every device token died"
    );
    let calls = fake.settle().await;
    let seen: Vec<String> = calls
        .iter()
        .map(|c| format!("{} {}", c.method, c.path))
        .collect();
    assert_eq!(
        seen,
        [
            format!(
                "DELETE /iptv/internal/members/{}",
                crate::proxy::encode_uri_component(ALICE)
            ),
            "DELETE /mc/api/media/watch".to_string(),
        ]
    );
    assert_eq!(calls[0].principal["role"], "admin");
    assert_eq!(calls[1].principal["sub"], ALICE);
}

#[tokio::test]
async fn the_last_admin_is_refused_and_left_intact() {
    let fake = Fake::start("gateway-test-internal-secret-0123456789ab").await;
    let dir = tempfile::tempdir().unwrap();
    let st = state(&dir, &fake, &[ORIGINS]).await;
    add_member(&st, ADMIN, "admin", "admin").await;
    let token = pair(&st, ADMIN, "01HADMINDEVICEADMINDEVICE0").await;
    let app = crate::router(st.clone());
    let r = send(&app, delete_self(Some(&token))).await;
    assert_eq!(
        (r.status.as_u16(), r.body.as_str()),
        (409, r#"{"error":"last_admin"}"#)
    );
    assert_eq!(revoked_at(&st, ADMIN).await, None);
    let devices = Request::get("/api/devices/self")
        .header("authorization", format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(&app, devices).await.status, 200);
    assert!(fake.settle().await.is_empty(), "no erasure step ran");
}

#[tokio::test]
async fn an_admin_may_go_while_another_admin_remains() {
    let fake = Fake::start("gateway-test-internal-secret-0123456789ab").await;
    let dir = tempfile::tempdir().unwrap();
    let st = state(&dir, &fake, &[ORIGINS]).await;
    add_member(&st, ADMIN, "admin", "admin").await;
    add_member(&st, BOB, "bob", "admin").await;
    let token = pair(&st, ADMIN, "01HADMINDEVICEADMINDEVICE0").await;
    let app = crate::router(st.clone());
    assert_eq!(send(&app, delete_self(Some(&token))).await.status, 204);
    assert!(revoked_at(&st, ADMIN).await.is_some());
}

#[tokio::test]
async fn admin_subs_count_as_admins_and_an_admin_subs_owner_is_refused() {
    let fake = Fake::start("gateway-test-internal-secret-0123456789ab").await;
    let owner = "apple:000000.0123456789abcdef0123456789abcdef.0000";
    let dir = tempfile::tempdir().unwrap();
    let st = state(&dir, &fake, &[ORIGINS, ("ADMIN_SUBS", owner)]).await;
    add_member(&st, ADMIN, "admin", "admin").await;
    let token = pair(&st, ADMIN, "01HADMINDEVICEADMINDEVICE0").await;
    let app = crate::router(st.clone());
    assert_eq!(
        send(&app, delete_self(Some(&token))).await.status,
        204,
        "the never-signed-in owner remains"
    );

    let dir = tempfile::tempdir().unwrap();
    let st = state(&dir, &fake, &[ORIGINS, ("ADMIN_SUBS", ADMIN)]).await;
    add_member(&st, ADMIN, "admin", "admin").await;
    add_member(&st, BOB, "bob", "admin").await;
    let token = pair(&st, ADMIN, "01HADMINDEVICEADMINDEVICE0").await;
    let app = crate::router(st.clone());
    assert_eq!(
        send(&app, delete_self(Some(&token))).await.status,
        409,
        "the env would re-admit them"
    );
    assert_eq!(revoked_at(&st, ADMIN).await, None);
}

#[tokio::test(flavor = "current_thread")]
async fn failed_steps_are_logged_and_never_surfaced() {
    capture_logs();
    let fake = Fake::start("gateway-test-internal-secret-0123456789ab").await;
    sidecars(&fake, 503, 404);
    let dir = tempfile::tempdir().unwrap();
    let st = state(&dir, &fake, &[ORIGINS]).await;
    add_member(&st, ALICE, "alice", "user").await;
    // A store file that is not JSON fails its step.
    std::fs::write(dir.path().join("policies.json"), "not json").unwrap();
    let token = pair(&st, ALICE, "01HABCDEFGHJKMNPQRSTVWXYZ0").await;
    let app = crate::router(st.clone());
    let r = send(&app, delete_self(Some(&token))).await;
    assert_eq!(r.status, 204);
    let failures = erase(&st, ALICE).await;
    let steps: Vec<&str> = failures.iter().map(|(s, _)| s.as_str()).collect();
    assert_eq!(steps, ["iptv", "policy", "media_watch_state"]);
    assert_eq!(failures[0].1, "iptv internal DELETE answered 503");
    assert_eq!(
        failures[2].1,
        "media-core DELETE /api/media/watch answered 404"
    );

    let out = logs();
    for step in ["iptv", "policy", "media_watch_state"] {
        assert!(
            out.contains("account erasure step failed")
                && out.contains(&format!("step=\"{step}\"")),
            "{step}: {out}"
        );
    }
    assert!(out.contains("account deleted"), "{out}");

    // A repaired local store and both recovered sidecars must drain on
    // a later sweep, even though the member can no longer authenticate.
    std::fs::write(dir.path().join("policies.json"), "{}").unwrap();
    sidecars(&fake, 200, 200);
    retry_pending(&st).await.unwrap();
    assert_eq!(pending(&st).await, 0);
}

#[tokio::test]
async fn iptv_disabled_and_no_media_core_skip_their_steps() {
    let fake = Fake::start("gateway-test-internal-secret-0123456789ab").await;
    let dir = tempfile::tempdir().unwrap();
    let st = state(
        &dir,
        &fake,
        &[("IPTV_DISABLED", "1"), ("USE_MEDIA_CORE", "0")],
    )
    .await;
    add_member(&st, ALICE, "alice", "user").await;
    auth::revoke_self(&st.auth.pool, &[], ALICE, &enabled_steps(&st))
        .await
        .unwrap();
    assert!(erase(&st, ALICE).await.is_empty());
    assert!(fake.settle().await.is_empty());
}

#[tokio::test]
async fn a_local_accounts_name_and_password_hash_are_erased() {
    let fake = Fake::start("gateway-test-internal-secret-0123456789ab").await;
    let dir = tempfile::tempdir().unwrap();
    let st = state(
        &dir,
        &fake,
        &[("IPTV_DISABLED", "1"), ("USE_MEDIA_CORE", "0")],
    )
    .await;
    let (sam, other) = (
        "local:01HABCDEFGHJKMNPQRSTVWXYZ1",
        "local:01HABCDEFGHJKMNPQRSTVWXYZ2",
    );
    for (sub, name) in [(sam, "sam"), (other, "other")] {
        add_member(&st, sub, name, "user").await;
        sqlx::query(
            "INSERT INTO local_accounts (sub, username, password_hash, created_at) \
             VALUES (?, ?, '$argon2id$test', datetime('now'))",
        )
        .bind(sub)
        .bind(name)
        .execute(&st.auth.pool)
        .await
        .unwrap();
    }
    auth::revoke_self(&st.auth.pool, &[], sam, &enabled_steps(&st))
        .await
        .unwrap();
    assert!(erase(&st, sam).await.is_empty());
    let left: Vec<String> = sqlx::query_scalar("SELECT sub FROM local_accounts")
        .fetch_all(&st.auth.pool)
        .await
        .unwrap();
    assert_eq!(left, [other]);
}

async fn pending(st: &AppState) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM account_erasure_steps")
        .fetch_one(&st.auth.pool)
        .await
        .unwrap()
}

fn sidecars(fake: &Fake, iptv: u16, media: u16) {
    fake.set_routes(vec![
        Route::json(
            "DELETE",
            &format!(
                "/iptv/internal/members/{}",
                crate::proxy::encode_uri_component(ALICE)
            ),
            iptv,
            json!({}),
        ),
        Route::json("DELETE", "/mc/api/media/watch", media, json!({})),
    ]);
}

#[tokio::test]
async fn restart_retries_only_unfinished_steps_and_replay_does_nothing() {
    let fake = Fake::start("gateway-test-internal-secret-0123456789ab").await;
    sidecars(&fake, 200, 503);
    let dir = tempfile::tempdir().unwrap();
    let st = state(&dir, &fake, &[ORIGINS]).await;
    add_member(&st, ALICE, "alice", "user").await;
    add_member(&st, BOB, "bob", "user").await;
    crate::stores::set_api_key(&st.auth.pool, "fixture", BOB, "unrelated")
        .await
        .unwrap();
    let token = pair(&st, ALICE, "01HABCDEFGHJKMNPQRSTVWXYZ0").await;
    let app = crate::router(st.clone());
    assert_eq!(send(&app, delete_self(Some(&token))).await.status, 204);
    assert_eq!(fake.settle().await.len(), 2);
    drop(app);
    st.auth.pool.close().await;
    drop(st);

    sidecars(&fake, 200, 200);
    let restarted = state(&dir, &fake, &[ORIGINS]).await;
    assert_eq!(pending(&restarted).await, 1);
    let worker = spawn_retry(restarted.clone()).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while pending(&restarted).await > 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("boot retry must finish without a new request");
    worker.abort();
    let calls = fake.settle().await;
    assert_eq!(calls.len(), 1, "only media-core failed");
    assert_eq!(calls[0].path, "/mc/api/media/watch");
    assert_eq!(calls[0].principal["sub"], ALICE);
    retry_pending(&restarted).await.unwrap();
    assert!(fake.settle().await.is_empty());
    assert_eq!(revoked_at(&restarted, BOB).await, None);
    assert_eq!(
        crate::stores::api_key(&restarted.auth.pool, "fixture", BOB)
            .await
            .unwrap()
            .as_deref(),
        Some("unrelated"),
    );
}

#[tokio::test]
async fn stale_attempt_cannot_touch_a_readmitted_members_data() {
    let fake = Fake::start("gateway-test-internal-secret-0123456789ab").await;
    sidecars(&fake, 200, 200);
    let dir = tempfile::tempdir().unwrap();
    let st = state(&dir, &fake, &[ORIGINS]).await;
    add_member(&st, ALICE, "alice", "user").await;
    let pool = &st.auth.pool;
    auth::revoke_self(pool, &[], ALICE, &enabled_steps(&st))
        .await
        .unwrap();

    let invite = auth::invites::issue(pool, ADMIN, Default::default())
        .await
        .unwrap();
    assert_eq!(
        auth::invites::redeem(
            pool,
            &invite.code,
            ALICE,
            Some("back"),
            auth::AuthMode::Apple
        )
        .await
        .unwrap(),
        auth::invites::Redeem::Created,
    );
    assert_eq!(pending(&st).await, 0);
    crate::stores::set_api_key(pool, "fixture", ALICE, "new-data")
        .await
        .unwrap();
    assert!(erase(&st, ALICE).await.is_empty());
    assert_eq!(
        crate::stores::api_key(pool, "fixture", ALICE)
            .await
            .unwrap()
            .as_deref(),
        Some("new-data")
    );
    assert!(fake.settle().await.is_empty());
}

#[tokio::test]
async fn boot_retires_old_work_for_a_new_admin_subs_owner() {
    let fake = Fake::start("gateway-test-internal-secret-0123456789ab").await;
    let dir = tempfile::tempdir().unwrap();
    let st = state(&dir, &fake, &[]).await;
    add_member(&st, ALICE, "alice", "user").await;
    auth::revoke_self(&st.auth.pool, &[], ALICE, &enabled_steps(&st))
        .await
        .unwrap();
    st.auth.pool.close().await;

    let owner = state(&dir, &fake, &[("ADMIN_SUBS", ALICE)]).await;
    let worker = spawn_retry(owner.clone()).await.unwrap();
    assert_eq!(pending(&owner).await, 0);
    assert!(fake.settle().await.is_empty());
    worker.abort();
}

#[tokio::test]
async fn regrant_waits_for_inflight_cleanup_without_tying_up_the_writer() {
    use tokio::time::timeout;

    let fake = Fake::start("gateway-test-internal-secret-0123456789ab").await;
    // The fake sends a streaming response until the client goes away.
    let mut slow = Route::json(
        "DELETE",
        "/iptv/internal/members/plex%3A3456",
        200,
        json!({}),
    );
    slow.slow = true;
    fake.set_routes(vec![slow]);
    let dir = tempfile::tempdir().unwrap();
    let st = state(&dir, &fake, &[]).await;
    let sub = "plex:3456";
    add_member(&st, sub, "member", "user").await;
    let pool = &st.auth.pool;
    auth::revoke_self(pool, &[], sub, &enabled_steps(&st))
        .await
        .unwrap();
    let task_st = st.clone();
    let attempt = tokio::spawn(async move { erase(&task_st, sub).await });
    timeout(Duration::from_secs(3), async {
        while fake.settle().await.is_empty() {}
    })
    .await
    .unwrap();
    let invite = timeout(
        Duration::from_secs(2),
        auth::invites::issue(pool, ADMIN, Default::default()),
    )
    .await
    .expect("other writes must not wait for the sidecar")
    .unwrap();
    let redeem = auth::invites::redeem(pool, &invite.code, sub, None, auth::AuthMode::Plex);
    tokio::pin!(redeem);
    assert!(
        timeout(Duration::from_millis(100), &mut redeem)
            .await
            .is_err()
    );
    assert!(revoked_at(&st, sub).await.is_some());

    attempt.abort();
    assert!(attempt.await.unwrap_err().is_cancelled());
    assert_eq!(redeem.await.unwrap(), auth::invites::Redeem::Created);
    assert_eq!(pending(&st).await, 0);
    retry_pending(&st).await.unwrap();
    assert!(fake.settle().await.is_empty());
}
