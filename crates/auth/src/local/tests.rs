//! Local accounts: the owner signs back in with the password, an invite
//! becomes a local account when there is no provider, and nothing here
//! bypasses the members allowlist.

use serde_json::{Value, json};

use super::*;
use crate::invites::IssueOptions;
use crate::testutil::*;

const PASSWORD: &str = "another long passphrase";

/// A claimed, provider-less install and its owner's sub.
async fn claimed_install() -> (Install, String) {
    let i = unclaimed().await;
    let r = post_claim(&i.app(), &i.code(), "Robin").await;
    assert_eq!(r.status, 200, "{}", r.body);
    let sub = session_of(&i.st, &r).sub;
    (i, sub)
}

async fn try_login(app: &axum::Router, username: &str, password: &str) -> JsonReply {
    request_json(
        app,
        "POST",
        "/api/auth/local/login",
        Some(json!({ "username": username, "password": password })),
    )
    .await
}

async fn try_signup(
    app: &axum::Router,
    invite: Option<&str>,
    username: &str,
    password: &str,
) -> JsonReply {
    let mut body = json!({ "username": username, "password": password });
    if let Some(code) = invite {
        body["inviteCode"] = code.into();
    }
    request_json(app, "POST", "/api/auth/local/signup", Some(body)).await
}

async fn invite(i: &Install, owner: &str) -> String {
    crate::invites::issue(&i.st.pool, owner, IssueOptions::default())
        .await
        .unwrap()
        .code
}

async fn count(i: &Install, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(&i.st.pool).await.unwrap()
}

#[test]
fn usernames_and_passwords_have_a_shape() {
    assert_eq!(
        normalize_username("  Robin.H_1-x "),
        Some("robin.h_1-x".into())
    );
    for bad in ["", "ab", "has space", "naïve", "a@b.c", &"x".repeat(33)] {
        assert_eq!(normalize_username(bad), None, "{bad}");
    }
    assert!(!valid_password("123456789"));
    assert!(valid_password("1234567890"));
    assert!(valid_password(&"p".repeat(PASSWORD_MAX)));
    assert!(!valid_password(&"p".repeat(PASSWORD_MAX + 1)));
}

#[tokio::test]
async fn the_owner_signs_in_again_from_another_browser() {
    let (i, owner) = claimed_install().await;
    let app = i.app();

    let ok = try_login(&app, "ROBIN ", OWNER_PASSWORD).await;
    assert_eq!(ok.status, 200, "{}", ok.body);
    assert_eq!(
        ok.body,
        json!({ "status": "authorized", "user": { "sub": owner, "username": "Robin", "role": "admin" } })
    );
    let session = session_of(&i.st, &ok);
    assert_eq!(
        (session.sub.as_str(), session.role),
        (owner.as_str(), Role::Admin)
    );
    assert_eq!(session.auth_mode, AuthMode::Local);
    // The cookie is a real session: /api/me reconciles it against members.
    let me = {
        use tower::ServiceExt;
        let token = ok.cookie.as_deref().unwrap().split(';').next().unwrap();
        let req = axum::http::Request::get("/api/me")
            .header("cookie", token)
            .body(axum::body::Body::empty())
            .unwrap();
        app.clone().oneshot(req).await.unwrap().status()
    };
    assert_eq!(me, 200);

    // A wrong password and an unknown name are the same answer.
    let wrong = try_login(&app, "robin", "not the password!").await;
    let unknown = try_login(&app, "nobody", OWNER_PASSWORD).await;
    for r in [&wrong, &unknown] {
        assert_eq!(r.status, 401);
        assert_eq!(r.body, json!({ "error": "invalid_credentials" }));
        assert!(r.cookie.is_none());
    }
    let r = request_json(
        &app,
        "POST",
        "/api/auth/local/login",
        Some(json!({ "username": "robin" })),
    )
    .await;
    assert_eq!(r.status, 400);
}

