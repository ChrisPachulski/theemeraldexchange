//! POST /score: load the sub's context, pick the model_config (cold start for
//! a thin household), run the recipe and return its top n with a diag block.
//!
//! Every response mints an impression id, carried by each item, that the
//! gateway logs with the picks it serves and the client sends back with what
//! the household does next. When a challenger model_config is flagged the
//! strip is a team-draft interleave of the active config (arm "a") and the
//! challenger (arm "b"); each item then names its arm and model_version.

use std::time::Instant;

use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use serde_json::{Map, Value, json};

use super::{ApiError, AppState, authoritative_sub, gate, validate};
use crate::context::{
    ModelConfig, UserContext, get_challenger_model_config, is_cold_start, load_user_context,
    select_model_config_for_context,
};
use crate::interleave::{self, Arm};
use crate::recipes::{self, ScoredItem};

/// 128 random bits as 32 lowercase hex digits (validate::is_impression_id).
pub fn new_impression_id() -> String {
    format!("{:032x}", rand::random::<u128>())
}

/// The challenger's ranking for arm "b", or None to serve the active config
/// alone: no challenger flagged, a cold-start household (both arms would be
/// the popularity recipe), or a challenger that fails to score (logged, never
/// the caller's problem).
async fn challenger_ranking(
    st: &AppState,
    ctx: &UserContext,
    n: usize,
) -> Option<(ModelConfig, Vec<ScoredItem>)> {
    if is_cold_start(&st.config, ctx) {
        return None;
    }
    let cfg = match get_challenger_model_config(&st.pool).await {
        Ok(cfg) => cfg?,
        Err(e) => {
            tracing::warn!("challenger model_config lookup failed: {e}; not interleaving");
            return None;
        }
    };
    match recipes::score(&cfg.1, &st.pool, &st.caches, ctx, n, &cfg.2).await {
        Ok(Some(mut result)) => {
            result.items.truncate(n);
            Some((cfg, result.items))
        }
        Ok(None) => None,
        Err(e) => {
            tracing::warn!(
                "challenger {} failed to score: {e}; not interleaving",
                cfg.0
            );
            None
        }
    }
}

fn item_json(item: &ScoredItem, impression_id: &str) -> Value {
    let mut v = serde_json::to_value(item).expect("a scored item serializes");
    v["impression_id"] = impression_id.into();
    v
}

pub async fn score(
    State(st): State<AppState>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Json<Value>, ApiError> {
    let (body, principal) = gate(&st, &headers, &bytes)?;
    let mut req = validate::score(&body).map_err(ApiError::Invalid)?;
    let t0 = Instant::now();
    // Per-user reads are as spoofable as writes: bind the verified principal.
    req.sub = authoritative_sub(&st.config, principal.as_ref(), &req.sub)?;
    if let validate::Body::Json(raw) = &body {
        // The tuner's copy of the lists; never on the request's clock.
        let lists = crate::household::Lists::from_score(&req.sub, req.kind, raw);
        let pool = st.pool.clone();
        tokio::spawn(async move {
            if let Err(e) = lists.remember(&pool).await {
                tracing::warn!("household lists not kept for the tuner: {e}");
            }
        });
    }
    let ctx = load_user_context(&st.pool, &req, true).await?;
    let (model_version, recipe, params) =
        select_model_config_for_context(&st.pool, &st.config, &ctx, None).await?;
    let n = req.n as usize;
    let Some(mut result) = recipes::score(&recipe, &st.pool, &st.caches, &ctx, n, &params).await?
    else {
        // Python str(KeyError(...)) keeps the quotes.
        return Err(ApiError::Detail(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("'unknown recipe: {recipe}'"),
        ));
    };
    result.items.truncate(n);

    let impression_id = new_impression_id();
    let mut interleaved = None;
    let items: Vec<Value> = match challenger_ranking(&st, &ctx, n).await {
        None => result
            .items
            .iter()
            .map(|it| item_json(it, &impression_id))
            .collect(),
        Some(((b_version, b_recipe, _), b_items)) => {
            let seed = interleave::seed_of(&impression_id);
            let drafted = interleave::team_draft(result.items, b_items, |it| it.tmdb_id, n, seed);
            let count = |arm| drafted.iter().filter(|(a, _)| *a == arm).count();
            interleaved = Some(json!({
                "challenger_version": b_version,
                "challenger_recipe": b_recipe,
                "a": count(Arm::A),
                "b": count(Arm::B),
            }));
            drafted
                .iter()
                .map(|(arm, it)| {
                    let mut v = item_json(it, &impression_id);
                    v["arm"] = arm.as_str().into();
                    v["model_version"] = match arm {
                        Arm::A => model_version.as_str().into(),
                        Arm::B => b_version.as_str().into(),
                    };
                    v
                })
                .collect()
        }
    };

    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let mut diag = Map::new();
    diag.insert(
        "elapsed_ms".into(),
        json!((elapsed_ms * 10.0).round() / 10.0),
    );
    diag.insert("user".into(), ctx.diag.clone());
    diag.extend(result.diag);
    if let Some(i) = interleaved {
        diag.insert("interleave".into(), i);
    }
    Ok(Json(json!({
        "items": items,
        "impression_id": impression_id,
        "model_version": model_version,
        "recipe": recipe,
        "diag": diag,
    })))
}
