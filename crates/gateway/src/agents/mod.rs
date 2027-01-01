//! Agent access: a household's own coding agent (Claude Code, Codex, ...)
//! reads and changes this server through MCP, under a token an admin made.
//!
//! - `store`: the tokens (hash only) and the change records, one private
//!   JSON file beside server.db.
//! - `mcp`: POST /api/mcp, the JSON-RPC endpoint and its tools.
//! - `read`: the read tools, answered by the gateway's own routes.
//! - `changes`: the change kinds, each with an apply and a revert.
//! - `layout_seam`: where a layout module plugs in as `layout.set`.
//!
//! An agent acts for the admin who made its token and never outlives them:
//! every call checks that they are still an admin. It holds no session, so
//! no route but /api/mcp takes its token.
//!
//! GET    /api/agents/tokens               list (admin)
//! POST   /api/agents/tokens               create; the secret is shown once (admin)
//! DELETE /api/agents/tokens/:id           revoke (admin)
//! GET    /api/agents/changes              change records, newest first (admin)
//! POST   /api/agents/changes/:id/approve  apply a pending change (admin)
//! POST   /api/agents/changes/:id/reject   close a pending change (admin)
//! POST   /api/agents/changes/:id/undo     revert an applied change (admin)
//! GET    /api/agents/activity             the newest log lines, ?limit=1..200 (admin)
//! POST   /api/mcp                         MCP (agent token)
//! GET    /api/mcp                         405: there is no event stream

mod changes;
mod layout_seam;
mod mcp;
mod read;
mod store;

use std::path::Path as FsPath;
use std::sync::Arc;
use std::time::Duration;

