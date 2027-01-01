//! The read tools. Each asks one of the gateway's own routes, in process, as
//! the admin the agent acts for, so what a route checks, fills in or leaves
//! out is decided in one place. The session made for that call never leaves
//! this process.

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use serde_json::{Map, Value, json};
use tower::ServiceExt;

use super::{Agent, AgentState, Fail, refused};
use crate::AppState;
use crate::proxy::encode_uri_component;
use crate::stores::positive_int;

const MAX_REPLY: usize = 8 * 1024 * 1024;
const MAX_QUERY_CHARS: usize = 200;

pub fn routes(app: &AppState) -> Router {
    let mut r = crate::arr::grabs::router()
        .merge(crate::proxy::iptv::router(app))
        .merge(crate::layout::router());
    if app.config.use_media_core {
        r = r.merge(crate::proxy::media::router());
    }
    r.with_state(app.clone())
}

async fn ask(st: &AgentState, agent: &Agent, path: &str) -> Result<Value, Fail> {
    let session = auth::session::mint(
        &st.app.auth.session_key,
        &agent.principal.session,
        chrono::Utc::now().timestamp(),
    );
    let req = Request::get(path)
        .header(
            header::COOKIE,
            format!("{}={session}", auth::session::COOKIE_NAME),
        )
        .body(Body::empty())
        .map_err(|_| Fail::Internal)?;
    let res = match st.agents.reads.clone().oneshot(req).await {
        Ok(res) => res,
        Err(never) => match never {},
    };
    let unavailable = || refused("unavailable", "That part of the server is not answering.");
    match res.status() {
        StatusCode::OK => {}
        StatusCode::NOT_FOUND => return Err(refused("not_found", "There is no such title.")),
        _ => return Err(unavailable()),
    }
    let bytes = axum::body::to_bytes(res.into_body(), MAX_REPLY)
        .await
        .map_err(|_| unavailable())?;
    serde_json::from_slice(&bytes).map_err(|_| unavailable())
}

fn bad(message: &str) -> Fail {
    refused("invalid_arguments", message)
}

/// `limit`: 1 to `max`.
pub fn limit(args: &Value, default: u64, max: u64) -> Result<u64, Fail> {
    match args.get("limit") {
        None => Ok(default),
        Some(v) => positive_int(v)
            .filter(|n| *n <= max)
            .ok_or_else(|| bad(&format!("limit must be a whole number from 1 to {max}."))),
    }
}

/// `?limit=&offset=&q=` from the arguments.
fn page(args: &Value, default: u64) -> Result<String, Fail> {
    let limit = limit(args, default, 200)?;
    let offset = match args.get("offset") {
        None => 0,
        Some(v) => v
            .as_u64()
            .ok_or_else(|| bad("offset must be zero or a positive whole number."))?,
    };
    let q = match args.get("query") {
        None => "",
        Some(Value::String(s)) if s.chars().count() <= MAX_QUERY_CHARS => s.trim(),
        Some(_) => return Err(bad("query must be a string of at most 200 characters.")),
    };
    let mut out = format!("?limit={limit}&offset={offset}");
    if !q.is_empty() {
        out += &format!("&q={}", encode_uri_component(q));
    }
    Ok(out)
}

fn library_on(st: &AgentState) -> Result<(), Fail> {
    if st.app.config.use_media_core {
        return Ok(());
    }
    Err(refused(
        "library_unavailable",
        "This server has no media library.",
    ))
}

/// The library's path segment for a `type` argument.
fn section(kind: &str) -> Option<&'static str> {
    match kind {
        "movie" => Some("movies"),
        "show" => Some("shows"),
        "episode" => Some("episodes"),
        _ => None,
    }
}

const TYPES: &str = "type must be \"movie\", \"show\" or \"episode\".";

pub async fn search_library(st: &AgentState, agent: &Agent, args: &Value) -> Result<Value, Fail> {
    let sections = match args.get("type") {
        None => vec!["movies", "shows"],
        Some(v) => vec![v.as_str().and_then(section).ok_or_else(|| bad(TYPES))?],
    };
    let page = page(args, 20)?;
    library_on(st)?;
    let mut out = Map::new();
    for s in sections {
        let found = ask(st, agent, &format!("/api/media/{s}{page}")).await?;
        out.insert(s.into(), found);
    }
    Ok(Value::Object(out))
}

pub async fn get_title(st: &AgentState, agent: &Agent, args: &Value) -> Result<Value, Fail> {
    let kind = args.get("type").and_then(Value::as_str);
    let section = kind.and_then(section).ok_or_else(|| bad(TYPES))?;
    let id = args
        .get("id")
        .and_then(positive_int)
        .ok_or_else(|| bad("id must be a positive whole number."))?;
    library_on(st)?;
    let title = ask(st, agent, &format!("/api/media/{section}/{id}")).await?;
    Ok(json!({ "type": kind, "title": title }))
}

pub async fn list_live_channels(
    st: &AgentState,
    agent: &Agent,
    args: &Value,
) -> Result<Value, Fail> {
    let page = page(args, 50)?;
    if st.app.config.auth.iptv_disabled {
        return Err(refused("live_unavailable", "This server has no live TV."));
    }
    ask(st, agent, &format!("/api/iptv/live{page}")).await
}

/// `{ rev, doc }`; revision 0 is the apps' own arrangement.
pub async fn get_layout(st: &AgentState, agent: &Agent) -> Result<Value, Fail> {
    ask(st, agent, "/api/layout").await
}

/// The household's download feed in the agent's terms: no account ids, and
/// the kind of title instead of the program that fetched it.
pub async fn list_recent_activity(
    st: &AgentState,
    agent: &Agent,
    args: &Value,
) -> Result<Value, Fail> {
    let limit = limit(args, 20, 200)?;
    let feed = ask(st, agent, &format!("/api/grabs/recent?limit={limit}")).await?;
    let items: Vec<Value> = feed
        .as_array()
        .into_iter()
        .flatten()
        .map(|e| {
            json!({
                "at": e["ts"],
                "type": if e["app"] == "radarr" { "movie" } else { "tv" },
                "event": e["type"],
                "title": e["title"],
            })
        })
        .collect();
    Ok(json!({ "items": items }))
}
