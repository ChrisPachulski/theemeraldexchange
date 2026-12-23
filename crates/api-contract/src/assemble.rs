//! Join the per-service parts into contract/openapi.json (OpenAPI 3.1), the
//! compact contract/tv-client-subset.json and contract/summary.json.
//!
//! The client-facing surface is: the gateway's own operations, the merged
//! auth operations, and every sidecar operation reachable through a gateway
//! `forward` route, with the auth class the gateway's probes derived. What a
//! sidecar registers but the gateway does not forward is listed under
//! `x-eex-internal`. Assembly fails when a registered route resolves to no
//! operation, when a client-reachable operation has no probe, or when two
//! parts define one schema name differently.

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::part::{Body, Conformance, Op, Part, auth};
use crate::schema::source;
use crate::walk::pairs;

pub const SIDECARS: [&str; 4] = ["media-core", "iptv", "transcoder", "recommender"];

#[derive(Deserialize, Clone, Debug)]
pub struct Probe {
    pub method: String,
    pub path: String,
    pub derived_auth: String,
    pub derived_gates: Vec<String>,
    pub anonymous: Value,
    pub member: Value,
    pub admin: Value,
    pub restricted: Value,
    pub capped: Value,
}

/// One client-reachable operation.
#[derive(Clone, Debug)]
pub struct Public {
    pub op: Op,
    /// The part that owns the handler.
    pub service: String,
    /// `gateway`, or `gateway -> <sidecar>` for a forwarded route.
    pub via: String,
    pub auth: String,
    pub gates: Vec<String>,
    pub probe: Option<Probe>,
}

pub struct Assembled {
    pub public: Vec<Public>,
    pub internal: Vec<(String, Op)>,
    pub proxies: Vec<Op>,
    pub schemas: BTreeMap<String, Value>,
    pub parts: BTreeMap<String, Part>,
}

fn matches(template: &str, path: &str) -> bool {
    let t: Vec<&str> = template.split('/').collect();
    let p: Vec<&str> = path.split('/').collect();
    for (i, seg) in t.iter().enumerate() {
        if seg.starts_with("{*") {
            return p.len() > i;
        }
        match p.get(i) {
            None => return false,
            Some(_) if seg.starts_with('{') => {}
            Some(other) if other == seg => {}
            Some(_) => return false,
        }
    }
    t.len() == p.len()
}

/// Lower is more specific: literal segments beat params beat a wildcard.
fn specificity(template: &str) -> (usize, usize, isize) {
    let segs: Vec<&str> = template.split('/').collect();
    let wild = segs.iter().filter(|s| s.starts_with("{*")).count();
    let params = segs
        .iter()
        .filter(|s| s.starts_with('{') && !s.starts_with("{*"))
        .count();
    (wild, params, -(segs.len() as isize))
}

fn load_json<T: for<'de> Deserialize<'de>>(rel: &str) -> Result<T, String> {
    let path = crate::repo_root().join(rel);
    let raw = std::fs::read_to_string(&path).map_err(|e| format!("{rel}: {e}"))?;
    serde_json::from_str(&raw).map_err(|e| format!("{rel}: {e}"))
}

