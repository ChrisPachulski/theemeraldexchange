//! Self-service account deletion for the Apple clients (App Store Guideline
//! 5.1.1(v); routes/account.ts, services/memberErasure.ts).
//!
//! `DELETE /api/account/self` revokes MY membership (the authoritative gate)
//! and every invite I issued, and queues cleanup in the same transaction:
//! - 204: revoked, or already revoked (an idempotent replay)
//! - 401: no credential, or an already-revoked one
//! - 409 `last_admin`: I am the only administrator (or an ADMIN_SUBS owner)
//!
//! The subject is always the caller. Cleanup happens after commit, so failed
//! steps are logged and retried without making the client believe it still
//! has access. Keep the revoked member and device audit rows, private media
//! playlists, household collections and all recommender data.

use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::delete;

use crate::AppState;
use crate::routes::err;

pub fn router() -> Router<AppState> {
    Router::new().route("/api/account/self", delete(delete_self))
}

async fn delete_self(
    State(st): State<AppState>,
    auth::RequireAuth(p): auth::RequireAuth,
    headers: HeaderMap,
) -> Response {
    let sub = &p.session.sub;
    let outcome = match auth::revoke_self(
        &st.auth.pool,
        &st.config.auth.admin_subs,
        sub,
        &enabled_steps(&st),
    )
    .await
    {
        Ok(auth::members::SelfRevocation::LastAdmin) => {
            return err(StatusCode::CONFLICT, "last_admin");
        }
        Ok(auth::members::SelfRevocation::Revoked) => "revoked",
        Ok(auth::members::SelfRevocation::AlreadyRevoked) => "already_revoked",
        Err(e) => return e.into_response(),
    };
    // Keep working through a client hang-up. A crash leaves unfinished steps
    // in server.db for the next boot.
    let (task_st, task_sub) = (st.clone(), sub.clone());
    let failures = tokio::spawn(async move { erase(&task_st, &task_sub).await })
        .await
        .unwrap_or_else(|e| vec![("erasure".into(), e.to_string())]);
    let request_id = headers
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("unavailable");
    log_failures(&failures, request_id);
    let failed: Vec<_> = failures.iter().map(|(s, _)| s).collect();
    tracing::info!(event = "account", outcome, failed_steps = ?failed, request_id, "account deleted");
    StatusCode::NO_CONTENT.into_response()
}

fn log_failures(failures: &[(String, String)], request_id: &str) {
    for (step, error) in failures {
        tracing::error!(
            event = "account",
            step,
            error,
            request_id,
            "account erasure step failed"
        );
    }
}

/// Snapshot the scope at revocation. Enabling a sidecar later must never
/// extend an old request to data it didn't cover.
fn enabled_steps(st: &AppState) -> Vec<&'static str> {
    let mut steps = vec!["device_tokens"];
    if !st.config.auth.iptv_disabled {
        steps.push("iptv");
    }
    steps.extend([
        "api_key",
        "passkeys",
        "password",
        "policy",
        "feedback",
        "watchlist",
    ]);
    if st.config.use_media_core {
        steps.push("media_watch_state");
    }
    steps
}

