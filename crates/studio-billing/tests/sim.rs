//! The engine against the independent oracle (`oracle/oracle.py`).
//!
//! * `sim_small` runs in the normal test suite.
//! * `sim_10k` is the full check: 10,000 accounts across 50 tenants over two
//!   years. Run it with
//!   `cargo test -p studio-billing --release -- --ignored sim_10k`
//!   (it prints its numbers even without `--nocapture`).

use std::io::Write;
use studio_billing::scenario::{GenParams, RunOptions, check};

fn out_file(name: &str) -> std::path::PathBuf {
    let dir = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
    dir.join(name)
}

#[test]
fn sim_small() {
    for seed in [1, 2, 3] {
        let params = GenParams {
            seed,
            accounts: 400,
            tenants: 8,
            months: 24,
        };
        let opts = RunOptions {
            checkpoints: 2,
            ..RunOptions::default()
        };
        let report = check(
            params,
            opts,
            &out_file(&format!("sim-small-{seed}.json")),
            true,
        );
        assert_eq!(
            report.oracle_mismatches,
            Some(0),
            "seed {seed}:\n{}",
            report.oracle_output
        );
        assert!(report.invoices > 1000);
    }
}

#[test]
#[ignore = "the full 10,000-account, two-year check; run with --release -- --ignored sim_10k"]
fn sim_10k() {
    let seed = std::env::var("SIM_SEED")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(18);
    let started = std::time::Instant::now();
    let report = check(
        GenParams::full(seed),
        RunOptions::default(),
        &out_file(&format!("sim-10k-{seed}.json")),
        true,
    );
    // Straight to stdout, so the numbers show even when the test passes.
    let mut out = std::io::stdout();
    writeln!(out, "\n=== sim_10k (seed {seed}) ===\n{report}").unwrap();
    writeln!(
        out,
        "total wall time:      {:.2}s",
        started.elapsed().as_secs_f64()
    )
    .unwrap();
    assert_eq!(report.accounts, 10_000);
    assert_eq!(
        report.oracle_mismatches,
        Some(0),
        "{}",
        report.oracle_output
    );
}
