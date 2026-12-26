//! Carried over from middleware/auth.test.ts, middleware/deviceTokenAuth.test.ts,
//! services/sessionGate.test.ts and the reconcile cases of
//! services/reconcileDeviceToken.test.ts. The golden replay runs the requests
//! gen-auth-goldens.ts sent through the untouched TS middleware. The
//! sessionGate Plex cases run against the local plex.tv fake; not carried
//! over: the ADMINS username and ownership-seal cases (neither is ported).

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::Request;
use axum::routing::get;
use serde_json::{Value, json};
use tower::ServiceExt;

use super::*;
use crate::device_tokens::{Keys, MintInput};
use crate::plex::tests::{Fake, fake};
use crate::testutil::{add_member, capture_logs, goldens, insert_rows, logs, set_revoked, state};

const OWNER: &str = "workos:user_01E4ZCR3C56J083X43JQXF3JK5";
const MEMBER: &str = "apple:000001.0123456789abcdef0123456789abcdef.0001";
const LOCAL: &str = "local:01ARZ3NDEKTSV4RRFFQ69G5FAV";

async fn echo(RequireAuth(p): RequireAuth) -> axum::Json<Value> {
    axum::Json(json!({ "user": p.session }))
}

async fn echo_admin(RequireAdmin(p): RequireAdmin) -> axum::Json<Value> {
    axum::Json(json!({ "user": p.session }))
}

/// The goldens' app: requireAuth / requireAdmin echo routes plus /api/me.
fn app(state: AuthState) -> Router {
    Router::new()
        .route("/needs-auth", get(echo))
        .route("/needs-admin", get(echo_admin))
        .with_state(state.clone())
        .merge(crate::router(state))
}

async fn send(app: &Router, path: &str, headers: &[(&str, &str)]) -> (u16, Value, Option<String>) {
    let mut req = Request::get(path);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let res = app
        .clone()
        .oneshot(req.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = res.status().as_u16();
    let cookie = res
        .headers()
        .get(header::SET_COOKIE)
        .map(|v| v.to_str().unwrap().to_string());
    let body = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    (status, serde_json::from_slice(&body).unwrap(), cookie)
}

#[tokio::test]
async fn replays_the_ts_middleware_goldens() {
    let g = goldens();
    let (db, mut st) = state().await;
    st.fixed_now = g["minted_at"].as_i64();
    insert_rows(&db, "members", &g["seed"]["members"]).await;
    insert_rows(&db, "device_tokens", &g["seed"]["device_tokens"]).await;
    let app = app(st);

    for s in g["scenarios"].as_array().unwrap() {
        let name = s["name"].as_str().unwrap();
        let headers: Vec<(&str, &str)> = s["headers"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str().unwrap()))
            .collect();
        let (status, body, cookie) = send(&app, s["path"].as_str().unwrap(), &headers).await;
        assert_eq!(status, s["status"].as_u64().unwrap() as u16, "{name}");
        assert_eq!(body, s["body"], "{name}");
        assert_eq!(json!(cookie), s["set_cookie"], "{name}");
    }

    let revocations: Vec<(String, String)> =
        sqlx::query_as("SELECT jti, reason FROM device_token_revocations ORDER BY jti")
            .fetch_all(&*db)
            .await
            .unwrap();
    let tokens: Vec<(String, Option<String>, i64)> = sqlx::query_as(
        "SELECT jti, last_seen_version, last_seen_at IS NOT NULL FROM device_tokens ORDER BY jti",
    )
    .fetch_all(&*db)
    .await
    .unwrap();
    let revocations: Vec<Value> = revocations
        .into_iter()
        .map(|(jti, reason)| json!({ "jti": jti, "reason": reason }))
        .collect();
    let tokens: Vec<Value> = tokens
        .into_iter()
        .map(|(jti, v, seen)| json!({ "jti": jti, "last_seen_version": v, "seen": seen }))
        .collect();
    assert_eq!(json!(revocations), g["final"]["revocations"]);
    assert_eq!(json!(tokens), g["final"]["device_tokens"]);
}

