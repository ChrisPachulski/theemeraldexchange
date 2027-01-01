//! /api/mcp: MCP over Streamable HTTP, one JSON-RPC 2.0 message per POST and
//! one plain JSON answer. No sessions and no event stream, so GET is a 405.
//!
//! It speaks the revisions that open with `initialize` (2025-11-25 and
//! before). A client that asks for another in `MCP-Protocol-Version` is told
//! which ones these are, in the error later revisions define for it.
//!
//! A tool outside the token's scopes is not listed, and refused if called.

use axum::Json;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use super::changes::{self, Kind};
use super::store::{Change, Scope, Status};
use super::{Agent, AgentState, Fail, authenticate, read, refused};

/// Newest first.
const VERSIONS: [&str; 3] = ["2025-11-25", "2025-06-18", "2025-03-26"];
/// A layout document is at most 64 KB.
const BODY_LIMIT: usize = 256 * 1024;

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;
const SCOPE_REQUIRED: i64 = -32003;
const UNSUPPORTED_VERSION: i64 = -32022;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tool {
    SearchLibrary,
    GetTitle,
    ListLiveChannels,
    ListRecentActivity,
    GetLayout,
    ProposeChange,
    ListChanges,
    UndoChange,
}

const TOOLS: [Tool; 8] = [
    Tool::SearchLibrary,
    Tool::GetTitle,
    Tool::ListLiveChannels,
    Tool::ListRecentActivity,
    Tool::GetLayout,
    Tool::ProposeChange,
    Tool::ListChanges,
    Tool::UndoChange,
];

/// The kinds of change `agent` may make, and those it may look at.
fn writable(agent: &Agent) -> Vec<Kind> {
    Kind::offered(|k| agent.token.has(k.write_scope()))
}

fn visible(agent: &Agent) -> Vec<Kind> {
    Kind::offered(|k| agent.token.has(k.read_scope()) || agent.token.has(k.write_scope()))
}

impl Tool {
    fn name(self) -> &'static str {
        match self {
            Tool::SearchLibrary => "search_library",
            Tool::GetTitle => "get_title",
            Tool::ListLiveChannels => "list_live_channels",
            Tool::ListRecentActivity => "list_recent_activity",
            Tool::GetLayout => "get_layout",
            Tool::ProposeChange => "propose_change",
            Tool::ListChanges => "list_changes",
            Tool::UndoChange => "undo_change",
        }
    }

    fn allowed(self, agent: &Agent) -> bool {
        match self {
            Tool::SearchLibrary | Tool::GetTitle | Tool::ListRecentActivity => {
                agent.token.has(Scope::LibraryRead)
            }
            Tool::ListLiveChannels => agent.token.has(Scope::LiveRead),
            Tool::GetLayout => agent.token.has(Scope::LayoutRead),
            Tool::ProposeChange | Tool::UndoChange => !writable(agent).is_empty(),
            Tool::ListChanges => !visible(agent).is_empty(),
        }
    }

    /// The entry `tools/list` shows this agent.
    fn definition(self, agent: &Agent) -> Value {
        let limit = |max: u32| json!({ "type": "integer", "minimum": 1, "maximum": max });
        let offset = json!({ "type": "integer", "minimum": 0 });
        let query = json!({ "type": "string", "maxLength": 200 });
        let media = json!({ "type": "string", "enum": ["movie", "show", "episode"] });
        let (description, properties, required) = match self {
            Tool::SearchLibrary => (
                "Search the titles this household owns. Without a query it lists them by name. Without a type it looks at movies and shows.".to_string(),
                json!({ "query": query, "type": media, "limit": limit(200), "offset": offset }),
                json!([]),
            ),
            Tool::GetTitle => (
                "Get one owned title by the id search_library returned.".to_string(),
                json!({ "type": media, "id": { "type": "integer", "minimum": 1 } }),
                json!(["type", "id"]),
            ),
            Tool::ListLiveChannels => (
                "List or search the live TV channels.".to_string(),
                json!({ "query": query, "limit": limit(200), "offset": offset }),
                json!([]),
            ),
            Tool::ListRecentActivity => (
                "List what was recently requested and downloaded for the library, newest first.".to_string(),
                json!({ "limit": limit(200) }),
                json!([]),
            ),
            Tool::GetLayout => (
                "Get the layout of the household's apps: which tabs and rows show, in what order, and the accent color. What is not listed keeps the app's default. rev counts the changes.".to_string(),
                json!({}),
                json!([]),
            ),
            Tool::ProposeChange => {
                let kinds = writable(agent);
                let lines: Vec<&str> = kinds.iter().map(|k| k.describe()).collect();
                (
                    format!(
                        "Change something on this server. The answer's status is \"applied\", or \"pending\" when an admin must approve it first. Kinds:\n{}",
                        lines.join("\n")
                    ),
                    json!({ "kind": { "type": "string", "enum": kinds }, "params": { "type": "object" } }),
                    json!(["kind", "params"]),
                )
            }
            Tool::ListChanges => (
                "List changes agents proposed, newest first, with their status and the state before and after.".to_string(),
                json!({
                    "status": { "type": "string", "enum": ["pending", "applied", "rejected", "undone", "failed"] },
                    "limit": limit(100),
                }),
                json!([]),
            ),
            Tool::UndoChange => (
                "Undo an applied change that this token made.".to_string(),
                json!({ "id": { "type": "string" } }),
                json!(["id"]),
            ),
        };
        let read_only = !matches!(self, Tool::ProposeChange | Tool::UndoChange);
        json!({
            "name": self.name(),
            "description": description,
            "inputSchema": { "type": "object", "properties": properties, "required": required },
            "annotations": { "readOnlyHint": read_only, "openWorldHint": false },
        })
    }

    async fn run(self, st: &AgentState, agent: &Agent, args: Value) -> Result<Value, Fail> {
        match self {
            Tool::SearchLibrary => read::search_library(st, agent, &args).await,
            Tool::GetTitle => read::get_title(st, agent, &args).await,
            Tool::ListLiveChannels => read::list_live_channels(st, agent, &args).await,
            Tool::ListRecentActivity => read::list_recent_activity(st, agent, &args).await,
            Tool::GetLayout => read::get_layout(st, agent).await,
            Tool::ProposeChange => propose_change(st, agent, args).await,
            Tool::ListChanges => list_changes(st, agent, &args).await,
            Tool::UndoChange => undo_change(st, agent, &args).await,
        }
    }
}

