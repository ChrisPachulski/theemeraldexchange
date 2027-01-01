//! The per-AI-call usage log (services/usageLog.ts) and /api/usage
//! (routes/usage.ts): one data/usage.jsonl line per provider call, success
//! or error, with tokens and estimated cost, behind the API-key card's own
//! summary, the admin dashboard and the spending caps ([`crate::ai`]).
//!
//! GET /api/usage/me     the caller's last-30-day summary (zeros if none)
//! GET /api/usage/admin  every user's (admin)
//! GET /api/usage/log    the newest raw events, ?limit=1..200 (admin)

use axum::Router;
use axum::extract::{Query, State};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use indexmap::IndexMap;
use serde::Serialize;
use serde_json::value::RawValue;
use serde_json::{Value, json};

use crate::AppState;
use crate::ai::provider::{Prices, Provider};
use crate::app::js_number;
use crate::jsonl::JsonlLog;
use crate::routes::js_str_number;
use crate::stores::Kind;
use crate::suggestions::prompt::Usage;

const THIRTY_DAYS_MS: f64 = 30.0 * 24.0 * 3600.0 * 1000.0;
/// Bounds a summary scan (~30 MB) if a clock jump hides the cutoff.
const SUMMARY_HARD_CAP: usize = 100_000;

/// One line, in the TS key order; absent fields are left out.
#[derive(Debug, Serialize)]
pub struct Event<'a> {
    pub ts: String,
    pub sub: &'a str,
    pub username: &'a str,
    #[serde(rename = "type")]
    pub event: &'static str,
    /// Left out for Anthropic, so older lines and its own read the same.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<&'static str>,
    pub model: &'a str,
    /// None for a settings test.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<Kind>,
    #[serde(rename = "callCount", skip_serializing_if = "Option::is_none")]
    pub call_count: Option<u32>,
    #[serde(rename = "inputTokens", skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(rename = "outputTokens", skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(
        rename = "cacheCreationInputTokens",
        skip_serializing_if = "Option::is_none"
    )]
    pub cache_creation_input_tokens: Option<u64>,
    #[serde(
        rename = "cacheReadInputTokens",
        skip_serializing_if = "Option::is_none"
    )]
    pub cache_read_input_tokens: Option<u64>,
    #[serde(rename = "costCents", skip_serializing_if = "Option::is_none")]
    pub cost_cents: Option<serde_json::Number>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<&'a str>,
}

impl<'a> Event<'a> {
    fn new(
        sub: &'a str,
        username: &'a str,
        event: &'static str,
        model: &'a str,
        kind: Kind,
    ) -> Event<'a> {
        Event {
            ts: auth::now_iso(),
            sub,
            username,
            event,
            provider: None,
            model,
            kind: Some(kind),
            call_count: None,
            input_tokens: None,
            output_tokens: None,
            cache_creation_input_tokens: None,
            cache_read_input_tokens: None,
            cost_cents: None,
            error: None,
        }
    }

    pub fn call(
        sub: &'a str,
        username: &'a str,
        model: &'a str,
        kind: Kind,
        calls: u32,
        u: &Usage,
        cost: f64,
    ) -> Event<'a> {
        Event {
            call_count: Some(calls),
            input_tokens: u.input,
            output_tokens: u.output,
            cache_creation_input_tokens: u.cache_creation,
            cache_read_input_tokens: u.cache_read,
            cost_cents: Some(js_number(cost)),
            ..Event::new(sub, username, "claude_call", model, kind)
        }
    }

    pub fn error(
        sub: &'a str,
        username: &'a str,
        model: &'a str,
        kind: Kind,
        error: &'a str,
    ) -> Event<'a> {
        Event {
            error: Some(error),
            ..Event::new(sub, username, "claude_error", model, kind)
        }
    }
}

pub async fn append(log: &JsonlLog, ev: &Event<'_>) -> std::io::Result<()> {
    log.append(&serde_json::to_string(ev)?).await
}

