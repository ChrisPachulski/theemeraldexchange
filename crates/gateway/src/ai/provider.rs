//! Where an AI request goes and how it is spelled there.
//!
//! The suggestions pipeline builds one request (the Messages API shape) and
//! this sends it: as it is to Anthropic, or respelled as a Chat Completions
//! request to an OpenAI-compatible server. The second is derived from the
//! first and never built from the library itself, so one provider can not be
//! told more than the other. Answers come back in the Messages shape.
//!
//! A member's address goes through the public fetcher, which refuses internal
//! addresses at the URL, at DNS and at every redirect. Only an origin the
//! administrator allowed is reached on the local network, and then only that
//! exact origin.

use emerald_fetch::{FetchError, Origin};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::AppState;
use crate::suggestions::prompt::{ANTHROPIC_VERSION, ClaudeError, Usage, status_message};
use crate::usage;

/// A ranked list is a few KB.
const ANSWER_LIMIT: usize = 2 * 1024 * 1024;
/// Of a provider's own error text.
const ERROR_LEN: usize = 300;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Provider {
    Anthropic,
    OpenaiCompatible,
}

impl Provider {
    pub fn as_str(self) -> &'static str {
        match self {
            Provider::Anthropic => "anthropic",
            Provider::OpenaiCompatible => "openai_compatible",
        }
    }
}

/// Cents per million tokens.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Prices {
    #[serde(rename = "inputCentsPerMTok")]
    pub input: f64,
    #[serde(rename = "outputCentsPerMTok")]
    pub output: f64,
}

/// One resolved destination. Not Debug: it holds the key.
#[derive(Clone)]
pub struct Target {
    pub provider: Provider,
    pub model: String,
    /// openai_compatible only, without a trailing slash.
    pub base_url: Option<String>,
    pub key: Option<String>,
    /// On an origin the administrator allowed.
    pub local: bool,
    pub prices: Option<Prices>,
}

pub struct Answer {
    /// In the Messages API shape, whoever answered.
    pub message: Value,
    /// What the provider says the call cost.
    pub reported_cents: Option<f64>,
}

impl Target {
    fn host_is(&self, host: &str) -> bool {
        self.base_url
            .as_deref()
            .and_then(|u| emerald_fetch::Url::parse(u).ok())
            .is_some_and(|u| u.host_str() == Some(host))
    }

    /// Prices to count tokens with; None when nobody named any.
    fn rates(&self) -> Option<Prices> {
        match self.provider {
            Provider::Anthropic => Some(usage::claude_prices(&self.model)),
            Provider::OpenaiCompatible => self.prices.or(self.local.then_some(Prices {
                input: 0.0,
                output: 0.0,
            })),
        }
    }

    /// OpenRouter states each call's cost in its answer.
    fn reports_cost(&self) -> bool {
        self.host_is("openrouter.ai")
    }

    /// Whether spending can be counted at all.
    pub fn priced(&self) -> bool {
        self.rates().is_some() || self.reports_cost()
    }

    /// A local server nobody put a price on: it can not add to any spending.
    pub fn free(&self) -> bool {
        self.local
            && self
                .prices
                .is_none_or(|p| p.input == 0.0 && p.output == 0.0)
    }

    /// None when the cost of these tokens is not known.
    pub fn cost_cents(&self, u: &Usage, reported: Option<f64>) -> Option<f64> {
        reported
            .filter(|_| self.reports_cost())
            .or_else(|| self.rates().map(|p| usage::compute_cost_cents(u, p)))
    }

    /// An error must never carry the key back, even if the provider echoes it.
    fn scrub(&self, message: String) -> String {
        match self.key.as_deref().filter(|k| !k.is_empty()) {
            Some(key) => message.replace(key, "[key]"),
            None => message,
        }
    }
}

/// Models that take `temperature` and a forced `tool_choice`. Newer ones
/// answer either with a 400.
fn takes_forced_tool(model: &str) -> bool {
    let newer = ["claude-opus-4-7", "claude-opus-4-8"];
    let older = [
        "claude-3",
        "claude-haiku-4",
        "claude-sonnet-4",
        "claude-opus-4",
    ];
    older.iter().any(|p| model.starts_with(p)) && !newer.iter().any(|p| model.starts_with(p))
}

