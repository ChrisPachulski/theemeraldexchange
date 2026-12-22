//! The full check as a binary: 10,000 accounts across 50 tenants over two
//! years, compared against the independent Python oracle.
//!
//! ```text
//! cargo run -p studio-billing --release --bin sim_10k -- [--accounts N]
//!     [--tenants N] [--months N] [--seed S] [--out FILE] [--no-oracle]
//! ```
//!
//! Exits non-zero if the oracle disagrees with the engine on anything.

use std::path::PathBuf;
use studio_billing::scenario::{GenParams, RunOptions, check};

fn main() {
    let mut params = GenParams::full(18);
    let mut out: Option<PathBuf> = None;
    let mut oracle = true;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let mut num = |what: &str| -> u64 {
            args.next()
                .and_then(|v| v.parse().ok())
                .unwrap_or_else(|| panic!("{what} needs a number"))
        };
        match a.as_str() {
            "--accounts" => params.accounts = num("--accounts") as usize,
            "--tenants" => params.tenants = num("--tenants") as usize,
            "--months" => params.months = num("--months") as i64,
            "--seed" => params.seed = num("--seed"),
            "--out" => out = args.next().map(PathBuf::from),
            "--no-oracle" => oracle = false,
            other => panic!("unknown argument {other}"),
        }
    }
    let out = out.unwrap_or_else(|| {
        std::env::temp_dir().join(format!("studio-billing-sim-{}.json", params.seed))
    });
    let report = check(params, RunOptions::default(), &out, oracle);
    println!("{report}");
    if report.oracle_mismatches.unwrap_or(0) != 0 {
        println!("{}", report.oracle_output);
        std::process::exit(1);
    }
}
