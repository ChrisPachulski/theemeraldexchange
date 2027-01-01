//! The contract's files agree with each other and with the server's route list.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use emerald_conformance::{Contract, contract::OPENAPI};
use serde_json::Value;

fn repo(path: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(path)
}

fn read(path: &str) -> String {
    std::fs::read_to_string(repo(path)).unwrap_or_else(|e| panic!("{path}: {e}"))
}

#[test]
fn the_checker_carries_the_published_contract() {
    assert!(
        read("spec/openapi.yaml") == OPENAPI,
        "copy spec/openapi.yaml over crates/conformance/openapi.yaml"
    );
}

/// `/a/{anything}` as `/a/{}`: names of parameters are not part of a route.
fn shape(path: &str) -> String {
    let segments = path
        .split('/')
        .map(|s| if s.starts_with('{') { "{}" } else { s });
    segments.collect::<Vec<_>>().join("/")
}

/// policy.json is the list the security matrix holds against the real routers.
#[test]
fn every_operation_is_a_route_a_client_can_reach() {
    let policy: Value =
        serde_json::from_str(&read("crates/gateway/tests/security_matrix/policy.json")).unwrap();
    let served: BTreeSet<(String, String)> = policy["rows"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["access"] != "internal")
        .map(|r| {
            (
                r["method"].as_str().unwrap().into(),
                shape(r["path"].as_str().unwrap()),
            )
        })
        .collect();
    let operations = Contract::load().unwrap().operations();
    assert!(operations.len() > 20, "{operations:?}");
    for (method, path) in operations {
        assert!(
            served.contains(&(method.clone(), shape(&path))),
            "{method} {path} is not served"
        );
    }
}

#[test]
fn the_prose_and_the_schemas_name_one_version() {
    // The prose lands in a commit of its own; once it is there it must agree.
    let Ok(spec) = std::fs::read_to_string(repo("spec/SPEC.md")) else {
        eprintln!("SKIP: no spec/SPEC.md");
        return;
    };
    let version = Contract::load().unwrap().version().to_string();
    assert!(
        spec.contains(&format!("Version {version}")),
        "SPEC.md is not at {version}"
    );
}
