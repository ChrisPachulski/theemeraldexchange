//! deviceLink.test.ts carried over (start -> claim with a WorkOS cookie ->
//! poll mints a device token for that member; wrong device_id; double claim;
//! consumed codes), plus expiry, the sweep, verify_url, a Bearer claim and
//! the body guards.

use super::*;
use crate::testutil::*;

const WORKOS: &str = "workos:user_01M12813GMJQQ4DXDWTBRC75G1";
const APPLE: &str = "apple:000001.0123456789abcdef0123456789abcdef.0001";
const PLEX: &str = "plex:12345";
const DEVICE: &str =
    r#"{"device_id":"ulid-tv-1","device_name":"Living room","device_platform":"tvos"}"#;

async fn post(
    app: &Router,
    path: &str,
    body: &str,
    extra: &[(&str, &str)],
) -> crate::testutil::Reply {
    let mut headers = vec![("content-type", "application/json")];
    headers.extend_from_slice(extra);
    call(
        app,
        "POST",
        &format!("/api/auth/device/link{path}"),
        &headers,
        Some(body),
    )
    .await
}

async fn started(app: &Router) -> String {
    let r = post(app, "/start", DEVICE, &[]).await;
    assert_eq!(r.status, 200, "{}", r.text);
    r.json()["code"].as_str().unwrap().to_string()
}

fn poll_body(code: &str, device_id: &str) -> String {
    json!({ "code": code, "device_id": device_id }).to_string()
}

async fn insert_code(st: &AuthState, code: &str, expires_at: i64) {
    sqlx::query(
        "INSERT INTO device_link_codes (code, device_id, device_name, device_platform, created_at, expires_at) \
         VALUES (?, 'ulid-tv-1', 'Living room', 'tvos', ?, ?)",
    )
    .bind(code)
    .bind(expires_at - LINK_CODE_TTL_SECS)
    .bind(expires_at)
    .execute(&st.pool)
    .await
    .unwrap();
}

#[test]
fn codes_are_8_chars_from_the_unambiguous_alphabet() {
    for _ in 0..50 {
        let c = generate_code();
        assert!(code_shape(&c), "{c}");
        assert!(!c.contains(['0', 'O', '1', 'I']), "{c}");
    }
}

#[test]
fn codes_normalize_case_spaces_and_dashes() {
    assert_eq!(normalize_code(Some(&json!(" abcd-efgh "))), "ABCDEFGH");
    assert_eq!(normalize_code(Some(&json!("ab cd\u{a0}ef gh"))), "ABCDEFGH");
    assert_eq!(normalize_code(Some(&json!(42))), "");
    assert!(!code_shape("ABCDEFG1") && !code_shape("ABCDEFG") && !code_shape("ABCDEFGHJ"));
}