async fn erase_step(st: &AppState, sub: &str, step: &str) -> Result<(), String> {
    let pool = &st.auth.pool;
    match step {
        "device_tokens" => {
            auth::device_tokens::cascade_revoke_for_sub(pool, sub, "account_deleted")
                .await
                .map(drop)
                .map_err(|e| e.to_string())
        }
        "api_key" => crate::stores::delete_api_key(pool, sub)
            .await
            .map(drop)
            .map_err(|e| e.to_string()),
        "passkeys" => sqlx::query("DELETE FROM webauthn_credentials WHERE sub = ?")
            .bind(sub)
            .execute(pool)
            .await
            .map(drop)
            .map_err(|e| e.to_string()),
        "password" => sqlx::query("DELETE FROM local_accounts WHERE sub = ?")
            .bind(sub)
            .execute(pool)
            .await
            .map(drop)
            .map_err(|e| e.to_string()),
        "policy" => st
            .stores
            .policies
            .remove(sub)
            .await
            .map_err(|e| e.to_string()),
        "feedback" => st
            .stores
            .feedback
            .clear_user(sub)
            .await
            .map_err(|e| e.to_string()),
        "watchlist" => st
            .stores
            .watchlist
            .clear_user(sub)
            .await
            .map_err(|e| e.to_string()),
        // Playlist tokens, favorites and watch history, in one IPTV transaction.
        "iptv" if !st.config.auth.iptv_disabled => {
            let path = format!(
                "/internal/members/{}",
                crate::proxy::encode_uri_component(sub)
            );
            crate::proxy::iptv_internal(
                st,
                Method::DELETE,
                &path,
                sub,
                None,
                Duration::from_secs(10),
            )
            .await
            .map(drop)
        }
        "media_watch_state" if st.config.use_media_core => {
            crate::proxy::media::erase_watch_state(st, sub).await
        }
        // Keep the work when a previously enabled sidecar is offline by config.
        _ => Err("cleanup step disabled or unknown".into()),
    }
}

/// A request and the sweeper can race. Read the queue under the same
/// per-subject lock as invite redemption, then keep it through the last
/// side effect. No SQLite transaction spans an HTTP or file operation.
async fn erase(st: &AppState, sub: &str) -> Vec<(String, String)> {
    let lock = auth::members::account_lock(sub);
    let _held = lock.lock().await;
    if st.config.auth.admin_subs.iter().any(|s| s == sub) {
        return vec![];
    }
    let pool = &st.auth.pool;
    let steps = sqlx::query_as::<_, (String, String)>(
        "SELECT step, revoked_at FROM account_erasure_steps AS work \
         JOIN members USING (sub, revoked_at) WHERE sub = ? ORDER BY work.rowid",
    )
    .bind(sub)
    .fetch_all(pool)
    .await;
    let steps = match steps {
        Ok(steps) => steps,
        Err(e) => return vec![("queue".into(), e.to_string())],
    };
    let mut failures = vec![];
    for (step, revoked_at) in steps {
        if let Err(e) = erase_step(st, sub, &step).await {
            failures.push((step, e));
            continue;
        }
        // Checkpoint each success. A crash before this write can replay
        // this one idempotent action, never one already acknowledged.
        if let Err(e) = sqlx::query(
            "DELETE FROM account_erasure_steps WHERE sub = ? AND revoked_at = ? AND step = ?",
        )
        .bind(sub)
        .bind(revoked_at)
        .bind(&step)
        .execute(pool)
        .await
        {
            failures.push((step, e.to_string()));
        }
    }
    failures
}

async fn retry_pending(st: &AppState) -> Result<(), sqlx::Error> {
    let subjects: Vec<String> =
        sqlx::query_scalar("SELECT DISTINCT sub FROM account_erasure_steps")
            .fetch_all(&st.auth.pool)
            .await?;
    for sub in subjects {
        log_failures(&erase(st, &sub).await, "background");
    }
    Ok(())
}

pub(crate) async fn spawn_retry(st: AppState) -> Result<tokio::task::JoinHandle<()>, sqlx::Error> {
    // An ADMIN_SUBS change re-admits an identity without changing its DB
    // row. Retire any old work before the gateway starts accepting requests.
    for owner in &st.config.auth.admin_subs {
        sqlx::query("DELETE FROM account_erasure_steps WHERE sub = ?")
            .bind(owner)
            .execute(&st.auth.pool)
            .await?;
    }
    Ok(tokio::spawn(async move {
        loop {
            if let Err(e) = retry_pending(&st).await {
                tracing::error!(event = "account", error = %e, "account cleanup sweep failed");
            }
            tokio::time::sleep(Duration::from_secs(5 * 60)).await;
        }
    }))
}

#[cfg(test)]
mod tests;
