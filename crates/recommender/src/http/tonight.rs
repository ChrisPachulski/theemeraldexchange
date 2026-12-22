//! POST /tonight: rank the owned, unwatched titles the gateway sends for the
//! members in the room (`recipes::tonight`). POST /tonight/watched: the
//! gateway's backfill of watch history as `watched` feedback.

use std::time::Instant;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use axum::{Json, Router};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::validate::Body;
use super::{ApiError, AppState, authoritative_sub, gate};
use crate::config::PrincipalMode;
use crate::db::utc_now_iso;
use crate::recipes::tonight::{self, Kind};

/// Watch rows one backfill call may carry.
pub const BACKFILL_MAX: usize = 500;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/tonight", post(rank))
        .route("/tonight/watched", post(watched))
}

fn invalid(msg: impl std::fmt::Display) -> ApiError {
    ApiError::Invalid(vec![json!({
        "type": "value_error",
        "loc": ["body"],
        "msg": msg.to_string(),
    })])
}

fn parse<T: DeserializeOwned>(body: Body) -> Result<T, ApiError> {
    match body {
        Body::Json(v) => serde_json::from_value(v).map_err(invalid),
        Body::Missing | Body::Raw(_) => Err(invalid("a JSON body is required")),
    }
}

async fn rank(
    State(st): State<AppState>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Json<Value>, ApiError> {
    let (body, principal) = gate(&st, &headers, &bytes)?;
    let req: tonight::Request = parse(body)?;
    req.check().map_err(invalid)?;
    // A room is readable only by someone in it.
    if let Some(p) = &principal
        && st.config.principal_mode == PrincipalMode::Enforce
        && !req.members.contains(&p.sub)
    {
        return Err(ApiError::Detail(
            StatusCode::FORBIDDEN,
            "verified internal-principal is not in the room".into(),
        ));
    }
    let t0 = Instant::now();
    // Detached: a first call builds the catalog and fits each member's model,
    // which can outlast the gateway's patience. The work then still finishes
    // and the next call is warm.
    let (pool, caches) = (st.pool.clone(), st.caches.clone());
    let ranked = tokio::spawn(async move { tonight::rank(&pool, &caches, req).await })
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))??;
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let mut diag = ranked.diag;
    diag["elapsed_ms"] = json!((elapsed_ms * 10.0).round() / 10.0);
    Ok(Json(json!({
        "items": ranked.items,
        "recipe": "tonight",
        "diag": diag,
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WatchedItem {
    kind: Kind,
    tmdb_id: i64,
    /// When it was watched (RFC 3339); now when absent.
    #[serde(default)]
    ts: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WatchedBatch {
    sub: String,
    items: Vec<WatchedItem>,
}

/// Record titles a member finished some time ago. Unlike a live
/// `/events/feedback` watched event this never clears a dislike or a veto
/// (the member may have judged the title after watching it): such a title is
/// skipped, and a title already marked watched keeps its first timestamp.
async fn watched(
    State(st): State<AppState>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Json<Value>, ApiError> {
    let (body, principal) = gate(&st, &headers, &bytes)?;
    let batch: WatchedBatch = parse(body)?;
    if emerald_contracts::sub::parse_sub(&batch.sub).is_err() {
        return Err(invalid("sub is not a member sub"));
    }
    if batch.items.len() > BACKFILL_MAX {
        return Err(invalid(format!("at most {BACKFILL_MAX} items")));
    }
    let now = utc_now_iso();
    let mut rows = Vec::with_capacity(batch.items.len());
    for it in &batch.items {
        if it.tmdb_id <= 0 {
            return Err(invalid("tmdb_id must be positive"));
        }
        let ts = match &it.ts {
            None => now.clone(),
            Some(ts) => chrono::DateTime::parse_from_rfc3339(ts)
                .map_err(|_| invalid("ts must be RFC 3339"))?
                .with_timezone(&chrono::Utc)
                // The column's format (db::utc_now_iso), so text order is time order.
                .format("%Y-%m-%dT%H:%M:%S%.6f+00:00")
                .to_string(),
        };
        rows.push((it.kind.as_str(), it.tmdb_id, ts));
    }
    let sub = authoritative_sub(&st.config, principal.as_ref(), &batch.sub)?;
    let pool = st.pool.clone();
    // Detached, as the event writers are: a caller that hangs up cannot
    // cancel half a batch.
    let inserted = tokio::spawn(async move {
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        let mut inserted = 0u64;
        for (kind, tmdb_id, ts) in rows {
            inserted += sqlx::query(
                "INSERT INTO user_feedback(sub, kind, tmdb_id, signal, ts)
                 SELECT ?1, ?2, ?3, 'watched', ?4
                 WHERE NOT EXISTS (
                   SELECT 1 FROM user_feedback
                   WHERE sub = ?1 AND kind = ?2 AND tmdb_id = ?3
                     AND signal IN ('dislike', 'reject'))
                 ON CONFLICT(sub, kind, tmdb_id, signal) DO NOTHING",
            )
            .bind(&sub)
            .bind(kind)
            .bind(tmdb_id)
            .bind(ts)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        }
        tx.commit().await?;
        Ok::<_, sqlx::Error>(inserted)
    })
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))??;
    Ok(Json(json!({ "ok": true, "inserted": inserted })))
}

#[cfg(test)]
mod tests;