pub fn assemble() -> Result<Assembled, String> {
    let mut parts = BTreeMap::new();
    for name in ["gateway", "auth"].into_iter().chain(SIDECARS) {
        parts.insert(name.to_string(), Part::load(name)?);
    }
    let probes: Vec<Probe> = load_json("contract/parts/gateway-probes.json")?;
    let probe_of: BTreeMap<(String, String), Probe> = probes
        .into_iter()
        .map(|p| ((p.method.clone(), p.path.clone()), p))
        .collect();
    let gateway = &parts["gateway"];
    let mut problems = Vec::new();

    // Every route the gateway registers resolves to an operation.
    let own: BTreeSet<(String, String)> = gateway.operations.iter().map(Op::key).collect();
    let auth_ops: BTreeSet<(String, String)> =
        parts["auth"].operations.iter().map(Op::key).collect();
    for key in pairs(&gateway.routes) {
        if !own.contains(&key) && !auth_ops.contains(&key) {
            problems.push(format!(
                "gateway route registered without a contract entry: {} {}",
                key.0, key.1
            ));
        }
    }
    for part in parts.values() {
        if let Err(e) = part.check_coverage(&if part.service == "gateway" {
            auth_ops.clone()
        } else {
            BTreeSet::new()
        }) {
            problems.push(e);
        }
    }

    let mut public = Vec::new();
    for o in &gateway.operations {
        if o.forward.is_none() {
            public.push((
                "gateway".to_string(),
                "gateway".to_string(),
                o.clone(),
                None,
            ));
        }
    }
    for o in &parts["auth"].operations {
        public.push(("auth".to_string(), "gateway".to_string(), o.clone(), None));
    }
    let forwards: Vec<&Op> = gateway
        .operations
        .iter()
        .filter(|o| o.forward.is_some())
        .collect();
    let mut internal = Vec::new();
    for service in SIDECARS {
        for o in &parts[service].operations {
            let mut candidates: Vec<&&Op> = forwards
                .iter()
                .filter(|g| {
                    let f = g.forward.as_ref().expect("filtered");
                    f.service == service
                        && matches(&g.path, &o.path)
                        && (g.method == o.method || g.method == "ANY")
                })
                .collect();
            candidates.sort_by_key(|g| (specificity(&g.path), g.method == "ANY"));
            // Only the most specific route sees the request; its method table decides.
            let best_path = candidates.first().map(|g| g.path.clone());
            let chosen = candidates
                .into_iter()
                .find(|g| Some(&g.path) == best_path.as_ref());
            match chosen {
                Some(g)
                    if o.method != "ANY"
                        && !g
                            .forward
                            .as_ref()
                            .expect("filtered")
                            .blocked
                            .contains(&o.path) =>
                {
                    public.push((
                        service.to_string(),
                        format!("gateway -> {service}"),
                        o.clone(),
                        Some((*g).clone()),
                    ));
                }
                _ => internal.push((service.to_string(), o.clone())),
            }
        }
    }

    let mut out = Vec::new();
    for (service, via, mut o, gate) in public {
        let probe = probe_of.get(&(o.method.clone(), o.path.clone())).cloned();
        let (mut class, mut gates) = match &probe {
            Some(p) => (p.derived_auth.clone(), p.derived_gates.clone()),
            None => {
                if o.condition.is_empty() || via != "gateway" {
                    problems.push(format!(
                        "client-reachable operation without an auth probe: {} {}",
                        o.method, o.path
                    ));
                }
                (o.auth.clone(), Vec::new())
            }
        };
        // A conditional gateway route the probe configuration does not
        // register keeps its declared class.
        if via == "gateway" && !o.condition.is_empty() && class != o.auth {
            class = o.auth.clone();
            gates.clear();
        }
        // The probe cannot present a valid stream token: where the gateway
        // accepts one in place of the session, say so.
        let token_ok = match &gate {
            Some(g) => {
                let f = g.forward.as_ref().expect("forward");
                f.token_prefixes
                    .iter()
                    .any(|p| o.path.starts_with(p.as_str()))
                    && (g.auth == auth::STREAM_TOKEN_OR_SESSION || !f.token_prefixes.is_empty())
                    && (o.auth == auth::STREAM_TOKEN_OR_SESSION
                        || g.path.contains("{*")
                        || g.auth == auth::STREAM_TOKEN_OR_SESSION)
            }
            None => o.auth == auth::STREAM_TOKEN_OR_SESSION,
        };
        if class == auth::SESSION && token_ok {
            let dvr_or_wild = gate.as_ref().is_none_or(|g| {
                g.auth == auth::STREAM_TOKEN_OR_SESSION
                    || o.path.contains("/stream/")
                    || o.path.contains("/session/")
                    || o.path.ends_with("/play")
            });
            if dvr_or_wild {
                class = auth::STREAM_TOKEN_OR_SESSION.to_string();
            }
        }
        for g in &o.gates {
            // A sidecar's own admin check sits behind the gateway's session.
            if g == "admin" && class == auth::SESSION {
                class = auth::ADMIN.to_string();
            } else if g != "admin" && !gates.contains(g) {
                gates.push(g.clone());
            }
        }
        if let Some(g) = &gate {
            if o.condition.is_empty() {
                o.condition = g.condition.clone();
            }
            // What the gateway answers before the sidecar is reached.
            if class != auth::PUBLIC {
                o.responses.insert(
                    "401".into(),
                    Body {
                        content_type: "application/json".into(),
                        schema: Some(crate::schema::obj(&[
                            ("error", crate::schema::string()),
                            ("reason?", crate::schema::string()),
                            ("detail?", crate::schema::string()),
                        ])),
                        source: source::DECLARED.into(),
                        description: "No valid session (or stream token)".into(),
                    },
                );
            }
            if !gates.is_empty() || class == auth::ADMIN {
                o.responses.entry("403".into()).or_insert(Body {
                    content_type: "application/json".into(),
                    schema: Some(crate::schema::obj(&[
                        ("error", crate::schema::string()),
                        ("reason?", crate::schema::string()),
                    ])),
                    source: source::DECLARED.into(),
                    description: "Refused by a gate (admin, section, rating cap)".into(),
                });
            }
            o.responses.entry("502".into()).or_insert(Body {
                content_type: "application/json".into(),
                schema: Some(crate::part::generic_error()),
                source: source::DECLARED.into(),
                description: "The sidecar could not be reached".into(),
            });
            o.responses.entry("504".into()).or_insert(Body {
                content_type: "application/json".into(),
                schema: Some(crate::schema::obj(&[
                    ("error", crate::schema::string()),
                    ("service?", crate::schema::string()),
                ])),
                source: source::DECLARED.into(),
                description: "The sidecar did not answer in time".into(),
            });
        }
        out.push(Public {
            op: o,
            service,
            via,
            auth: class,
            gates,
            probe,
        });
    }
    out.sort_by_key(|p| (p.op.path.clone(), p.op.method.clone()));

    let mut schemas: BTreeMap<String, Value> = BTreeMap::new();
    for part in parts.values() {
        for (name, schema) in &part.schemas {
            match schemas.get(name) {
                Some(prev) if prev != schema => problems.push(format!(
                    "schema {name} is defined differently by two parts (second: {})",
                    part.service
                )),
                _ => {
                    schemas.insert(name.clone(), schema.clone());
                }
            }
        }
    }
    if !problems.is_empty() {
        return Err(format!(
            "contract assembly: {} problem(s)\n  {}",
            problems.len(),
            problems.join("\n  ")
        ));
    }
    Ok(Assembled {
        public: out,
        internal,
        proxies: forwards
            .into_iter()
            .filter(|o| o.method == "ANY" || o.path.contains("{*"))
            .cloned()
            .collect(),
        schemas,
        parts,
    })
}