#[tokio::test]
async fn password_guessing_is_rate_limited_per_username() {
    let (i, _) = claimed_install().await;
    let app = i.app();
    for _ in 0..5 {
        assert_eq!(
            try_login(&app, "robin", "wrong password 1").await.status,
            401
        );
    }
    // The sixth try in the minute is refused before any password is checked,
    // right or wrong; another name still has its own budget.
    let r = try_login(&app, "robin", OWNER_PASSWORD).await;
    assert_eq!(r.status, 429);
    assert_eq!(r.body, json!({ "error": "rate_limited" }));
    assert!(r.retry_after.is_some() && r.cookie.is_none());
    assert_eq!(
        try_login(&app, "someone", "wrong password 1").await.status,
        401
    );
}

#[tokio::test]
async fn an_invite_becomes_a_local_account_when_there_is_no_provider() {
    let (i, owner) = claimed_install().await;
    let app = i.app();
    let code = invite(&i, &owner).await;

    let ok = try_signup(&app, Some(&code), "Sam", PASSWORD).await;
    assert_eq!(ok.status, 200, "{}", ok.body);
    assert_eq!(ok.body["user"]["role"], "user");
    let session = session_of(&i.st, &ok);
    assert!(session.sub.starts_with("local:") && session.sub != owner);
    assert_eq!(session.role, Role::User);
    let member = crate::members::is_member(&i.st.pool, &session.sub)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(member.auth_mode, "local");
    assert_eq!(member.invited_by.as_deref(), Some(owner.as_str()));
    assert_eq!(member.display_name.as_deref(), Some("Sam"));
    let hash: String =
        sqlx::query_scalar("SELECT password_hash FROM local_accounts WHERE username = 'sam'")
            .fetch_one(&i.st.pool)
            .await
            .unwrap();
    assert!(hash.starts_with("$argon2id$") && !hash.contains(PASSWORD));

    // The member signs in later with the password; the invite is spent.
    assert_eq!(try_login(&app, "sam", PASSWORD).await.status, 200);
    let replay = try_signup(&app, Some(&code), "eve", PASSWORD).await;
    assert_eq!(replay.status, 403);
    assert_eq!(
        replay.body,
        json!({ "status": "denied", "reason": "invite_used" })
    );
    assert_eq!(count(&i, "SELECT COUNT(*) FROM local_accounts").await, 2);
    assert_eq!(count(&i, "SELECT COUNT(*) FROM members").await, 2);
}

#[tokio::test]
async fn sign_up_without_a_live_invite_creates_nothing() {
    let (i, owner) = claimed_install().await;
    let app = i.app();

    let none = try_signup(&app, None, "eve", PASSWORD).await;
    assert_eq!(none.status, 403);
    assert_eq!(
        none.body,
        json!({ "status": "denied", "reason": "no_invite" })
    );
    let bogus = try_signup(&app, Some("not-an-invite"), "eve", PASSWORD).await;
    assert_eq!(
        bogus.body,
        json!({ "status": "denied", "reason": "invite_invalid" })
    );
    // A taken username is not revealed to someone without an invite.
    let probe = try_signup(&app, Some("not-an-invite"), "robin", PASSWORD).await;
    assert_eq!(probe.body, bogus.body);

    let expired = crate::invites::issue(
        &i.st.pool,
        &owner,
        IssueOptions {
            expires_in_days: Some(-1.0),
            ..IssueOptions::default()
        },
    )
    .await
    .unwrap()
    .code;
    let r = try_signup(&app, Some(&expired), "eve", PASSWORD).await;
    assert_eq!(
        r.body,
        json!({ "status": "denied", "reason": "invite_expired" })
    );

    let code = invite(&i, &owner).await;
    for (name, password, error) in [
        ("e", PASSWORD, "invalid_username"),
        ("eve", "short", "weak_password"),
    ] {
        let r = try_signup(&app, Some(&code), name, password).await;
        assert_eq!((r.status, &r.body), (400, &json!({ "error": error })));
    }
    for r in [&none, &bogus, &probe] {
        assert!(r.cookie.is_none());
    }
    assert_eq!(count(&i, "SELECT COUNT(*) FROM local_accounts").await, 1);
    assert_eq!(count(&i, "SELECT COUNT(*) FROM members").await, 1);
    assert_eq!(
        count(&i, "SELECT COALESCE(SUM(used_count), 0) FROM invites").await,
        0
    );
}

