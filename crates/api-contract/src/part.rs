//! One service's slice of the contract: its walked route table, one [`Op`]
//! per route and the component schemas those operations reference.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::schema::{self, source};
use crate::validate::validate;
use crate::walk::{RouteEntry, pairs};

/// Auth classes. The gateway's are what a client must present; a sidecar's
/// are what it demands of the gateway.
pub mod auth {
    /// No credential. The handler may still check a nonce, origin or rate limit.
    pub const PUBLIC: &str = "public";
    /// The `eex.session` cookie or a device-token `Authorization: Bearer`.
    pub const SESSION: &str = "session";
    /// A session whose reconciled role is admin.
    pub const ADMIN: &str = "admin";
    /// A signed stream token in the query string (`?t=`, `?u=` for segments).
    pub const STREAM_TOKEN: &str = "stream-token";
    /// A stream token when `?t=` is present, otherwise a session.
    pub const STREAM_TOKEN_OR_SESSION: &str = "stream-token-or-session";
    /// A shared-secret header for a service integration.
    pub const SHARED_SECRET: &str = "shared-secret";
    /// The gateway's internal-principal bearer (service to service only).
    pub const INTERNAL: &str = "internal";
    /// Unauthenticated, but only reachable on the service's private listener.
    pub const INTERNAL_OPEN: &str = "internal-open";
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Param {
    pub name: String,
    /// `path`, `query` or `header`.
    #[serde(rename = "in")]
    pub location: String,
    pub required: bool,
    pub schema: Value,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Body {
    pub content_type: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub schema: Option<Value>,
    /// One of [`source`].
    pub source: String,
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub description: String,
}

/// How a gateway route hands requests to a sidecar's own routes.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Forward {
    /// The part whose operations supply the request/response schemas.
    pub service: String,
    /// Sidecar paths under this prefix are reachable through the route.
    pub prefix: String,
    /// Sidecar paths the gateway refuses before forwarding.
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub blocked: Vec<String>,
    /// Path prefixes under which a `?t=` stream token is accepted in place
    /// of the session.
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub token_prefixes: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Op {
    pub method: String,
    /// The axum path template (`{name}` params, `{*rest}` wildcards).
    pub path: String,
    pub tag: String,
    pub summary: String,
    pub auth: String,
    /// Extra gates past the auth class: `section:live`, `rating-cap`,
    /// `rate-limited`, `trusted-origin`, `owner-or-admin` ...
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub gates: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub params: Vec<Param>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub request: Option<Body>,
    pub responses: BTreeMap<String, Body>,
    /// TV/phone client feature groups this operation belongs to.
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub client: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub forward: Option<Forward>,
    /// When the route is only registered under some configuration.
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub condition: String,
}

pub fn op(method: &str, path: &str) -> Op {
    let params = path
        .split('/')
        .filter_map(|seg| {
            let name = seg.strip_prefix('{')?.strip_suffix('}')?;
            Some(Param {
                name: name.trim_start_matches('*').to_string(),
                location: "path".into(),
                required: true,
                schema: schema::string(),
            })
        })
        .collect();
    Op {
        method: method.to_string(),
        path: path.to_string(),
        tag: String::new(),
        summary: String::new(),
        auth: String::new(),
        gates: Vec::new(),
        params,
        request: None,
        responses: BTreeMap::new(),
        client: Vec::new(),
        forward: None,
        condition: String::new(),
    }
}

impl Op {
    pub fn tag(mut self, tag: &str) -> Op {
        self.tag = tag.into();
        self
    }
    pub fn sum(mut self, summary: &str) -> Op {
        self.summary = summary.into();
        self
    }
    pub fn auth(mut self, class: &str) -> Op {
        self.auth = class.into();
        self
    }
    pub fn gate(mut self, gate: &str) -> Op {
        self.gates.push(gate.into());
        self
    }
    pub fn client(mut self, group: &str) -> Op {
        self.client.push(group.into());
        self
    }
    pub fn when(mut self, condition: &str) -> Op {
        self.condition = condition.into();
        self
    }
    pub fn forward(mut self, service: &str, prefix: &str, blocked: &[&str]) -> Op {
        self.forward = Some(Forward {
            service: service.into(),
            prefix: prefix.into(),
            blocked: blocked.iter().map(|s| (*s).to_string()).collect(),
            token_prefixes: Vec::new(),
        });
        self
    }
    /// Paths under `prefix` take a `?t=` stream token instead of the session.
    pub fn token_under(mut self, prefix: &str) -> Op {
        self.forward
            .as_mut()
            .expect("token_under follows forward")
            .token_prefixes
            .push(prefix.into());
        self
    }
    /// Retype a path parameter (they default to string).
    pub fn path_param(mut self, name: &str, schema: Value) -> Op {
        let p = self
            .params
            .iter_mut()
            .find(|p| p.location == "path" && p.name == name)
            .unwrap_or_else(|| panic!("{} {} has no path param {name}", self.method, self.path));
        p.schema = schema;
        self
    }
    /// A query parameter: `"name"` required, `"name?"` optional.
    pub fn q(mut self, name: &str, schema: Value) -> Op {
        let (name, required) = match name.strip_suffix('?') {
            Some(n) => (n, false),
            None => (name, true),
        };
        self.params.push(Param {
            name: name.into(),
            location: "query".into(),
            required,
            schema,
        });
        self
    }
    pub fn header(mut self, name: &str, required: bool) -> Op {
        self.params.push(Param {
            name: name.into(),
            location: "header".into(),
            required,
            schema: schema::string(),
        });
        self
    }
    /// A JSON request body.
    pub fn body(mut self, schema: Value, src: &str) -> Op {
        self.request = Some(Body {
            content_type: "application/json".into(),
            schema: Some(schema),
            source: src.into(),
            description: String::new(),
        });
        self
    }
    /// A request body relayed as-is (opaque JSON or bytes).
    pub fn body_untyped(mut self, content_type: &str, description: &str) -> Op {
        self.request = Some(Body {
            content_type: content_type.into(),
            schema: None,
            source: source::UNTYPED.into(),
            description: description.into(),
        });
        self
    }
    /// A JSON response.
    pub fn json(mut self, status: u16, schema: Value, src: &str) -> Op {
        self.responses.insert(
            status.to_string(),
            Body {
                content_type: "application/json".into(),
                schema: Some(schema),
                source: src.into(),
                description: String::new(),
            },
        );
        self
    }
    /// 200 with a schemars-derived serde type.
    pub fn ok_derived(self, schema: Value) -> Op {
        self.json(200, schema, source::DERIVED)
    }
    /// 200 with a declared envelope around derived rows.
    pub fn ok_rows(self, schema: Value) -> Op {
        self.json(200, schema, source::ENVELOPE)
    }
    /// 200 with a schema declared beside the handler's `json!` body.
    pub fn ok(self, schema: Value) -> Op {
        self.json(200, schema, source::DECLARED)
    }
    /// A JSON response relayed from an upstream: explicitly untyped.
    pub fn untyped(mut self, status: u16, description: &str) -> Op {
        self.responses.insert(
            status.to_string(),
            Body {
                content_type: "application/json".into(),
                schema: None,
                source: source::UNTYPED.into(),
                description: description.into(),
            },
        );
        self
    }
    /// JSON the handler builds itself, not typed in the contract yet.
    pub fn unspecified(mut self, status: u16, description: &str) -> Op {
        self.responses.insert(
            status.to_string(),
            Body {
                content_type: "application/json".into(),
                schema: None,
                source: source::UNSPECIFIED.into(),
                description: description.into(),
            },
        );
        self
    }
    /// A non-JSON response (bytes, playlist, image, text, redirect).
    pub fn binary(mut self, status: u16, content_type: &str, description: &str) -> Op {
        self.responses.insert(
            status.to_string(),
            Body {
                content_type: content_type.into(),
                schema: None,
                source: source::BINARY.into(),
                description: description.into(),
            },
        );
        self
    }
    /// A response with no body.
    pub fn empty(mut self, status: u16, description: &str) -> Op {
        self.responses.insert(
            status.to_string(),
            Body {
                content_type: String::new(),
                schema: None,
                source: source::EMPTY.into(),
                description: description.into(),
            },
        );
        self
    }
    /// `{"error": <one of codes>}` at `status`.
    pub fn err(mut self, status: u16, codes: &[&str]) -> Op {
        let key = status.to_string();
        let mut all: BTreeSet<String> = codes.iter().map(|c| (*c).to_string()).collect();
        if let Some(prev) = self.responses.get(&key)
            && let Some(Value::Array(prev)) = prev
                .schema
                .as_ref()
                .and_then(|s| s.pointer("/properties/error/enum"))
        {
            all.extend(prev.iter().filter_map(Value::as_str).map(str::to_string));
        }
        let codes: Vec<&str> = all.iter().map(String::as_str).collect();
        self.responses.insert(
            key,
            Body {
                content_type: "application/json".into(),
                schema: Some(schema::error_body(&codes)),
                source: source::DECLARED.into(),
                description: String::new(),
            },
        );
        self
    }

    pub fn key(&self) -> (String, String) {
        (self.method.clone(), self.path.clone())
    }

    /// The lowest declared 2xx/3xx response.
    pub fn success(&self) -> Option<(&String, &Body)> {
        self.responses
            .iter()
            .find(|(status, _)| status.starts_with('2') || status.starts_with('3'))
    }

    /// `typed`, `untyped` (opaque upstream JSON), `unspecified` or `non-json`,
    /// by the success response.
    pub fn typing(&self) -> &'static str {
        match self.success().map(|(_, b)| b.source.as_str()) {
            Some(source::DERIVED | source::ENVELOPE | source::DECLARED) => "typed",
            Some(source::UNTYPED) => "untyped",
            Some(source::UNSPECIFIED) | None => "unspecified",
            _ => "non-json",
        }
    }
}

/// One real request/response pair to hold against the contract.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Exchange {
    pub method: String,
    /// The operation's path template.
    pub template: String,
    /// The concrete path and query that was sent.
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub request_body: Option<Value>,
    pub status: u16,
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub content_type: String,
    /// The response body when it parsed as JSON.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub response_body: Option<Value>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Part {
    pub service: String,
    pub routes: Vec<RouteEntry>,
    pub operations: Vec<Op>,
    pub schemas: BTreeMap<String, Value>,
}

