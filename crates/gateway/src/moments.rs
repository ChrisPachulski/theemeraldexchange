//! POST /api/search/moments: a remembered line of dialogue, answered with the
//! moments in the household's library where it is said. media-core's index
//! (`media_core::moments`) finds the lines.
//!
//! The client sends `{query}` and nothing else counts. Who is asking and what
//! they may see come from the session and the parental policy: every moment
//! passes the gate its playback grant would ([`crate::parental`]), so under a
//! cap an R-rated or unrated title does not appear, neither its name nor its
//! line, and nothing says that something was left out. media-core itself
//! knows no cap; it answers this route's service principal only.
//!
//! On only with MOMENTS_ENABLED=1 beside media-core. What a member types is
//! never logged.

use std::collections::HashMap;
use std::time::Duration;

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use media_core::rate_limit::RateLimiter;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::AppState;
use crate::parental::{Title, rating_blocked};
use crate::routes::err;

const BODY_LIMIT: usize = 16 * 1024;
/// media-core's own ceiling.
const QUERY_MAX_CHARS: usize = 500;
/// Moments per answer.
const RESULTS: usize = 8;
/// Moments asked for under a cap, so that the ones left out do not leave the
/// answer empty.
const CAPPED_ASK: usize = 60;

pub struct Moments {
    /// Per member: the box asks as people type.
    pub limit: RateLimiter,
    pub timeout: Duration,
}

impl Default for Moments {
    fn default() -> Self {
        Moments {
            limit: RateLimiter::new(60, 60, Duration::from_secs(60)),
            timeout: Duration::from_secs(4),
        }
    }
}

pub fn router() -> Router<AppState> {
    Router::new().route("/api/search/moments", post(search))
}

/// media-core's answer, as far as it is read, and the client's.
#[derive(Deserialize)]
struct Answer {
    moments: Vec<Moment>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all(serialize = "camelCase"))]
struct Moment {
    kind: String,
    id: i64,
    title: String,
    year: Option<i64>,
    season: Option<i64>,
    episode: Option<i64>,
    episode_title: Option<String>,
    line: String,
    start_secs: i64,
    /// `exact`, `close`, or `guess` when nothing better was found.
    fidelity: String,
}

async fn search(
    State(st): State<AppState>,
    auth::RequireAuth(p): auth::RequireAuth,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, Response> {
    if !st.config.moments_enabled() {
        return Err(err(StatusCode::SERVICE_UNAVAILABLE, "moments_disabled"));
    }
    st.moments.limit.check(&format!("sub:{}", p.session.sub))?;
    let raw = auth::json_body(body, BODY_LIMIT).await?;
    let query = raw
        .get("query")
        .and_then(Value::as_str)
        .map(auth::js_trim)
        .filter(|q| !q.is_empty() && q.chars().count() <= QUERY_MAX_CHARS)
        .ok_or_else(|| err(StatusCode::BAD_REQUEST, "invalid_query"))?;

    // Decides only how much to ask for; each moment is gated below.
    let capped = st
        .stores
        .policies
        .cap_blocks_unrated(&p.session)
        .await
        .map_err(IntoResponse::into_response)?;
    let limit = if capped { CAPPED_ASK } else { RESULTS };
    let found = ask(&st, &headers, query, limit).await?;

    let mut allowed: HashMap<(String, i64), bool> = HashMap::new();
    let mut moments = Vec::with_capacity(RESULTS);
    for m in found {
        if moments.len() == RESULTS {
            break;
        }
        let key = (m.kind.clone(), m.id);
        let ok = match allowed.get(&key) {
            Some(ok) => *ok,
            None => {
                // Anything but a film or an episode has no rating to check.
                let ok = match Title::parse(&m.kind) {
                    Some(t @ (Title::Movie | Title::Episode)) => {
                        !rating_blocked(&st, &p.session, t, m.id as f64)
                            .await
                            .map_err(IntoResponse::into_response)?
                    }
                    _ => false,
                };
                allowed.insert(key, ok);
                ok
            }
        };
        if ok {
            moments.push(m);
        }
    }
    Ok(Json(json!({ "moments": moments })).into_response())
}

async fn ask(
    st: &AppState,
    headers: &HeaderMap,
    query: &str,
    limit: usize,
) -> Result<Vec<Moment>, Response> {
    // The words stay out of every line written here.
    let failed = |status: Option<u16>| {
        tracing::warn!(event = "moments", status, "media-core search failed");
        err(StatusCode::BAD_GATEWAY, "moments_unavailable")
    };
    let body = json!({ "query": query, "limit": limit }).to_string();
    let timeout = st.moments.timeout;
    let answer = async {
        let sent = crate::proxy::search_moments(st, headers, body, timeout).await?;
        let Some(res) = sent else {
            return Err(failed(None));
        };
        let status = res.status().as_u16();
        if status != 200 {
            return Err(failed(Some(status)));
        }
        match res.json::<Answer>().await {
            Ok(a) => Ok(a.moments),
            Err(_) => Err(failed(Some(status))),
        }
    };
    match tokio::time::timeout(timeout, answer).await {
        Ok(answered) => answered,
        Err(_) => Err(failed(None)),
    }
}

#[cfg(test)]
mod tests;
