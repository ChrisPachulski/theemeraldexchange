//! One target driven by the stable engine: seeds first, then generated and
//! mutated inputs from a seeded PRNG until the time or count runs out.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::corpus;
use crate::engine::{Rng, mutate, parse_dict};
use crate::guard::{self, Failure};
use crate::targets::Target;

pub const MAX_LEN: usize = 64 * 1024;

pub struct Options {
    pub seed: u64,
    pub time: Duration,
    pub max_execs: u64,
    pub artifacts: PathBuf,
}

/// One distinct failure (by panic location, or by kind) and its smallest input.
pub struct Found {
    pub failure: Failure,
    pub input: Vec<u8>,
}

#[derive(Default)]
pub struct Report {
    pub execs: u64,
    pub secs: f64,
    pub max_ms: f64,
    pub max_peak: usize,
    pub found: Vec<Found>,
}

fn key(f: &Failure) -> String {
    match f {
        Failure::Panic(m) => m.rsplit_once(" at ").map_or(m.clone(), |(_, at)| at.into()),
        Failure::Slow { .. } => "slow".into(),
        Failure::Alloc { .. } => "alloc".into(),
    }
}

/// Every stored input for `target`: committed seeds, then past failures.
pub fn stored(target: &Target) -> Vec<(String, Vec<u8>)> {
    let mut v: Vec<(String, Vec<u8>)> = target
        .seeds
        .iter()
        .enumerate()
        .map(|(i, s)| (format!("inline-{i}"), s.to_vec()))
        .collect();
    v.extend(corpus::read_dir(&corpus::seeds_dir(target.name)));
    v.extend(corpus::read_dir(&corpus::regressions_dir(target.name)));
    v
}

pub fn generate(target: &Target, rng: &mut Rng) -> Vec<u8> {
    let f = target.generate[rng.below(target.generate.len())];
    let mut v = f(rng);
    v.truncate(MAX_LEN);
    v
}

/// Whether the fuzz loop should run another generated or mutated input.
/// When both budgets are positive and no stored fixtures ran, allow one
/// iteration even if setup or descheduling already consumed the time window.
fn should_continue(execs: u64, max_execs: u64, elapsed: Duration, time: Duration) -> bool {
    execs < max_execs && !time.is_zero() && (elapsed < time || execs == 0)
}

pub fn run(target: &Target, opts: &Options) -> Report {
    let mut report = Report::default();
    let mut found: BTreeMap<String, Found> = BTreeMap::new();
    let start = Instant::now();
    let mut one = |input: &[u8], report: &mut Report| {
        let out = guard::execute(
            target.name,
            target.run,
            input,
            &target.limits,
            &opts.artifacts,
        );
        report.execs += 1;
        report.max_ms = report.max_ms.max(out.took.as_secs_f64() * 1e3);
        report.max_peak = report.max_peak.max(out.peak);
        if let Some(failure) = out.failure {
            let k = key(&failure);
            if let std::collections::btree_map::Entry::Vacant(e) = found.entry(k.clone()) {
                let input = shrink(target, input, &k, opts);
                e.insert(Found { failure, input });
            }
        }
    };
    let mut pool: Vec<Vec<u8>> = stored(target).into_iter().map(|(_, b)| b).collect();
    for input in &pool {
        one(input, &mut report);
    }
    let dict = std::fs::read_to_string(corpus::dict_path(target.name))
        .map(|t| parse_dict(&t))
        .unwrap_or_default();
    let mut rng = Rng::new(opts.seed ^ corpus::fnv(target.name.as_bytes()));
    while should_continue(report.execs, opts.max_execs, start.elapsed(), opts.time) {
        let input = if pool.is_empty() || rng.chance(2) {
            let v = generate(target, &mut rng);
            if pool.len() < 256 {
                pool.push(v.clone());
            } else {
                let i = rng.below(pool.len());
                pool[i] = v.clone();
            }
            v
        } else {
            let base = rng.below(pool.len());
            let other = rng.below(pool.len());
            mutate(&pool[base], &mut rng, &dict, &pool[other], MAX_LEN)
        };
        one(&input, &mut report);
    }
    report.secs = start.elapsed().as_secs_f64();
    report.found = found.into_values().collect();
    report
}

/// Greedy chunk removal while the same failure reproduces (at most 2 s).
fn shrink(target: &Target, input: &[u8], want: &str, opts: &Options) -> Vec<u8> {
    let mut best = input.to_vec();
    let until = Instant::now() + Duration::from_secs(2);
    let mut size = best.len() / 2;
    while size > 0 {
        let mut at = 0;
        while at < best.len() {
            if Instant::now() > until {
                return best;
            }
            let mut cand = best.clone();
            cand.drain(at..(at + size).min(best.len()));
            let out = guard::execute(
                target.name,
                target.run,
                &cand,
                &target.limits,
                &opts.artifacts,
            );
            if out.failure.is_some_and(|f| key(&f) == want) {
                best = cand;
            } else {
                at += size;
            }
        }
        size /= 2;
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budget_decision_covers_zero_and_exhausted_cases() {
        let budget = Duration::from_millis(900);
        // Zero time or zero item budget never runs an iteration.
        assert!(!should_continue(0, 10, Duration::ZERO, Duration::ZERO));
        assert!(!should_continue(0, 0, Duration::ZERO, budget));
        // Positive budgets allow the first iteration after setup consumes the window.
        assert!(should_continue(0, 10, budget, budget));
        assert!(should_continue(0, 1, Duration::from_secs(2), budget));
        // Once work has run, an exhausted time or item budget stops further work.
        assert!(!should_continue(1, 10, budget, budget));
        assert!(!should_continue(1, 10, Duration::from_secs(2), budget));
        assert!(!should_continue(10, 10, Duration::from_millis(10), budget));
        // Under both budgets, work continues.
        assert!(should_continue(1, 10, Duration::from_millis(10), budget));
    }
}