fn operation_id(method: &str, path: &str) -> String {
    let mut id = method.to_lowercase();
    for seg in path.split('/').filter(|s| !s.is_empty() && *s != "api") {
        let clean: String = seg
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        let mut chars = clean.chars();
        if let Some(first) = chars.next() {
            if seg.starts_with('{') {
                id.push_str("By");
            }
            id.push(first.to_ascii_uppercase());
            id.push_str(chars.as_str());
        }
    }
    id
}

fn status_text(status: &str) -> &'static str {
    match status {
        "200" => "OK",
        "201" => "Created",
        "202" => "Accepted",
        "204" => "No content",
        "206" => "Partial content",
        "302" => "Redirect",
        "400" => "Bad request",
        "401" => "Not authenticated",
        "403" => "Forbidden",
        "404" => "Not found",
        "405" => "Method not allowed",
        "409" => "Conflict",
        "410" => "Gone",
        "413" => "Body too large",
        "415" => "Unsupported media",
        "416" => "Range not satisfiable",
        "422" => "Unprocessable",
        "429" => "Rate limited",
        "500" => "Internal error",
        "502" => "Upstream failure",
        "503" => "Unavailable",
        _ => "Response",
    }
}

fn body_content(b: &Body) -> Option<Value> {
    if b.source == source::EMPTY || b.content_type.is_empty() {
        return None;
    }
    let mut media = Map::new();
    match (&b.schema, b.source.as_str()) {
        (Some(s), _) => {
            media.insert("schema".into(), s.clone());
        }
        (None, source::BINARY) => {
            media.insert(
                "schema".into(),
                json!({ "type": "string", "format": "binary" }),
            );
        }
        (None, _) => {
            media.insert("schema".into(), json!({}));
        }
    }
    media.insert("x-eex-schema-source".into(), json!(b.source));
    Some(json!({ b.content_type.clone(): Value::Object(media) }))
}

