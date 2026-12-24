//! POST /api/search/plain: "something funny under 90 minutes we haven't
//! seen", answered by the recommender's `/search`.
//!
//! The client sends `{query}` and nothing else counts. Who is asking and what
//! they may see come from the session, the members table and the parental
//! policy:
//!
//! - The asker is the signed-in member, under their own effective cap.
//! - "we", "us" and "our" mean everyone who can sign in here: the asker plus
//!   every member whose access is not revoked. The members table has no
//!   smaller group than that. The strictest cap among them applies, so asking
//!   for the household never shows more than asking alone.
//! - Admins have no cap, as everywhere else ([`crate::parental`]).
//!
//! The recommender filters by those caps; the answer is then checked again
//! here against the library's own certifications (Radarr, Sonarr) or TMDB's,
//! and under a cap an unknown one is dropped.
//!
//! On only with PLAIN_SEARCH_ENABLED=1 beside the local recommender. Every
//! failure is an error status: the app keeps its title search either way.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use indexmap::IndexMap;
use media_core::rate_limit::RateLimiter;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::AppState;
use crate::parental::{rating_allowed, severity};
use crate::recommender::{Caller, SCORE_TIMEOUT, search_once};
use crate::routes::err;
use crate::stores::{Kind, effective_cap};
use crate::suggestions::{map_limit, tmdb};
use crate::upstream::Arr;

const BODY_LIMIT: usize = 16 * 1024;
/// The recommender's own ceiling.
const QUERY_MAX_CHARS: usize = 500;
/// Titles per answer; each one outside the library is a TMDB lookup.
const RESULTS: usize = 16;
/// Asked for when someone asking has a cap: this server drops what it cannot
/// rate, and a short answer would read as "nothing else fits".
const RESULTS_UNDER_CAP: usize = 48;
/// TMDB art and certifications change rarely.
const DETAILS_TTL: Duration = Duration::from_secs(24 * 3600);
const DETAILS_MAX_KEYS: usize = 5000;

/// What the understood request may carry to the client. Member names stay
/// here: the recommender knows members by their account ids.
const PARSED_FIELDS: &[&str] = &[
    "runtime",
    "year",
    "kind",
    "genres",
    "genres_any",
    "genres_not",
    "certification",
    "owned",
    "watched",
    "languages",
    "languages_not",
    "people",
    "like",
    "title",
    "tone",
    "avoid",
    "prior",
    "descriptive",
    "rating_cap",
    "not_understood",
];

pub struct PlainSearch {
    /// Per member: the box asks as people type.
    pub limit: RateLimiter,
    pub timeout: Duration,
    details: std::sync::Mutex<IndexMap<(Kind, i64), (Details, Instant)>>,
}

impl Default for PlainSearch {
    fn default() -> Self {
        PlainSearch {
            limit: RateLimiter::new(60, 60, Duration::from_secs(60)),
            timeout: SCORE_TIMEOUT,
            details: Default::default(),
        }
    }
}

pub fn router() -> Router<AppState> {
    Router::new().route("/api/search/plain", post(search))
}

// --- who is asking ---------------------------------------------------------------------

/// The request speaks for the household. "us" is also a country and half of
/// some titles, so it counts only in lowercase and not after "of" ("The Last
/// of Us") unless a number of people precedes ("the two of us"). A wrong yes
/// only narrows the answer.
pub fn asks_for_household(query: &str) -> bool {
    let text = query.replace('\u{2019}', "'");
    let raw: Vec<&str> = text
        .split(|c: char| !(c.is_alphanumeric() || c == '\''))
        .filter(|w| !w.is_empty())
        .collect();
    let low: Vec<String> = raw.iter().map(|w| w.to_lowercase()).collect();
    low.iter().enumerate().any(|(i, w)| match w.as_str() {
        "we" | "we've" | "we're" | "we'll" | "we'd" | "weve" | "our" | "ours" | "ourselves" => true,
        "us" if raw[i] == "us" && raw.len() > 1 => {
            i == 0
                || low[i - 1] != "of"
                || (i >= 2
                    && matches!(
                        low[i - 2].as_str(),
                        "all" | "both" | "any" | "none" | "two" | "three" | "four" | "five" | "six"
                    ))
        }
        _ => false,
    })
}