#[tokio::test]
async fn a_taken_username_gives_the_invite_its_use_back() {
    let (i, owner) = claimed_install().await;
    let app = i.app();
    let code = invite(&i, &owner).await;

    let taken = try_signup(&app, Some(&code), "Robin", PASSWORD).await;
    assert_eq!(
        (taken.status, &taken.body),
        (409, &json!({ "error": "username_taken" }))
    );
    assert_eq!(count(&i, "SELECT used_count FROM invites").await, 0);
    assert_eq!(count(&i, "SELECT COUNT(*) FROM members").await, 1);
    // The owner's password is untouched, and the invite still works.
    assert_eq!(try_login(&app, "robin", PASSWORD).await.status, 401);
    assert_eq!(try_login(&app, "robin", OWNER_PASSWORD).await.status, 200);
    assert_eq!(
        try_signup(&app, Some(&code), "sam", PASSWORD).await.status,
        200
    );
}

#[tokio::test]
async fn a_revoked_member_is_refused_with_the_right_password() {
    let (i, owner) = claimed_install().await;
    let app = i.app();
    let code = invite(&i, &owner).await;
    let sam = session_of(&i.st, &try_signup(&app, Some(&code), "sam", PASSWORD).await).sub;
    set_revoked(&i.st.pool, &sam).await;

    let r = try_login(&app, "sam", PASSWORD).await;
    assert_eq!(r.status, 403);
    assert_eq!(r.body, json!({ "status": "denied", "reason": "no_invite" }));
    assert!(r.cookie.is_none());
}

#[tokio::test]
async fn an_install_with_a_provider_and_no_local_account_has_no_local_surface() {
    // The existing deployment: ADMIN_SUBS owners and an external provider.
    let i = install(&[("APPLE_CLIENT_ID", "com.example.eex")]).await;
    let app = i.app();
    assert!(!enabled(&i.st).await.unwrap());
    let status = request_json(&app, "GET", "/api/setup/status", None).await;
    assert_eq!(status.body, json!({ "claimed": true, "local": false }));

    let owner = i.st.config.admin_subs[0].clone();
    let code = invite(&i, &owner).await;
    for r in [
        try_login(&app, "robin", OWNER_PASSWORD).await,
        try_signup(&app, Some(&code), "sam", PASSWORD).await,
    ] {
        assert_eq!((r.status, &r.body), (404, &json!({ "error": "not_found" })));
    }
    assert_eq!(count(&i, "SELECT COUNT(*) FROM local_accounts").await, 0);
    assert_eq!(count(&i, "SELECT used_count FROM invites").await, 0);
    // /api/auth/methods keeps its four keys.
    let methods = request_json(&app, "GET", "/api/auth/methods", None)
        .await
        .body;
    assert_eq!(methods.as_object().map(|m| m.len()), Some(4));
    let _: Value = methods;
}

#[tokio::test]
async fn an_admin_subs_install_without_a_provider_can_use_local_invites() {
    let i = install(&[]).await;
    let app = i.app();
    assert!(enabled(&i.st).await.unwrap());
    let owner = i.st.config.admin_subs[0].clone();
    let code = invite(&i, &owner).await;
    assert_eq!(
        try_signup(&app, Some(&code), "sam", PASSWORD).await.status,
        200
    );
    assert_eq!(try_login(&app, "sam", PASSWORD).await.status, 200);
}

#[tokio::test]
async fn a_reset_replaces_the_owners_password_and_nothing_else() {
    let (i, owner) = claimed_install().await;
    let app = i.app();
    let code = invite(&i, &owner).await;
    assert_eq!(
        try_signup(&app, Some(&code), "sam", PASSWORD).await.status,
        200
    );

    // No name: the account that claimed the server.
    let (name, fresh) = reset_password(&i.st.pool, None).await.unwrap().unwrap();
    assert_eq!(name, "robin");
    assert!(valid_password(&fresh));
    let r = try_login(&app, "robin", &fresh).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(session_of(&i.st, &r).sub, owner, "same owner, same data");
    assert_eq!(session_of(&i.st, &r).role, Role::Admin);
    assert_eq!(try_login(&app, "sam", PASSWORD).await.status, 200);

    // By name: that member, still a plain member, and the old one is dead.
    let (_, fresh) = reset_password(&i.st.pool, Some(" Sam "))
        .await
        .unwrap()
        .unwrap();
    let r = try_login(&app, "sam", &fresh).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(session_of(&i.st, &r).role, Role::User);
    assert_eq!(try_login(&app, "sam", PASSWORD).await.status, 401);
}