fn security(class: &str) -> Value {
    match class {
        auth::PUBLIC | auth::INTERNAL_OPEN => json!([]),
        auth::SESSION | auth::ADMIN => json!([{ "sessionCookie": [] }, { "deviceBearer": [] }]),
        auth::STREAM_TOKEN => json!([{ "streamToken": [] }]),
        auth::STREAM_TOKEN_OR_SESSION => {
            json!([{ "streamToken": [] }, { "sessionCookie": [] }, { "deviceBearer": [] }])
        }
        auth::SHARED_SECRET => json!([{ "sharedSecret": [] }]),
        _ => json!([{ "internalPrincipal": [] }]),
    }
}

fn operation(o: &Op, class: &str, gates: &[String], service: &str, via: &str) -> Value {
    let mut out = Map::new();
    out.insert(
        "operationId".into(),
        json!(operation_id(&o.method, &o.path)),
    );
    out.insert("tags".into(), json!([o.tag]));
    out.insert("summary".into(), json!(o.summary));
    if !o.params.is_empty() {
        out.insert(
            "parameters".into(),
            Value::Array(
                o.params
                    .iter()
                    .map(|p| json!({ "name": p.name, "in": p.location, "required": p.required, "schema": p.schema }))
                    .collect(),
            ),
        );
    }
    if let Some(b) = &o.request {
        let mut rb = Map::new();
        if !b.description.is_empty() {
            rb.insert("description".into(), json!(b.description));
        }
        rb.insert(
            "content".into(),
            body_content(b).unwrap_or_else(|| json!({})),
        );
        out.insert("requestBody".into(), Value::Object(rb));
    }
    let mut responses = Map::new();
    for (status, b) in &o.responses {
        let mut r = Map::new();
        let description = if b.description.is_empty() {
            status_text(status).to_string()
        } else {
            b.description.clone()
        };
        r.insert("description".into(), json!(description));
        if let Some(content) = body_content(b) {
            r.insert("content".into(), content);
        }
        responses.insert(status.clone(), Value::Object(r));
    }
    out.insert("responses".into(), Value::Object(responses));
    out.insert("security".into(), security(class));
    out.insert("x-eex-auth".into(), json!(class));
    if !gates.is_empty() {
        out.insert("x-eex-gates".into(), json!(gates));
    }
    out.insert("x-eex-service".into(), json!(service));
    out.insert("x-eex-via".into(), json!(via));
    out.insert("x-eex-typing".into(), json!(o.typing()));
    if !o.client.is_empty() {
        out.insert("x-eex-client".into(), json!(o.client));
    }
    if !o.condition.is_empty() {
        out.insert("x-eex-condition".into(), json!(o.condition));
    }
    Value::Object(out)
}