/// Every member this search is for (the asker first) with their effective
/// cap; None is uncapped.
async fn askers(
    st: &AppState,
    session: &auth::session::Session,
    household: bool,
) -> Result<IndexMap<String, Option<String>>, Response> {
    let policies = st
        .stores
        .policies
        .get()
        .await
        .map_err(IntoResponse::into_response)?;
    let cap = |sub: &str, admin: bool| {
        policies
            .get(sub)
            .filter(|_| !admin)
            .and_then(effective_cap)
            .map(String::from)
    };
    let mut out = IndexMap::new();
    out.insert(
        session.sub.clone(),
        cap(&session.sub, session.role == auth::Role::Admin),
    );
    if household {
        let owners = &st.config.auth.admin_subs;
        let members = auth::members::list(&st.auth.pool)
            .await
            .map_err(IntoResponse::into_response)?;
        for m in members {
            let owner = owners.contains(&m.sub);
            if m.revoked_at.is_none() || owner {
                let cap = cap(&m.sub, owner || m.role == auth::Role::Admin);
                out.entry(m.sub).or_insert(cap);
            }
        }
    }
    Ok(out)
}

// --- the answer ------------------------------------------------------------------------

/// The recommender's answer, as far as it is read.
#[derive(Deserialize)]
struct Answer {
    results: Vec<Hit>,
    #[serde(default)]
    parsed: Map<String, Value>,
}