async fn propose_change(st: &AgentState, agent: &Agent, args: Value) -> Result<Value, Fail> {
    let kind: Kind = args
        .get("kind")
        .and_then(|k| serde_json::from_value(k.clone()).ok())
        .ok_or_else(|| refused("invalid_arguments", "There is no such kind of change."))?;
    if !agent.token.has(kind.write_scope()) {
        return Err(refused(
            "scope_required",
            format!("This token needs {}.", kind.write_scope().as_str()),
        ));
    }
    let params = args.get("params").cloned().unwrap_or(Value::Null);
    if !params.is_object() {
        return Err(refused("invalid_arguments", "params must be an object."));
    }
    let change = changes::propose(st, agent, kind, params).await?;
    Ok(json!({ "change": as_seen(agent, &change) }))
}

/// A change as an agent sees it: whether it made it, and that an admin
/// decided, but not which account did.
fn as_seen(agent: &Agent, c: &Change) -> Value {
    let mut v = json!(c);
    v["mine"] = c.actor.is_agent(&agent.token.id).into();
    for by in ["decidedBy", "undoneBy"] {
        if v[by]["type"] == "admin" {
            v[by] = json!({ "type": "admin" });
        }
    }
    v
}

async fn list_changes(st: &AgentState, agent: &Agent, args: &Value) -> Result<Value, Fail> {
    let status = match args.get("status") {
        None => None,
        Some(v) => Some(
            v.as_str()
                .and_then(Status::parse)
                .ok_or_else(|| refused("invalid_arguments", "There is no such status."))?,
        ),
    };
    let limit = read::limit(args, 20, 100)? as usize;
    let kinds = visible(agent);
    let file = st.agents.store.get().await?;
    let list = file.recent_changes(limit, |c| {
        kinds.contains(&c.kind) && status.is_none_or(|s| c.status == s)
    });
    let list: Vec<Value> = list.into_iter().map(|c| as_seen(agent, c)).collect();
    Ok(json!({ "changes": list }))
}

async fn undo_change(st: &AgentState, agent: &Agent, args: &Value) -> Result<Value, Fail> {
    let id = args
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| refused("invalid_arguments", "id must be a change's id."))?;
    let (principal, by) = (agent.principal.clone(), agent.actor());
    let change = changes::undo(st, principal, by, id.to_string()).await?;
    Ok(json!({ "change": as_seen(agent, &change) }))
}

// --- JSON-RPC -------------------------------------------------------------------

fn rpc_error(
    status: StatusCode,
    id: &Value,
    code: i64,
    message: &str,
    data: Option<Value>,
) -> Response {
    let mut error = json!({ "code": code, "message": message });
    if let Some(data) = data {
        error["data"] = data;
    }
    let body = json!({ "jsonrpc": "2.0", "id": id, "error": error });
    (status, Json(body)).into_response()
}

fn rpc_result(id: &Value, result: Value) -> Response {
    Json(json!({ "jsonrpc": "2.0", "id": id, "result": result })).into_response()
}

pub async fn no_stream() -> Response {
    (
        StatusCode::METHOD_NOT_ALLOWED,
        [(header::ALLOW, "POST")],
        Json(json!({ "error": "method_not_allowed" })),
    )
        .into_response()
}