fn insert_op(paths: &mut Map<String, Value>, path: &str, method: &str, value: Value) {
    let entry = paths
        .entry(path.to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    entry
        .as_object_mut()
        .expect("path item")
        .insert(method.to_lowercase(), value);
}

fn count_by<'a>(items: impl Iterator<Item = &'a str>) -> BTreeMap<String, usize> {
    let mut out = BTreeMap::new();
    for i in items {
        *out.entry(i.to_string()).or_insert(0) += 1;
    }
    out
}

pub fn summary(a: &Assembled) -> Value {
    let mut conformance = Map::new();
    let (mut exchanges, mut passed) = (0, 0);
    let mut exercised = BTreeSet::new();
    for name in ["auth", "gateway", "media-core", "iptv", "transcoder"] {
        if let Ok(c) = load_json::<Conformance>(&format!("contract/conformance/{name}.json")) {
            exchanges += c.exchanges;
            passed += c.passed;
            exercised.extend(c.operations_exercised.iter().cloned());
            conformance.insert(
                name.into(),
                json!({ "exchanges": c.exchanges, "passed": c.passed, "operations_exercised": c.operations_exercised.len() }),
            );
        }
    }
    let public_keys: BTreeSet<String> = a
        .public
        .iter()
        .map(|p| format!("{} {}", p.op.method, p.op.path))
        .collect();
    let registered: usize = a
        .parts
        .iter()
        .filter(|(name, _)| name.as_str() != "auth")
        .map(|(_, p)| pairs(&p.routes).len())
        .sum();
    json!({
        "generated_by": "cargo run -p api-contract --bin eex-contract",
        "operations": {
            "client_reachable": a.public.len(),
            "internal_only": a.internal.len(),
            "gateway_proxy_routes": a.proxies.len(),
            "registered_method_paths_all_routers": registered,
        },
        "client_reachable": {
            "by_typing": count_by(a.public.iter().map(|p| p.op.typing())),
            "by_auth": count_by(a.public.iter().map(|p| p.auth.as_str())),
            "by_service": count_by(a.public.iter().map(|p| p.service.as_str())),
            "with_gates": a.public.iter().filter(|p| !p.gates.is_empty()).count(),
            "in_tv_client_subset": a.public.iter().filter(|p| !p.op.client.is_empty()).count(),
            "tv_client_subset_by_typing": count_by(
                a.public.iter().filter(|p| !p.op.client.is_empty()).map(|p| p.op.typing())
            ),
        },
        "internal_only_by_typing": count_by(a.internal.iter().map(|(_, o)| o.typing())),
        "schemas": a.schemas.len(),
        "server_conformance": {
            "exchanges": exchanges,
            "passed": passed,
            "client_reachable_operations_exercised": exercised.intersection(&public_keys).count(),
            "by_service": conformance,
        },
    })
}

