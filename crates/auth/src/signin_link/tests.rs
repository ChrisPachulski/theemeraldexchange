//! Personal sign-in links: mint (self and admin-for-member), redeem, the
//! one-use and one-live-link rules, live membership and role at redeem, the
//! revoke cascades, the rate limit, the off-switch, and that the plaintext
//! code is never stored or logged.

use serde_json::{Value, json};

use super::*;
use crate::testutil::*;

const WORKOS: &str = "workos:user_01M12813GMJQQ4DXDWTBRC75G1";
const APPLE: &str = "apple:000001.0123456789abcdef0123456789abcdef.0001";
const PLEX: &str = "plex:12345";
const ADMIN: &str = "google:1122334455";
const MINT: &str = "/api/auth/device/signin-link";
const REDEEM: &str = "/api/auth/device/signin-link/redeem";

fn admin_path(sub: &str) -> String {
    format!("/api/admin/members/{sub}/signin-link")
}

async fn post(app: &Router, path: &str, body: Option<&str>, extra: &[(&str, &str)]) -> Reply {
    let mut headers = vec![("content-type", "application/json")];
    headers.extend_from_slice(extra);
    call(app, "POST", path, &headers, body).await
}

fn redeem_body(code: &str, device_id: &str) -> String {
    json!({
        "code": code,
        "device_id": device_id,
        "device_name": "Living room",
        "device_platform": "tvos",
    })
    .to_string()
}

async fn redeem_with(app: &Router, code: &str) -> Reply {
    post(app, REDEEM, Some(&redeem_body(code, "ulid-tv-1")), &[]).await
}

/// Mint for `sub` over its own cookie; the 201 body.
async fn mint_own_ok(app: &Router, st: &AuthState, sub: &str, name: &str) -> Value {
    let cookie = cookie(st, sub, name, Role::User);
    let r = post(app, MINT, None, &[("cookie", &cookie)]).await;
    assert_eq!(r.status, 201, "{}", r.text);
    r.json()
}

fn code_of(v: &Value) -> String {
    v["code"].as_str().unwrap().to_string()
}

async fn row_count(st: &AuthState, sql: &str) -> i64 {
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_string()))
        .fetch_one(&st.pool)
        .await
        .unwrap()
}

