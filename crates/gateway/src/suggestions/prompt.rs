//! The paid-provider side of the suggestions route: the privacy-bounded system
//! prompt, allowlisted coarse genre profile, pre-screened public candidate pool
//! block, forced tool-use contract and the Messages API call with its deadline
//! and one 529/503 retry.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use serde_json::{Map, Value, json};

use super::{Item, LibItem, genre_counts, tmdb};
use crate::AppState;
use crate::ai::provider::{self, Provider, Target};
use crate::routes::truthy;
use crate::stores::{Kind, sanitize_title};

/// Headroom over the 20-card strip for local validation drops.
pub const CLAUDE_OVERFETCH: usize = 30;
/// 30 picks with reasons fit with room to spare.
const MAX_TOKENS: u32 = 4096;
/// Enough spread that refreshes differ, still in the "obvious yes" zone.
const TEMPERATURE: f64 = 0.7;
/// Maximum allowlisted genres emitted in the coarse genre profile.
const COARSE_GENRE_CAP: usize = 5;
/// The per-attempt deadline; its text is what the usage log records.
pub const CLAUDE_TIMEOUT_MS: u64 = 20_000;
pub const ANTHROPIC_VERSION: &str = "2023-06-01";
const TOOL_NAME: &str = "submit_recommendations";
const RETRY_TOOL_USE_ID: &str = "toolu_retry_1";

const SYSTEM_PROMPT: &str = r#"You are a media ranking agent. Given an approximate target genre mix and an optional pre-screened public candidate pool, return ranked recommendations that match the target genres and balance quality with broad appeal.

Rules:
- Mirror the target genre proportions when provided. Do NOT over-index on any single genre cluster when multiple genres are listed.
- When a CANDIDATE POOL is provided, pick primarily from that numbered list and rank the strongest matches first.
- Only reach outside the candidate pool when it lacks enough strong options to fill the requested count.
- Prefer well-regarded, mainstream-adjacent titles. Critical reception and audience acclaim are strong signals; obscurity for its own sake is not.
- Real, released titles only. No imaginary or future-dated releases.
- Be exact with titles and years so they can be looked up in TMDB.
- COUNT CONTRACT: always fill the requested number of picks. A short list or empty array is a failure; if obvious choices run short, return your best adjacent attempts rather than fewer picks than requested.

Output is consumed by code — return tool input only, no commentary."#;

const TOOL_DESCRIPTION: &str = r#"Submit the ranked list of recommended titles. Prefer titles from the CANDIDATE POOL when provided. Each entry MUST be a real, released title. For each pick, include a concise `reason` (≤90 chars) describing its genre, tone, or critical appeal — e.g. "acclaimed prestige crime drama", "tense sci-fi thriller with strong ensemble"."#;

const REASON_DESCRIPTION: &str = r#"Concise one-clause pitch (≤90 chars) describing genre, tone, or critical appeal — e.g. "acclaimed prestige crime drama" or "sharp dark comedy with strong cast"."#;