impl Part {
    pub fn new(
        service: &str,
        routes: Vec<RouteEntry>,
        mut operations: Vec<Op>,
        schemas: BTreeMap<String, Value>,
    ) -> Part {
        operations.sort_by_key(|o| (o.path.clone(), o.method.clone()));
        Part {
            service: service.into(),
            routes,
            operations,
            schemas,
        }
    }

    pub fn load(service: &str) -> Result<Part, String> {
        let path = crate::repo_root().join(format!("contract/parts/{service}.json"));
        let raw = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        serde_json::from_str(&raw).map_err(|e| format!("{}: {e}", path.display()))
    }

    pub fn rel_path(&self) -> String {
        format!("contract/parts/{}.json", self.service)
    }

    pub fn find(&self, method: &str, template: &str) -> Option<&Op> {
        self.operations
            .iter()
            .find(|o| o.method == method && o.path == template)
    }

    /// 100% coverage both ways: every registered method+path has an
    /// operation, every operation names a registered method+path, and every
    /// operation is complete enough to publish. `also` holds route keys an
    /// adjacent part documents (the gateway merges the auth router).
    pub fn check_coverage(&self, also: &BTreeSet<(String, String)>) -> Result<(), String> {
        let served: BTreeSet<(String, String)> = pairs(&self.routes).into_iter().collect();
        let mut documented = BTreeSet::new();
        let mut problems = Vec::new();
        for o in &self.operations {
            if !documented.insert(o.key()) {
                problems.push(format!("duplicate operation {} {}", o.method, o.path));
            }
            if o.auth.is_empty() {
                problems.push(format!("{} {}: no auth class", o.method, o.path));
            }
            if o.tag.is_empty() || o.summary.is_empty() {
                problems.push(format!("{} {}: no tag or summary", o.method, o.path));
            }
            if o.responses.is_empty() && o.forward.is_none() {
                problems.push(format!("{} {}: no responses", o.method, o.path));
            }
            for (status, body) in &o.responses {
                if let Some(s) = &body.schema {
                    self.check_refs(
                        s,
                        &format!("{} {} {status}", o.method, o.path),
                        &mut problems,
                    );
                }
            }
            if let Some(s) = o.request.as_ref().and_then(|b| b.schema.as_ref()) {
                self.check_refs(
                    s,
                    &format!("{} {} request", o.method, o.path),
                    &mut problems,
                );
            }
        }
        for key in served.difference(&documented) {
            if !also.contains(key) {
                problems.push(format!(
                    "route registered without a contract entry: {} {}",
                    key.0, key.1
                ));
            }
        }
        for key in documented.difference(&served) {
            problems.push(format!(
                "contract entry for a route that is not registered: {} {}",
                key.0, key.1
            ));
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(format!(
                "{} contract coverage: {} problem(s)\n  {}",
                self.service,
                problems.len(),
                problems.join("\n  ")
            ))
        }
    }