use auth::AuthState;
use axum::body::Body;
use axum::extract::{FromRef, Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use media_core::rate_limit::RateLimiter;
use serde_json::{Value, json};

use crate::AppState;
use crate::jsonl::JsonlLog;
use crate::routes::{err, js_str_number, ok};
use crate::stores::{JsonStore, StoreError};
use store::{Actor, File, Scope, Status, Token};

const BODY_LIMIT: usize = 4 * 1024;
const MAX_NAME_LEN: usize = 60;
const DEFAULT_EXPIRY_DAYS: u64 = 90;
const MAX_EXPIRY_DAYS: u64 = 365;
const DEFAULT_DAILY_CHANGES: u64 = 50;
const MAX_DAILY_CHANGES: u64 = 1000;

/// Why an agent's or an admin's request was not carried out.
#[derive(Debug)]
pub enum Fail {
    /// A plain refusal: a stable code and a sentence for the caller.
    Refused(&'static str, String),
    Store(StoreError),
    Internal,
}

pub(crate) fn refused(code: &'static str, message: impl Into<String>) -> Fail {
    Fail::Refused(code, message.into())
}

impl From<StoreError> for Fail {
    fn from(e: StoreError) -> Fail {
        Fail::Store(e)
    }
}

impl IntoResponse for Fail {
    fn into_response(self) -> Response {
        match self {
            Fail::Refused(code, message) => {
                let status = match code {
                    "not_found" => StatusCode::NOT_FOUND,
                    _ => StatusCode::CONFLICT,
                };
                (status, Json(json!({ "error": code, "message": message }))).into_response()
            }
            Fail::Store(e) => e.into_response(),
            Fail::Internal => err(StatusCode::INTERNAL_SERVER_ERROR, "internal"),
        }
    }
}

pub struct Agents {
    store: JsonStore<File>,
    /// agents-activity.jsonl: one line per tool call and per change.
    log: JsonlLog,
    /// One change is applied, decided or undone at a time.
    writes: tokio::sync::Mutex<()>,
    /// Per token.
    limit: RateLimiter,
    /// The routes the read tools ask (see `read`).
    reads: Router,
}

#[derive(Clone)]
pub struct AgentState {
    app: AppState,
    agents: Arc<Agents>,
}

impl FromRef<AgentState> for AuthState {
    fn from_ref(st: &AgentState) -> AuthState {
        st.app.auth.clone()
    }
}

impl AgentState {
    fn new(app: &AppState) -> AgentState {
        let beside = |name: &str| FsPath::new(&app.config.auth.server_db_path).with_file_name(name);
        AgentState {
            agents: Arc::new(Agents {
                store: JsonStore::new(beside("agents.json"), "agents", store::parse),
                log: JsonlLog::new(beside("agents-activity.jsonl")),
                writes: tokio::sync::Mutex::new(()),
                limit: RateLimiter::new(120, 120, Duration::from_secs(60)),
                reads: read::routes(app),
            }),
            app: app.clone(),
        }
    }

    /// Append one line; a failed write is logged and never fails the call.
    async fn record(&self, actor: &Actor, event: &str, detail: Value) {
        let mut line = json!({ "ts": auth::now_iso(), "event": event, "actor": actor });
        if let (Some(line), Value::Object(detail)) = (line.as_object_mut(), detail) {
            line.extend(detail);
        }
        if let Err(e) = self.agents.log.append(&line.to_string()).await {
            tracing::error!(event = "agents", error = %e, "activity log write failed");
        }
    }
}

pub fn router(app: &AppState) -> Router<AppState> {
    Router::new()
        .route("/api/agents/tokens", get(tokens_list).post(tokens_create))
        .route("/api/agents/tokens/{id}", delete(tokens_revoke))
        .route("/api/agents/changes", get(changes_list))
        .route("/api/agents/changes/{id}/approve", post(changes_approve))
        .route("/api/agents/changes/{id}/reject", post(changes_reject))
        .route("/api/agents/changes/{id}/undo", post(changes_undo))
        .route("/api/agents/activity", get(activity))
        .route("/api/mcp", post(mcp::endpoint).get(mcp::no_stream))
        .with_state(AgentState::new(app))
}

// --- who is calling -----------------------------------------------------------

/// An agent, and the admin it acts for.
#[derive(Clone)]
pub struct Agent {
    token: Token,
    principal: auth::Principal,
}

impl Agent {
    fn actor(&self) -> Actor {
        Actor::Agent {
            id: self.token.id.clone(),
            name: self.token.name.clone(),
        }
    }
}

fn admin_actor(p: &auth::Principal) -> Actor {
    Actor::Admin {
        id: p.session.sub.clone(),
        name: p.session.username.clone(),
    }
}

fn unauthenticated(reason: &str) -> Response {
    let mut res = (
        StatusCode::UNAUTHORIZED,
        Json(json!({ "error": "unauthenticated", "reason": reason })),
    )
        .into_response();
    res.headers_mut()
        .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    res
}

/// The live agent token of `Authorization: Bearer`, or the 401. A session or
/// a device token is never one.
async fn authenticate(st: &AgentState, headers: &HeaderMap) -> Result<Agent, Response> {
    let secret = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().strip_prefix("Bearer "))
        .map(str::trim)
        .ok_or_else(|| unauthenticated("agent_token_required"))?;
    let file = st
        .agents
        .store
        .get()
        .await
        .map_err(IntoResponse::into_response)?;
    let token = file
        .token_for(secret)
        .ok_or_else(|| unauthenticated("invalid_token"))?;
    match token.status(&auth::now_iso()) {
        "active" => {}
        "expired" => return Err(unauthenticated("token_expired")),
        _ => return Err(unauthenticated("token_revoked")),
    }
    let (pool, subs) = (&st.app.auth.pool, &st.app.config.auth.admin_subs);
    let sub = &token.created_by;
    let member = auth::member_status(pool, subs, sub)
        .await
        .map_err(IntoResponse::into_response)?;
    let role = auth::effective_role(pool, subs, sub)
        .await
        .map_err(IntoResponse::into_response)?;
    let mode = auth::AuthMode::parse(sub.split(':').next().unwrap_or_default());
    let (auth::members::MemberStatus::Allowed, auth::Role::Admin, Some(auth_mode)) =
        (member, role, mode)
    else {
        return Err(unauthenticated("owner_not_admin"));
    };
    Ok(Agent {
        principal: auth::Principal {
            session: auth::session::Session {
                sub: sub.clone(),
                username: token.name.clone(),
                role,
                auth_mode,
                plex_auth_token: None,
            },
            device: None,
            login_id: None,
        },
        token: token.clone(),
    })
}

// --- /api/agents/tokens ---------------------------------------------------------

async fn tokens_list(
    State(st): State<AgentState>,
    _admin: auth::RequireAdmin,
) -> Result<Response, StoreError> {
    let now = auth::now_iso();
    let file = st.agents.store.get().await?;
    let tokens: Vec<Value> = file.tokens.iter().rev().map(|t| t.public(&now)).collect();
    Ok(Json(json!({ "tokens": tokens })).into_response())
}

struct NewToken {
    name: String,
    scopes: Vec<Scope>,
    days: u64,
    daily: u64,
}

fn parse_new_token(body: &Value) -> Result<NewToken, &'static str> {
    let o = body.as_object().ok_or("invalid_body")?;
    let name = crate::stores::sanitize_title(o.get("name").and_then(Value::as_str).unwrap_or(""));
    if name.is_empty() || auth::js_len(&name) > MAX_NAME_LEN {
        return Err("invalid_name");
    }
    let mut scopes: Vec<Scope> = vec![];
    for s in o
        .get("scopes")
        .and_then(Value::as_array)
        .ok_or("invalid_scopes")?
    {
        let scope = serde_json::from_value(s.clone()).map_err(|_| "invalid_scopes")?;
        if !scopes.contains(&scope) {
            scopes.push(scope);
        }
    }
    if scopes.is_empty() {
        return Err("invalid_scopes");
    }
    let number = |key: &str, default: u64, min: u64, max: u64| match o.get(key) {
        None => Some(default),
        Some(v) => v.as_u64().filter(|n| (min..=max).contains(n)),
    };
    Ok(NewToken {
        name,
        scopes,
        days: number("expiresInDays", DEFAULT_EXPIRY_DAYS, 1, MAX_EXPIRY_DAYS)
            .ok_or("invalid_expiresInDays")?,
        daily: number(
            "dailyChangeLimit",
            DEFAULT_DAILY_CHANGES,
            0,
            MAX_DAILY_CHANGES,
        )
        .ok_or("invalid_dailyChangeLimit")?,
    })
}