/// The same request for a current Claude model: the prompt already asks for
/// the tool by name, and low effort keeps its thinking inside the deadline.
fn for_current_claude(body: &Value) -> Value {
    let mut body = body.clone();
    if let Some(o) = body.as_object_mut() {
        o.remove("temperature");
        if o.contains_key("tool_choice") {
            o.insert(
                "tool_choice".into(),
                json!({ "type": "auto", "disable_parallel_tool_use": true }),
            );
            o.insert("max_tokens".into(), 8192.into());
        }
        o.insert("output_config".into(), json!({ "effort": "low" }));
    }
    body
}

/// Send one Messages-shaped request to the target, once.
pub async fn send(st: &AppState, target: &Target, body: &Value) -> Result<Answer, ClaudeError> {
    let sent = match target.provider {
        Provider::Anthropic => anthropic(st, target, body).await,
        Provider::OpenaiCompatible => openai(st, target, body).await,
    };
    sent.map_err(|e| ClaudeError {
        message: target.scrub(e.message),
        ..e
    })
}

fn fail(message: impl Into<String>) -> ClaudeError {
    ClaudeError {
        message: message.into(),
        status: None,
    }
}

async fn anthropic(st: &AppState, target: &Target, body: &Value) -> Result<Answer, ClaudeError> {
    let current;
    let body = if takes_forced_tool(&target.model) {
        body
    } else {
        current = for_current_claude(body);
        &current
    };
    let transport = |e: FetchError| fail(e.without_url().to_string());
    let base = &st.config.ext.anthropic_base;
    let res = st
        .upstream
        .service(base)
        .post(format!("{base}/v1/messages"))
        .header("x-api-key", target.key.as_deref().unwrap_or_default())
        .header("anthropic-version", ANTHROPIC_VERSION)
        .json(body)
        .send()
        .await
        .map_err(transport)?;
    let status = res.status().as_u16();
    let text = res
        .text()
        .await
        .map_err(|e| fail(e.without_url().to_string()))?;
    if !(200..300).contains(&status) {
        return Err(ClaudeError {
            message: status_message(status, &text),
            status: Some(status),
        });
    }
    Ok(Answer {
        message: serde_json::from_str(&text).map_err(|e| fail(e.to_string()))?,
        reported_cents: None,
    })
}

async fn openai(st: &AppState, target: &Target, body: &Value) -> Result<Answer, ClaudeError> {
    // Refusals name addresses and DNS answers: those stay in the log.
    let transport = |e: FetchError| {
        if e.blocked().is_some() {
            tracing::warn!(event = "ai", error = %e.without_url(), "AI address refused");
            return fail("the address is not allowed");
        }
        fail(e.without_url().to_string())
    };
    let base = target.base_url.as_deref().unwrap_or_default();
    let url = format!("{base}/chat/completions");
    let req = if target.local {
        st.upstream.service(base).post(url)
    } else {
        st.upstream.public().post(url)
    };
    let req = match &target.key {
        Some(key) => req.bearer_auth(key),
        None => req,
    };
    let mut body = chat_body(body, target.host_is("api.openai.com"));
    if target.reports_cost() {
        body["usage"] = json!({ "include": true });
    }
    let res = req.json(&body).send().await.map_err(transport)?;
    let status = res.status().as_u16();
    let bytes = emerald_fetch::read_capped(res, ANSWER_LIMIT)
        .await
        .map_err(transport)?;
    let text = String::from_utf8_lossy(&bytes);
    if !(200..300).contains(&status) {
        let said = serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|v| v["error"]["message"].as_str().map(String::from));
        let message = match said {
            Some(m) => format!("{status} {m}"),
            None => status_message(status, &text),
        };
        // Scrubbed before the cut, which could leave half a key behind.
        return Err(ClaudeError {
            message: auth::js_slice(&target.scrub(message), ERROR_LEN).to_string(),
            status: Some(status),
        });
    }
    let v: Value = serde_json::from_str(&text).map_err(|e| fail(e.to_string()))?;
    let reported_cents = v["usage"]["cost"]
        .as_f64()
        .filter(|c| c.is_finite() && *c >= 0.0)
        .map(|usd| usd * 100.0);
    Ok(Answer {
        message: from_chat(&v).ok_or_else(|| fail("the answer has no choices"))?,
        reported_cents,
    })
}

