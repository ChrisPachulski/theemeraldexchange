//! Accounts, sessions, CSRF, rate limiting, tenant resolution.

mod common;

use axum::http::{Method, StatusCode};
use common::*;
use serde_json::json;

#[tokio::test]
async fn login_sets_a_hardened_tenant_bound_cookie() {
    let h = Harness::new().await;
    let a = seed_tenant(&h, "alpha", "AAA", "public", "open").await;
    let b = seed_tenant(&h, "bravo", "BBB", "public", "open").await;

    let r = h
        .json(
            Method::POST,
            &a.host,
            "/api/auth/login",
            None,
            json!({"email": a.member_email, "password": PASSWORD}),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK);
    let set = r.header("set-cookie");
    for flag in [
        "__Host-studio_session=",
        "HttpOnly",
        "Secure",
        "SameSite=Lax",
        "Path=/",
    ] {
        assert!(set.contains(flag), "cookie is missing {flag}: {set}");
    }
    assert!(
        !set.contains("Domain="),
        "a Domain attribute would share the cookie across tenants"
    );
    let token = set
        .split(';')
        .next()
        .unwrap()
        .split('=')
        .nth(1)
        .unwrap()
        .to_string();
    let login = Login {
        cookie: set.split(';').next().unwrap().to_string(),
        csrf: r.json()["csrf"].as_str().unwrap().into(),
    };

    // The raw session token is not stored anywhere; only a hash is.
    let rows = format!("{:?}", a.db.debug_dump().await.unwrap());
    assert!(!rows.contains(&token), "session token stored in the clear");
    assert!(rows.contains("$argon2id$"), "passwords are argon2id hashes");
    assert!(!rows.contains(PASSWORD));

    // On A it is the member; on B the very same cookie is nobody.
    assert_eq!(
        h.get(&a.host, "/api/session", Some(&login)).await.json()["user"]["email"],
        a.member_email.to_lowercase()
    );
    assert_eq!(
        h.get(&b.host, "/api/session", Some(&login)).await.json()["user"],
        serde_json::Value::Null
    );
    assert_eq!(
        h.get(&b.host, "/api/account", Some(&login)).await.status,
        StatusCode::UNAUTHORIZED
    );

    // Changing the password ends every other session and re-issues this one.
    let other_device = h.login(&a.host, &a.member_email, PASSWORD).await.unwrap();
    let bad = h
        .json(
            Method::POST,
            &a.host,
            "/api/account/password",
            Some(&login),
            json!({"current": "not my password", "new": "a brand new password"}),
        )
        .await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);
    let changed = h
        .json(
            Method::POST,
            &a.host,
            "/api/account/password",
            Some(&login),
            json!({"current": PASSWORD, "new": "a brand new password"}),
        )
        .await;
    assert_eq!(changed.status, StatusCode::OK);
    assert_eq!(
        h.get(&a.host, "/api/account", Some(&other_device))
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        h.get(&a.host, "/api/account", Some(&login)).await.status,
        StatusCode::UNAUTHORIZED,
        "the old cookie is dead too"
    );
    let login = Login {
        cookie: changed
            .header("set-cookie")
            .split(';')
            .next()
            .unwrap()
            .to_string(),
        csrf: changed.json()["csrf"].as_str().unwrap().into(),
    };
    assert_eq!(
        h.get(&a.host, "/api/account", Some(&login)).await.status,
        StatusCode::OK
    );
    assert!(h.login(&a.host, &a.member_email, PASSWORD).await.is_none());

    // Logout kills it.
    assert_eq!(
        h.json(
            Method::POST,
            &a.host,
            "/api/auth/logout",
            Some(&login),
            json!({})
        )
        .await
        .status,
        StatusCode::OK
    );
    assert_eq!(
        h.get(&a.host, "/api/account", Some(&login)).await.status,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn same_email_at_two_tenants_is_two_unrelated_accounts() {
    let h = Harness::new().await;
    let a = seed_tenant(&h, "alpha", "AAA", "public", "open").await;
    let b = seed_tenant(&h, "bravo", "BBB", "public", "open").await;
    for (host, pw) in [
        (&a.host, "password-for-alpha"),
        (&b.host, "password-for-bravo"),
    ] {
        let r = h
            .json(
                Method::POST,
                host,
                "/api/auth/signup",
                None,
                json!({"email": "same@person.test", "password": pw}),
            )
            .await;
        assert_eq!(r.status, StatusCode::OK);
    }
    assert!(
        h.login(&a.host, "same@person.test", "password-for-alpha")
            .await
            .is_some()
    );
    assert!(
        h.login(&b.host, "same@person.test", "password-for-bravo")
            .await
            .is_some()
    );
    assert!(
        h.login(&a.host, "same@person.test", "password-for-bravo")
            .await
            .is_none()
    );
    assert!(
        h.login(&b.host, "same@person.test", "password-for-alpha")
            .await
            .is_none()
    );
    let ua =
        a.db.user_by_email("same@person.test")
            .await
            .unwrap()
            .unwrap();
    let ub =
        b.db.user_by_email("same@person.test")
            .await
            .unwrap()
            .unwrap();
    assert_ne!(ua.id, ub.id);
    assert!(
        b.db.user(&ua.id).await.unwrap().is_none(),
        "A's user id means nothing in B"
    );
}

#[tokio::test]
async fn no_user_enumeration() {
    let h = Harness::new().await;
    let a = seed_tenant(&h, "alpha", "AAA", "public", "open").await;
    // Login: unknown account and wrong password are the same response.
    let unknown = h
        .json(
            Method::POST,
            &a.host,
            "/api/auth/login",
            None,
            json!({"email": "nobody@x.test", "password": PASSWORD}),
        )
        .await;
    let wrong = h
        .json(
            Method::POST,
            &a.host,
            "/api/auth/login",
            None,
            json!({"email": a.member_email, "password": "wrong password!"}),
        )
        .await;
    assert_eq!(
        (unknown.status, unknown.text()),
        (wrong.status, wrong.text())
    );
    assert_eq!(unknown.status, StatusCode::UNAUTHORIZED);
    assert!(unknown.header("set-cookie").is_empty());
    // Sign-up: an address that already has an account answers exactly like a new one,
    // and does not change the existing account.
    let fresh = h
        .json(
            Method::POST,
            &a.host,
            "/api/auth/signup",
            None,
            json!({"email": "brand-new@x.test", "password": "some long password"}),
        )
        .await;
    let taken = h
        .json(
            Method::POST,
            &a.host,
            "/api/auth/signup",
            None,
            json!({"email": a.member_email, "password": "attacker password"}),
        )
        .await;
    assert_eq!((fresh.status, fresh.text()), (taken.status, taken.text()));
    assert!(
        h.login(&a.host, &a.member_email, "attacker password")
            .await
            .is_none()
    );
    assert!(h.login(&a.host, &a.member_email, PASSWORD).await.is_some());
    // A disabled account looks like a wrong password.
    a.db.set_user_active(&a.guest_id, false).await.unwrap();
    let disabled = h
        .json(
            Method::POST,
            &a.host,
            "/api/auth/login",
            None,
            json!({"email": a.guest_email, "password": PASSWORD}),
        )
        .await;
    assert_eq!(
        (disabled.status, disabled.text()),
        (wrong.status, wrong.text())
    );
}

#[tokio::test]
async fn csrf_and_cross_site_writes_are_refused() {
    let h = Harness::new().await;
    let a = seed_tenant(&h, "alpha", "AAA", "public", "open").await;
    let owner = h.login(&a.host, &a.owner_email, PASSWORD).await.unwrap();
    let body = json!({"title": "x"}).to_string();
    let base = Req {
        method: Some(Method::POST),
        host: a.host.clone(),
        uri: "/api/admin/videos".into(),
        json: Some(body),
        ..Default::default()
    };

    // Cookie alone (what a cross-site form post would carry): refused.
    let no_token = h
        .send(Req {
            headers: vec![("cookie".into(), owner.cookie.clone())],
            ..base.clone()
        })
        .await;
    assert_eq!(no_token.status, StatusCode::FORBIDDEN);
    assert_eq!(no_token.json()["error"], "csrf");
    // Wrong token: refused.
    let wrong = h
        .send(Req {
            login: Some(Login {
                csrf: "x".repeat(43),
                ..owner.clone()
            }),
            ..base.clone()
        })
        .await;
    assert_eq!(wrong.status, StatusCode::FORBIDDEN);
    // Right token but the browser says it came from another origin: refused.
    for hdr in [
        ("origin", "https://evil.example"),
        ("origin", "https://bravo.studio.test"),
        ("origin", "null"),
        ("sec-fetch-site", "cross-site"),
    ] {
        let r = h
            .send(Req {
                login: Some(owner.clone()),
                headers: vec![(hdr.0.into(), hdr.1.into())],
                ..base.clone()
            })
            .await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{hdr:?}");
    }
    // Pre-auth writes too: a cross-site login post is refused before it runs.
    let x = h
        .send(Req {
            method: Some(Method::POST),
            host: a.host.clone(),
            uri: "/api/auth/login".into(),
            json: Some(json!({"email": a.owner_email, "password": PASSWORD}).to_string()),
            headers: vec![("origin".into(), "https://evil.example".into())],
            ..Default::default()
        })
        .await;
    assert_eq!(x.status, StatusCode::FORBIDDEN);
    // JSON endpoints refuse form-encoded bodies (what a plain HTML form can send).
    let form = h
        .send(Req {
            method: Some(Method::POST),
            host: a.host.clone(),
            uri: "/api/auth/login".into(),
            raw: Some((
                b"email=a&password=b".to_vec(),
                "application/x-www-form-urlencoded",
            )),
            ..Default::default()
        })
        .await;
    assert_eq!(form.status, StatusCode::BAD_REQUEST);
    // Same origin, right token: accepted.
    let good = h
        .send(Req {
            login: Some(owner.clone()),
            headers: vec![("origin".into(), format!("https://{}", a.host))],
            ..base.clone()
        })
        .await;
    assert_eq!(good.status, StatusCode::CREATED);
    assert_eq!(
        a.db.list_videos()
            .await
            .unwrap()
            .iter()
            .filter(|v| v.title == "x")
            .count(),
        1,
        "only the legitimate request created a video"
    );
}

#[tokio::test]
async fn auth_is_rate_limited_per_tenant() {
    let h = Harness::with(|c| c.auth_rate_max = 5).await;
    let a = seed_tenant(&h, "alpha", "AAA", "public", "open").await;
    let b = seed_tenant(&h, "bravo", "BBB", "public", "open").await;
    let attempt = |host: String, email: String| {
        let h = &h;
        async move {
            h.json(
                Method::POST,
                &host,
                "/api/auth/login",
                None,
                json!({"email": email, "password": "wrong password"}),
            )
            .await
        }
    };
    for _ in 0..5 {
        assert_eq!(
            attempt(a.host.clone(), a.member_email.clone()).await.status,
            StatusCode::UNAUTHORIZED
        );
    }
    let blocked = attempt(a.host.clone(), a.member_email.clone()).await;
    assert_eq!(blocked.status, StatusCode::TOO_MANY_REQUESTS);
    assert!(!blocked.header("retry-after").is_empty());
    // Even the right password is refused while limited.
    let r = h
        .json(
            Method::POST,
            &a.host,
            "/api/auth/login",
            None,
            json!({"email": a.member_email, "password": PASSWORD}),
        )
        .await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS);
    // The limit is per tenant: hammering A does not lock anyone out of B.
    assert_eq!(
        attempt(b.host.clone(), b.member_email.clone()).await.status,
        StatusCode::UNAUTHORIZED
    );
    // Sign-up and claim are limited by the same counter.
    let su = h
        .json(
            Method::POST,
            &a.host,
            "/api/auth/signup",
            None,
            json!({"email": "n@x.test", "password": "long enough pw"}),
        )
        .await;
    assert_eq!(su.status, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn claim_links_are_single_use_hashed_and_tenant_bound() {
    let h = Harness::new().await;
    let a = seed_tenant(&h, "alpha", "AAA", "public", "open").await;
    let b = seed_tenant(&h, "bravo", "BBB", "public", "open").await;
    let owner = h.login(&a.host, &a.owner_email, PASSWORD).await.unwrap();
    let r = h
        .json(
            Method::POST,
            &a.host,
            "/api/admin/members",
            Some(&owner),
            json!({"email": "invited@x.test"}),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text());
    let token = r.json()["claim_path"]
        .as_str()
        .unwrap()
        .trim_start_matches("/#/claim/")
        .to_string();
    assert!(
        !format!("{:?}", a.db.debug_dump().await.unwrap()).contains(&token),
        "claim token stored in the clear"
    );
    assert!(
        h.login(&a.host, "invited@x.test", "my new password")
            .await
            .is_none(),
        "no password yet"
    );

    // The link does nothing on another tenant's host.
    let wrong_host = h
        .json(
            Method::POST,
            &b.host,
            "/api/auth/claim",
            None,
            json!({"token": token, "password": "my new password"}),
        )
        .await;
    assert_eq!(wrong_host.status, StatusCode::BAD_REQUEST);
    let okr = h
        .json(
            Method::POST,
            &a.host,
            "/api/auth/claim",
            None,
            json!({"token": token, "password": "my new password"}),
        )
        .await;
    assert_eq!(okr.status, StatusCode::OK);
    assert!(
        h.login(&a.host, "invited@x.test", "my new password")
            .await
            .is_some()
    );
    let again = h
        .json(
            Method::POST,
            &a.host,
            "/api/auth/claim",
            None,
            json!({"token": token, "password": "second password!"}),
        )
        .await;
    assert_eq!(again.status, StatusCode::BAD_REQUEST, "single use");
    assert!(
        h.login(&a.host, "invited@x.test", "second password!")
            .await
            .is_none()
    );
}

#[tokio::test]
async fn roles_are_enforced() {
    let h = Harness::new().await;
    let a = seed_tenant(&h, "alpha", "AAA", "public", "open").await;
    let member = h.login(&a.host, &a.member_email, PASSWORD).await.unwrap();
    let owner = h.login(&a.host, &a.owner_email, PASSWORD).await.unwrap();
    let staff_resp = h
        .json(
            Method::POST,
            &a.host,
            "/api/admin/members",
            Some(&owner),
            json!({"email": "staff@x.test", "role": "staff"}),
        )
        .await;
    assert_eq!(staff_resp.status, StatusCode::CREATED);
    let staff_id = staff_resp.json()["user"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let staff = h.session_for(&a.id, &staff_id).await;

    assert_eq!(
        h.get(&a.host, "/api/admin/members", Some(&member))
            .await
            .status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        h.get(&a.host, "/api/admin/members", Some(&staff))
            .await
            .status,
        StatusCode::OK
    );
    // Staff cannot change the look, create staff, import, or touch the owner.
    assert_eq!(
        h.json(
            Method::PUT,
            &a.host,
            "/api/admin/branding",
            Some(&staff),
            json!({"display_name": "x"})
        )
        .await
        .status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        h.json(
            Method::POST,
            &a.host,
            "/api/admin/members",
            Some(&staff),
            json!({"email": "s2@x.test", "role": "staff"})
        )
        .await
        .status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        h.json(
            Method::POST,
            &a.host,
            "/api/admin/import",
            Some(&staff),
            json!({})
        )
        .await
        .status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        h.json(
            Method::PATCH,
            &a.host,
            &format!("/api/admin/members/{}", a.owner_id),
            Some(&staff),
            json!({"active": false})
        )
        .await
        .status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        h.json(
            Method::POST,
            &a.host,
            &format!("/api/admin/members/{}/claim-link", a.owner_id),
            Some(&staff),
            json!({})
        )
        .await
        .status,
        StatusCode::FORBIDDEN,
        "staff cannot mint a password link for the owner"
    );
    // Nobody can make themselves or anyone an owner through the API.
    assert_eq!(
        h.json(
            Method::POST,
            &a.host,
            "/api/admin/members",
            Some(&owner),
            json!({"email": "o2@x.test", "role": "owner"})
        )
        .await
        .status,
        StatusCode::BAD_REQUEST
    );
    // Disabling a member ends their sessions at once.
    assert_eq!(
        h.json(
            Method::PATCH,
            &a.host,
            &format!("/api/admin/members/{}", a.member_id),
            Some(&staff),
            json!({"active": false})
        )
        .await
        .status,
        StatusCode::OK
    );
    assert_eq!(
        h.get(&a.host, "/api/account", Some(&member)).await.status,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn operator_api_needs_the_platform_host_and_the_token() {
    let h = Harness::new().await;
    let a = seed_tenant(&h, "alpha", "AAA", "public", "open").await;
    let owner = h.login(&a.host, &a.owner_email, PASSWORD).await.unwrap();
    let list = |host: &str, headers: Vec<(String, String)>, login: Option<Login>| {
        let (h, host) = (&h, host.to_string());
        async move {
            h.send(Req {
                host,
                uri: "/api/platform/tenants".into(),
                headers,
                login,
                ..Default::default()
            })
            .await
            .status
        }
    };
    assert_eq!(list(BASE, h.operator(), None).await, StatusCode::OK);
    assert_eq!(list(BASE, vec![], None).await, StatusCode::UNAUTHORIZED);
    assert_eq!(
        list(
            BASE,
            vec![("authorization".into(), "Bearer wrong".into())],
            None
        )
        .await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        list(BASE, vec![], Some(owner.clone())).await,
        StatusCode::UNAUTHORIZED,
        "a tenant owner is not an operator"
    );
    assert_eq!(
        list(&a.host, h.operator(), None).await,
        StatusCode::NOT_FOUND,
        "operator routes do not exist on tenant hosts"
    );
    assert_eq!(
        list(&a.host, vec![], Some(owner)).await,
        StatusCode::NOT_FOUND
    );

    // Create, suspend, resume.
    let c = h.send(Req { method: Some(Method::POST), host: BASE.into(), uri: "/api/platform/tenants".into(), headers: h.operator(), json: Some(json!({"slug": "newco", "display_name": "New Co", "owner_email": "boss@newco.test"}).to_string()), ..Default::default() }).await;
    assert_eq!(c.status, StatusCode::CREATED, "{}", c.text());
    let id = c.json()["id"].as_str().unwrap().to_string();
    let claim = c.json()["owner_claim_path"]
        .as_str()
        .unwrap()
        .trim_start_matches("/#/claim/")
        .to_string();
    let host = format!("newco.{BASE}");
    assert_eq!(
        h.json(
            Method::POST,
            &host,
            "/api/auth/claim",
            None,
            json!({"token": claim, "password": "the boss password"})
        )
        .await
        .status,
        StatusCode::OK
    );
    let boss = h
        .login(&host, "boss@newco.test", "the boss password")
        .await
        .unwrap();
    assert_eq!(
        h.get(&host, "/api/admin/videos", Some(&boss)).await.status,
        StatusCode::OK
    );
    let dup = h
        .send(Req {
            method: Some(Method::POST),
            host: BASE.into(),
            uri: "/api/platform/tenants".into(),
            headers: h.operator(),
            json: Some(
                json!({"slug": "newco", "display_name": "Again", "owner_email": "x@y.test"})
                    .to_string(),
            ),
            ..Default::default()
        })
        .await;
    assert_eq!(dup.status, StatusCode::CONFLICT);

    let patch = |body: serde_json::Value| {
        let (h, id) = (&h, id.clone());
        async move {
            h.send(Req {
                method: Some(Method::PATCH),
                host: BASE.into(),
                uri: format!("/api/platform/tenants/{id}"),
                headers: h.operator(),
                json: Some(body.to_string()),
                ..Default::default()
            })
            .await
            .status
        }
    };
    assert_eq!(patch(json!({"suspended": true})).await, StatusCode::OK);
    assert_eq!(
        h.get(&host, "/api/branding", None).await.status,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        h.get(&host, "/api/admin/videos", Some(&boss)).await.status,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(patch(json!({"suspended": false})).await, StatusCode::OK);
    assert_eq!(
        h.get(&host, "/api/branding", None).await.status,
        StatusCode::OK
    );

    // Custom domain: resolves to the tenant; cannot shadow the base domain.
    assert_eq!(
        patch(json!({"custom_domain": "watch.newco-films.test"})).await,
        StatusCode::OK
    );
    assert_eq!(
        h.get("watch.newco-films.test", "/api/branding", None)
            .await
            .json()["display_name"],
        "New Co"
    );
    assert_eq!(
        patch(json!({"custom_domain": format!("alpha.{BASE}")})).await,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn tenant_comes_from_the_host_only() {
    let h = Harness::new().await;
    let a = seed_tenant(&h, "alpha", "AAA", "public", "open").await;
    let b = seed_tenant(&h, "bravo", "BBB", "public", "open").await;
    let name = |r: &Resp| r.json()["display_name"].as_str().unwrap_or("").to_string();
    assert_eq!(
        name(&h.get(&a.host, "/api/branding", None).await),
        "CANARYAAA_PUB_name"
    );
    assert_eq!(
        name(
            &h.get(
                &format!("{}:8443", b.host.to_uppercase()),
                "/api/branding",
                None
            )
            .await
        ),
        "CANARYBBB_PUB_name"
    );
    // Not production: dev header and forwarded host are ignored.
    for hdr in ["x-studio-tenant", "x-forwarded-host"] {
        let value = if hdr == "x-studio-tenant" {
            b.slug.clone()
        } else {
            b.host.clone()
        };
        let r = h
            .send(Req {
                host: a.host.clone(),
                uri: "/api/branding".into(),
                headers: vec![(hdr.into(), value)],
                ..Default::default()
            })
            .await;
        assert_eq!(
            name(&r),
            "CANARYAAA_PUB_name",
            "{hdr} must not change the tenant"
        );
    }
    for host in [
        "nope.studio.test",
        "evil.example",
        "a.b.studio.test",
        "studio.test.evil.example",
        "",
    ] {
        assert_eq!(
            h.get(host, "/api/branding", None).await.status,
            StatusCode::NOT_FOUND,
            "{host}"
        );
    }
    assert_eq!(
        h.get(BASE, "/api/branding", None).await.status,
        StatusCode::NOT_FOUND,
        "the platform host is not a tenant"
    );
    assert_eq!(
        h.get("evil.example", "/healthz", None).await.status,
        StatusCode::OK
    );
    assert_eq!(
        h.get("evil.example", "/version", None).await.json()["name"],
        "emerald-studio"
    );

    // In dev mode the header works (local use only).
    let dev = Harness::with(|c| c.dev_mode = true).await;
    seed_tenant(&dev, "alpha", "AAA", "public", "open").await;
    let r = dev
        .send(Req {
            host: "localhost".into(),
            uri: "/api/branding".into(),
            headers: vec![("x-studio-tenant".into(), "alpha".into())],
            ..Default::default()
        })
        .await;
    assert_eq!(name(&r), "CANARYAAA_PUB_name");
}

#[tokio::test]
async fn pages_carry_a_strict_csp_and_never_embed_tenant_text() {
    let h = Harness::new().await;
    let a = seed_tenant(&h, "alpha", "AAA", "public", "open").await;
    let owner = h.login(&a.host, &a.owner_email, PASSWORD).await.unwrap();
    // A hostile owner stores script in every free-text field.
    let xss = "<img src=x onerror=alert(1)><script>alert(2)</script>";
    let r = h
        .json(
            Method::PUT,
            &a.host,
            "/api/admin/branding",
            Some(&owner),
            json!({"display_name": xss, "tagline": xss}),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK);
    h.json(
        Method::POST,
        &a.host,
        "/api/admin/videos",
        Some(&owner),
        json!({"title": xss, "description": xss}),
    )
    .await;
    for bad in [
        json!({"color_primary": "red;}</style><script>alert(1)</script>"}),
        json!({"font": "x;}body{display:none}"}),
        json!({"terms_url": "javascript:alert(1)"}),
    ] {
        assert_eq!(
            h.json(
                Method::PUT,
                &a.host,
                "/api/admin/branding",
                Some(&owner),
                bad
            )
            .await
            .status,
            StatusCode::BAD_REQUEST
        );
    }
    for path in ["/", "/admin"] {
        let page = h.get(&a.host, path, None).await;
        assert_eq!(page.status, StatusCode::OK);
        let csp = page.header("content-security-policy");
        assert!(
            csp.contains("default-src 'none'")
                && csp.contains("script-src 'self'")
                && csp.contains("frame-ancestors 'none'"),
            "{csp}"
        );
        assert!(!csp.contains("unsafe-inline") && !csp.contains("unsafe-eval"));
        assert!(
            !page.text().contains("onerror") && !page.text().contains("alert("),
            "tenant text reached the HTML"
        );
        assert!(
            !page.text().contains("<script>"),
            "no inline script in pages"
        );
        assert_eq!(page.header("x-content-type-options"), "nosniff");
        assert_eq!(page.header("x-frame-options"), "DENY");
    }
    // The stylesheet only ever contains validated tokens.
    let css = h.get(&a.host, "/theme.css", None).await.text();
    assert!(!css.contains('<') && !css.contains("alert"), "{css}");
    // JSON carries the text as data, with a JSON content type and nosniff.
    let bj = h.get(&a.host, "/api/branding", None).await;
    assert!(bj.header("content-type").starts_with("application/json"));
    assert_eq!(bj.json()["display_name"], xss);
    // The shipped scripts never use the HTML-parsing sinks.
    for asset in ["app.js", "admin.js", "operator.js", "common.js"] {
        let js = h
            .get(&a.host, &format!("/assets/{asset}"), None)
            .await
            .text();
        for sink in [
            "innerHTML",
            "outerHTML",
            "insertAdjacentHTML",
            "document.write",
            "eval(",
        ] {
            assert!(!js.contains(sink), "{asset} uses {sink}");
        }
    }
    // Uploaded "images" that are not images are refused (no SVG, no HTML).
    let svg = h
        .send(Req {
            method: Some(Method::PUT),
            host: a.host.clone(),
            uri: "/api/admin/branding/logo".into(),
            login: Some(owner),
            raw: Some((b"<svg onload=alert(1)>".to_vec(), "image/svg+xml")),
            ..Default::default()
        })
        .await;
    assert_eq!(svg.status, StatusCode::BAD_REQUEST);
}