/// Allowlisted coarse genre weight: a static TMDB genre label paired with a
/// 10%-bucketed approximate share (10..=100).
pub type CoarseGenre = (&'static str, u8);

/// `["Drama 38%", ...]`, weighted by genre tags (used locally for `_diag`).
pub fn compute_genre_distribution(library: &[LibItem], top_n: usize) -> Vec<String> {
    let counts = genre_counts(library);
    let total: usize = counts.iter().map(|(_, n)| n).sum();
    if total == 0 {
        return vec![];
    }
    counts
        .iter()
        .take(top_n)
        .map(|(g, n)| {
            let pct = (*n as f64 / total as f64 * 100.0).round() as i64;
            format!("{g} {pct}%")
        })
        .collect()
}

/// Aggregate allowlisted coarse genre profile for the paid provider. Unknown
/// or raw tags are dropped, per-item aliases are deduped, proportions are
/// rounded to 10% buckets, and ties break alphabetically so library order
/// never leaks.
pub fn build_coarse_genre_profile(kind: Kind, library: &[LibItem]) -> Vec<CoarseGenre> {
    let mut counts: HashMap<&'static str, usize> = HashMap::new();
    for it in library {
        let mut seen_ids = HashSet::new();
        for g in &it.genres {
            if let Some((id, label)) = tmdb::allowlisted_genre(kind, g)
                && seen_ids.insert(id)
            {
                *counts.entry(label).or_default() += 1;
            }
        }
    }
    let total: usize = counts.values().sum();
    if total == 0 {
        return vec![];
    }
    let mut ranked: Vec<(&'static str, usize)> = counts.into_iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    ranked
        .into_iter()
        .take(COARSE_GENRE_CAP)
        .map(|(label, n)| {
            let raw = (n as f64 / total as f64) * 100.0;
            let bucket = (((raw / 10.0).round() as i64).clamp(1, 10) * 10) as u8;
            (label, bucket)
        })
        .collect()
}

/// Renders the allowlisted coarse genre profile, or empty when none exist.
pub fn build_genre_profile_block(profile: &[CoarseGenre]) -> String {
    if profile.is_empty() {
        return String::new();
    }
    let parts: Vec<String> = profile
        .iter()
        .map(|(label, pct)| format!("{label} ~{pct}%"))
        .collect();
    format!(
        "TARGET GENRE MIX (approximate coarse proportions across your picks): {}",
        parts.join(", ")
    )
}

/// Sanitizes pre-screened public TMDB candidates into `(title, year?)` pairs.
pub fn sanitized_candidates(candidates: &[Item]) -> Vec<(String, Option<i64>)> {
    candidates
        .iter()
        .filter_map(|c| {
            let title = sanitize_title(&c.title);
            (!title.is_empty()).then_some((title, c.year.filter(|y| *y != 0)))
        })
        .collect()
}

/// A numbered list of pre-screened public TMDB titles to rank.
pub fn build_candidate_pool_block(candidates: &[Item]) -> String {
    format_candidate_pool(&sanitized_candidates(candidates))
}

fn format_candidate_pool(clean: &[(String, Option<i64>)]) -> String {
    if clean.is_empty() {
        return String::new();
    }
    let lines = clean
        .iter()
        .enumerate()
        .map(|(i, (title, year))| match year {
            Some(y) => format!("{}. {title} ({y})", i + 1),
            None => format!("{}. {title}", i + 1),
        })
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "CANDIDATE POOL \u{2014} {} public candidate titles matching the target genres. \
         RANK these by quality, appeal, and fit for the target genre mix. \
         Pick your recommendations PRIMARILY from this list \u{2014} only reach outside it when the pool lacks enough strong options to fill the requested count.\n\n{lines}",
        clean.len()
    )
}

/// 16 hex characters of per-request entropy outside the cached prefix.
pub fn refresh_salt() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..16].to_string()
}

fn user_ask(kind: Kind, n: usize, salt: &str, focus_genres: &[&'static str]) -> String {
    let what = match kind {
        Kind::Movie => "movies",
        Kind::Tv => "TV shows",
    };
    let genre_clause = if focus_genres.is_empty() {
        String::new()
    } else {
        format!(
            "\n\nGENRE FOCUS this call: {}. Lean into these genres while keeping the overall mix balanced.",
            focus_genres.join(" and ")
        )
    };
    format!(
        "[Request salt: {salt}]\n\n\
         Recommend exactly {n} {what} by calling {TOOL_NAME}. \
         Match the target genre proportions when provided and pick primarily from the CANDIDATE POOL when present.\n\n\
         Return {n} real, released picks, never fewer; if the candidate pool runs short, add well-regarded adjacent titles matching the target genres.{genre_clause}"
    )
}

fn submit_tool() -> Value {
    json!({
        "name": TOOL_NAME,
        "description": TOOL_DESCRIPTION,
        "input_schema": {
            "type": "object",
            "properties": {
                "picks": {
                    "type": "array",
                    "description": "Ordered list, most-likely-loved first.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "title": { "type": "string" },
                            "year": { "type": "integer" },
                            "reason": { "type": "string", "description": REASON_DESCRIPTION },
                        },
                        "required": ["title"],
                        "additionalProperties": false,
                    },
                },
            },
            "required": ["picks"],
            "additionalProperties": false,
        },
    })
}