pub fn openapi(a: &Assembled) -> Value {
    let mut paths = Map::new();
    for p in &a.public {
        let mut v = operation(&p.op, &p.auth, &p.gates, &p.service, &p.via);
        v.as_object_mut()
            .expect("operation")
            .insert("x-eex-auth-probed".into(), json!(p.probe.is_some()));
        insert_op(&mut paths, &p.op.path, &p.op.method, v);
    }
    let mut internal = Map::new();
    for (service, o) in &a.internal {
        let entry = internal
            .entry(service.clone())
            .or_insert_with(|| Value::Object(Map::new()));
        let method = if o.method == "ANY" {
            "x-any"
        } else {
            &o.method
        };
        insert_op(
            entry.as_object_mut().expect("service paths"),
            &o.path,
            method,
            operation(o, &o.auth, &o.gates, service, "private listener"),
        );
    }
    let proxies: Vec<Value> = a
        .proxies
        .iter()
        .map(|o| {
            json!({
                "method": o.method,
                "path": o.path,
                "summary": o.summary,
                "auth": o.auth,
                "condition": o.condition,
                "forward": o.forward,
            })
        })
        .collect();
    let tags: BTreeSet<&str> = a.public.iter().map(|p| p.op.tag.as_str()).collect();
    let mut schemas = a.schemas.clone();
    schemas.insert("Error".into(), crate::part::generic_error());
    let mut paths = Value::Object(paths);
    let mut internal = Value::Object(internal);
    share_error(&mut paths);
    share_error(&mut internal);
    json!({
        "openapi": "3.1.0",
        "info": {
            "title": "The Emerald Exchange API",
            "version": "1",
            "description": "Generated from the Rust routers by `cargo run -p api-contract --bin eex-contract`; do not edit. `paths` is everything a client can reach through the gateway. Each operation carries `x-eex-auth` (public, session, admin, stream-token, stream-token-or-session), derived by probing the real gates (the five answers per operation are in contract/parts/gateway-probes.json), `x-eex-gates`, and `x-eex-typing`: `typed` (schema derived from the handler's serde types or declared beside its json! body and checked against real responses), `untyped` (opaque upstream JSON relayed as-is), `unspecified` (handler-built JSON not typed yet) or `non-json`. Sidecar routes the gateway does not forward are under `x-eex-internal`.",
        },
        "servers": [{ "url": "/", "description": "The gateway origin" }],
        "tags": tags.into_iter().map(|t| json!({ "name": t })).collect::<Vec<_>>(),
        "paths": paths,
        "components": {
            "schemas": schemas,
            "securitySchemes": {
                "sessionCookie": { "type": "apiKey", "in": "cookie", "name": "eex.session", "description": "The browser session (an encrypted JWE cookie set by a sign-in route)." },
                "deviceBearer": { "type": "http", "scheme": "bearer", "description": "A device token minted by device pairing (`token` of /api/auth/device/link/poll and the native sign-in routes). When a Bearer is presented it is the only credential considered." },
                "streamToken": { "type": "apiKey", "in": "query", "name": "t", "description": "A signed, short-lived token bound to one resource or session; it arrives already appended to the URLs a grant returns. Segment URLs carry it as `u`." },
                "internalPrincipal": { "type": "http", "scheme": "bearer", "description": "The gateway's encrypted internal principal. Service to service only." },
                "sharedSecret": { "type": "apiKey", "in": "header", "name": "x-recommender-secret", "description": "A service integration secret. Service to service only." },
            },
        },
        "x-eex-proxies": proxies,
        "x-eex-internal": internal,
        "x-eex-summary": summary(a),
    })
}

/// Point every inline copy of the generic `{"error": string}` body at one
/// shared component.
fn share_error(v: &mut Value) {
    let generic = crate::part::generic_error();
    match v {
        Value::Object(o) => {
            for x in o.values_mut() {
                if *x == generic {
                    *x = json!({ "$ref": "#/components/schemas/Error" });
                } else {
                    share_error(x);
                }
            }
        }
        Value::Array(a) => a.iter_mut().for_each(share_error),
        _ => {}
    }
}

fn local_refs(v: &mut Value) {
    match v {
        Value::Object(o) => {
            if let Some(Value::String(r)) = o.get_mut("$ref") {
                *r = r.replace("#/components/schemas/", "#/schemas/");
            }
            o.values_mut().for_each(local_refs);
        }
        Value::Array(a) => a.iter_mut().for_each(local_refs),
        _ => {}
    }
}

fn collect_refs(v: &Value, out: &mut BTreeSet<String>) {
    match v {
        Value::Object(o) => {
            if let Some(Value::String(r)) = o.get("$ref")
                && let Some(name) = r.strip_prefix("#/components/schemas/")
            {
                out.insert(name.to_string());
            }
            o.values().for_each(|x| collect_refs(x, out));
        }
        Value::Array(a) => a.iter().for_each(|x| collect_refs(x, out)),
        _ => {}
    }
}