    fn check_refs(&self, schema: &Value, at: &str, problems: &mut Vec<String>) {
        match schema {
            Value::Object(o) => {
                if let Some(Value::String(r)) = o.get("$ref") {
                    let name = r.strip_prefix("#/components/schemas/").unwrap_or(r);
                    if !self.schemas.contains_key(name) {
                        problems.push(format!("{at}: unresolved $ref {r}"));
                    }
                }
                for v in o.values() {
                    self.check_refs(v, at, problems);
                }
            }
            Value::Array(a) => {
                for v in a {
                    self.check_refs(v, at, problems);
                }
            }
            _ => {}
        }
    }

    /// Hold one real exchange against its operation: the status must be
    /// declared, a JSON body must satisfy the declared schema, and a request
    /// body that the server accepted must satisfy the request schema.
    pub fn check_exchange(&self, ex: &Exchange) -> Result<(), String> {
        let who = format!("{} {} -> {}", ex.method, ex.path, ex.status);
        let op = self
            .find(&ex.method, &ex.template)
            .ok_or_else(|| format!("{who}: no operation {} {}", ex.method, ex.template))?;
        let Some(declared) = op.responses.get(&ex.status.to_string()) else {
            return Err(format!(
                "{who}: status not declared (declared: {})",
                op.responses.keys().cloned().collect::<Vec<_>>().join(", ")
            ));
        };
        let mut errors = Vec::new();
        if let Some(schema) = &declared.schema {
            match &ex.response_body {
                Some(body) => errors.extend(validate(body, schema, &self.schemas)),
                None => errors.push("response body is not JSON".to_string()),
            }
        }
        if (200..300).contains(&ex.status)
            && let Some(schema) = op.request.as_ref().and_then(|b| b.schema.as_ref())
            && let Some(body) = &ex.request_body
        {
            errors.extend(
                validate(body, schema, &self.schemas)
                    .into_iter()
                    .map(|e| format!("request {e}")),
            );
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(format!("{who}: {}", errors.join("; ")))
        }
    }
}