#[tokio::test]
async fn start_claim_poll_mints_a_device_token_for_the_claiming_member() {
    let (_db, st) = state().await;
    add_member(&st.pool, WORKOS, "user", "workos").await;
    let app = crate::router(st.clone());

    let r = post(&app, "/start", DEVICE, &[]).await;
    assert_eq!(r.status, 200);
    let code = r.json()["code"].as_str().unwrap().to_string();
    assert_eq!(
        r.text,
        format!(
            r#"{{"code":"{code}","verify_url":"/#/link/{code}","expires_in":600,"interval":2}}"#
        ),
        "no Host, no SPA origin: a relative verify_url"
    );

    let pending = post(&app, "/poll", &poll_body(&code, "ulid-tv-1"), &[]).await;
    assert_eq!(pending.text, r#"{"status":"pending"}"#);

    let cookie = cookie(&st, WORKOS, "ana", Role::User);
    let claim = post(
        &app,
        "/claim",
        &json!({ "code": code.to_lowercase(), "typed": true }).to_string(),
        &[("cookie", &cookie)],
    )
    .await;
    assert_eq!(claim.status, 200);
    assert_eq!(
        claim.text,
        r#"{"ok":true,"device_name":"Living room","device_platform":"tvos"}"#
    );

    let done = post(&app, "/poll", &poll_body(&code, "ulid-tv-1"), &[]).await;
    let body = done.json();
    assert_eq!(body["status"], "authorized");
    assert_eq!(
        body["user"],
        json!({ "sub": WORKOS, "username": "ana", "role": "user" })
    );
    let server_id = crate::ensure_server_id(&st.pool).await.unwrap();
    assert_eq!(body["server_id"], server_id.as_str());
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
    assert_eq!(claims.sub, WORKOS);
    assert_eq!(claims.auth_mode, "workos");
    assert_eq!(claims.device_id, "ulid-tv-1");
    assert_eq!(claims.device_platform, "tvos");
    let (name, username): (String, Option<String>) =
        sqlx::query_as("SELECT device_name, username FROM device_tokens WHERE jti = ?")
            .bind(&claims.jti)
            .fetch_one(&st.pool)
            .await
            .unwrap();
    assert_eq!(
        (name.as_str(), username.as_deref()),
        ("Living room", Some("ana"))
    );

    // One-shot: a replayed poll is denied, and so is a second claim.
    let replay = post(&app, "/poll", &poll_body(&code, "ulid-tv-1"), &[]).await;
    assert_eq!(
        replay.text,
        r#"{"status":"denied","reason":"unknown_code"}"#
    );
    let again = post(
        &app,
        "/claim",
        &json!({ "code": code }).to_string(),
        &[("cookie", &cookie)],
    )
    .await;
    assert_eq!(again.status, 409);
    assert_eq!(again.text, r#"{"error":"already_claimed"}"#);
    let tokens: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM device_tokens")
        .fetch_one(&st.pool)
        .await
        .unwrap();
    assert_eq!(tokens, 1);
}

#[tokio::test]
async fn poll_with_another_device_id_looks_like_an_unknown_code() {
    let (_db, st) = state().await;
    let app = crate::router(st);
    let code = started(&app).await;
    let r = post(&app, "/poll", &poll_body(&code, "someone-else"), &[]).await;
    assert_eq!(r.status, 200);
    assert_eq!(r.text, r#"{"status":"denied","reason":"unknown_code"}"#);
    let unknown = post(&app, "/poll", &poll_body("ABCDEFGH", "ulid-tv-1"), &[]).await;
    assert_eq!(unknown.text, r.text);
}

#[tokio::test]
async fn claim_requires_a_session_and_a_real_code() {
    let (_db, st) = state().await;
    add_member(&st.pool, APPLE, "user", "apple").await;
    let app = crate::router(st.clone());
    let none = post(&app, "/claim", r#"{"code":"ABCDEFGH"}"#, &[]).await;
    assert_eq!(none.status, 401);
    let cookie = cookie(&st, APPLE, "p", Role::User);
    let unknown = post(
        &app,
        "/claim",
        r#"{"code":"ABCDEFGH"}"#,
        &[("cookie", &cookie)],
    )
    .await;
    assert_eq!(
        (unknown.status, unknown.text.as_str()),
        (404, r#"{"error":"unknown_code"}"#)
    );
    let bad = post(&app, "/claim", r#"{"code":"nope"}"#, &[("cookie", &cookie)]).await;
    assert_eq!(
        (bad.status, bad.text.as_str()),
        (400, r#"{"error":"invalid_code"}"#)
    );
}

#[tokio::test]
async fn an_expired_code_is_gone_for_claim_and_denied_for_poll() {
    let (_db, st) = state().await;
    add_member(&st.pool, APPLE, "user", "apple").await;
    insert_code(&st, "EXPD2345", st.now() - 1).await;
    let app = crate::router(st.clone());
    let cookie = cookie(&st, APPLE, "p", Role::User);
    let claim = post(
        &app,
        "/claim",
        r#"{"code":"EXPD2345"}"#,
        &[("cookie", &cookie)],
    )
    .await;
    assert_eq!(
        (claim.status, claim.text.as_str()),
        (410, r#"{"error":"expired"}"#)
    );
    let poll = post(&app, "/poll", &poll_body("EXPD2345", "ulid-tv-1"), &[]).await;
    assert_eq!(poll.text, r#"{"status":"denied","reason":"expired"}"#);
}

#[tokio::test]
async fn a_bearer_claim_binds_the_device_name_and_its_provider() {
    let (_db, st) = state().await;
    add_member(&st.pool, APPLE, "user", "apple").await;
    let bearer = device_token(&st, APPLE, "01HABCDEFGHJKMNPQRSTVWXYZ0", "Kitchen iPad").await;
    let app = crate::router(st.clone());
    let code = started(&app).await;
    let auth = format!("Bearer {bearer}");
    let claim = post(
        &app,
        "/claim",
        &json!({ "code": code }).to_string(),
        &[("authorization", &auth)],
    )
    .await;
    assert_eq!(claim.status, 200);
    let row: (String, String, String, String) = sqlx::query_as(
        "SELECT claimed_sub, claimed_username, claimed_role, claimed_auth_mode FROM device_link_codes WHERE code = ?",
    )
    .bind(&code)
    .fetch_one(&st.pool)
    .await
    .unwrap();
    assert_eq!(
        row,
        (
            APPLE.into(),
            "Kitchen iPad".into(),
            "user".into(),
            "apple".into()
        )
    );
}

#[tokio::test]
async fn a_plex_members_claim_mints_a_plex_device_token_that_authenticates() {
    let (_db, st) = state().await;
    add_member(&st.pool, PLEX, "user", "plex").await;
    let app = crate::router(st.clone());
    let code = started(&app).await;
    let cookie = cookie(&st, PLEX, "plexuser", Role::User);
    let claim = post(
        &app,
        "/claim",
        &json!({ "code": code, "typed": true }).to_string(),
        &[("cookie", &cookie)],
    )
    .await;
    assert_eq!(claim.status, 200, "{}", claim.text);
    let done = post(&app, "/poll", &poll_body(&code, "ulid-tv-1"), &[]).await;
    let body = done.json();
    assert_eq!(body["status"], "authorized", "{}", done.text);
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
        (claims.sub.as_str(), claims.auth_mode.as_str()),
        (PLEX, "plex")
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
    assert_eq!(me.json()["user"]["auth_mode"], "plex");
}

#[tokio::test]
async fn start_sweeps_codes_expired_more_than_a_ttl_ago() {
    let (_db, st) = state().await;
    let now = st.now();
    insert_code(&st, "OLDD2345", now - LINK_CODE_TTL_SECS - 1).await;
    insert_code(&st, "RCNT2345", now - LINK_CODE_TTL_SECS + 5).await;
    // Another device's codes: a device's own unclaimed one goes at once.
    sqlx::query("UPDATE device_link_codes SET device_id = 'ulid-tv-9'")
        .execute(&st.pool)
        .await
        .unwrap();
    started(&crate::router(st.clone())).await;
    let left: Vec<String> = sqlx::query_scalar(
        "SELECT code FROM device_link_codes WHERE code IN ('OLDD2345', 'RCNT2345')",
    )
    .fetch_all(&st.pool)
    .await
    .unwrap();
    assert_eq!(left, ["RCNT2345"]);
}

#[tokio::test]
async fn verify_url_uses_the_spa_origin() {
    let host = [("host", "eex.local:8080")];
    let (_db, st) = state().await;
    let r = post(&crate::router(st), "/start", DEVICE, &host).await;
    let code = r.json()["code"].as_str().unwrap().to_string();
    assert_eq!(
        r.json()["verify_url"],
        format!("http://eex.local:8080/#/link/{code}")
    );

    let db = pool().await;
    let st = AuthState::new(
        (*db).clone(),
        config(&[("ALLOWED_ORIGINS", "https://app.example,https://b.example")]),
    );
    let r = post(&crate::router(st), "/start", DEVICE, &host).await;
    let code = r.json()["code"].as_str().unwrap().to_string();
    assert_eq!(
        r.json()["verify_url"],
        format!("https://app.example/#/link/{code}")
    );

    let db = pool().await;
    let st = AuthState::new(
        (*db).clone(),
        config(&[
            ("SERVE_SPA", "1"),
            ("ALLOWED_ORIGINS", "https://app.example"),
        ]),
    );
    let r = post(&crate::router(st), "/start", DEVICE, &host).await;
    let code = r.json()["code"].as_str().unwrap().to_string();
    assert_eq!(
        r.json()["verify_url"],
        format!("http://eex.local:8080/#/link/{code}")
    );
}

#[tokio::test]
async fn start_and_poll_reject_bad_bodies() {
    capture_logs();
    let (_db, st) = state().await;
    let app = crate::router(st);
    for body in [
        "{}",
        "not json",
        r#"{"device_id":" ","device_name":"x","device_platform":"tvos"}"#,
        r#"{"device_id":1,"device_name":"x","device_platform":"tvos"}"#,
    ] {
        let r = post(&app, "/start", body, &[]).await;
        assert_eq!(
            (r.status, r.text.as_str()),
            (400, r#"{"error":"missing_device_fields"}"#),
            "{body}"
        );
    }
    let big = format!(r#"{{"device_id":"{}"}}"#, "a".repeat(2048));
    assert_eq!(post(&app, "/start", &big, &[]).await.status, 413);
    assert_eq!(post(&app, "/poll", &big, &[]).await.status, 413);
    for body in [
        r#"{"code":"ABCDEFGH"}"#,
        r#"{"code":"ABC","device_id":"d"}"#,
        "null",
    ] {
        let r = post(&app, "/poll", body, &[]).await;
        assert_eq!(
            (r.status, r.text.as_str()),
            (400, r#"{"error":"invalid_request"}"#),
            "{body}"
        );
    }
    let logs = logs();
    assert!(logs.contains("outcome=\"invalid\""), "{logs}");
    assert!(logs.contains("provider=\"link\""), "{logs}");
}

#[tokio::test]
async fn inspect_shows_the_request_and_changes_nothing() {
    let (_db, st) = state().await;
    add_member(&st.pool, APPLE, "user", "apple").await;
    let app = crate::router(st.clone());
    let code = started(&app).await;
    let body = json!({ "code": code }).to_string();
    assert_eq!(post(&app, "/inspect", &body, &[]).await.status, 401);

    let cookie = cookie(&st, APPLE, "p", Role::User);
    let auth = [("cookie", cookie.as_str())];
    for _ in 0..2 {
        let r = post(&app, "/inspect", &body, &auth).await;
        assert_eq!(r.status, 200, "{}", r.text);
        let v = r.json();
        assert_eq!(v["device_name"], "Living room");
        assert_eq!(v["device_platform"], "tvos");
        assert_eq!(v["same_network"], "unknown");
        assert!(v["age_secs"].as_i64().unwrap() <= 5);
        assert!((595..=600).contains(&v["expires_in"].as_i64().unwrap()));
    }
    let pending = post(&app, "/poll", &poll_body(&code, "ulid-tv-1"), &[]).await;
    assert_eq!(pending.text, r#"{"status":"pending"}"#);

    insert_code(&st, "EXPD2345", st.now() - 1).await;
    let typed = json!({ "code": code, "typed": true }).to_string();
    assert_eq!(post(&app, "/claim", &typed, &auth).await.status, 200);
    for (code, status) in [
        ("nope", 400),
        ("ABCDEFGH", 404),
        ("EXPD2345", 410),
        (code.as_str(), 409),
    ] {
        let r = post(
            &app,
            "/inspect",
            &json!({ "code": code }).to_string(),
            &auth,
        )
        .await;
        assert_eq!(r.status, status, "{code}: {}", r.text);
    }
}

#[tokio::test]
async fn a_devices_new_code_replaces_its_unclaimed_one_only() {
    let (_db, st) = state().await;
    add_member(&st.pool, APPLE, "user", "apple").await;
    let app = crate::router(st.clone());
    let cookie = cookie(&st, APPLE, "p", Role::User);
    let auth = [("cookie", cookie.as_str())];
    let first = started(&app).await;
    let other = post(
        &app,
        "/start",
        r#"{"device_id":"ulid-tv-2","device_name":"Bedroom","device_platform":"tvos"}"#,
        &[],
    )
    .await
    .json()["code"]
        .as_str()
        .unwrap()
        .to_string();
    let second = started(&app).await;
    let claim = |code: String| {
        let (app, auth) = (&app, &auth);
        async move {
            post(
                app,
                "/claim",
                &json!({ "code": code, "typed": true }).to_string(),
                auth,
            )
            .await
            .status
        }
    };
    assert_eq!(claim(first).await, 404);
    assert_eq!(claim(second.clone()).await, 200);
    assert_eq!(claim(other).await, 200);
    // A claimed code survives a restart of the pairing until it is collected.
    started(&app).await;
    let done = post(&app, "/poll", &poll_body(&second, "ulid-tv-1"), &[]).await;
    assert_eq!(done.json()["status"], "authorized", "{}", done.text);
}

#[test]
fn networks_compare_only_within_one_ip_version() {
    use SameNetwork::*;
    let (a, b) = (Some("198.51.100.7"), Some("203.0.113.9"));
    let (c, d) = (Some("2001:db8:1:2::/64"), Some("2001:db8:1:3::/64"));
    for (device, member, want) in [
        (a, a, Yes),
        (c, c, Yes),
        (a, b, No),
        (c, d, No),
        (a, c, Unknown),
        (c, a, Unknown),
        (a, None, Unknown),
        (None, a, Unknown),
        (None, None, Unknown),
    ] {
        assert_eq!(same_network(device, member), want, "{device:?} {member:?}");
    }
}

/// One tap is enough only from the device's own network. A code that arrived
/// in a link from elsewhere has to be typed off the device's screen.
#[tokio::test]
async fn a_code_from_another_network_must_be_typed() {
    let db = pool().await;
    let st = AuthState::new((*db).clone(), config(&[("TRUST_CLIENT_IP_HEADERS", "1")]));
    add_member(&st.pool, APPLE, "user", "apple").await;
    let app = crate::router(st.clone());
    let cookie = cookie(&st, APPLE, "p", Role::User);
    let bearer = format!(
        "Bearer {}",
        device_token(&st, APPLE, "01HABCDEFGHJKMNPQRSTVWXYZ0", "Phone").await
    );
    let (home, away, v6) = ("198.51.100.7", "203.0.113.9", "2001:db8::1");
    let browser = ("cookie", cookie.as_str());
    let phone = ("authorization", bearer.as_str());
    // (device at, member at, credential, extra body, inspect says, claim status)
    for (at, from, who, extra, near, want) in [
        (Some(home), Some(home), browser, json!({}), "yes", 200),
        (Some(home), Some(away), browser, json!({}), "no", 403),
        (
            Some(home),
            Some(away),
            browser,
            json!({ "typed": false }),
            "no",
            403,
        ),
        (
            Some(home),
            Some(away),
            browser,
            json!({ "typed": "true" }),
            "no",
            403,
        ),
        (
            Some(home),
            Some(away),
            browser,
            json!({ "typed": true }),
            "no",
            200,
        ),
        (Some(home), Some(v6), browser, json!({}), "unknown", 403),
        (None, Some(home), browser, json!({}), "unknown", 403),
        (Some(home), None, browser, json!({}), "unknown", 403),
        // An app from before the field asks in its own sheet.
        (Some(home), Some(away), phone, json!({}), "no", 200),
        (
            Some(home),
            Some(away),
            phone,
            json!({ "typed": false }),
            "no",
            403,
        ),
        (
            Some(home),
            Some(away),
            phone,
            json!({ "typed": null }),
            "no",
            403,
        ),
    ] {
        let ip = |a: Option<&'static str>| a.map(|a| ("cf-connecting-ip", a));
        let start: Vec<_> = ip(at).into_iter().collect();
        let code = post(&app, "/start", DEVICE, &start).await.json()["code"].clone();
        let mut headers = vec![who];
        headers.extend(ip(from));
        let mut body = extra.clone();
        body["code"] = code.clone();
        let seen = post(&app, "/inspect", &body.to_string(), &headers).await;
        assert_eq!(seen.json()["same_network"], near, "{at:?} {from:?}");
        let r = post(&app, "/claim", &body.to_string(), &headers).await;
        assert_eq!(
            r.status, want,
            "{at:?} {from:?} {} {extra}: {}",
            who.0, r.text
        );
        if want == 403 {
            assert_eq!(r.text, r#"{"error":"confirm_required"}"#);
            let code = code.as_str().unwrap();
            let poll = post(&app, "/poll", &poll_body(code, "ulid-tv-1"), &start).await;
            assert_eq!(poll.text, r#"{"status":"pending"}"#);
        }
    }
}

/// Any page can send the origin `null`, so one the member happens to open at
/// home could ask for a code from the home network and send them to approve
/// it. Only a device (no origin) and the site's own page are believed.
#[tokio::test]
async fn a_code_asked_for_by_another_sites_page_must_be_typed() {
    let db = pool().await;
    let st = AuthState::new(
        (*db).clone(),
        config(&[
            ("TRUST_CLIENT_IP_HEADERS", "1"),
            ("ALLOWED_ORIGINS", "https://app.example"),
        ]),
    );
    add_member(&st.pool, APPLE, "user", "apple").await;
    let app = crate::router(st.clone());
    let cookie = cookie(&st, APPLE, "p", Role::User);
    let home = ("cf-connecting-ip", "198.51.100.7");
    let host = ("host", "api.example");
    let member = [("cookie", cookie.as_str()), home, host];
    for (origins, near, want) in [
        (&[][..], "yes", 200),
        (&["https://app.example"], "yes", 200),
        (&["https://api.example"], "yes", 200),
        (&["null"], "unknown", 403),
        (&["https://appassets.androidplatform.net"], "unknown", 403),
        (&["https://evil.example"], "unknown", 403),
        (&["https://app.example", "null"], "unknown", 403),
    ] {
        let mut start = vec![home, host];
        start.extend(origins.iter().map(|o| ("origin", *o)));
        let code = post(&app, "/start", DEVICE, &start).await.json()["code"].clone();
        let body = json!({ "code": code }).to_string();
        let seen = post(&app, "/inspect", &body, &member).await;
        assert_eq!(seen.json()["same_network"], near, "{origins:?}");
        let r = post(&app, "/claim", &body, &member).await;
        assert_eq!(r.status, want, "{origins:?}: {}", r.text);
        if want == 403 {
            let typed = json!({ "code": code, "typed": true }).to_string();
            assert_eq!(post(&app, "/claim", &typed, &member).await.status, 200);
        }
    }
}

/// The approving session's role, whether the box was ticked, and what the
/// linked device can then do.
#[tokio::test]
async fn a_linked_device_is_admin_only_when_an_admin_allows_it() {
    let (_db, st) = state().await;
    add_member(&st.pool, PLEX, "admin", "plex").await;
    add_member(&st.pool, APPLE, "user", "apple").await;
    let app = crate::router(st.clone());
    let link = |credential: (&'static str, String), extra: Value| {
        let app = &app;
        async move {
            let code = started(app).await;
            let mut body = json!({ "code": code, "typed": true });
            body.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            let headers = [(credential.0, credential.1.as_str())];
            let r = post(app, "/claim", &body.to_string(), &headers).await;
            assert_eq!(r.status, 200, "{}", r.text);
            let done = post(app, "/poll", &poll_body(&code, "ulid-tv-1"), &[]).await;
            let done = done.json();
            let bearer = format!("Bearer {}", done["token"].as_str().unwrap());
            let auth = [("authorization", bearer.as_str())];
            let me = call(app, "GET", "/api/me", &auth, None).await;
            assert_eq!(me.json()["user"]["role"], done["user"]["role"]);
            let admin = call(app, "GET", "/api/admin/devices", &auth, None).await;
            (
                done["user"]["role"].as_str().unwrap().to_string(),
                admin.status,
                bearer,
            )
        }
    };
    let owner = || ("cookie", cookie(&st, PLEX, "owner", Role::Admin));
    let member = || ("cookie", cookie(&st, APPLE, "p", Role::User));
    let yes = json!({ "allow_admin": true });

    for extra in [
        json!({}),
        json!({ "allow_admin": false }),
        json!({ "allow_admin": "true" }),
    ] {
        let (role, admin, _) = link(owner(), extra.clone()).await;
        assert_eq!((role.as_str(), admin), ("user", 403), "{extra}");
    }
    let (role, admin, allowed) = link(owner(), yes.clone()).await;
    assert_eq!((role.as_str(), admin), ("admin", 200));
    let (role, admin, _) = link(member(), yes.clone()).await;
    assert_eq!((role.as_str(), admin), ("user", 403));

    // A linked device passes on no more than it has.
    let (_, _, plain) = link(owner(), json!({})).await;
    let (role, admin, _) = link(("authorization", plain), yes.clone()).await;
    assert_eq!((role.as_str(), admin), ("user", 403));
    let (role, admin, _) = link(("authorization", allowed.clone()), yes).await;
    assert_eq!((role.as_str(), admin), ("admin", 200));

    // The owner's phone app from before the field approves a TV as it always
    // has; once an app sends the field, only true counts.
    let phone = || ("authorization", allowed.clone());
    let (role, admin, _) = link(phone(), json!({})).await;
    assert_eq!((role.as_str(), admin), ("admin", 200));
    for extra in [
        json!({ "allow_admin": false }),
        json!({ "allow_admin": null }),
    ] {
        let (role, admin, _) = link(phone(), extra.clone()).await;
        assert_eq!((role.as_str(), admin), ("user", 403), "{extra}");
    }
}

/// Devices signed in before the flag existed keep the member's role.
#[tokio::test]
async fn a_token_row_without_the_flag_keeps_the_members_role() {
    let (_db, st) = state().await;
    add_member(&st.pool, PLEX, "admin", "plex").await;
    let token = device_token(&st, PLEX, "01HABCDEFGHJKMNPQRSTVWXYZ0", "Old TV").await;
    // The insert a server without 0014 made: the column takes its default.
    let mut conn = st.pool.acquire().await.unwrap();
    for sql in [
        "CREATE TEMP TABLE old AS SELECT jti, sub, device_id, device_name, username, platform, \
         server_id, kid, issued_at, expires_at FROM device_tokens",
        "DELETE FROM device_tokens",
        "INSERT INTO device_tokens (jti, sub, device_id, device_name, username, platform, \
         server_id, kid, issued_at, expires_at) SELECT * FROM old",
    ] {
        sqlx::query(sql).execute(&mut *conn).await.unwrap();
    }
    drop(conn);
    let auth = format!("Bearer {token}");
    let headers = [("authorization", auth.as_str())];
    let me = call(&crate::router(st), "GET", "/api/me", &headers, None).await;
    assert_eq!(me.json()["user"]["role"], "admin", "{}", me.text);
}

#[test]
fn a_network_is_an_ipv4_address_or_an_ipv6_64() {
    let of = |v: &str, trust| {
        let mut h = HeaderMap::new();
        h.insert("cf-connecting-ip", v.parse().unwrap());
        network(&h, trust)
    };
    assert_eq!(of("198.51.100.7", true).as_deref(), Some("198.51.100.7"));
    assert_eq!(of("::ffff:198.51.100.7", true), of("198.51.100.7", true));
    assert_eq!(of("2001:db8:1:2::9", true), of("2001:db8:1:2:f::1", true));
    assert_ne!(of("2001:db8:1:3::9", true), of("2001:db8:1:2::9", true));
    assert_eq!(of("nonsense", true), None);
    assert_eq!(of("198.51.100.7", false), None);
    assert_eq!(network(&HeaderMap::new(), true), None);
}