/// The operations a TV/phone client needs, grouped by feature, with only the
/// schemas they reference.
pub fn tv_subset(a: &Assembled) -> Value {
    const GROUPS: [(&str, &str); 12] = [
        ("bootstrap", "Server discovery and feature flags"),
        (
            "auth",
            "Sign-in, device link/pair, the session, own devices",
        ),
        (
            "home",
            "Home shelves: continue watching, next up, watchlist, suggestions",
        ),
        ("library", "Browse movies, shows and episodes; artwork"),
        ("search", "Search the library and the guide"),
        (
            "playback",
            "Start playback, stream, transcode session control, markers, chapters",
        ),
        ("progress", "Report and read playback progress (resume)"),
        ("tracks", "Subtitle and audio tracks"),
        (
            "live",
            "Live TV channels, favorites, tune (grant + stream), sessions",
        ),
        ("epg", "Programme guide"),
        ("dvr", "Recordings"),
        ("requests", "Add titles through Radarr/Sonarr"),
    ];
    let mut groups = Map::new();
    let mut refs = BTreeSet::new();
    for (group, description) in GROUPS {
        let mut ops = Vec::new();
        for p in a
            .public
            .iter()
            .filter(|p| p.op.client.iter().any(|g| g == group))
        {
            let o = &p.op;
            let mut responses = Map::new();
            let mut errors = Map::new();
            for (status, b) in &o.responses {
                if status.as_str() >= "400" {
                    // Error bodies are `{"error": code}`: list the codes.
                    let codes = b
                        .schema
                        .as_ref()
                        .and_then(|s| {
                            s.pointer("/properties/error/enum")
                                .or(s.pointer("/properties/error/const"))
                        })
                        .cloned()
                        .unwrap_or_else(|| json!(status_text(status)));
                    errors.insert(status.clone(), codes);
                    continue;
                }
                let v = match (&b.schema, b.source.as_str()) {
                    (Some(s), _) => s.clone(),
                    (None, source::BINARY) => json!({ "non_json": b.content_type }),
                    (None, source::EMPTY) => json!({ "empty": true }),
                    (None, other) => json!({ "json": other }),
                };
                collect_refs(&v, &mut refs);
                responses.insert(status.clone(), v);
            }
            let query: Vec<Value> = o
                .params
                .iter()
                .filter(|q| q.location != "path")
                .map(|q| json!({ "name": q.name, "in": q.location, "required": q.required, "schema": q.schema }))
                .collect();
            let request = o.request.as_ref().map(|b| match &b.schema {
                Some(s) => s.clone(),
                None => json!({ "untyped": b.description }),
            });
            if let Some(r) = &request {
                collect_refs(r, &mut refs);
            }
            let mut entry = Map::new();
            entry.insert("method".into(), json!(o.method));
            entry.insert("path".into(), json!(o.path));
            entry.insert("summary".into(), json!(o.summary));
            entry.insert("auth".into(), json!(p.auth));
            if !p.gates.is_empty() {
                entry.insert("gates".into(), json!(p.gates));
            }
            entry.insert("typing".into(), json!(o.typing()));
            if !query.is_empty() {
                entry.insert("params".into(), json!(query));
            }
            if let Some(r) = request {
                entry.insert("request".into(), r);
            }
            entry.insert("responses".into(), Value::Object(responses));
            entry.insert("errors".into(), Value::Object(errors));
            if !o.condition.is_empty() {
                entry.insert("when".into(), json!(o.condition));
            }
            ops.push(Value::Object(entry));
        }
        groups.insert(
            group.into(),
            json!({ "description": description, "operations": ops }),
        );
    }
    // Transitive closure over the referenced schemas.
    let mut schemas = BTreeMap::new();
    let mut queue: Vec<String> = refs.into_iter().collect();
    while let Some(name) = queue.pop() {
        if schemas.contains_key(&name) {
            continue;
        }
        if let Some(s) = a.schemas.get(&name) {
            let mut more = BTreeSet::new();
            collect_refs(s, &mut more);
            queue.extend(more);
            schemas.insert(name, s.clone());
        }
    }
    let total: usize = a.public.iter().filter(|p| !p.op.client.is_empty()).count();
    // Self-contained: refs point at this file's own `schemas`.
    let mut groups = Value::Object(groups);
    let mut schemas = json!(schemas);
    local_refs(&mut groups);
    local_refs(&mut schemas);
    json!({
        "generated_by": "cargo run -p api-contract --bin eex-contract",
        "about": "The subset of contract/openapi.json a TV or phone client (Roku, Android TV, tvOS) implements, grouped by feature. Paths are relative to the server origin. Schemas are JSON Schema 2020-12; `$ref` resolves into `schemas` below. `errors` maps each error status to the `error` codes the body can carry.",
        "operations_total": total,
        "auth": {
            "session": "Send `Authorization: Bearer <device token>`. Obtain the token by device link: POST /api/auth/device/link/start, show `code` and `verify_url`, POST /api/auth/device/link/poll every `interval` seconds until `status` is `authorized` (then `token`) or `denied`. A 401 `unauthenticated` on any call means the token was revoked: pair again.",
            "admin": "As session, and the member's role is admin (403 otherwise).",
            "public": "No credential.",
            "stream-token": "No header. The URL a grant returned already carries `?t=`; fetch it as-is and never log it.",
            "stream-token-or-session": "Either of the two above.",
            "gates": {
                "section": "403 when the member's policy (GET /api/policy `allowedSections`) excludes the section the route belongs to.",
                "rating-cap": "403 `rating_blocked` when the member's `maxContentRating` excludes the title (or any unrated catalog).",
            },
        },
        "errors": "Non-2xx JSON bodies are `{\"error\": \"<code>\"}`, sometimes with `reason`, `detail` or `message`. Branch on the status and `error`, never on prose.",
        "vectors": [
            "tests/vectors/api-auth.json",
            "tests/vectors/api-gateway.json",
            "tests/vectors/api-media-core.json",
            "tests/vectors/api-iptv.json",
            "tests/vectors/api-transcoder.json",
        ],
        "groups": groups,
        "schemas": schemas,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The CI gate: the committed OpenAPI document, TV subset and summary are
    /// exactly what the committed parts assemble to, every registered route
    /// resolves to an operation and every client-reachable operation was
    /// auth-probed. (Each service crate's `contract_part_is_current` test
    /// holds its part to its real router.)
    #[test]
    fn committed_contract_is_current() {
        let a = assemble().unwrap_or_else(|e| panic!("{e}"));
        for (rel, content) in [
            ("contract/openapi.json", crate::pretty(&openapi(&a))),
            (
                "contract/tv-client-subset.json",
                crate::pretty(&tv_subset(&a)),
            ),
            ("contract/summary.json", crate::pretty(&summary(&a))),
        ] {
            let committed =
                std::fs::read_to_string(crate::repo_root().join(rel)).unwrap_or_default();
            assert!(
                committed == content,
                "{rel} is stale. Regenerate with scripts/contract.sh update"
            );
        }
        assert!(
            a.public
                .iter()
                .all(|p| p.probe.is_some() || !p.op.condition.is_empty())
        );
    }

    #[test]
    fn a_route_without_an_operation_fails_coverage() {
        let mut part = Part::load("transcoder").unwrap();
        part.operations.pop();
        let err = part.check_coverage(&Default::default()).unwrap_err();
        assert!(
            err.contains("route registered without a contract entry"),
            "{err}"
        );
    }

    #[test]
    fn template_matching_prefers_the_specific_route() {
        assert!(matches(
            "/api/iptv/{*rest}",
            "/api/iptv/stream/live/{id}/grant"
        ));
        assert!(matches(
            "/api/iptv/stream/{*rest}",
            "/api/iptv/stream/live/{id}/grant"
        ));
        assert!(!matches("/api/dvr/recordings", "/api/dvr/recordings/{id}"));
        assert!(specificity("/api/iptv/stream/{*rest}") < specificity("/api/iptv/{*rest}"));
        assert!(specificity("/api/iptv/playlist.m3u") < specificity("/api/iptv/{*rest}"));
    }
}