/// Privacy-bounded prompt blocks: only the allowlisted coarse genre profile
/// and the pre-screened public TMDB candidate pool.
pub struct Blocks {
    pub genre_profile: Vec<CoarseGenre>,
    pub pool: String,
    pub public_candidates: Vec<(String, Option<i64>)>,
}

impl Blocks {
    pub fn new(genre_profile: Vec<CoarseGenre>, candidates: &[Item]) -> Blocks {
        let public_candidates = sanitized_candidates(candidates);
        let pool = format_candidate_pool(&public_candidates);
        Blocks {
            genre_profile,
            pool,
            public_candidates,
        }
    }

    /// Static system instructions (cached), followed by the allowlisted coarse
    /// genre profile and pre-screened public candidate pool.
    fn system(&self) -> Value {
        let mut out = vec![json!({
            "type": "text",
            "text": SYSTEM_PROMPT,
            "cache_control": { "type": "ephemeral" },
        })];
        let profile = build_genre_profile_block(&self.genre_profile);
        for text in [profile.as_str(), self.pool.as_str()] {
            if !text.is_empty() {
                out.push(json!({ "type": "text", "text": text }));
            }
        }
        Value::Array(out)
    }

    fn focus_genres(&self) -> Vec<&'static str> {
        self.genre_profile
            .iter()
            .take(2)
            .map(|(label, _)| *label)
            .collect()
    }
}

fn request(model: &str, system: Value, messages: Value) -> Value {
    json!({
        "model": model,
        "max_tokens": MAX_TOKENS,
        "temperature": TEMPERATURE,
        "system": system,
        "tools": [submit_tool()],
        "tool_choice": { "type": "tool", "name": TOOL_NAME, "disable_parallel_tool_use": true },
        "messages": messages,
    })
}

pub fn initial_body(model: &str, kind: Kind, b: &Blocks, salt: &str) -> Value {
    let focus = b.focus_genres();
    let ask = user_ask(kind, CLAUDE_OVERFETCH, salt, &focus);
    request(
        model,
        b.system(),
        json!([{ "role": "user", "content": ask }]),
    )
}

fn pick_year(v: &Value) -> Option<i64> {
    v.as_i64()
        .or_else(|| {
            v.as_f64()
                .filter(|f| f.is_finite() && f.fract() == 0.0)
                .map(|f| f as i64)
        })
        .filter(|y| *y != 0)
}

/// Reconstructs prior picks strictly from round-1 public candidates that match
/// the model's returned titles, dropping outside guesses, reasons, and extras.
fn sanitized_prior_input(picks: &[Pick], public_candidates: &[(String, Option<i64>)]) -> Value {
    let mut seen = HashSet::new();
    let mut clean = vec![];
    for p in picks {
        let title = sanitize_title(&p.title);
        if title.is_empty() {
            continue;
        }
        let py = pick_year(&p.year);
        let matched = public_candidates
            .iter()
            .find(|(ct, cy)| *ct == title && py.is_some() && *cy == py)
            .or_else(|| public_candidates.iter().find(|(ct, _)| *ct == title));
        if let Some((ct, cy)) = matched
            && seen.insert((ct.as_str(), *cy))
        {
            let mut obj = Map::new();
            obj.insert("title".into(), Value::String(ct.clone()));
            if let Some(y) = cy {
                obj.insert("year".into(), (*y).into());
            }
            clean.push(Value::Object(obj));
        }
    }
    json!({ "picks": clean })
}