pub async fn endpoint(
    State(st): State<AgentState>,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, Response> {
    let agent = authenticate(&st, &headers).await?;
    st.agents.limit.check(&agent.token.id)?;
    let msg = auth::json_body(body, BODY_LIMIT).await?;
    let bad = StatusCode::BAD_REQUEST;
    if msg.is_null() {
        return Ok(rpc_error(
            bad,
            &Value::Null,
            PARSE_ERROR,
            "Parse error",
            None,
        ));
    }
    let id = msg.get("id").cloned().unwrap_or(Value::Null);
    if msg["jsonrpc"] != "2.0" || !(id.is_null() || id.is_string() || id.is_number()) {
        let text = "Invalid request: send one JSON-RPC 2.0 message";
        return Ok(rpc_error(bad, &Value::Null, INVALID_REQUEST, text, None));
    }
    let method = msg["method"].as_str().unwrap_or_default();
    if let Some(v) = headers.get("mcp-protocol-version")
        && method != "initialize"
        && !VERSIONS.iter().any(|s| v == s)
    {
        let data =
            json!({ "supported": VERSIONS, "requested": String::from_utf8_lossy(v.as_bytes()) });
        let text = "Unsupported protocol version";
        return Ok(rpc_error(bad, &id, UNSUPPORTED_VERSION, text, Some(data)));
    }
    // A notification, or an answer to a request this server never sends.
    if msg.get("id").is_none() || method.is_empty() {
        return Ok(StatusCode::ACCEPTED.into_response());
    }
    let params = &msg["params"];
    Ok(match method {
        "initialize" => {
            let asked = params["protocolVersion"].as_str().unwrap_or_default();
            let version = VERSIONS.iter().find(|v| **v == asked);
            rpc_result(
                &id,
                json!({
                    "protocolVersion": version.unwrap_or(&VERSIONS[0]),
                    "capabilities": { "tools": {} },
                    "serverInfo": {
                        "name": "emerald-exchange",
                        "title": "The Emerald Exchange",
                        "version": st.app.config.release,
                    },
                    "instructions": "This is a household's own media server. Changes are recorded and can be undone with undo_change; some wait for an admin.",
                }),
            )
        }
        "ping" => rpc_result(&id, json!({})),
        "tools/list" => {
            let tools: Vec<Value> = TOOLS
                .into_iter()
                .filter(|t| t.allowed(&agent))
                .map(|t| t.definition(&agent))
                .collect();
            rpc_result(&id, json!({ "tools": tools }))
        }
        "tools/call" => call(&st, &agent, &id, params).await,
        _ => rpc_error(
            StatusCode::OK,
            &id,
            METHOD_NOT_FOUND,
            "Method not found",
            None,
        ),
    })
}

async fn call(st: &AgentState, agent: &Agent, id: &Value, params: &Value) -> Response {
    let actor = agent.actor();
    let log = async |tool: &str, error: Option<&str>| {
        let mut detail = json!({ "tool": tool, "ok": error.is_none() });
        if let Some(e) = error {
            detail["error"] = e.into();
        }
        st.record(&actor, "tool", detail).await;
    };
    let name = params["name"].as_str().unwrap_or_default();
    let Some(tool) = TOOLS.into_iter().find(|t| t.name() == name) else {
        // Not the name: it is whatever the caller sent.
        log("unknown", Some("unknown_tool")).await;
        return rpc_error(StatusCode::OK, id, INVALID_PARAMS, "Unknown tool", None);
    };
    if !tool.allowed(agent) {
        log(tool.name(), Some("scope_required")).await;
        let data = json!({ "error": "scope_required", "tool": tool.name() });
        let text = "This token's scopes do not include that tool";
        return rpc_error(StatusCode::OK, id, SCOPE_REQUIRED, text, Some(data));
    }
    let args = match params.get("arguments") {
        None | Some(Value::Null) => json!({}),
        Some(v) => v.clone(),
    };
    if !args.is_object() {
        log(tool.name(), Some("invalid_arguments")).await;
        let text = "arguments must be an object";
        return rpc_error(StatusCode::OK, id, INVALID_PARAMS, text, None);
    }
    let (content, error) = match tool.run(st, agent, args).await {
        Ok(v) => (v, None),
        Err(Fail::Refused(code, message)) => {
            (json!({ "error": code, "message": message }), Some(code))
        }
        Err(e) => {
            // Logs the cause; the agent learns only that it failed.
            let _ = e.into_response();
            let message = "The server could not do that.";
            (
                json!({ "error": "internal", "message": message }),
                Some("internal"),
            )
        }
    };
    log(tool.name(), error).await;
    rpc_result(
        id,
        json!({
            "content": [{ "type": "text", "text": content.to_string() }],
            "structuredContent": content,
            "isError": error.is_some(),
        }),
    )
}