async fn tokens_create(
    State(st): State<AgentState>,
    auth::RequireAdmin(p): auth::RequireAdmin,
    body: Body,
) -> Result<Response, Response> {
    let body = auth::json_body(body, BODY_LIMIT).await?;
    let new = parse_new_token(&body).map_err(|code| err(StatusCode::BAD_REQUEST, code))?;
    let (token, secret) = Token::mint(new.name, new.scopes, new.days, new.daily, &p.session.sub);
    let now = auth::now_iso();
    let mut body = token.public(&now);
    body["token"] = secret.into();
    let mut added = false;
    st.agents
        .store
        .update(|f| {
            let mut next = f.clone();
            added = next.add_token(token, &now);
            added.then_some(next)
        })
        .await
        .map_err(IntoResponse::into_response)?;
    if !added {
        return Err(err(StatusCode::CONFLICT, "too_many_tokens"));
    }
    Ok((
        StatusCode::CREATED,
        [(header::CACHE_CONTROL, "no-store")],
        Json(body),
    )
        .into_response())
}

async fn tokens_revoke(
    State(st): State<AgentState>,
    _admin: auth::RequireAdmin,
    Path(id): Path<String>,
) -> Result<Response, StoreError> {
    let mut found = false;
    st.agents
        .store
        .update(|f| {
            let mut next = f.clone();
            let token = next.tokens.iter_mut().find(|t| t.id == id)?;
            found = true;
            if token.revoked_at.is_some() {
                return None;
            }
            token.revoked_at = Some(auth::now_iso());
            Some(next)
        })
        .await?;
    Ok(if found {
        ok()
    } else {
        err(StatusCode::NOT_FOUND, "not_found")
    })
}

// --- /api/agents/changes and /api/agents/activity ---------------------------------

type Pairs = Query<Vec<(String, String)>>;

fn limit(q: &[(String, String)]) -> usize {
    let n = q
        .iter()
        .find(|(k, _)| k == "limit")
        .map_or(f64::NAN, |(_, v)| js_str_number(v));
    if n.is_finite() && n >= 1.0 {
        (n.floor() as usize).min(200)
    } else {
        50
    }
}

async fn changes_list(
    State(st): State<AgentState>,
    _admin: auth::RequireAdmin,
    Query(q): Pairs,
) -> Result<Response, Response> {
    let status = match q.iter().find(|(k, _)| k == "status") {
        None => None,
        Some((_, s)) => {
            Some(Status::parse(s).ok_or_else(|| err(StatusCode::BAD_REQUEST, "invalid_status"))?)
        }
    };
    let file = st
        .agents
        .store
        .get()
        .await
        .map_err(IntoResponse::into_response)?;
    let list = file.recent_changes(limit(&q), |c| status.is_none_or(|s| c.status == s));
    Ok(Json(json!({ "changes": list })).into_response())
}

async fn changes_approve(
    State(st): State<AgentState>,
    auth::RequireAdmin(p): auth::RequireAdmin,
    Path(id): Path<String>,
) -> Result<Response, Fail> {
    let change = changes::decide(&st, p, id, true).await?;
    Ok(Json(json!({ "change": change })).into_response())
}

async fn changes_reject(
    State(st): State<AgentState>,
    auth::RequireAdmin(p): auth::RequireAdmin,
    Path(id): Path<String>,
) -> Result<Response, Fail> {
    let change = changes::decide(&st, p, id, false).await?;
    Ok(Json(json!({ "change": change })).into_response())
}

async fn changes_undo(
    State(st): State<AgentState>,
    auth::RequireAdmin(p): auth::RequireAdmin,
    Path(id): Path<String>,
) -> Result<Response, Fail> {
    let by = admin_actor(&p);
    let change = changes::undo(&st, p, by, id).await?;
    Ok(Json(json!({ "change": change })).into_response())
}

async fn activity(
    State(st): State<AgentState>,
    _admin: auth::RequireAdmin,
    Query(q): Pairs,
) -> Response {
    let events = crate::usage::recent(&st.agents.log, limit(&q)).await;
    Json(json!({ "activity": events })).into_response()
}

#[cfg(test)]
mod tests;
