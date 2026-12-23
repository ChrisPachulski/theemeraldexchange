//! Tooling for the machine-checked API contract (contract/openapi.json).
//!
//! Each service crate owns a test-only `contract` module that
//! 1. walks its real axum `Router` ([`walk::walk`]) for the method+path table,
//! 2. registers one [`part::Op`] per route with schemas derived by schemars
//!    from the handlers' serde types (or declared next to a `json!` body),
//! 3. drives the router in-process and checks real responses against those
//!    schemas ([`part::Part::check_exchange`]),
//!
//! and writes the result as contract/parts/<service>.json. The `eex-contract`
//! binary ([`assemble`]) joins the parts into the OpenAPI 3.1 document.
//!
//! Nothing here is linked by a service binary: the crate is a dev-dependency.

pub mod assemble;
pub mod flows;
pub mod part;
pub mod schema;
pub mod validate;
pub mod walk;

pub use part::{Body, Exchange, Op, Param, Part, op};
pub use schema::*;
pub use walk::{RouteEntry, walk};

use std::path::PathBuf;

/// The workspace root (two levels above this crate's manifest).
pub fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("workspace root")
}

/// `UPDATE_CONTRACT=1` rewrites the committed contract files instead of
/// failing when they are stale.
pub fn updating() -> bool {
    std::env::var("UPDATE_CONTRACT").is_ok_and(|v| v == "1")
}

/// Compare `content` with the committed file at `rel` (relative to the
/// workspace root), or write it under `UPDATE_CONTRACT=1`.
pub fn check_or_update(rel: &str, content: &str) -> Result<(), String> {
    let path = repo_root().join(rel);
    if updating() {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        std::fs::write(&path, content).map_err(|e| e.to_string())?;
        return Ok(());
    }
    let committed = std::fs::read_to_string(&path).unwrap_or_default();
    if committed == content {
        return Ok(());
    }
    let at = committed
        .lines()
        .zip(content.lines())
        .position(|(a, b)| a != b)
        .unwrap_or_else(|| committed.lines().count().min(content.lines().count()));
    Err(format!(
        "{rel} is stale (first difference at line {}; committed {} lines, generated {} lines). \
         Regenerate with scripts/contract.sh update",
        at + 1,
        committed.lines().count(),
        content.lines().count()
    ))
}

/// Pretty JSON with a trailing newline, the on-disk form of every contract file.
pub fn pretty(v: &impl serde::Serialize) -> String {
    let mut s = serde_json::to_string_pretty(v).expect("serializable");
    s.push('\n');
    s
}

/// The standard body of a crate's `contract_part_is_current` test: with
/// `CONTRACT_BASELINE=1` only snapshot the walked route table (the Step 1
/// measurement, contract/baseline/routes-<service>.json); otherwise enforce
/// 100% route coverage and the committed part file.
pub fn check_part(part: &Part, also: &std::collections::BTreeSet<(String, String)>) {
    if std::env::var("CONTRACT_BASELINE").is_ok_and(|v| v == "1") {
        let rel = format!("contract/baseline/routes-{}.json", part.service);
        std::fs::create_dir_all(repo_root().join("contract/baseline")).expect("mkdir");
        std::fs::write(repo_root().join(rel), pretty(&part.routes)).expect("write");
        return;
    }
    if let Err(e) = part.check_coverage(also) {
        panic!("{e}");
    }
    if let Err(e) = check_or_update(&part.rel_path(), &pretty(part)) {
        panic!("{e}");
    }
}

/// The standard tail of a crate's conformance test: the step failures and
/// the contract failures must both be empty, and the summary is committed as
/// contract/conformance/<service>.json.
pub fn check_conformance(result: &part::Conformance, step_failures: &[String]) {
    let rel = format!("contract/conformance/{}.json", result.service);
    assert!(
        step_failures.is_empty() && result.failures.is_empty(),
        "{} conformance: {} step failure(s), {} contract failure(s)\n  {}\n  {}",
        result.service,
        step_failures.len(),
        result.failures.len(),
        step_failures.join("\n  "),
        result.failures.join("\n  ")
    );
    if let Err(e) = check_or_update(&rel, &pretty(result)) {
        panic!("{e}");
    }
}