fn mint_input<'a>(sub: &'a str, auth_mode: AuthMode, name: &'a str) -> MintInput<'a> {
    MintInput {
        sub,
        role: Role::User,
        admin_allowed: true,
        auth_mode,
        device_id: "01ARZ3NDEKTSV4RRFFQ69G5FAV",
        device_platform: "tvos",
        device_name: name,
        username: None,
        server_id: "srv",
    }
}

fn unix_now() -> i64 {
    chrono::Utc::now().timestamp()
}

async fn device(
    st: &AuthState,
    sub: &str,
    auth_mode: AuthMode,
    name: &str,
) -> (String, DeviceClaims) {
    let keys: &Keys = st.device_keys.as_deref().unwrap();
    let token = device_tokens::mint(&st.pool, keys, &mint_input(sub, auth_mode, name))
        .await
        .unwrap();
    let claims = device_tokens::verify(&st.pool, keys, &token, unix_now())
        .await
        .unwrap()
        .unwrap();
    (token, claims)
}

async fn last_seen(pool: &SqlitePool, jti: &str) -> (Option<String>, Option<String>) {
    sqlx::query_as("SELECT last_seen_at, last_seen_version FROM device_tokens WHERE jti = ?")
        .bind(jti)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn revocations(pool: &SqlitePool) -> Vec<(String, String)> {
    sqlx::query_as("SELECT jti, reason FROM device_token_revocations ORDER BY jti")
        .fetch_all(pool)
        .await
        .unwrap()
}

fn subs(st: &AuthState) -> &[String] {
    &st.config.admin_subs
}

#[tokio::test]
async fn bearer_reconcile_touches_the_row_and_coalesces_the_app_version() {
    let (db, st) = state().await;
    // OWNER is in ADMIN_SUBS: allowed with no members row, admin role.
    let (_, claims) = device(&st, OWNER, AuthMode::Workos, "Chris iPhone").await;
    let s = reconcile_bearer(&db, subs(&st), &claims, Some("app-1.2.3"), unix_now())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (s.sub.as_str(), s.username.as_str(), s.role),
        (OWNER, "Chris iPhone", Role::Admin)
    );
    let (seen, version) = last_seen(&db, &claims.jti).await;
    assert!(seen.is_some());
    assert_eq!(version.as_deref(), Some("app-1.2.3"));

    // A request without X-App-Version keeps the prior version.
    reconcile_bearer(&db, subs(&st), &claims, None, unix_now())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        last_seen(&db, &claims.jti).await.1.as_deref(),
        Some("app-1.2.3")
    );
    assert!(revocations(&db).await.is_empty());
}

const DAY: i64 = 24 * 60 * 60;

/// GET /needs-auth with the device's token, `days` after it was paired.
async fn use_after(st: &AuthState, token: &str, claims: &DeviceClaims, days: i64) -> u16 {
    let mut st = st.clone();
    st.fixed_now = Some(claims.iat + days * DAY);
    let auth = format!("Bearer {token}");
    send(&app(st), "/needs-auth", &[("authorization", &auth)])
        .await
        .0
}

