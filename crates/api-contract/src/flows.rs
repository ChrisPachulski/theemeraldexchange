//! Shared conformance vectors (tests/vectors/api-<service>.json): ordered
//! request/response steps any client or server implementation can replay.
//!
//! A step names who sends it (`as`), the request, the expected status, a
//! subset the response body must contain, and values to capture for later
//! steps (`{{name}}` placeholders). The Rust services replay them in-process
//! against their real routers; contract/tools/conformance.mjs replays the
//! gateway-level files against a booted gateway; native clients (Roku,
//! Android, Swift) can replay them against a server or use the recorded
//! shapes as fixtures.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::part::{Exchange, Recorder, json_body};

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct VectorFile {
    pub description: String,
    /// The contract part the operations belong to.
    pub service: String,
    /// What the server must hold before the flows run.
    #[serde(default)]
    pub fixture: Value,
    pub flows: Vec<Flow>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Flow {
    pub name: String,
    /// Upstream stand-ins the flow needs (`media-core-stub` ...); a runner
    /// that cannot provide one skips the flow.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requires: Vec<String>,
    pub steps: Vec<Step>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Step {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    /// `anonymous`, `member`, `admin`, `restricted` (a member whose policy
    /// denies every section) or `bearer:{{token}}`.
    #[serde(rename = "as")]
    pub actor: String,
    pub method: String,
    /// The operation's path template in the contract.
    pub template: String,
    /// The concrete path and query (may hold `{{captures}}`).
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<Value>,
    pub status: u16,
    /// A subset the JSON response must contain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_contains: Option<Value>,
    /// name -> JSON pointer into the response body.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub capture: BTreeMap<String, String>,
}

pub fn load(rel: &str) -> VectorFile {
    let path = crate::repo_root().join(rel);
    let raw = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    serde_json::from_str(&raw).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// A request ready to send.
#[derive(Clone, Debug)]
pub struct Outgoing {
    pub actor: String,
    pub method: String,
    pub path: String,
    pub body: Option<Value>,
}

pub struct Reply {
    pub status: u16,
    pub content_type: String,
    pub bytes: Vec<u8>,
}

/// Replays one flow step by step.
pub struct FlowRun<'a> {
    flow: &'a Flow,
    next: usize,
    vars: BTreeMap<String, String>,
}

fn fill(s: &str, vars: &BTreeMap<String, String>) -> String {
    let mut out = s.to_string();
    for (k, v) in vars {
        out = out.replace(&format!("{{{{{k}}}}}"), v);
    }
    out
}

fn fill_value(v: &Value, vars: &BTreeMap<String, String>) -> Value {
    match v {
        Value::String(s) => Value::String(fill(s, vars)),
        Value::Array(a) => Value::Array(a.iter().map(|x| fill_value(x, vars)).collect()),
        Value::Object(o) => Value::Object(
            o.iter()
                .map(|(k, x)| (k.clone(), fill_value(x, vars)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// `want` is contained in `got`: objects by key, everything else by equality.
pub fn contains(got: &Value, want: &Value) -> bool {
    match (got, want) {
        (Value::Object(g), Value::Object(w)) => w
            .iter()
            .all(|(k, wv)| g.get(k).is_some_and(|gv| contains(gv, wv))),
        (Value::Array(g), Value::Array(w)) => {
            g.len() == w.len() && g.iter().zip(w).all(|(a, b)| contains(a, b))
        }
        _ => got == want,
    }
}

impl<'a> FlowRun<'a> {
    pub fn new(flow: &'a Flow) -> FlowRun<'a> {
        FlowRun {
            flow,
            next: 0,
            vars: BTreeMap::new(),
        }
    }

    pub fn next_request(&self) -> Option<Outgoing> {
        let step = self.flow.steps.get(self.next)?;
        Some(Outgoing {
            actor: fill(&step.actor, &self.vars),
            method: step.method.clone(),
            path: fill(&step.path, &self.vars),
            body: step.body.as_ref().map(|b| fill_value(b, &self.vars)),
        })
    }

    /// Check the reply against the step and the contract, record it, and
    /// move on. Returns the step's own failures (the recorder keeps the
    /// contract's).
    pub fn accept(&mut self, sent: &Outgoing, reply: Reply, rec: &mut Recorder<'_>) -> Vec<String> {
        let step = &self.flow.steps[self.next];
        self.next += 1;
        let who = format!(
            "{} / {} {}",
            self.flow.name,
            step.method,
            if step.name.is_empty() {
                &step.path
            } else {
                &step.name
            }
        );
        let body = json_body(&reply.content_type, &reply.bytes);
        let mut failures = Vec::new();
        if reply.status != step.status {
            failures.push(format!(
                "{who}: expected status {}, got {} ({})",
                step.status,
                reply.status,
                String::from_utf8_lossy(&reply.bytes)
                    .chars()
                    .take(200)
                    .collect::<String>()
            ));
        }
        if let Some(want) = &step.body_contains {
            let want = fill_value(want, &self.vars);
            if !body.as_ref().is_some_and(|got| contains(got, &want)) {
                failures.push(format!("{who}: body does not contain {want}"));
            }
        }
        for (name, pointer) in &step.capture {
            match body.as_ref().and_then(|b| b.pointer(pointer)) {
                Some(Value::String(s)) => {
                    self.vars.insert(name.clone(), s.clone());
                }
                Some(other) => {
                    self.vars.insert(name.clone(), other.to_string());
                }
                None => failures.push(format!("{who}: nothing to capture at {pointer}")),
            }
        }
        rec.record(Exchange {
            method: step.method.clone(),
            template: step.template.clone(),
            path: sent.path.clone(),
            request_body: sent.body.clone(),
            status: reply.status,
            content_type: reply.content_type,
            response_body: body,
        });
        failures
    }
}

/// Send `out` through an axum router with the given extra headers.
pub async fn send(app: &axum::Router, out: &Outgoing, headers: &[(String, String)]) -> Reply {
    use tower::ServiceExt;
    let mut req = axum::http::Request::builder()
        .method(out.method.as_str())
        .uri(out.path.as_str());
    for (k, v) in headers {
        req = req.header(k.as_str(), v.as_str());
    }
    let body = match &out.body {
        Some(b) => {
            req = req.header("content-type", "application/json");
            axum::body::Body::from(b.to_string())
        }
        None => axum::body::Body::empty(),
    };
    let res = app
        .clone()
        .oneshot(req.body(body).expect("request"))
        .await
        .expect("infallible router");
    let status = res.status().as_u16();
    let content_type = res
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    let bytes = axum::body::to_bytes(res.into_body(), 8 << 20)
        .await
        .map(|b| b.to_vec())
        .unwrap_or_default();
    Reply {
        status,
        content_type,
        bytes,
    }
}

/// Replay every flow of `file` through `app`; `credentials` turns a step's
/// actor into request headers. Returns the steps' own failures.
pub async fn replay<F>(
    app: &axum::Router,
    file: &VectorFile,
    rec: &mut Recorder<'_>,
    credentials: F,
) -> Vec<String>
where
    F: Fn(&str) -> Vec<(String, String)>,
{
    let mut failures = Vec::new();
    for flow in &file.flows {
        let mut run = FlowRun::new(flow);
        while let Some(out) = run.next_request() {
            let reply = send(app, &out, &credentials(&out.actor)).await;
            failures.extend(run.accept(&out, reply, rec));
        }
    }
    failures
}