/// Everyone who had a passkey in v0.9.0, and nobody else, gets a password on
/// the sub they already are.
#[tokio::test]
async fn passkey_members_of_v0_9_get_passwords_on_the_same_sub() {
    let i = unclaimed().await;
    let sub = |n: u8| format!("local:01J0000000000000000000000{n}");
    for (sub, name, role, revoked) in [
        (sub(1), "Gone", "admin", Some("2026-01-01")),
        (sub(2), "Zoe Lee", "admin", None),
        (sub(3), "M\u{f6}", "user", None),
        (sub(4), "zoe lee", "user", None),
        ("plex:7".into(), "Plexer", "user", None),
    ] {
        sqlx::query(
            "INSERT INTO members (sub, display_name, role, auth_mode, joined_at, revoked_at) \
             VALUES (?, ?, ?, 'local', '2026-02-02', ?)",
        )
        .bind(sub)
        .bind(name)
        .bind(role)
        .bind(revoked)
        .execute(&i.st.pool)
        .await
        .unwrap();
    }
    let given = passwords_for_passkey_members(&i.st.pool).await.unwrap();
    let names: Vec<_> = given
        .iter()
        .map(|(display, name, _)| (display.as_str(), name.as_str()))
        .collect();
    assert_eq!(
        names,
        [
            ("Zoe Lee", "zoe-lee"),
            ("M\u{f6}", "member"),
            ("zoe lee", "zoe-lee2")
        ]
    );
    let r = try_login(&i.app(), "zoe-lee", &given[0].2).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let session = session_of(&i.st, &r);
    assert_eq!((session.sub, session.role), (sub(2), Role::Admin));
    let again = passwords_for_passkey_members(&i.st.pool).await.unwrap();
    assert!(again.is_empty());
}

#[tokio::test]
async fn a_reset_never_creates_an_account() {
    let i = unclaimed().await;
    assert!(reset_password(&i.st.pool, None).await.unwrap().is_none());
    for name in ["nobody", "no", "bad name!"] {
        assert!(
            reset_password(&i.st.pool, Some(name))
                .await
                .unwrap()
                .is_none()
        );
    }
    assert_eq!(count(&i, "SELECT COUNT(*) FROM local_accounts").await, 0);
    assert_eq!(count(&i, "SELECT COUNT(*) FROM members").await, 0);
}

/// Signing in through Tailscale's https address keeps the cookie off plain
/// http; signing in at http://nas:3001 must not, or it would not stick.
#[tokio::test]
async fn the_cookie_is_secure_exactly_when_the_visitor_came_over_https() {
    use tower::ServiceExt;
    let (i, _) = claimed_install().await;
    let cookies = |proto: Option<&'static str>| {
        let app = i.app();
        async move {
            let mut req = axum::http::Request::post("/api/auth/local/login")
                .header("content-type", "application/json");
            if let Some(p) = proto {
                req = req.header("x-forwarded-proto", p);
            }
            let body = json!({ "username": "robin", "password": OWNER_PASSWORD }).to_string();
            let req = req.body(axum::body::Body::from(body)).unwrap();
            let res = app.oneshot(req).await.unwrap();
            assert_eq!(res.status(), 200);
            let all = res.headers().get_all("set-cookie");
            all.iter()
                .map(|v| v.to_str().unwrap().to_string())
                .collect::<Vec<_>>()
        }
    };
    for (proto, secure) in [
        (None, 0),
        (Some("http"), 0),
        (Some("https"), 1),
        (Some("https, http"), 1),
    ] {
        let got = cookies(proto).await;
        assert_eq!(got.len(), 1, "{proto:?}: {got:?}");
        assert_eq!(
            got[0].matches("Secure").count(),
            secure,
            "{proto:?}: {got:?}"
        );
        assert!(got[0].contains("HttpOnly"), "{got:?}");
    }
}