/// Anthropic's list prices in cents per million tokens, by model name (checked
/// 2026-12-10). A name not listed counts as the dearest, so a cap never
/// undercounts it.
pub fn claude_prices(model: &str) -> Prices {
    const TABLE: &[(&str, f64, f64)] = &[
        // First match wins: longer names before the families they belong to.
        ("claude-haiku-5", 10.0, 50.0),
        ("claude-haiku-4", 100.0, 500.0),
        ("claude-sonnet-5", 200.0, 1000.0),
        ("claude-sonnet-4", 300.0, 1500.0),
        ("claude-opus-5-5", 400.0, 2000.0),
        ("claude-opus-5-6", 400.0, 2000.0),
        ("claude-opus-5", 500.0, 2500.0),
        ("claude-opus-4-5", 500.0, 2500.0),
        ("claude-opus-4-6", 500.0, 2500.0),
        ("claude-opus-4-7", 500.0, 2500.0),
        ("claude-opus-4-8", 500.0, 2500.0),
        ("claude-fable-5-2", 800.0, 4000.0),
        ("claude-fable-5", 1000.0, 5000.0),
    ];
    let (_, input, output) = TABLE
        .iter()
        .find(|(name, ..)| model.starts_with(name))
        .unwrap_or(&("", 1500.0, 7500.0));
    Prices {
        input: *input,
        output: *output,
    }
}

/// Cents, to 4 decimals. A cache write costs 1.25 times the input price and
/// a cache read a tenth of it (some models charge less for a read).
pub fn compute_cost_cents(u: &Usage, p: Prices) -> f64 {
    let n = |x: Option<u64>| x.unwrap_or(0) as f64;
    let cents = n(u.input) * (p.input / 1_000_000.0)
        + n(u.output) * (p.output / 1_000_000.0)
        + n(u.cache_creation) * (p.input * 1.25 / 1_000_000.0)
        + n(u.cache_read) * (p.input * 0.1 / 1_000_000.0);
    (cents * 10000.0).round() / 10000.0
}

/// An amount for the wire: cents to 4 decimals.
pub fn cents(n: f64) -> Value {
    Value::Number(js_number((n * 10000.0).round() / 10000.0))
}

/// What an event says about its provider.
pub fn provider_field(p: Provider) -> Option<&'static str> {
    (p != Provider::Anthropic).then_some(p.as_str())
}

/// The newest `limit` events (each line that parses, served as written),
/// spilling into the rotated file.
pub async fn recent(log: &JsonlLog, limit: usize) -> Vec<Box<RawValue>> {
    let parse = |lines: Vec<String>| -> Vec<Box<RawValue>> {
        lines
            .into_iter()
            .filter_map(|l| RawValue::from_string(l).ok())
            .collect()
    };
    let mut out = parse(log.tail(log.path().into(), limit).await);
    if out.len() < limit {
        out.extend(parse(log.tail(log.rotated(), limit - out.len()).await));
    }
    out
}

/// `new Date(ts).getTime()`: NaN when unparsable (and NaN is never "older").
fn ts_ms(ev: &Value) -> f64 {
    match &ev["ts"] {
        Value::String(s) => chrono::DateTime::parse_from_rfc3339(s)
            .map_or(f64::NAN, |d| d.timestamp_millis() as f64),
        Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
        _ => f64::NAN,
    }
}

/// Newest-first events of `path` until the first one older than the cutoff.
async fn until_cutoff(
    log: &JsonlLog,
    path: std::path::PathBuf,
    cutoff: f64,
    cap: usize,
) -> Vec<Value> {
    log.tail(path, cap)
        .await
        .into_iter()
        .filter_map(|l| serde_json::from_str::<Value>(&l).ok())
        .take_while(|ev| ts_ms(ev).partial_cmp(&cutoff) != Some(std::cmp::Ordering::Less))
        .take(cap)
        .collect()
}

#[derive(Debug, Default, PartialEq)]
pub struct Summary {
    pub sub: String,
    pub username: Value,
    pub calls: f64,
    pub errors: f64,
    pub input_tokens: f64,
    pub output_tokens: f64,
    pub cache_creation_input_tokens: f64,
    pub cache_read_input_tokens: f64,
    pub cost_cents: f64,
    /// Calls per provider and model, the most recently used first.
    pub models: Vec<ModelUse>,
}

#[derive(Debug, Default, PartialEq)]
pub struct ModelUse {
    pub provider: String,
    pub model: String,
    pub calls: f64,
    pub cost_cents: f64,
}

impl Summary {
    fn add_model(&mut self, ev: &Value, calls: f64, cost_cents: f64) {
        let provider = ev["provider"].as_str().unwrap_or("anthropic");
        let model = ev["model"].as_str().unwrap_or_default();
        let known = |m: &ModelUse| m.provider == provider && m.model == model;
        let i = self.models.iter().position(known).unwrap_or_else(|| {
            self.models.push(ModelUse {
                provider: provider.into(),
                model: model.into(),
                ..ModelUse::default()
            });
            self.models.len() - 1
        });
        self.models[i].calls += calls;
        self.models[i].cost_cents += cost_cents;
    }

