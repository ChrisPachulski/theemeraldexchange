//! The owner claim's contract: only the code on the box claims, guessing is
//! locked out, the code expires and rotates, a race yields one owner, a
//! claimed server stays claimed across restarts, and ADMIN_SUBS wins.

use serde_json::json;

use super::*;
use crate::testutil::*;

async fn count(pool: &SqlitePool, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

async fn status_of(app: &axum::Router) -> serde_json::Value {
    let r = request_json(app, "GET", "/api/setup/status", None).await;
    assert_eq!(r.status, 200);
    r.body
}

/// A well-formed code that is not `code`.
fn other_than(code: &str) -> String {
    if code == "0000-0000" {
        "1111-1111".into()
    } else {
        "0000-0000".into()
    }
}

#[tokio::test]
async fn an_unclaimed_boot_publishes_a_private_code_and_stores_only_its_hash() {
    capture_logs();
    let i = unclaimed().await;
    let code = i.code();
    assert_eq!(code.len(), 9);
    assert!(
        code.bytes().enumerate().all(|(n, b)| if n == 4 {
            b == b'-'
        } else {
            ALPHABET.contains(&b)
        }),
        "{code}"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(code_path(&i.st.config))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    // Neither the database nor the tracing stream (telemetry) holds the code.
    let stored: Vec<String> = sqlx::query_scalar("SELECT value FROM server_state")
        .fetch_all(&i.st.pool)
        .await
        .unwrap();
    let bare = code.replace('-', "");
    assert!(
        stored
            .iter()
            .all(|v| !v.contains(&bare) && !v.contains(&code))
    );
    assert!(stored.contains(&hex(&hash_code(&bare))));
    assert!(!logs().contains(&code) && !logs().contains(&bare));

    assert_eq!(
        status_of(&i.app()).await,
        json!({ "claimed": false, "local": false })
    );
    assert!(!is_claimed(&i.st).await.unwrap());
}

#[tokio::test]
async fn the_right_code_makes_the_owner_and_a_wrong_one_makes_nothing() {
    let i = unclaimed().await;
    let app = i.app();
    let code = i.code();

    let wrong = post_claim(&app, &other_than(&code), "Robin").await;
    assert_eq!(wrong.status, 403);
    assert_eq!(wrong.body, json!({ "error": "invalid_code" }));
    assert!(wrong.cookie.is_none());
    assert_eq!(count(&i.st.pool, "SELECT COUNT(*) FROM members").await, 0);
    assert_eq!(
        count(&i.st.pool, "SELECT COUNT(*) FROM local_accounts").await,
        0
    );

    let ok = post_claim(&app, &code, " Robin ").await;
    assert_eq!(ok.status, 200, "{}", ok.body);
    assert_eq!(ok.body["status"], "authorized");
    assert_eq!(ok.body["user"]["role"], "admin");
    assert_eq!(ok.body["user"]["username"], "Robin");
    let session = session_of(&i.st, &ok);
    assert!(session.sub.starts_with("local:") && crate::valid_sub(&session.sub));
    assert_eq!(session.role, Role::Admin);
    assert_eq!(session.auth_mode, AuthMode::Local);

    let member = crate::members::is_member(&i.st.pool, &session.sub)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(member.role, Role::Admin);
    assert_eq!(member.auth_mode, "local");
    assert_eq!(member.invited_by, None);
    let (username, hash): (String, String) =
        sqlx::query_as("SELECT username, password_hash FROM local_accounts WHERE sub = ?")
            .bind(&session.sub)
            .fetch_one(&i.st.pool)
            .await
            .unwrap();
    assert_eq!(username, "robin");
    assert!(hash.starts_with("$argon2id$") && !hash.contains(OWNER_PASSWORD));

    // The code is spent: its file and its state are gone.
    assert!(!code_path(&i.st.config).exists());
    assert_eq!(
        count(
            &i.st.pool,
            "SELECT COUNT(*) FROM server_state WHERE key LIKE 'claim_%'"
        )
        .await,
        0
    );
    assert_eq!(
        status_of(&app).await,
        json!({ "claimed": true, "local": true })
    );
}

#[tokio::test]
async fn a_typed_code_may_drop_the_hyphen_change_case_and_carry_spaces() {
    let i = unclaimed().await;
    let typed = format!(" {} ", i.code().replace('-', " ").to_lowercase());
    assert_eq!(post_claim(&i.app(), &typed, "robin").await.status, 200);
    assert_eq!(normalize_code("oil1-o0lI"), "0111-0011".replace('-', ""));
}

#[tokio::test]
async fn a_malformed_request_is_a_400_and_never_spends_a_guess() {
    let i = unclaimed().await;
    let app = i.app();
    let code = i.code();
    let post = |body| request_json(&app, "POST", "/api/setup/claim", Some(body));
    for _ in 0..MAX_FAILURES + 2 {
        let r = post(json!({ "code": code, "username": "x", "password": OWNER_PASSWORD })).await;
        assert_eq!(
            (r.status, &r.body),
            (400, &json!({ "error": "invalid_username" }))
        );
        let r = post(json!({ "code": code, "username": "robin", "password": "short" })).await;
        assert_eq!(
            (r.status, &r.body),
            (400, &json!({ "error": "weak_password" }))
        );
        let r = post(json!({ "username": "robin", "password": OWNER_PASSWORD })).await;
        assert_eq!(
            (r.status, &r.body),
            (400, &json!({ "error": "invalid_request" }))
        );
    }
    // Same answers for a wrong code: the shape checks are no code oracle.
    let r = post(json!({ "code": other_than(&code), "username": "x", "password": "p" })).await;
    assert_eq!(r.status, 400);
    assert_eq!(i.code(), code);
    assert_eq!(post_claim(&app, &code, "robin").await.status, 200);
}

#[tokio::test]
async fn five_wrong_guesses_replace_the_code_and_lock_claiming() {
    let mut i = unclaimed().await;
    let t0 = 1_800_000_000;
    i.st.fixed_now = Some(t0);
    // Re-mint under the pinned clock.
    sqlx::query("DELETE FROM server_state WHERE key LIKE 'claim_%'")
        .execute(&i.st.pool)
        .await
        .unwrap();
    status_of(&i.app()).await;
    let first = i.code();
    let app = i.app();

    for n in 1..=MAX_FAILURES {
        let r = post_claim(&app, &other_than(&first), "mallory").await;
        assert_eq!(r.status, 403, "guess {n}");
        // The code survives until the last allowed guess.
        assert_eq!(i.code() == first, n < MAX_FAILURES, "guess {n}");
    }
    let second = i.code();
    assert_ne!(second, first);

    // Locked: the old code, the new code and a wrong one all get the same 429.
    for code in [&first, &second, &other_than(&second)] {
        let r = post_claim(&app, code, "mallory").await;
        assert_eq!(r.status, 429);
        assert_eq!(r.body, json!({ "error": "claim_locked" }));
        assert_eq!(r.retry_after.as_deref(), Some("600"));
    }
    assert_eq!(count(&i.st.pool, "SELECT COUNT(*) FROM members").await, 0);
    // Locked attempts neither extend the lock nor touch the code.
    assert_eq!(i.code(), second);

    i.st.fixed_now = Some(t0 + LOCKOUT_SECS - 1);
    assert_eq!(post_claim(&i.app(), &second, "robin").await.status, 429);
    i.st.fixed_now = Some(t0 + LOCKOUT_SECS);
    let app = i.app();
    // The guessed-against code is dead for good; the replacement works.
    assert_eq!(post_claim(&app, &first, "mallory").await.status, 403);
    let ok = post_claim(&app, &second, "robin").await;
    assert_eq!(ok.status, 200, "{}", ok.body);
}

#[tokio::test]
async fn an_expired_code_is_refused_and_replaced() {
    let mut i = unclaimed().await;
    let first = i.code();
    let booted = chrono::Utc::now().timestamp();

    i.st.fixed_now = Some(booted + CODE_TTL_SECS + 5);
    let app = i.app();
    let r = post_claim(&app, &first, "robin").await;
    assert_eq!(r.status, 403);
    assert_eq!(r.body, json!({ "error": "code_expired" }));
    assert_eq!(count(&i.st.pool, "SELECT COUNT(*) FROM members").await, 0);
    let second = i.code();
    assert_ne!(second, first);
    // Expiry is not a guess, and the old code stays dead.
    assert_eq!(post_claim(&app, &first, "robin").await.status, 403);
    assert_eq!(post_claim(&app, &second, "robin").await.status, 200);
}

#[tokio::test]
async fn the_status_probe_replaces_an_expired_code_before_anyone_types_it() {
    let mut i = unclaimed().await;
    let first = i.code();
    status_of(&i.app()).await;
    assert_eq!(i.code(), first);
    i.st.fixed_now = Some(chrono::Utc::now().timestamp() + CODE_TTL_SECS + 5);
    status_of(&i.app()).await;
    assert_ne!(i.code(), first);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn racing_claimers_with_the_right_code_yield_exactly_one_owner() {
    let i = unclaimed().await;
    let code = i.code();
    let mut tasks = Vec::new();
    for n in 0..6 {
        let (app, code) = (i.app(), code.clone());
        tasks.push(tokio::spawn(async move {
            post_claim(&app, &code, &format!("claimer{n}")).await
        }));
    }
    let mut statuses = Vec::new();
    let mut winner = None;
    for t in tasks {
        let r = t.await.unwrap();
        if r.status == 200 {
            winner = Some(session_of(&i.st, &r).sub);
        } else {
            assert_eq!(r.body, json!({ "error": "already_claimed" }));
            assert!(r.cookie.is_none());
        }
        statuses.push(r.status);
    }
    statuses.sort_unstable();
    assert_eq!(statuses, [200, 410, 410, 410, 410, 410]);
    assert_eq!(count(&i.st.pool, "SELECT COUNT(*) FROM members").await, 1);
    assert_eq!(
        count(&i.st.pool, "SELECT COUNT(*) FROM local_accounts").await,
        1
    );
    let marker: String =
        sqlx::query_scalar("SELECT value FROM server_state WHERE key = 'owner_claimed_by'")
            .fetch_one(&i.st.pool)
            .await
            .unwrap();
    assert_eq!(Some(marker), winner);
}

#[tokio::test]
async fn a_claimed_server_never_claims_again_even_after_a_restart() {
    let i = unclaimed().await;
    let code = i.code();
    assert_eq!(post_claim(&i.app(), &code, "robin").await.status, 200);

    // Replay with the spent code, and a fresh guess: both gone.
    for c in [code.clone(), other_than(&code)] {
        let r = post_claim(&i.app(), &c, "mallory").await;
        assert_eq!(r.status, 410);
        assert_eq!(r.body, json!({ "error": "already_claimed" }));
    }

    // Restart: the boot hook mints nothing and the endpoint is still dead.
    let st = i.restart().await;
    assert!(boot(&st.pool, &st.config).await.unwrap());
    assert!(!code_path(&st.config).exists());
    assert!(is_claimed(&st).await.unwrap());
    let app = crate::router(st.clone());
    assert_eq!(post_claim(&app, &code, "mallory").await.status, 410);
    assert_eq!(count(&st.pool, "SELECT COUNT(*) FROM members").await, 1);

    // Even with the owner's row revoked and the marker's cache cold, a server
    // that had an owner is not up for grabs.
    sqlx::query("UPDATE members SET revoked_at = ?")
        .bind(now_iso())
        .execute(&st.pool)
        .await
        .unwrap();
    let st = i.restart().await;
    assert!(boot(&st.pool, &st.config).await.unwrap());
    assert_eq!(
        post_claim(&crate::router(st), &code, "mallory")
            .await
            .status,
        410
    );
}

#[tokio::test]
async fn an_unclaimed_restart_rotates_the_code_and_clears_the_lock() {
    let i = unclaimed().await;
    let first = i.code();
    for _ in 0..MAX_FAILURES {
        post_claim(&i.app(), &other_than(&first), "mallory").await;
    }
    assert_eq!(post_claim(&i.app(), &i.code(), "robin").await.status, 429);

    let st = i.restart().await;
    assert!(!boot(&st.pool, &st.config).await.unwrap());
    let fresh = i.code();
    assert_ne!(fresh, first);
    let app = crate::router(st);
    assert_eq!(post_claim(&app, &first, "mallory").await.status, 403);
    assert_eq!(post_claim(&app, &fresh, "robin").await.status, 200);
}

#[tokio::test]
async fn admin_subs_means_claimed_and_no_claim_surface() {
    // The goldens' config lists owners in ADMIN_SUBS: the existing deployment.
    let i = install(&[]).await;
    assert!(!i.st.config.admin_subs.is_empty());
    assert!(boot(&i.st.pool, &i.st.config).await.unwrap());
    assert!(!code_path(&i.st.config).exists());
    assert_eq!(
        count(
            &i.st.pool,
            "SELECT COUNT(*) FROM server_state WHERE key LIKE 'claim_%'"
        )
        .await,
        0
    );
    let app = i.app();
    assert_eq!(status_of(&app).await["claimed"], true);
    let r = post_claim(&app, "0000-0000", "mallory").await;
    assert_eq!(r.status, 410);
    assert_eq!(count(&i.st.pool, "SELECT COUNT(*) FROM members").await, 0);
    assert_eq!(
        count(&i.st.pool, "SELECT COUNT(*) FROM local_accounts").await,
        0
    );
}

/// A household that ever let anyone in has an owner, whatever its settings say
/// today: an update that loses ADMIN_SUBS must not lock everyone out and offer
/// the server to whoever reads the console.
#[tokio::test]
async fn anyone_ever_let_in_means_claimed() {
    for seed in ["user", "admin", "revoked", "device", "invite"] {
        let i = install(&[("ADMIN_SUBS", "")]).await;
        assert!(!claimed(&i.st.pool, &[]).await.unwrap());
        match seed {
            "device" => {
                device_token(&i.st, "google:1", "01HABCDEFGHJKMNPQRSTVWXYZ0", "TV").await;
            }
            "invite" => {
                sqlx::query(
                    "INSERT INTO invites (code_hash, issued_by, role, max_uses, used_count, created_at) \
                     VALUES ('h', 'google:9', 'user', 1, 0, ?)",
                )
                .bind(now_iso())
                .execute(&i.st.pool)
                .await
                .unwrap();
            }
            role => {
                let role = if role == "admin" { "admin" } else { "user" };
                add_member(&i.st.pool, "google:1", role, "google").await;
            }
        }
        if seed == "revoked" {
            set_revoked(&i.st.pool, "google:1").await;
        }
        assert!(claimed(&i.st.pool, &[]).await.unwrap(), "{seed}");
        assert!(boot(&i.st.pool, &i.st.config).await.unwrap(), "{seed}");
        assert!(!code_path(&i.st.config).exists(), "{seed}");
        let r = post_claim(&i.app(), "0000-0000", "mallory").await;
        assert_eq!(r.status, 410, "{seed}");
    }
}

/// An owner named only in ADMIN_SUBS leaves no members row, so the boot
/// writes down that there is one.
#[tokio::test]
async fn an_owner_once_named_in_admin_subs_is_remembered_without_it() {
    let i = install(&[]).await;
    assert!(boot(&i.st.pool, &i.st.config).await.unwrap());
    let mut config = (*i.st.config).clone();
    config.admin_subs.clear();
    assert!(boot(&i.st.pool, &config).await.unwrap());
    assert!(!code_path(&config).exists());
    let app = crate::router(crate::AuthState::new(i.st.pool.clone(), config));
    let r = post_claim(&app, "0000-0000", "mallory").await;
    assert_eq!(r.status, 410);
}