#[derive(Deserialize)]
struct Hit {
    tmdb_id: i64,
    kind: String,
    title: String,
    #[serde(default)]
    year: Option<i64>,
    #[serde(default)]
    runtime: Option<i64>,
    #[serde(default)]
    why: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Title {
    tmdb_id: i64,
    kind: Kind,
    title: String,
    year: Option<i64>,
    runtime: Option<i64>,
    poster_path: Option<String>,
    certification: Option<String>,
    why: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Details {
    poster_path: Option<String>,
    certification: Option<String>,
}

/// The reasons in words a member reads. The recommender names watchers by
/// account id, which never leaves the server.
fn reasons(why: Vec<String>, household: bool) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for w in why {
        let line = if w.starts_with("not watched by ") {
            if household {
                "nobody here has seen it"
            } else {
                "you haven't seen it"
            }
            .to_string()
        } else if w.starts_with("watched by ") {
            if household {
                "seen here before"
            } else {
                "you've seen it"
            }
            .to_string()
        } else if let Some(k) = w.strip_prefix("keyword: ") {
            k.to_string()
        } else {
            w
        };
        if !out.contains(&line) {
            out.push(line);
        }
    }
    out
}

/// TMDB's poster and strictest US certification.
fn details_of(kind: Kind, body: &Value) -> Details {
    let us = |path: &str| {
        body.pointer(path)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .find(|r| r["iso_3166_1"] == "US")
    };
    let certs: Vec<&str> = match kind {
        Kind::Movie => us("/release_dates/results")
            .and_then(|r| r["release_dates"].as_array())
            .into_iter()
            .flatten()
            .filter_map(|d| d["certification"].as_str())
            .collect(),
        Kind::Tv => us("/content_ratings/results")
            .and_then(|r| r["rating"].as_str())
            .into_iter()
            .collect(),
    };
    Details {
        poster_path: body["poster_path"].as_str().map(String::from),
        certification: certs
            .into_iter()
            .filter(|c| severity(c).is_some())
            .max_by_key(|c| severity(c))
            .map(String::from),
    }
}

/// Unknown (the default) when TMDB is off or fails; only a real answer is kept.
async fn details(st: &AppState, kind: Kind, id: i64) -> Details {
    let cache = &st.plain_search.details;
    if let Some((d, at)) = cache.lock().unwrap().get(&(kind, id))
        && at.elapsed() < DETAILS_TTL
    {
        return d.clone();
    }
    let extra = match kind {
        Kind::Movie => "release_dates",
        Kind::Tv => "content_ratings",
    };
    let Some(body) = tmdb::title(st, kind, id, extra).await else {
        return Details::default();
    };
    let d = details_of(kind, &body);
    let mut cache = cache.lock().unwrap();
    cache.insert((kind, id), (d.clone(), Instant::now()));
    while cache.len() > DETAILS_MAX_KEYS {
        cache.shift_remove_index(0);
    }
    d
}

/// Library certifications by TMDB id: what the rest of the app enforces.
async fn library_certs(st: &AppState) -> HashMap<(Kind, i64), Option<String>> {
    let (movies, shows) = tokio::join!(
        async {
            match st.config.radarr_enabled() {
                true => Some(crate::arr::search::library(st, Arr::Radarr).await),
                false => None,
            }
        },
        async {
            match st.config.sonarr_enabled() {
                true => Some(crate::arr::search::library(st, Arr::Sonarr).await),
                false => None,
            }
        },
    );
    let mut out = HashMap::new();
    for (kind, rows) in [(Kind::Movie, movies), (Kind::Tv, shows)] {
        for row in rows.iter().flat_map(|r| r.iter()) {
            if let Some(id) = row["tmdbId"].as_i64().filter(|id| *id > 0) {
                let cert = row["certification"].as_str().map(String::from);
                out.insert((kind, id), cert);
            }
        }
    }
    out
}

async fn search(
    State(st): State<AppState>,
    auth::RequireAuth(p): auth::RequireAuth,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, Response> {
    if !st.config.plain_search_enabled() {
        return Err(err(
            StatusCode::SERVICE_UNAVAILABLE,
            "plain_search_disabled",
        ));
    }
    st.plain_search
        .limit
        .check(&format!("sub:{}", p.session.sub))?;
    let raw = auth::json_body(body, BODY_LIMIT).await?;
    let query = raw
        .get("query")
        .and_then(Value::as_str)
        .map(auth::js_trim)
        .filter(|q| !q.is_empty() && q.chars().count() <= QUERY_MAX_CHARS)
        .ok_or_else(|| err(StatusCode::BAD_REQUEST, "invalid_query"))?;

    let household = asks_for_household(query);
    let caps = askers(&st, &p.session, household).await?;
    let ask_for = if caps.values().any(Option::is_some) {
        RESULTS_UNDER_CAP
    } else {
        RESULTS
    };
    let req = json!({
        "query": query,
        "members": caps.keys().collect::<Vec<_>>(),
        "caps": caps,
        "k": ask_for,
    });
    let caller = Caller::new(&p, &headers);
    let answer: Answer = search_once(&st, &req, Some(&caller), st.plain_search.timeout)
        .await
        .map_err(|e| {
            // Never the query: what a member types stays out of the log.
            tracing::warn!(
                event = "plain_search",
                status = e.status,
                "recommender search failed"
            );
            match e.status {
                Some(503) => err(StatusCode::SERVICE_UNAVAILABLE, "plain_search_not_ready"),
                _ => err(StatusCode::BAD_GATEWAY, "plain_search_unavailable"),
            }
        })?;

    let hits: Vec<(Kind, Hit)> = answer
        .results
        .into_iter()
        .filter_map(|h| Some((Kind::parse(&h.kind)?, h)))
        .take(ask_for)
        .collect();
    let owned = library_certs(&st).await;
    let (st, owned, caps) = (&st, &owned, &caps);
    let mut results: Vec<Title> = Vec::with_capacity(RESULTS);
    let mut hits = hits.into_iter();
    while results.len() < RESULTS {
        let batch: Vec<_> = hits.by_ref().take(RESULTS).collect();
        if batch.is_empty() {
            break;
        }
        let kept = map_limit(
            batch,
            tmdb::LOOKUP_CONCURRENCY,
            |(_, (kind, h))| async move {
                let library = owned.get(&(kind, h.tmdb_id));
                // The app has its own poster and rating for a library title.
                let d = match library {
                    Some(cert) => Details {
                        certification: cert.clone(),
                        poster_path: None,
                    },
                    None => details(st, kind, h.tmdb_id).await,
                };
                let allowed = caps
                    .values()
                    .all(|cap| rating_allowed(d.certification.as_deref(), cap.as_deref()));
                allowed.then(|| Title {
                    tmdb_id: h.tmdb_id,
                    kind,
                    title: h.title,
                    year: h.year,
                    runtime: h.runtime,
                    poster_path: d.poster_path,
                    certification: d.certification,
                    why: reasons(h.why, household),
                })
            },
        )
        .await;
        results.extend(kept.into_iter().flatten());
    }
    results.truncate(RESULTS);

    let parsed: Map<String, Value> = answer
        .parsed
        .into_iter()
        .filter(|(k, _)| PARSED_FIELDS.contains(&k.as_str()))
        .collect();
    Ok(Json(json!({
        "scope": if household { "household" } else { "you" },
        "parsed": parsed,
        "results": results,
    }))
    .into_response())
}

#[cfg(test)]
mod tests;