    /// With the member's own cap and what is left of it.
    async fn json_with_cap(&self, st: &AppState) -> Result<Value, auth::Error> {
        let cap = crate::ai::member_cap(&st.auth.pool, &self.sub).await?;
        let mut v = self.json();
        for (k, f) in crate::ai::cap_fields(cap, self.cost_cents) {
            v[k] = f;
        }
        Ok(v)
    }

    pub fn json(&self) -> Value {
        let n = |f: f64| Value::Number(js_number(f));
        json!({
            "sub": self.sub,
            "username": self.username,
            "calls": n(self.calls),
            "errors": n(self.errors),
            "inputTokens": n(self.input_tokens),
            "outputTokens": n(self.output_tokens),
            "cacheCreationInputTokens": n(self.cache_creation_input_tokens),
            "cacheReadInputTokens": n(self.cache_read_input_tokens),
            "costCents": n(self.cost_cents),
            "models": self.models.iter().map(|m| json!({
                "provider": m.provider,
                "model": m.model,
                "calls": n(m.calls),
                "costCents": n(m.cost_cents),
            })).collect::<Vec<_>>(),
        })
    }
}

/// Per-user totals since `since_ms`, most expensive first; spans the rotated
/// file when the window crosses a rotation.
pub async fn summarize(log: &JsonlLog, since_ms: f64) -> Vec<Summary> {
    let mut events = until_cutoff(log, log.path().into(), since_ms, SUMMARY_HARD_CAP).await;
    let remaining = SUMMARY_HARD_CAP.saturating_sub(events.len());
    if remaining > 0 {
        events.extend(until_cutoff(log, log.rotated(), since_ms, remaining).await);
    }
    let mut by_user: IndexMap<String, Summary> = IndexMap::new();
    let num = |ev: &Value, k: &str| ev[k].as_f64().unwrap_or(0.0);
    for ev in &events {
        let Some(sub) = ev["sub"].as_str() else {
            continue;
        };
        let row = by_user.entry(sub.to_string()).or_insert_with(|| Summary {
            sub: sub.to_string(),
            username: ev.get("username").cloned().unwrap_or(Value::Null),
            ..Summary::default()
        });
        match ev["type"].as_str() {
            Some("claude_call") => {
                let calls = ev["callCount"].as_f64().unwrap_or(1.0);
                row.calls += calls;
                row.add_model(ev, calls, num(ev, "costCents"));
            }
            Some("claude_error") => row.errors += 1.0,
            _ => {}
        }
        row.input_tokens += num(ev, "inputTokens");
        row.output_tokens += num(ev, "outputTokens");
        row.cache_creation_input_tokens += num(ev, "cacheCreationInputTokens");
        row.cache_read_input_tokens += num(ev, "cacheReadInputTokens");
        row.cost_cents += num(ev, "costCents");
    }
    let mut rows: Vec<Summary> = by_user.into_values().collect();
    rows.sort_by(|a, b| b.cost_cents.total_cmp(&a.cost_cents));
    rows
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/usage/me", get(me))
        .route("/api/usage/admin", get(admin))
        .route("/api/usage/log", get(log))
}

pub(crate) fn since() -> f64 {
    chrono::Utc::now().timestamp_millis() as f64 - THIRTY_DAYS_MS
}

/// Always a row, so the SPA has no cold path.
async fn me(
    State(st): State<AppState>,
    auth::RequireAuth(p): auth::RequireAuth,
) -> Result<Response, auth::Error> {
    let s = &p.session;
    let row = summarize(&st.usage, since())
        .await
        .into_iter()
        .find(|r| r.sub == s.sub)
        .unwrap_or_else(|| Summary {
            sub: s.sub.clone(),
            username: s.username.clone().into(),
            ..Summary::default()
        });
    Ok(axum::Json(row.json_with_cap(&st).await?).into_response())
}

async fn admin(
    State(st): State<AppState>,
    _admin: auth::RequireAdmin,
) -> Result<Response, auth::Error> {
    let mut rows = vec![];
    for row in summarize(&st.usage, since()).await {
        rows.push(row.json_with_cap(&st).await?);
    }
    Ok(axum::Json(rows).into_response())
}

async fn log(
    State(st): State<AppState>,
    _admin: auth::RequireAdmin,
    Query(q): Query<Vec<(String, String)>>,
) -> Response {
    let n = q
        .iter()
        .find(|(k, _)| k == "limit")
        .map_or(f64::NAN, |(_, v)| js_str_number(v));
    let limit = if n.is_finite() && n > 0.0 {
        (n.floor() as usize).min(200)
    } else {
        50
    };
    axum::Json(recent(&st.usage, limit).await).into_response()
}

#[cfg(test)]
mod tests;