fn text_of(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|b| b["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n\n"),
        _ => String::new(),
    }
}

/// The Messages request respelled for Chat Completions, adding nothing.
/// `openai`: OpenAI itself wants `max_completion_tokens`, and its reasoning
/// models refuse a temperature.
pub fn chat_body(body: &Value, openai: bool) -> Value {
    let mut messages = vec![];
    let system = text_of(&body["system"]);
    if !system.is_empty() {
        messages.push(json!({ "role": "system", "content": system }));
    }
    for m in body["messages"].as_array().into_iter().flatten() {
        let blocks = m["content"].as_array().map_or(&[][..], Vec::as_slice);
        let calls: Vec<Value> = blocks
            .iter()
            .filter(|b| b["type"] == "tool_use")
            .map(|b| {
                json!({
                    "id": b["id"],
                    "type": "function",
                    "function": { "name": b["name"], "arguments": b["input"].to_string() },
                })
            })
            .collect();
        if !calls.is_empty() {
            messages.push(json!({ "role": "assistant", "content": null, "tool_calls": calls }));
            continue;
        }
        let results: Vec<Value> = blocks
            .iter()
            .filter(|b| b["type"] == "tool_result")
            .map(|b| {
                json!({
                    "role": "tool",
                    "tool_call_id": b["tool_use_id"],
                    "content": text_of(&b["content"]),
                })
            })
            .collect();
        if results.is_empty() {
            messages.push(json!({ "role": m["role"], "content": text_of(&m["content"]) }));
        } else {
            messages.extend(results);
        }
    }
    let mut out = Map::new();
    out.insert("model".into(), body["model"].clone());
    let limit = if openai {
        "max_completion_tokens"
    } else {
        "max_tokens"
    };
    out.insert(limit.into(), body["max_tokens"].clone());
    if let Some(t) = body.get("temperature").filter(|_| !openai) {
        out.insert("temperature".into(), t.clone());
    }
    out.insert("messages".into(), messages.into());
    if let Some(tools) = body["tools"].as_array() {
        let tools: Vec<Value> = tools
            .iter()
            .map(|t| {
                json!({
                    "type": "function",
                    "function": {
                        "name": t["name"],
                        "description": t["description"],
                        "parameters": t["input_schema"],
                    },
                })
            })
            .collect();
        out.insert("tools".into(), tools.into());
        out.insert(
            "tool_choice".into(),
            json!({ "type": "function", "function": { "name": body["tool_choice"]["name"] } }),
        );
    }
    Value::Object(out)
}

/// A Chat Completions answer in the Messages shape. Small local models often
/// write the picks as text instead of calling the tool; that counts too.
fn from_chat(v: &Value) -> Option<Value> {
    let choice = v["choices"].as_array()?.first()?;
    let message = &choice["message"];
    let call = message["tool_calls"]
        .as_array()
        .and_then(|calls| calls.first())
        .map(|c| match &c["function"]["arguments"] {
            Value::String(s) => serde_json::from_str(s).unwrap_or(Value::Null),
            other => other.clone(),
        });
    let text = message["content"].as_str().unwrap_or_default();
    let written = || {
        let body = text.get(text.find('{')?..=text.rfind('}')?)?;
        serde_json::from_str::<Value>(body)
            .ok()
            .filter(|v| v["picks"].is_array())
    };
    let content = match call.or_else(written) {
        Some(input) => json!([{ "type": "tool_use", "input": input }]),
        None => json!([{ "type": "text", "text": text }]),
    };
    let u = &v["usage"];
    Some(json!({
        "model": v["model"],
        "content": content,
        "stop_reason": if choice["finish_reason"] == "length" { "max_tokens" } else { "tool_use" },
        "usage": { "input_tokens": u["prompt_tokens"], "output_tokens": u["completion_tokens"] },
    }))
}

/// Whether `url` is on one of the allowed origins.
pub fn on_allowed_origin(url: &str, allowed: &[String]) -> bool {
    let origin = Origin::parse(url);
    origin.is_some() && allowed.iter().any(|a| Origin::parse(a) == origin)
}