async fn expires_at(pool: &SqlitePool, jti: &str) -> String {
    sqlx::query_scalar("SELECT expires_at FROM device_tokens WHERE jti = ?")
        .bind(jti)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_device_in_use_is_never_signed_out() {
    let (_db, st) = state().await;
    let (token, claims) = device(&st, OWNER, AuthMode::Workos, "Living room").await;
    // Once every 100 days, far past the 180-day exp inside the token itself.
    for days in [100, 200, 300, 400, 500] {
        assert_eq!(
            use_after(&st, &token, &claims, days).await,
            200,
            "day {days}"
        );
    }
    // Then unused for more than 180 days.
    assert_eq!(use_after(&st, &token, &claims, 500 + 181).await, 401);
}

#[tokio::test]
async fn an_idle_device_still_expires_after_180_days() {
    let (_db, st) = state().await;
    let (token, claims) = device(&st, OWNER, AuthMode::Workos, "Attic").await;
    assert_eq!(use_after(&st, &token, &claims, 181).await, 401);
}

#[tokio::test]
async fn a_revoke_ends_a_renewed_device() {
    let (db, st) = state().await;
    let (token, claims) = device(&st, OWNER, AuthMode::Workos, "Sold TV").await;
    assert_eq!(use_after(&st, &token, &claims, 170).await, 200);
    device_tokens::revoke(&db, &claims.jti, "user_revoked")
        .await
        .unwrap();
    assert_eq!(use_after(&st, &token, &claims, 171).await, 401);
}

#[tokio::test]
async fn the_expiry_is_rewritten_at_most_once_a_day() {
    let (db, st) = state().await;
    let (token, claims) = device(&st, OWNER, AuthMode::Workos, "Busy TV").await;
    let first = expires_at(&db, &claims.jti).await;
    assert_eq!(use_after(&st, &token, &claims, 0).await, 200);
    assert_eq!(expires_at(&db, &claims.jti).await, first);
    assert_eq!(use_after(&st, &token, &claims, 2).await, 200);
    assert!(expires_at(&db, &claims.jti).await > first);
}

#[tokio::test]
async fn bearer_role_follows_the_members_row_not_the_token_claim() {
    let (db, st) = state().await;
    add_member(&db, LOCAL, "admin", "local").await;
    let (_, claims) = device(&st, LOCAL, AuthMode::Local, "Owner phone").await;
    let role = |db: &SqlitePool| {
        let (db, claims, st) = (db.clone(), claims.clone(), st.clone());
        async move {
            reconcile_bearer(&db, subs(&st), &claims, None, unix_now())
                .await
                .unwrap()
                .unwrap()
                .role
        }
    };
    assert_eq!(role(&db).await, Role::Admin);
    sqlx::query("UPDATE members SET role = 'user' WHERE sub = ?")
        .bind(LOCAL)
        .execute(&*db)
        .await
        .unwrap();
    assert_eq!(role(&db).await, Role::User);
}

#[tokio::test]
async fn bearer_with_no_row_is_rejected_without_a_revocation() {
    let (db, st) = state().await;
    let (_, mut claims) = device(&st, OWNER, AuthMode::Workos, "TV").await;
    claims.jti = "jti-missing".into();
    assert_eq!(
        reconcile_bearer(&db, subs(&st), &claims, Some("app-9"), unix_now())
            .await
            .unwrap(),
        None
    );
    assert!(revocations(&db).await.is_empty());
}

#[tokio::test]
async fn bearer_of_a_revoked_or_unknown_sub_cascades() {
    let (db, st) = state().await;
    add_member(&db, MEMBER, "user", "apple").await;
    set_revoked(&db, MEMBER).await;
    let (_, c1) = device(&st, MEMBER, AuthMode::Apple, "TV").await;
    let (_, c2) = device(&st, MEMBER, AuthMode::Apple, "Phone").await;
    assert_eq!(
        reconcile_bearer(&db, subs(&st), &c1, None, unix_now())
            .await
            .unwrap(),
        None
    );
    let mut expected = vec![
        (c1.jti.clone(), "member_revoked".to_string()),
        (c2.jti.clone(), "member_revoked".to_string()),
    ];
    expected.sort();
    assert_eq!(revocations(&db).await, expected);

    let (_, stranger) = device(&st, LOCAL, AuthMode::Local, "TV").await;
    assert_eq!(
        reconcile_bearer(&db, subs(&st), &stranger, None, unix_now())
            .await
            .unwrap(),
        None
    );
    assert!(
        revocations(&db)
            .await
            .contains(&(stranger.jti.clone(), "not_member".into()))
    );
}

fn cookie_session(sub: &str, auth_mode: AuthMode, role: Role) -> Session {
    Session {
        sub: sub.into(),
        username: "Owner".into(),
        role,
        auth_mode,
        plex_auth_token: None,
    }
}

#[tokio::test]
async fn cookie_role_is_recomputed_from_the_members_row() {
    let (db, st) = state().await;
    add_member(&db, LOCAL, "admin", "local").await;
    let s = reconcile_cookie(&st, cookie_session(LOCAL, AuthMode::Local, Role::User))
        .await
        .unwrap();
    assert_eq!(s.map(|s| s.role), Some(Role::Admin));

    // A user row never escalates, whatever the cookie claims.
    sqlx::query("UPDATE members SET role = 'user' WHERE sub = ?")
        .bind(LOCAL)
        .execute(&*db)
        .await
        .unwrap();
    let s = reconcile_cookie(&st, cookie_session(LOCAL, AuthMode::Local, Role::Admin))
        .await
        .unwrap();
    assert_eq!(s.map(|s| s.role), Some(Role::User));
}

#[tokio::test]
async fn cookie_of_a_denied_sub_signs_out_and_cascades() {
    let (db, st) = state().await;
    // Not a member: denied, its devices revoked as not_member.
    let (_, stranger) = device(&st, LOCAL, AuthMode::Local, "TV").await;
    let s = cookie_session(LOCAL, AuthMode::Local, Role::User);
    assert_eq!(reconcile_cookie(&st, s).await.unwrap(), None);
    assert_eq!(
        revocations(&db).await,
        [(stranger.jti.clone(), "not_member".into())]
    );

    // Revoked: member_revoked.
    add_member(&db, MEMBER, "user", "apple").await;
    let (_, d) = device(&st, MEMBER, AuthMode::Apple, "TV").await;
    set_revoked(&db, MEMBER).await;
    let s = cookie_session(MEMBER, AuthMode::Apple, Role::User);
    assert_eq!(reconcile_cookie(&st, s).await.unwrap(), None);
    assert!(
        revocations(&db)
            .await
            .contains(&(d.jti.clone(), "member_revoked".into()))
    );
}

#[tokio::test]
async fn cookie_of_an_allowed_member_does_not_cascade() {
    let (db, st) = state().await;
    add_member(&db, MEMBER, "user", "apple").await;
    device(&st, MEMBER, AuthMode::Apple, "TV").await;
    let s = cookie_session(MEMBER, AuthMode::Apple, Role::User);
    assert!(reconcile_cookie(&st, s).await.unwrap().is_some());
    assert!(revocations(&db).await.is_empty());
}

#[tokio::test]
async fn cascade_logs_never_carry_the_sub() {
    let (db, st) = state().await;
    capture_logs();

    // Success: a warn with the count, no sub.
    let (_, d) = device(&st, LOCAL, AuthMode::Local, "TV").await;
    let s = cookie_session(LOCAL, AuthMode::Local, Role::User);
    assert_eq!(reconcile_cookie(&st, s).await.unwrap(), None);
    assert!(logs().contains("revoked_count=1"), "{}", logs());

    // Failure: the denial still stands, the error is logged without the sub.
    sqlx::query(
        "CREATE TRIGGER fail_revocation BEFORE INSERT ON device_token_revocations \
         BEGIN SELECT RAISE(ABORT, 'forced cascade failure'); END",
    )
    .execute(&*db)
    .await
    .unwrap();
    let (_, other) = device(&st, MEMBER, AuthMode::Apple, "TV").await;
    assert_eq!(
        reconcile_bearer(&db, subs(&st), &other, None, unix_now())
            .await
            .unwrap(),
        None
    );
    let text = logs();
    assert!(text.contains("bookkeeping_failed"), "{text}");
    assert!(!text.contains(LOCAL) && !text.contains(MEMBER), "{text}");
    assert!(!text.contains(&d.jti));
}

fn with_bearer(token: &str) -> HeaderMap {
    let mut h = HeaderMap::new();
    h.insert(
        header::AUTHORIZATION,
        format!("Bearer {token}").parse().unwrap(),
    );
    h
}

#[tokio::test]
async fn bearer_time_window_has_30s_nbf_and_5s_exp_skew() {
    let (_db, mut st) = state().await;
    let (token, c) = device(&st, OWNER, AuthMode::Workos, "TV").await;
    let at = |st: &mut AuthState, t: i64| {
        st.fixed_now = Some(t);
        st.clone()
    };
    let h = with_bearer(&token);
    let s = at(&mut st, c.nbf - 60);
    assert_eq!(
        authenticate(&s, &h).await.err(),
        Some(Rejection::InvalidBearer)
    );
    let s = at(&mut st, c.nbf - 10);
    assert!(authenticate(&s, &h).await.is_ok());
    let s = at(&mut st, c.exp + 60);
    assert_eq!(
        authenticate(&s, &h).await.err(),
        Some(Rejection::InvalidBearer)
    );
}

#[tokio::test]
async fn inner_whitespace_after_the_scheme_is_skipped_and_a_bad_token_is_invalid() {
    let (_db, st) = state().await;
    // Fetch Headers trims only the ends, so the inner run is the token.
    let mut h = HeaderMap::new();
    h.insert(header::AUTHORIZATION, "Bearer \t x".parse().unwrap());
    assert_eq!(
        authenticate(&st, &h).await.err(),
        Some(Rejection::InvalidBearer)
    );
}

#[tokio::test]
async fn without_a_device_secret_every_bearer_is_invalid() {
    let (_db, mut st) = state().await;
    let (token, _) = device(&st, OWNER, AuthMode::Workos, "TV").await;
    st.device_keys = None;
    assert_eq!(
        authenticate(&st, &with_bearer(&token)).await.err(),
        Some(Rejection::InvalidBearer)
    );
}

#[tokio::test]
async fn api_me_over_a_bearer_reports_the_device_name() {
    let (_db, st) = state().await;
    let (token, _) = device(&st, OWNER, AuthMode::Workos, "Living Room Apple TV").await;
    let auth = format!("Bearer {token}");
    let (status, body, _) = send(&app(st), "/api/me", &[("Authorization", &auth)]).await;
    assert_eq!(status, 200);
    assert_eq!(
        body,
        json!({ "user": { "sub": OWNER, "username": "Living Room Apple TV",
                          "role": "admin", "auth_mode": "workos" } })
    );
}

#[tokio::test]
async fn a_plex_cookie_keeps_its_token_through_reconcile_but_api_me_never_shows_it() {
    let (db, st) = state().await;
    const PLEX: &str = "plex:12345";
    add_member(&db, PLEX, "user", "plex").await;
    let session = Session {
        plex_auth_token: Some("plex-token-secret".into()),
        ..cookie_session(PLEX, AuthMode::Plex, Role::User)
    };
    let s = reconcile_cookie(&st, session.clone()).await.unwrap();
    assert_eq!(
        s.unwrap().plex_auth_token.as_deref(),
        Some("plex-token-secret")
    );

    let cookie = format!(
        "eex.session={}",
        session::mint(&st.session_key, &session, chrono::Utc::now().timestamp())
    );
    let (status, body, _) = send(&app(st), "/api/me", &[("Cookie", &cookie)]).await;
    assert_eq!(status, 200);
    assert_eq!(
        body,
        json!({ "user": { "sub": PLEX, "username": "Owner", "role": "user", "auth_mode": "plex" } })
    );
    assert!(!body.to_string().contains("plex-token-secret"));
}

#[tokio::test]
async fn a_cookie_names_its_sign_in_and_a_bearer_names_its_device() {
    let (db, st) = state().await;
    add_member(&db, LOCAL, "user", "local").await;
    let session = cookie_session(LOCAL, AuthMode::Local, Role::User);
    let sign_in = || {
        let token = session::mint(&st.session_key, &session, unix_now());
        let mut h = HeaderMap::new();
        h.insert(
            header::COOKIE,
            format!("eex.session={token}").parse().unwrap(),
        );
        h
    };
    let (laptop, desktop) = (sign_in(), sign_in());
    let who = async |h: &HeaderMap| authenticate(&st, h).await.unwrap();
    let (a, b) = (who(&laptop).await, who(&desktop).await);
    assert_eq!(
        (&a.session.sub, &b.session.sub),
        (&session.sub, &session.sub)
    );
    assert!(a.device.is_none() && b.device.is_none());
    assert!(a.login_id.is_some() && a.login_id != b.login_id);
    assert_eq!(who(&laptop).await.login_id, a.login_id, "the same browser");

    let (token, claims) = device(&st, LOCAL, AuthMode::Local, "Apple TV").await;
    let tv = who(&with_bearer(&token)).await;
    assert_eq!(tv.device, Some(claims));
    assert_eq!(tv.login_id, None);
}

// ── sessionGate: the plex.tv token check ──

const PLEX_SUB: &str = "plex:42";
const HOME: &str = "home-machine-id";
const TOKEN: &str = "token-xyz";

struct Gate {
    db: crate::testutil::TestDb,
    st: AuthState,
    f: Fake,
}

/// A plex.tv fake, a user member PLEX_SUB, and `env` (PLEX_SERVER_ID unless
/// the caller passes its own).
async fn gate_with(env: &[(&str, &str)]) -> Gate {
    let f = fake().await;
    let db = crate::testutil::pool().await;
    let mut st = AuthState::new((*db).clone(), f.config(env));
    st.plex = Arc::new(f.plex());
    add_member(&db, PLEX_SUB, "user", "plex").await;
    Gate { db, st, f }
}

async fn gate() -> Gate {
    gate_with(&[("PLEX_SERVER_ID", HOME)]).await
}

fn home_share(server: &str) -> Value {
    json!([{ "name": "Home", "clientIdentifier": server, "owned": true, "home": false, "provides": "server" }])
}

fn plex_session(token: Option<&str>, role: Role) -> Session {
    Session {
        plex_auth_token: token.map(String::from),
        ..cookie_session(PLEX_SUB, AuthMode::Plex, role)
    }
}

impl Gate {
    fn resources(&self, status: u16, body: Value) {
        self.f.stub(
            "/api/v2/resources",
            status,
            &body.to_string(),
            &[("content-type", "application/json")],
        );
    }

    fn probes(&self) -> usize {
        self.f
            .calls()
            .iter()
            .filter(|c| c.contains("/resources"))
            .count()
    }

    async fn reconcile(&self, token: Option<&str>) -> Option<Session> {
        reconcile_cookie(&self.st, plex_session(token, Role::User))
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn a_revoked_plex_token_signs_out_and_cascades_plex_auth_revoked() {
    for status in [401, 403] {
        // A configured admin is signed out too: the token itself is dead.
        let g = gate_with(&[("PLEX_SERVER_ID", HOME), ("ADMIN_SUBS", PLEX_SUB)]).await;
        let (_, d) = device(&g.st, PLEX_SUB, AuthMode::Plex, "TV").await;
        g.resources(status, json!({}));
        assert_eq!(g.reconcile(Some(TOKEN)).await, None, "{status}");
        assert_eq!(
            revocations(&g.db).await,
            [(d.jti.clone(), "plex_auth_revoked".into())]
        );
        // Over HTTP: access_revoked, which clears the cookie.
        let cookie = format!(
            "eex.session={}",
            session::mint(
                &g.st.session_key,
                &plex_session(Some(TOKEN), Role::User),
                g.st.now()
            )
        );
        let mut h = HeaderMap::new();
        h.insert(header::COOKIE, cookie.parse().unwrap());
        assert_eq!(
            authenticate(&g.st, &h).await.err(),
            Some(Rejection::AccessRevoked)
        );
    }
}

#[tokio::test]
async fn the_allowlist_denies_before_plex_is_asked() {
    let g = gate().await;
    g.resources(200, home_share(HOME));
    set_revoked(&g.db, PLEX_SUB).await;
    assert_eq!(g.reconcile(Some(TOKEN)).await, None);
    let stranger = Session {
        sub: "plex:77".into(),
        ..plex_session(Some(TOKEN), Role::User)
    };
    assert_eq!(reconcile_cookie(&g.st, stranger).await.unwrap(), None);
    assert_eq!(g.probes(), 0);
}

#[tokio::test]
async fn a_plex_member_passes_and_does_not_cascade() {
    let g = gate().await;
    device(&g.st, PLEX_SUB, AuthMode::Plex, "TV").await;
    g.resources(200, home_share(HOME));
    let s = g.reconcile(Some(TOKEN)).await.unwrap();
    assert_eq!((s.sub.as_str(), s.role), (PLEX_SUB, Role::User));
    assert_eq!(g.probes(), 1);
    assert_eq!(g.f.call(0).headers["x-plex-token"].to_str().unwrap(), TOKEN);
    assert!(revocations(&g.db).await.is_empty());
}

#[tokio::test]
async fn a_plex_not_member_stays_signed_in_and_waits_out_the_ttl() {
    let g = gate().await;
    device(&g.st, PLEX_SUB, AuthMode::Plex, "TV").await;
    g.resources(200, json!([]));
    assert!(g.reconcile(Some(TOKEN)).await.is_some());
    assert!(g.reconcile(Some(TOKEN)).await.is_some());
    assert_eq!(g.probes(), 1);
    // Another server's share is not ours either (a new token re-checks).
    g.resources(200, home_share("someone-else"));
    assert!(g.reconcile(Some("other-token")).await.is_some());
    assert_eq!(g.probes(), 2);
    assert!(revocations(&g.db).await.is_empty());
}

/// Review finding: an invited Plex user (no share on PLEX_SERVER_ID) once
/// re-probed plex.tv on every request after /plex/check's prime expired.
#[tokio::test]
async fn an_invited_plex_user_past_the_prime_makes_one_probe_per_ttl() {
    let mut g = gate().await;
    let t0 = chrono::Utc::now().timestamp();
    g.st.plex_gate.prime(PLEX_SUB, TOKEN, HOME, t0);
    g.st.fixed_now = Some(t0 + GATE_TTL_SECS);
    g.resources(200, json!([]));
    for _ in 0..10 {
        assert!(g.reconcile(Some(TOKEN)).await.is_some());
    }
    assert_eq!(g.probes(), 1);
}

#[tokio::test]
async fn a_burst_of_parallel_requests_shares_one_probe() {
    let g = gate().await;
    g.resources(200, json!([]));
    let mut set = tokio::task::JoinSet::new();
    for _ in 0..10 {
        let st = g.st.clone();
        set.spawn(async move {
            reconcile_cookie(&st, plex_session(Some(TOKEN), Role::User))
                .await
                .unwrap()
        });
    }
    while let Some(r) = set.join_next().await {
        assert!(r.unwrap().is_some());
    }
    assert_eq!(g.probes(), 1);
}

/// Review finding: one process-wide probe lock queued every member's stale
/// probe behind every other's, so with plex.tv hanging the fourth member
/// waited 4 x GATE_TIMEOUT. Each waits at most one timeout, as in TS.
#[tokio::test]
async fn a_hung_plex_tv_stalls_each_member_for_one_timeout_not_the_queue() {
    let mut g = gate().await;
    // Accepts connections (the kernel backlog) and never answers.
    let hung = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    g.st.plex = Arc::new(crate::plex::Plex::at(&format!(
        "http://{}",
        hung.local_addr().unwrap()
    )));
    let mut set = tokio::task::JoinSet::new();
    for i in 0..4 {
        let sub = format!("plex:{}", 100 + i);
        add_member(&g.db, &sub, "user", "plex").await;
        let st = g.st.clone();
        set.spawn(async move {
            let start = std::time::Instant::now();
            let s = Session {
                sub,
                ..plex_session(Some(&format!("token-{i}")), Role::User)
            };
            let r = reconcile_cookie(&st, s).await.unwrap();
            (r.is_some(), start.elapsed())
        });
    }
    while let Some(r) = set.join_next().await {
        let (signed_in, waited) = r.unwrap();
        assert!(signed_in);
        assert!(waited < GATE_TIMEOUT + Duration::from_secs(2), "{waited:?}");
    }
    drop(hung);
}

#[tokio::test]
async fn a_plex_outage_fails_open_and_waits_out_the_ttl() {
    capture_logs();
    let mut g = gate().await;
    device(&g.st, PLEX_SUB, AuthMode::Plex, "TV").await;
    g.resources(503, json!({}));
    assert!(g.reconcile(Some(TOKEN)).await.is_some());
    assert!(g.reconcile(Some(TOKEN)).await.is_some());
    assert_eq!(g.probes(), 1);
    assert!(logs().contains("status=503"), "{}", logs());

    // Connection refused, with a new token so the cache does not answer.
    g.st.plex = Arc::new(crate::plex::Plex::at(&crate::testutil::dead_url().await));
    assert!(g.reconcile(Some("other-token")).await.is_some());
    assert!(revocations(&g.db).await.is_empty());
    assert!(!logs().contains(TOKEN) && !logs().contains(PLEX_SUB));
}

#[tokio::test]
async fn plex_is_never_asked_without_a_token_a_server_id_or_a_plex_cookie() {
    let g = gate().await;
    g.resources(401, json!({}));
    // No token: an owner-added member who never signed in with Plex.
    assert!(g.reconcile(None).await.is_some());
    // An apple member, even one carrying a stray token.
    add_member(&g.db, MEMBER, "user", "apple").await;
    let apple = Session {
        plex_auth_token: Some(TOKEN.into()),
        ..cookie_session(MEMBER, AuthMode::Apple, Role::User)
    };
    assert!(reconcile_cookie(&g.st, apple).await.unwrap().is_some());
    // A Plex device's Bearer.
    let (token, _) = device(&g.st, PLEX_SUB, AuthMode::Plex, "TV").await;
    assert!(authenticate(&g.st, &with_bearer(&token)).await.is_ok());
    assert_eq!(g.probes(), 0);

    // No PLEX_SERVER_ID: no gate.
    let g = gate_with(&[]).await;
    g.resources(401, json!({}));
    assert!(g.reconcile(Some(TOKEN)).await.is_some());
    assert_eq!(g.probes(), 0);
}

#[tokio::test]
async fn one_probe_per_sub_per_15_minutes() {
    let mut g = gate().await;
    let t0 = chrono::Utc::now().timestamp();
    g.st.fixed_now = Some(t0);
    g.resources(200, home_share(HOME));
    for _ in 0..3 {
        assert!(g.reconcile(Some(TOKEN)).await.is_some());
    }
    assert_eq!(g.probes(), 1);
    g.st.fixed_now = Some(t0 + 899);
    assert!(g.reconcile(Some(TOKEN)).await.is_some());
    assert_eq!(g.probes(), 1);
    g.st.fixed_now = Some(t0 + 900);
    assert!(g.reconcile(Some(TOKEN)).await.is_some());
    assert_eq!(g.probes(), 2);
}

#[tokio::test]
async fn a_new_token_or_server_id_re_checks() {
    let mut g = gate().await;
    g.resources(200, home_share(HOME));
    g.reconcile(Some(TOKEN)).await.unwrap();
    // A second sign-in's token for the same sub is not vouched for by the first.
    g.reconcile(Some("token-two")).await.unwrap();
    assert_eq!(g.probes(), 2);
    g.reconcile(Some("token-two")).await.unwrap();
    assert_eq!(g.probes(), 2);
    // PLEX_SERVER_ID moved to another server.
    g.st.config = Arc::new(g.f.config(&[("PLEX_SERVER_ID", "new-home")]));
    g.resources(200, home_share("new-home"));
    g.reconcile(Some("token-two")).await.unwrap();
    assert_eq!(g.probes(), 3);
}

#[tokio::test]
async fn a_primed_sub_skips_plex_but_its_role_is_still_recomputed() {
    let g = gate().await;
    g.resources(401, json!({}));
    g.st.plex_gate.prime(PLEX_SUB, TOKEN, HOME, g.st.now());
    // The cookie claims admin; the members row says user.
    let s = reconcile_cookie(&g.st, plex_session(Some(TOKEN), Role::Admin))
        .await
        .unwrap();
    assert_eq!(s.map(|s| s.role), Some(Role::User));
    assert_eq!(g.probes(), 0);
}

#[test]
fn the_gate_holds_1000_subs_and_evicts_the_oldest_write() {
    let gate = PlexGate::default();
    let sub = |i: usize| format!("plex:{i}");
    for i in 0..1000 {
        gate.prime(&sub(i), TOKEN, HOME, 0);
    }
    // Rewriting sub 0 makes sub 1 the oldest.
    gate.prime(&sub(0), TOKEN, HOME, 0);
    gate.prime(&sub(1000), TOKEN, HOME, 0);
    let fresh = |i: usize| gate.fresh(&sub(i), &fingerprint(TOKEN), HOME, 0);
    assert!(fresh(0) && fresh(2) && fresh(1000));
    assert!(!fresh(1));
    assert_eq!(gate.entries.lock().unwrap().1.len(), 1000);
}

#[test]
fn the_fingerprint_is_node_sha256_base64url() {
    // node -e "...createHash('sha256').update('token-xyz').digest('base64url')"
    assert_eq!(
        fingerprint(TOKEN),
        "D1UzO6-r95d0MAsZZWIq-yPNQJUmqAsbfOJT99GyQMc"
    );
}
