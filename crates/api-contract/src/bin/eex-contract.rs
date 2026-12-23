//! `cargo run -p api-contract --bin eex-contract [-- --check]`
//!
//! Assembles contract/parts/*.json into contract/openapi.json,
//! contract/tv-client-subset.json and contract/summary.json. With `--check`
//! nothing is written: a stale committed file, a registered route without a
//! contract entry or a client-reachable operation without an auth probe exits
//! non-zero.

use api_contract::assemble::{assemble, openapi, summary, tv_subset};

fn main() {
    let check = std::env::args().any(|a| a == "--check");
    let assembled = match assemble() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    };
    let files = [
        (
            "contract/openapi.json",
            api_contract::pretty(&openapi(&assembled)),
        ),
        (
            "contract/tv-client-subset.json",
            api_contract::pretty(&tv_subset(&assembled)),
        ),
        (
            "contract/summary.json",
            api_contract::pretty(&summary(&assembled)),
        ),
    ];
    let mut stale = Vec::new();
    for (rel, content) in &files {
        let path = api_contract::repo_root().join(rel);
        if check {
            if std::fs::read_to_string(&path).unwrap_or_default() != *content {
                stale.push(*rel);
            }
        } else {
            std::fs::write(&path, content).unwrap_or_else(|e| panic!("{rel}: {e}"));
        }
    }
    if !stale.is_empty() {
        eprintln!(
            "stale: {}. Regenerate with scripts/contract.sh update",
            stale.join(", ")
        );
        std::process::exit(1);
    }
    println!("{}", api_contract::pretty(&summary(&assembled)));
}