/// The retry replays the privacy-safe initial exchange, echoes only model picks
/// that exactly match round-1 public candidates under a fixed tool ID, and asks
/// for replacement picks without disclosing ownership, exclusions, or reasons.
pub fn retry_body(
    model: &str,
    kind: Kind,
    b: &Blocks,
    prior_picks: &[Pick],
    n_needed: usize,
    salt: &str,
) -> Value {
    let tool_result = format!(
        "Additional picks are needed to complete the list. \
         Call {TOOL_NAME} again with {n_needed} replacement picks that do not repeat titles from your previous response."
    );
    let focus = b.focus_genres();
    let ask = user_ask(kind, CLAUDE_OVERFETCH, salt, &focus);
    request(
        model,
        b.system(),
        json!([
            { "role": "user", "content": ask },
            { "role": "assistant", "content": [
                {
                    "type": "tool_use",
                    "id": RETRY_TOOL_USE_ID,
                    "name": TOOL_NAME,
                    "input": sanitized_prior_input(prior_picks, &b.public_candidates),
                },
            ] },
            { "role": "user", "content": [
                { "type": "tool_result", "tool_use_id": RETRY_TOOL_USE_ID, "content": tool_result },
            ] },
        ]),
    )
}

// --- the Messages API ------------------------------------------------------------------

/// One pick as Claude sent it: `year` and `reason` stay raw (Null when
/// absent), since the validator reads them with JS semantics.
#[derive(Clone, Debug)]
pub struct Pick {
    pub title: String,
    pub year: Value,
    pub reason: Value,
}

/// Marker that the model returned a `tool_use` block (raw tool metadata is not echoed).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ToolUse;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    pub input: Option<u64>,
    pub output: Option<u64>,
    pub cache_creation: Option<u64>,
    pub cache_read: Option<u64>,
}

impl Usage {
    /// Token counts add up (0 when both are absent); a cache total of 0
    /// reads as absent.
    pub fn merge(self, b: Usage) -> Usage {
        let sum = |x: Option<u64>, y: Option<u64>| x.unwrap_or(0) + y.unwrap_or(0);
        let nonzero = |n: u64| (n != 0).then_some(n);
        Usage {
            input: Some(sum(self.input, b.input)),
            output: Some(sum(self.output, b.output)),
            cache_creation: nonzero(sum(self.cache_creation, b.cache_creation)),
            cache_read: nonzero(sum(self.cache_read, b.cache_read)),
        }
    }
}

#[derive(Clone, Debug)]
pub struct ClaudeResponse {
    pub tool_use: Option<ToolUse>,
    pub picks: Vec<Pick>,
    pub usage: Usage,
    /// What the provider itself says the call cost.
    pub reported_cents: Option<f64>,
    /// stop_reason max_tokens: the picks are cut short.
    pub truncated: bool,
}

#[derive(Clone, Debug)]
pub struct ClaudeError {
    pub message: String,
    /// The API's status; None when it never answered.
    pub status: Option<u16>,
}

/// One retry, 3 s later, for the documented transient states (529
/// Overloaded, 503); anything else, or a timeout, fails at once.
pub async fn call(
    st: &AppState,
    target: &Target,
    body: &Value,
) -> Result<ClaudeResponse, ClaudeError> {
    let t = st.suggestions.timings;
    let limit = deadline(st, target);
    let attempt = || async {
        tokio::time::timeout(limit, send(st, target, body))
            .await
            .unwrap_or_else(|_| {
                Err(ClaudeError {
                    message: match target.provider {
                        Provider::Anthropic => {
                            format!("Claude request exceeded {CLAUDE_TIMEOUT_MS}ms")
                        }
                        _ => format!("AI request exceeded {}ms", limit.as_millis()),
                    },
                    status: None,
                })
            })
    };
    match attempt().await {
        Err(e) if matches!(e.status, Some(529 | 503)) => {
            tracing::warn!(
                event = "suggestions",
                status = e.status,
                retry_delay_ms = t.anthropic_retry_delay.as_millis() as u64,
                "AI provider transient error \u{2014} retrying"
            );
            tokio::time::sleep(t.anthropic_retry_delay).await;
            attempt().await
        }
        other => other,
    }
}