fn denied(reason: &str) -> String {
    format!(r#"{{"status":"denied","reason":"{reason}"}}"#)
}

#[test]
fn codes_are_10_chars_from_the_unambiguous_alphabet() {
    for _ in 0..100 {
        let c = generate_code();
        assert!(code_shape(&c), "{c}");
        assert!(!c.contains(['0', 'O', '1', 'I']), "{c}");
    }
    assert_eq!(dashed("ABCDEFGHJK"), "ABCDE-FGHJK");
}

#[test]
fn only_normalized_alphabet_codes_have_the_shape() {
    assert_eq!(normalize_code(Some(&json!(" abcde-fghjk "))), "ABCDEFGHJK");
    assert_eq!(normalize_code(Some(&json!("ab cde fgh-jk"))), "ABCDEFGHJK");
    assert!(code_shape(&normalize_code(Some(&json!("abcde-fghjk")))));
    for bad in [
        "ABCDEFGHJ",
        "ABCDEFGHJKL",
        "ABCDEFGHJ0",
        "ABCDEFGHJO",
        "ABCDEFGHJ1",
        "ABCDEFGHJI",
        "ABCDEFGHJ!",
    ] {
        assert!(!code_shape(bad), "{bad}");
    }
}

#[tokio::test]
async fn mint_then_redeem_signs_the_device_in_as_the_member_with_the_live_role() {
    let (_db, st) = state().await;
    add_named_member(&st.pool, WORKOS, Some("Ana"), "user", "workos").await;
    let app = crate::router(st.clone());

    let minted = mint_own_ok(&app, &st, WORKOS, "session-name").await;
    let code = code_of(&minted);
    assert!(code_shape(&code), "{code}");
    let now = st.now();
    let expires_at = minted["expires_at"].as_i64().unwrap();
    assert!(
        (now + SIGNIN_LINK_TTL_SECS - expires_at).abs() <= 2,
        "{expires_at}"
    );
    assert_eq!(
        minted,
        json!({
            "code": code,
            "url": format!("/tv/{}", dashed(&code)),
            "expires_at": expires_at,
            "sub": WORKOS,
        }),
        "no Host, no SPA origin: a relative url"
    );
    // Key order on the wire is the contract's.
    let cookie = cookie(&st, WORKOS, "x", Role::User);
    let raw = post(&app, MINT, None, &[("cookie", &cookie)]).await.text;
    assert!(
        raw.starts_with(r#"{"code":""#) && raw.contains(r#"","url":""#),
        "{raw}"
    );
    let code = code_of(&serde_json::from_str(&raw).unwrap());

    // Promoted after the mint: the role is read live at redeem.
    sqlx::query("UPDATE members SET role = 'admin' WHERE sub = ?")
        .bind(WORKOS)
        .execute(&st.pool)
        .await
        .unwrap();
    let typed = dashed(&code).to_lowercase();
    let done = post(
        &app,
        REDEEM,
        Some(&redeem_body(&format!(" {typed} "), "ulid-tv-1")),
        &[],
    )
    .await;
    assert_eq!(done.status, 200, "{}", done.text);
    let body = done.json();
    assert_eq!(body["status"], "authorized");
    assert_eq!(
        body["user"],
        json!({ "sub": WORKOS, "username": "Ana", "role": "admin" })
    );
    let server_id = crate::ensure_server_id(&st.pool).await.unwrap();
    assert_eq!(body["server_id"], server_id.as_str());
    assert!(
        done.text.starts_with(r#"{"status":"authorized","token":""#),
        "the device-link poll's authorized body: {}",
        done.text
    );
    let token = body["token"].as_str().unwrap();
    let claims = device_tokens::verify(
        &st.pool,
        st.device_keys.as_deref().unwrap(),
        token,
        unix_now(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        (
            claims.sub.as_str(),
            claims.role.as_str(),
            claims.auth_mode.as_str(),
            claims.device_id.as_str(),
            claims.device_platform.as_str()
        ),
        (WORKOS, "admin", "workos", "ulid-tv-1", "tvos")
    );
    let (name, username): (String, Option<String>) =
        sqlx::query_as("SELECT device_name, username FROM device_tokens WHERE jti = ?")
            .bind(&claims.jti)
            .fetch_one(&st.pool)
            .await
            .unwrap();
    assert_eq!(
        (name.as_str(), username.as_deref()),
        ("Living room", Some("Ana"))
    );
    let me = call(
        &app,
        "GET",
        "/api/me",
        &[("authorization", &format!("Bearer {token}"))],
        None,
    )
    .await;
    assert_eq!(me.status, 200, "{}", me.text);
    assert_eq!(me.json()["user"]["sub"], WORKOS);

    // One use: the second redeem is "used", and no second token exists.
    let again = redeem_with(&app, &code).await;
    assert_eq!(
        (again.status, again.text.as_str()),
        (200, denied("used").as_str())
    );
    assert_eq!(
        row_count(&st, "SELECT COUNT(*) FROM device_tokens").await,
        1
    );
    let consumed: (Option<i64>, Option<String>) = sqlx::query_as(
        "SELECT consumed_at, consumed_device_id FROM signin_links WHERE code_hash = ?",
    )
    .bind(hash_code(&code))
    .fetch_one(&st.pool)
    .await
    .unwrap();
    assert!(consumed.0.is_some());
    assert_eq!(consumed.1.as_deref(), Some("ulid-tv-1"));
}

#[tokio::test]
async fn a_cookie_name_stands_in_only_when_the_member_has_none() {
    let (_db, st) = state().await;
    add_member(&st.pool, PLEX, "user", "plex").await;
    let app = crate::router(st.clone());
    let code = code_of(&mint_own_ok(&app, &st, PLEX, "plexuser").await);
    let body = redeem_with(&app, &code).await.json();
    assert_eq!(body["user"]["username"], "plexuser");
    assert_eq!(body["status"], "authorized");

    // Over a Bearer the session name is the device's, so the sub stands in.
    add_member(&st.pool, APPLE, "user", "apple").await;
    let bearer = device_token(&st, APPLE, "01HABCDEFGHJKMNPQRSTVWXYZ0", "Kitchen iPad").await;
    let r = post(
        &app,
        MINT,
        None,
        &[("authorization", &format!("Bearer {bearer}"))],
    )
    .await;
    assert_eq!(r.status, 201, "{}", r.text);
    let body = redeem_with(&app, &code_of(&r.json())).await.json();
    assert_eq!(body["user"]["username"], APPLE);
}

#[tokio::test]
async fn an_expired_link_is_expired_and_an_unknown_one_is_unknown() {
    let (_db, st) = state().await;
    add_member(&st.pool, APPLE, "user", "apple").await;
    let now = st.now();
    sqlx::query(
        "INSERT INTO signin_links (code_hash, sub, issued_by, username, auth_mode, created_at, expires_at) \
         VALUES (?, ?, ?, 'p', 'apple', ?, ?)",
    )
    .bind(hash_code("EXPDABCDEF"))
    .bind(APPLE)
    .bind(APPLE)
    .bind(now - SIGNIN_LINK_TTL_SECS - 1)
    .bind(now - 1)
    .execute(&st.pool)
    .await
    .unwrap();
    let app = crate::router(st.clone());
    assert_eq!(
        redeem_with(&app, "EXPDA-BCDEF").await.text,
        denied("expired")
    );
    let unknown = redeem_with(&app, "ZZZZZ-ZZZZZ").await;
    assert_eq!(
        (unknown.status, unknown.text.as_str()),
        (200, denied("unknown_code").as_str())
    );
    assert_eq!(
        row_count(&st, "SELECT COUNT(*) FROM device_tokens").await,
        0
    );
}

#[tokio::test]
async fn a_new_mint_revokes_the_members_earlier_link() {
    let (_db, st) = state().await;
    add_member(&st.pool, APPLE, "user", "apple").await;
    add_member(&st.pool, PLEX, "user", "plex").await;
    let app = crate::router(st.clone());
    let first = code_of(&mint_own_ok(&app, &st, APPLE, "p").await);
    let other = code_of(&mint_own_ok(&app, &st, PLEX, "q").await);
    let second = code_of(&mint_own_ok(&app, &st, APPLE, "p").await);
    assert_ne!(first, second);
    assert_eq!(
        row_count(
            &st,
            &format!(
                "SELECT COUNT(*) FROM signin_links WHERE sub = '{APPLE}' AND revoked_at IS NULL"
            )
        )
        .await,
        1
    );
    assert_eq!(redeem_with(&app, &first).await.text, denied("unknown_code"));
    assert_eq!(
        redeem_with(&app, &second).await.json()["status"],
        "authorized"
    );
    // Another member's link is untouched.
    assert_eq!(
        redeem_with(&app, &other).await.json()["status"],
        "authorized"
    );
}

#[tokio::test]
async fn the_admin_mints_for_a_member_and_redeem_signs_in_as_that_member() {
    let (_db, st) = state().await;
    add_member(&st.pool, ADMIN, "admin", "google").await;
    add_named_member(&st.pool, APPLE, Some("Pat"), "user", "apple").await;
    let app = crate::router(st.clone());
    let admin = cookie(&st, ADMIN, "Owner", Role::Admin);
    let r = post(&app, &admin_path(APPLE), None, &[("cookie", &admin)]).await;
    assert_eq!(r.status, 201, "{}", r.text);
    let minted = r.json();
    assert_eq!(minted["sub"], APPLE);
    let issued_by: String = sqlx::query_scalar("SELECT issued_by FROM signin_links WHERE sub = ?")
        .bind(APPLE)
        .fetch_one(&st.pool)
        .await
        .unwrap();
    assert_eq!(issued_by, ADMIN);
    let body = redeem_with(&app, &code_of(&minted)).await.json();
    assert_eq!(
        body["user"],
        json!({ "sub": APPLE, "username": "Pat", "role": "user" })
    );

    // The sub may arrive percent-encoded.
    let encoded = admin_path(&APPLE.replace(':', "%3A"));
    assert_eq!(
        post(&app, &encoded, None, &[("cookie", &admin)])
            .await
            .status,
        201
    );

    // An admin may mint for themselves through the admin route.
    let own = post(&app, &admin_path(ADMIN), None, &[("cookie", &admin)]).await;
    assert_eq!(own.status, 201, "{}", own.text);
}

#[tokio::test]
async fn an_admin_cannot_mint_for_another_admin_or_a_non_member() {
    let (_db, st) = state().await;
    let owner = goldens()["admin_subs"][0].as_str().unwrap().to_string();
    add_member(&st.pool, ADMIN, "admin", "google").await;
    add_member(&st.pool, WORKOS, "admin", "workos").await;
    add_member(&st.pool, PLEX, "user", "plex").await;
    set_revoked(&st.pool, PLEX).await;
    let app = crate::router(st.clone());
    let admin = cookie(&st, ADMIN, "Owner", Role::Admin);
    let refuse = r#"{"error":"cannot_mint_for_admin"}"#;
    for target in [WORKOS, owner.as_str()] {
        let r = post(&app, &admin_path(target), None, &[("cookie", &admin)]).await;
        assert_eq!((r.status, r.text.as_str()), (403, refuse), "{target}");
    }
    for target in [PLEX, APPLE, "garbage"] {
        let r = post(&app, &admin_path(target), None, &[("cookie", &admin)]).await;
        assert_eq!(
            (r.status, r.text.as_str()),
            (404, r#"{"error":"not_found"}"#),
            "{target}"
        );
    }
    assert_eq!(row_count(&st, "SELECT COUNT(*) FROM signin_links").await, 0);
}

#[tokio::test]
async fn the_admin_route_needs_an_admin_and_minting_needs_a_session() {
    let (_db, st) = state().await;
    add_member(&st.pool, APPLE, "user", "apple").await;
    add_member(&st.pool, PLEX, "user", "plex").await;
    let app = crate::router(st.clone());
    let user = cookie(&st, APPLE, "p", Role::User);
    let r = post(&app, &admin_path(PLEX), None, &[("cookie", &user)]).await;
    assert_eq!(
        (r.status, r.text.as_str()),
        (403, r#"{"error":"forbidden","reason":"admin_only"}"#)
    );
    for path in [MINT.to_string(), admin_path(PLEX)] {
        let r = post(&app, &path, None, &[]).await;
        assert_eq!(r.status, 401, "{path}");
        assert_eq!(r.json()["error"], "unauthenticated", "{path}");
    }
    // A revoked member's cookie mints nothing either.
    set_revoked(&st.pool, APPLE).await;
    let r = post(&app, MINT, None, &[("cookie", &user)]).await;
    assert_eq!(r.status, 401, "{}", r.text);
    assert_eq!(row_count(&st, "SELECT COUNT(*) FROM signin_links").await, 0);
}

#[tokio::test]
async fn a_revoked_members_link_is_dead() {
    // IPTV off: the revoke's playlist-token cascade has nothing to call.
    let db = pool().await;
    let st = AuthState::new((*db).clone(), config(&[("IPTV_DISABLED", "1")]));
    add_member(&st.pool, ADMIN, "admin", "google").await;
    add_member(&st.pool, APPLE, "user", "apple").await;
    add_member(&st.pool, PLEX, "user", "plex").await;
    let app = crate::router(st.clone());
    let admin = cookie(&st, ADMIN, "Owner", Role::Admin);

    // Revoked through the admin route: the cascade revokes the row.
    let code = code_of(
        &post(&app, &admin_path(APPLE), None, &[("cookie", &admin)])
            .await
            .json(),
    );
    let del = call(
        &app,
        "DELETE",
        &format!("/api/admin/members/{APPLE}"),
        &[("cookie", &admin)],
        None,
    )
    .await;
    assert_eq!(del.status, 200, "{}", del.text);
    let revoked: Option<i64> =
        sqlx::query_scalar("SELECT revoked_at FROM signin_links WHERE sub = ?")
            .bind(APPLE)
            .fetch_one(&st.pool)
            .await
            .unwrap();
    assert!(revoked.is_some());
    assert_eq!(redeem_with(&app, &code).await.text, denied("unknown_code"));

    // Revoked behind the cascade's back: redeem's live check still refuses.
    let code = code_of(
        &post(&app, &admin_path(PLEX), None, &[("cookie", &admin)])
            .await
            .json(),
    );
    set_revoked(&st.pool, PLEX).await;
    assert_eq!(redeem_with(&app, &code).await.text, denied("unknown_code"));
    assert_eq!(
        row_count(&st, "SELECT COUNT(*) FROM device_tokens").await,
        0
    );
}

#[tokio::test]
async fn account_self_deletion_revokes_the_members_links() {
    let (_db, st) = state().await;
    add_member(&st.pool, APPLE, "user", "apple").await;
    let app = crate::router(st.clone());
    let code = code_of(&mint_own_ok(&app, &st, APPLE, "p").await);
    assert_eq!(
        crate::revoke_self(&st.pool, &st.config.admin_subs, APPLE)
            .await
            .unwrap(),
        crate::members::SelfRevocation::Revoked
    );
    assert_eq!(
        row_count(
            &st,
            "SELECT COUNT(*) FROM signin_links WHERE revoked_at IS NULL"
        )
        .await,
        0
    );
    assert_eq!(redeem_with(&app, &code).await.text, denied("unknown_code"));
}

#[tokio::test]
async fn two_racing_redeems_mint_one_token() {
    let (_db, st) = state().await;
    add_member(&st.pool, APPLE, "user", "apple").await;
    let app = crate::router(st.clone());
    let code = code_of(&mint_own_ok(&app, &st, APPLE, "p").await);
    let (a, b) = tokio::join!(redeem_with(&app, &code), redeem_with(&app, &code));
    let mut statuses = [a.json()["status"].clone(), b.json()["status"].clone()];
    statuses.sort_by_key(|s| s.as_str().unwrap().to_string());
    assert_eq!(statuses, [json!("authorized"), json!("denied")]);
    assert_eq!(
        row_count(&st, "SELECT COUNT(*) FROM device_tokens").await,
        1
    );
}

#[tokio::test]
async fn the_plaintext_code_is_neither_stored_nor_logged() {
    capture_logs();
    let (_db, st) = state().await;
    add_member(&st.pool, APPLE, "user", "apple").await;
    let app = crate::router(st.clone());
    let code = code_of(&mint_own_ok(&app, &st, APPLE, "p").await);
    let row: (String, String, String, String, String) =
        sqlx::query_as("SELECT code_hash, sub, issued_by, username, auth_mode FROM signin_links")
            .fetch_one(&st.pool)
            .await
            .unwrap();
    assert_eq!(row.0, format!("{:x}", Sha256::digest(code.as_bytes())));
    assert_eq!(row.0.len(), 64);
    let dump: String = sqlx::query_scalar(
        "SELECT group_concat(code_hash || sub || issued_by || username || auth_mode || \
         created_at || expires_at, '|') FROM signin_links",
    )
    .fetch_one(&st.pool)
    .await
    .unwrap();
    assert!(
        !dump.contains(&code) && !dump.contains(&dashed(&code)),
        "{dump}"
    );
    redeem_with(&app, &code).await;
    redeem_with(&app, &code).await;
    let logs = logs();
    assert!(logs.contains("signin_link"), "{logs}");
    assert!(
        !logs.contains(&code) && !logs.contains(&dashed(&code)),
        "{logs}"
    );
}

#[tokio::test]
async fn redeem_rejects_bad_bodies() {
    capture_logs();
    let (_db, st) = state().await;
    let app = crate::router(st);
    for body in [
        r#"{"code":"ABCDE-FGHJK"}"#,
        r#"{"code":"ABCDE-FGHJK","device_id":"  "}"#,
        r#"{"code":"ABCDE-FGHJ","device_id":"d"}"#,
        r#"{"code":"ABCDE-FGHJ0","device_id":"d"}"#,
        r#"{"code":12,"device_id":"d"}"#,
        "not json",
        "null",
    ] {
        let r = post(&app, REDEEM, Some(body), &[]).await;
        assert_eq!(
            (r.status, r.text.as_str()),
            (400, r#"{"error":"invalid_request"}"#),
            "{body}"
        );
    }
    let big = format!(
        r#"{{"code":"ABCDE-FGHJK","device_id":"{}"}}"#,
        "a".repeat(2048)
    );
    assert_eq!(post(&app, REDEEM, Some(&big), &[]).await.status, 413);
    let logs = logs();
    assert!(logs.contains("outcome=\"invalid\""), "{logs}");
}

#[tokio::test]
async fn redeem_trips_its_own_rate_limit() {
    let (_db, st) = state().await;
    let app = crate::router(st.clone());
    for i in 0..60 {
        let r = redeem_with(&app, "ZZZZZ-ZZZZZ").await;
        assert_eq!(r.status, 200, "attempt {i}");
    }
    let r = redeem_with(&app, "ZZZZZ-ZZZZZ").await;
    assert_eq!(
        (r.status, r.text.as_str()),
        (429, r#"{"error":"rate_limited"}"#)
    );
    assert!(r.headers.get("retry-after").is_some());
    // Its own buckets: the device-link poll is not affected.
    let poll = call(
        &app,
        "POST",
        "/api/auth/device/link/poll",
        &[("content-type", "application/json")],
        Some(r#"{"code":"ABCDEFGH","device_id":"d"}"#),
    )
    .await;
    assert_eq!(poll.status, 200);

    // Behind a trusted proxy one client gets 10 a minute.
    let db = pool().await;
    let st = AuthState::new((*db).clone(), config(&[("TRUST_CLIENT_IP_HEADERS", "1")]));
    let app = crate::router(st);
    let h = [
        ("content-type", "application/json"),
        ("cf-connecting-ip", "198.51.100.7"),
    ];
    let body = redeem_body("ZZZZZ-ZZZZZ", "d");
    for _ in 0..10 {
        assert_eq!(
            call(&app, "POST", REDEEM, &h, Some(&body)).await.status,
            200
        );
    }
    assert_eq!(
        call(&app, "POST", REDEEM, &h, Some(&body)).await.status,
        429
    );
    let other = [
        ("content-type", "application/json"),
        ("cf-connecting-ip", "198.51.100.8"),
    ];
    assert_eq!(
        call(&app, "POST", REDEEM, &other, Some(&body)).await.status,
        200
    );
}

#[tokio::test]
async fn the_off_switch_unmounts_every_route() {
    let db = pool().await;
    let st = AuthState::new((*db).clone(), config(&[("SIGNIN_LINK_DISABLED", "1")]));
    assert!(st.config.signin_link_disabled);
    add_member(&st.pool, ADMIN, "admin", "google").await;
    add_member(&st.pool, APPLE, "user", "apple").await;
    let app = crate::router(st.clone());
    let admin = cookie(&st, ADMIN, "Owner", Role::Admin);
    assert_eq!(
        post(&app, MINT, None, &[("cookie", &admin)]).await.status,
        404
    );
    assert_eq!(
        post(&app, &admin_path(APPLE), None, &[("cookie", &admin)])
            .await
            .status,
        404
    );
    assert_eq!(redeem_with(&app, "ABCDE-FGHJK").await.status, 404);
    assert_eq!(row_count(&st, "SELECT COUNT(*) FROM signin_links").await, 0);
    assert!(config(&[("SIGNIN_LINK_DISABLED", "true")]).signin_link_disabled);
    assert!(!config(&[]).signin_link_disabled);
    assert!(!config(&[("SIGNIN_LINK_DISABLED", "0")]).signin_link_disabled);
}

#[tokio::test]
async fn the_url_uses_the_spa_origin() {
    let db = pool().await;
    let st = AuthState::new(
        (*db).clone(),
        config(&[(
            "ALLOWED_ORIGINS",
            "https://app.example:8443,https://b.example",
        )]),
    );
    add_member(&st.pool, APPLE, "user", "apple").await;
    let app = crate::router(st.clone());
    let cookie = cookie(&st, APPLE, "p", Role::User);
    let r = post(
        &app,
        MINT,
        None,
        &[("cookie", &cookie), ("host", "api.example")],
    )
    .await;
    let v = r.json();
    assert_eq!(
        v["url"],
        format!("https://app.example:8443/tv/{}", dashed(&code_of(&v)))
    );

    let db = pool().await;
    let st = AuthState::new((*db).clone(), config(&[("SERVE_SPA", "1")]));
    add_member(&st.pool, APPLE, "user", "apple").await;
    let app = crate::router(st.clone());
    let cookie = crate::testutil::cookie(&st, APPLE, "p", Role::User);
    let r = post(
        &app,
        MINT,
        None,
        &[("cookie", &cookie), ("host", "eex.local:8080")],
    )
    .await;
    let v = r.json();
    assert_eq!(
        v["url"],
        format!("http://eex.local:8080/tv/{}", dashed(&code_of(&v)))
    );
}

/// The `signin_links` row for `code`: (consumed, revoked).
async fn link_state(st: &AuthState, code: &str) -> (bool, bool) {
    let (consumed, revoked): (Option<i64>, Option<i64>) =
        sqlx::query_as("SELECT consumed_at, revoked_at FROM signin_links WHERE code_hash = ?")
            .bind(hash_code(code))
            .fetch_one(&st.pool)
            .await
            .unwrap();
    (consumed.is_some(), revoked.is_some())
}

#[tokio::test]
async fn a_delegated_link_never_yields_an_admin_session() {
    let (_db, st) = state().await;
    add_member(&st.pool, ADMIN, "admin", "google").await;
    add_member(&st.pool, APPLE, "user", "apple").await;
    let app = crate::router(st.clone());
    let admin = cookie(&st, ADMIN, "Owner", Role::Admin);
    let r = post(&app, &admin_path(APPLE), None, &[("cookie", &admin)]).await;
    assert_eq!(r.status, 201, "{}", r.text);
    let code = code_of(&r.json());

    // Promoted between the admin's mint and the redeem.
    sqlx::query("UPDATE members SET role = 'admin' WHERE sub = ?")
        .bind(APPLE)
        .execute(&st.pool)
        .await
        .unwrap();
    assert_eq!(redeem_with(&app, &code).await.text, denied("unknown_code"));
    assert_eq!(
        link_state(&st, &code).await,
        (false, false),
        "left unconsumed"
    );
    assert_eq!(
        row_count(&st, "SELECT COUNT(*) FROM device_tokens").await,
        0
    );

    // An admin's own link, from the menu or the admin route, still signs in as admin.
    let own = code_of(&mint_own_ok(&app, &st, ADMIN, "Owner").await);
    let body = redeem_with(&app, &own).await.json();
    assert_eq!(body["user"]["role"], "admin", "{body}");
    let own = post(&app, &admin_path(ADMIN), None, &[("cookie", &admin)]).await;
    let body = redeem_with(&app, &code_of(&own.json())).await.json();
    assert_eq!(body["user"]["role"], "admin", "{body}");
}

/// Two admins; the second (WORKOS) mints for a regular member (APPLE).
async fn delegated_setup() -> (TestDb, AuthState, Router, String) {
    let db = pool().await;
    let st = AuthState::new((*db).clone(), config(&[("IPTV_DISABLED", "1")]));
    add_member(&st.pool, ADMIN, "admin", "google").await;
    add_member(&st.pool, WORKOS, "admin", "workos").await;
    add_member(&st.pool, APPLE, "user", "apple").await;
    let app = crate::router(st.clone());
    let issuer = cookie(&st, WORKOS, "Second", Role::Admin);
    let r = post(&app, &admin_path(APPLE), None, &[("cookie", &issuer)]).await;
    assert_eq!(r.status, 201, "{}", r.text);
    let code = code_of(&r.json());
    (db, st, app, code)
}

#[tokio::test]
async fn an_issuer_revoked_by_another_admin_takes_their_links_with_them() {
    let (_db, st, app, code) = delegated_setup().await;
    let admin = cookie(&st, ADMIN, "Owner", Role::Admin);
    let del = call(
        &app,
        "DELETE",
        &format!("/api/admin/members/{WORKOS}"),
        &[("cookie", &admin)],
        None,
    )
    .await;
    assert_eq!(del.status, 200, "{}", del.text);
    assert_eq!(link_state(&st, &code).await, (false, true), "cascaded");
    assert_eq!(redeem_with(&app, &code).await.text, denied("unknown_code"));
}

#[tokio::test]
async fn an_issuer_who_deletes_their_account_takes_their_links_with_them() {
    let (_db, st, app, code) = delegated_setup().await;
    assert_eq!(
        crate::revoke_self(&st.pool, &st.config.admin_subs, WORKOS)
            .await
            .unwrap(),
        crate::members::SelfRevocation::Revoked
    );
    assert_eq!(link_state(&st, &code).await, (false, true), "cascaded");
    assert_eq!(redeem_with(&app, &code).await.text, denied("unknown_code"));
}

#[tokio::test]
async fn an_issuer_demoted_to_user_takes_their_links_with_them() {
    let (_db, st, app, code) = delegated_setup().await;
    sqlx::query("UPDATE members SET role = 'user' WHERE sub = ?")
        .bind(WORKOS)
        .execute(&st.pool)
        .await
        .unwrap();
    assert_eq!(redeem_with(&app, &code).await.text, denied("unknown_code"));
    assert_eq!(
        link_state(&st, &code).await,
        (false, false),
        "left unconsumed"
    );

    // Revoked behind the cascade's back: the live issuer check refuses too.
    let (_db, st, app, code) = delegated_setup().await;
    set_revoked(&st.pool, WORKOS).await;
    assert_eq!(redeem_with(&app, &code).await.text, denied("unknown_code"));
    assert_eq!(
        row_count(&st, "SELECT COUNT(*) FROM device_tokens").await,
        0
    );
}

#[tokio::test]
async fn a_mint_racing_a_revocation_stores_no_live_link() {
    let (_db, st) = state().await;
    add_member(&st.pool, ADMIN, "admin", "google").await;
    add_member(&st.pool, APPLE, "user", "apple").await;
    let live = "SELECT COUNT(*) FROM signin_links WHERE revoked_at IS NULL";

    // The handler resolved the holder, then the member was revoked before
    // the write lock was taken.
    let h = holder(&st, APPLE, None).await.unwrap().unwrap();
    set_revoked(&st.pool, APPLE).await;
    assert!(store_link(&st, &h, APPLE).await.unwrap().is_none());
    assert!(store_link(&st, &h, ADMIN).await.unwrap().is_none());
    assert_eq!(row_count(&st, live).await, 0);

    // A delegated mint whose issuer lost admin in the same window.
    add_member(&st.pool, PLEX, "user", "plex").await;
    let h = holder(&st, PLEX, None).await.unwrap().unwrap();
    sqlx::query("UPDATE members SET role = 'user' WHERE sub = ?")
        .bind(ADMIN)
        .execute(&st.pool)
        .await
        .unwrap();
    assert!(store_link(&st, &h, ADMIN).await.unwrap().is_none());
    assert_eq!(row_count(&st, live).await, 0);

    // Still allowed: the same path stores the link.
    assert!(store_link(&st, &h, PLEX).await.unwrap().is_some());
    assert_eq!(row_count(&st, live).await, 1);
}

async fn load_row(st: &AuthState, code: &str) -> Row {
    sqlx::query_as(
        "SELECT sub, issued_by, username, auth_mode, expires_at, consumed_at, revoked_at \
         FROM signin_links WHERE code_hash = ?",
    )
    .bind(hash_code(code))
    .fetch_one(&st.pool)
    .await
    .unwrap()
}

const TV: Device<'static> = Device {
    id: "ulid-tv-1",
    name: "Living room",
    platform: "tvos",
};

#[tokio::test]
async fn a_member_revoked_before_issuance_gets_no_token() {
    let (_db, st) = state().await;
    add_member(&st.pool, ADMIN, "admin", "google").await;
    add_member(&st.pool, APPLE, "user", "apple").await;
    add_member(&st.pool, PLEX, "user", "plex").await;
    let app = crate::router(st.clone());
    let keys = st.device_keys.as_deref().unwrap();

    // The redeem's early checks passed; the member is revoked before issuance.
    let code = code_of(&mint_own_ok(&app, &st, APPLE, "p").await);
    let row = load_row(&st, &code).await;
    set_revoked(&st.pool, APPLE).await;
    let issued = issue_token(
        &st,
        keys,
        &hash_code(&code),
        &row,
        AuthMode::Apple,
        &TV,
        st.now(),
    )
    .await
    .unwrap();
    assert!(matches!(issued, Issued::NotAllowed));
    assert_eq!(
        row_count(&st, "SELECT COUNT(*) FROM device_tokens").await,
        0
    );
    assert_eq!(
        link_state(&st, &code).await,
        (false, false),
        "left unconsumed"
    );

    // A delegated link whose issuer is revoked in the same window.
    let admin = cookie(&st, ADMIN, "Owner", Role::Admin);
    let code = code_of(
        &post(&app, &admin_path(PLEX), None, &[("cookie", &admin)])
            .await
            .json(),
    );
    let row = load_row(&st, &code).await;
    set_revoked(&st.pool, ADMIN).await;
    let issued = issue_token(
        &st,
        keys,
        &hash_code(&code),
        &row,
        AuthMode::Plex,
        &TV,
        st.now(),
    )
    .await
    .unwrap();
    assert!(matches!(issued, Issued::NotAllowed));
    assert_eq!(
        row_count(&st, "SELECT COUNT(*) FROM device_tokens").await,
        0
    );
    assert_eq!(
        link_state(&st, &code).await,
        (false, false),
        "left unconsumed"
    );
}

#[tokio::test]
async fn issuance_mints_exactly_one_token_with_the_live_role() {
    let (_db, st) = state().await;
    add_member(&st.pool, APPLE, "user", "apple").await;
    let app = crate::router(st.clone());
    let keys = st.device_keys.as_deref().unwrap();
    let code = code_of(&mint_own_ok(&app, &st, APPLE, "p").await);
    let row = load_row(&st, &code).await;
    sqlx::query("UPDATE members SET role = 'admin' WHERE sub = ?")
        .bind(APPLE)
        .execute(&st.pool)
        .await
        .unwrap();
    let Issued::Token { token, role, .. } = issue_token(
        &st,
        keys,
        &hash_code(&code),
        &row,
        AuthMode::Apple,
        &TV,
        st.now(),
    )
    .await
    .unwrap() else {
        panic!("not issued");
    };
    assert_eq!(role, Role::Admin);
    let claims = device_tokens::verify(&st.pool, keys, &token, unix_now())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (claims.sub.as_str(), claims.role.as_str()),
        (APPLE, "admin")
    );
    assert_eq!(
        row_count(&st, "SELECT COUNT(*) FROM device_tokens").await,
        1
    );
    assert_eq!(link_state(&st, &code).await, (true, false));
    let again = issue_token(
        &st,
        keys,
        &hash_code(&code),
        &row,
        AuthMode::Apple,
        &TV,
        st.now(),
    )
    .await
    .unwrap();
    assert!(matches!(again, Issued::Used));
    assert_eq!(
        row_count(&st, "SELECT COUNT(*) FROM device_tokens").await,
        1
    );
}