/// The outcome of a crate's in-process conformance run, committed as
/// contract/conformance/<service>.json.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Conformance {
    pub service: String,
    pub exchanges: usize,
    pub passed: usize,
    /// Operations with at least one validated exchange.
    pub operations_exercised: Vec<String>,
    pub failures: Vec<String>,
}

/// Collects exchanges during a conformance test.
pub struct Recorder<'a> {
    part: &'a Part,
    exercised: BTreeSet<String>,
    exchanges: Vec<Exchange>,
    failures: Vec<String>,
}

impl<'a> Recorder<'a> {
    pub fn new(part: &'a Part) -> Recorder<'a> {
        Recorder {
            part,
            exercised: BTreeSet::new(),
            exchanges: Vec::new(),
            failures: Vec::new(),
        }
    }

    pub fn record(&mut self, ex: Exchange) {
        match self.part.check_exchange(&ex) {
            Ok(()) => {
                self.exercised
                    .insert(format!("{} {}", ex.method, ex.template));
            }
            Err(e) => self.failures.push(e),
        }
        self.exchanges.push(ex);
    }

    pub fn exchanges(&self) -> &[Exchange] {
        &self.exchanges
    }

    pub fn finish(self) -> Conformance {
        Conformance {
            service: self.part.service.clone(),
            exchanges: self.exchanges.len(),
            passed: self.exchanges.len() - self.failures.len(),
            operations_exercised: self.exercised.into_iter().collect(),
            failures: self.failures,
        }
    }
}

/// Parse a response body for an [`Exchange`].
pub fn json_body(content_type: &str, bytes: &[u8]) -> Option<Value> {
    if content_type.contains("json") || bytes.first().is_some_and(|b| *b == b'{' || *b == b'[') {
        serde_json::from_slice(bytes).ok()
    } else {
        None
    }
}

/// The shared `{"error": string}` envelope most 4xx/5xx bodies use.
pub fn generic_error() -> Value {
    json!({ "type": "object", "required": ["error"], "properties": { "error": { "type": "string" } } })
}
