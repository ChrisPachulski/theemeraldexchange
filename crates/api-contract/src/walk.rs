//! The method+path table of a built axum `Router`.
//!
//! axum 0.8 has no public route introspection, but `Router`'s `Debug` prints
//! the path router: every `RouteId` with its `MethodRouter` (which methods
//! hold a handler, whether a method fallback is set) and the id-to-path map.
//! This reads that output, so the table is whatever was really registered:
//! conditional routes, merges and nests included. The format is pinned by
//! Cargo.lock's axum version; [`tests`] fail loudly if an upgrade changes it.

use std::collections::BTreeMap;

use regex::Regex;
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct RouteEntry {
    pub path: String,
    /// Methods with an explicit handler, upper-case, sorted.
    pub methods: Vec<String>,
    /// A method fallback is set (`any(h)` or `get(h).fallback(h2)`): every
    /// other method reaches a handler too.
    pub fallback: bool,
    /// Registered with `route_service`/`nest_service` (no method table).
    pub service: bool,
}

const METHODS: [&str; 9] = [
    "get", "head", "delete", "options", "patch", "post", "put", "trace", "connect",
];

pub fn walk<S>(router: &axum::Router<S>) -> Vec<RouteEntry> {
    parse(&format!("{router:?}"))
}

fn parse(debug: &str) -> Vec<RouteEntry> {
    // Only the path router: the fallback router repeats the same shape.
    let main = debug
        .split(", fallback_router: ")
        .next()
        .expect("split yields one item");
    let (routes, node) = main
        .split_once(", node: Node { paths: ")
        .expect("axum Router Debug changed: no `node: Node { paths:`");

    let fields = METHODS
        .iter()
        .map(|m| format!(r"{m}: (\w+)"))
        .collect::<Vec<_>>()
        .join(", ");
    let method_router = Regex::new(&format!(
        r"RouteId\((\d+)\): MethodRouter\(MethodRouter \{{ {fields}, fallback: (\w+)"
    ))
    .expect("static regex");
    let service = Regex::new(r"RouteId\((\d+)\): Route\(Route\)").expect("static regex");
    let path = Regex::new(r#"RouteId\((\d+)\): "((?:[^"\\]|\\.)*)""#).expect("static regex");

    let paths: BTreeMap<u32, String> = path
        .captures_iter(node)
        .map(|c| (c[1].parse().expect("id"), c[2].to_string()))
        .collect();

    let mut out = Vec::new();
    let mut seen = 0usize;
    for c in method_router.captures_iter(routes) {
        seen += 1;
        let id: u32 = c[1].parse().expect("id");
        let methods = METHODS
            .iter()
            .enumerate()
            .filter(|(i, _)| &c[i + 2] != "None")
            .map(|(_, m)| m.to_uppercase())
            .collect::<Vec<_>>();
        let mut methods = methods;
        methods.sort();
        out.push(RouteEntry {
            path: paths.get(&id).cloned().expect("route id has a path"),
            methods,
            fallback: &c[11] != "Default",
            service: false,
        });
    }
    for c in service.captures_iter(routes) {
        seen += 1;
        let id: u32 = c[1].parse().expect("id");
        out.push(RouteEntry {
            path: paths.get(&id).cloned().expect("route id has a path"),
            methods: Vec::new(),
            fallback: true,
            service: true,
        });
    }
    assert_eq!(
        seen,
        paths.len(),
        "axum Router Debug changed: {} endpoints parsed for {} paths",
        seen,
        paths.len()
    );
    out.sort();
    out
}

/// `(METHOD, path)` pairs, `ANY` standing for a method fallback.
pub fn pairs(routes: &[RouteEntry]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for r in routes {
        for m in &r.methods {
            out.push((m.clone(), r.path.clone()));
        }
        if r.fallback {
            out.push(("ANY".to_string(), r.path.clone()));
        }
    }
    out.sort();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::routing::{any, get, post};

    async fn h() {}

    #[test]
    fn walks_methods_fallbacks_nests_state_and_layers() {
        let inner: Router<u8> = Router::new()
            .route("/items", get(h).post(h))
            .route("/items/{id}", get(h).delete(h).patch(h));
        let app: Router = Router::new()
            .route("/health", get(h))
            .route("/proxy/{*rest}", any(h))
            .route("/mixed", post(h).fallback(h))
            .nest("/api", inner)
            .layer(axum::middleware::from_fn(
                |req: axum::extract::Request, next: axum::middleware::Next| async move {
                    next.run(req).await
                },
            ))
            .with_state(7u8);
        let got = pairs(&walk(&app));
        let want: Vec<(String, String)> = [
            ("ANY", "/mixed"),
            ("ANY", "/proxy/{*rest}"),
            ("DELETE", "/api/items/{id}"),
            ("GET", "/api/items"),
            ("GET", "/api/items/{id}"),
            ("GET", "/health"),
            ("PATCH", "/api/items/{id}"),
            ("POST", "/api/items"),
            ("POST", "/mixed"),
        ]
        .iter()
        .map(|(m, p)| (m.to_string(), p.to_string()))
        .collect();
        assert_eq!(got, want);
    }

    #[test]
    fn empty_router_has_no_routes() {
        let app: Router = Router::new();
        assert!(walk(&app).is_empty());
    }
}