async fn send(st: &AppState, target: &Target, body: &Value) -> Result<ClaudeResponse, ClaudeError> {
    let answer = provider::send(st, target, body).await?;
    let read = read_tool_use(&answer.message).ok_or_else(|| ClaudeError {
        message: "Claude response has no content array".into(),
        status: None,
    })?;
    Ok(ClaudeResponse {
        reported_cents: answer.reported_cents,
        ..read
    })
}

/// A home server writes slower than a cloud one. Twice the deadline, and twice
/// again for the one retry, still ends before a tunnel gives up at 100 s.
pub fn deadline(st: &AppState, target: &Target) -> Duration {
    let t = st.suggestions.timings.claude_timeout;
    if target.local { t * 2 } else { t }
}

/// The SDK's error text: `<status> <body.message | body JSON | body text>`.
/// The JSON is the body as sent (the SDK re-serialized it compactly).
pub(crate) fn status_message(status: u16, text: &str) -> String {
    let msg = match serde_json::from_str::<Value>(text) {
        Ok(v) if truthy(&v) => match v.get("message") {
            Some(Value::String(s)) if !s.is_empty() => s.clone(),
            Some(m) if truthy(m) => m.to_string(),
            _ => text.trim().to_string(),
        },
        _ => text.to_string(),
    };
    if msg.is_empty() {
        format!("{status} status code (no body)")
    } else {
        format!("{status} {msg}")
    }
}

pub fn usage_of(resp: &Value) -> Usage {
    let u = &resp["usage"];
    Usage {
        input: u["input_tokens"].as_u64(),
        output: u["output_tokens"].as_u64(),
        cache_creation: u["cache_creation_input_tokens"].as_u64(),
        cache_read: u["cache_read_input_tokens"].as_u64(),
    }
}

/// The first tool_use block's picks (string titles only). No block, or a
/// max_tokens cut, is logged; a missing content array is None.
pub fn read_tool_use(resp: &Value) -> Option<ClaudeResponse> {
    let usage = usage_of(resp);
    let content = resp.get("content")?.as_array()?;
    let Some(tu) = content.iter().find(|b| b["type"] == "tool_use") else {
        let types: Vec<String> = content
            .iter()
            .map(|b| crate::tmdb::js_string(&b["type"]))
            .collect();
        tracing::error!(event = "suggestions", content_types = %types.join(","), stop_reason = %resp["stop_reason"], "Claude returned no tool_use block");
        return Some(ClaudeResponse {
            tool_use: None,
            picks: vec![],
            usage,
            reported_cents: None,
            truncated: false,
        });
    };
    let truncated = resp["stop_reason"] == "max_tokens";
    if truncated {
        tracing::error!(
            event = "suggestions",
            "tool_use truncated by max_tokens \u{2014} picks list will be incomplete or empty; raise max_tokens or shrink CLAUDE_OVERFETCH"
        );
    }
    let input = tu.get("input").cloned().unwrap_or(Value::Null);
    let raw = input["picks"].as_array().map_or(&[][..], Vec::as_slice);
    let picks: Vec<Pick> = raw
        .iter()
        .filter_map(|p| {
            let title = p.as_object()?.get("title")?.as_str()?;
            (!auth::js_trim(title).is_empty()).then(|| Pick {
                title: title.to_string(),
                year: p.get("year").cloned().unwrap_or(Value::Null),
                reason: p.get("reason").cloned().unwrap_or(Value::Null),
            })
        })
        .collect();
    if !raw.is_empty() && picks.len() < raw.len() {
        tracing::warn!(
            event = "suggestions",
            filtered = raw.len() - picks.len(),
            received = raw.len(),
            "readToolUse dropped malformed picks (missing/non-string title)"
        );
    }
    Some(ClaudeResponse {
        tool_use: Some(ToolUse),
        picks,
        usage,
        reported_cents: None,
        truncated,
    })
}

/// How long the transient retry waits.
pub const ANTHROPIC_RETRY_DELAY: Duration = Duration::from_secs(3);
