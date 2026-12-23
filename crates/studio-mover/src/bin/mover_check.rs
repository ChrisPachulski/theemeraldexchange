//! `mover-check`: generate broken export bundles with known truth, run the
//! mover on each, and print how much came out exactly right, how much was
//! flagged, and how much was silently wrong (which must be zero).

use std::collections::BTreeMap;
use std::process::ExitCode;
use std::time::Instant;
use studio_mover::check::{Cat, GenConfig, Rng, Score, generate, score};
use studio_mover::run_move;

fn size_for(i: u64, total: u64, r: &mut Rng) -> usize {
    // Mostly small bundles, a tail of large ones, and a fixed few at 50,000.
    let big = (total / 200).max(1);
    if i < big {
        50_000
    } else if i < big * 4 {
        r.range(5_000, 20_000) as usize
    } else if i < total / 5 {
        r.range(500, 5_000) as usize
    } else {
        r.range(10, 500) as usize
    }
}

fn row(name: &str, c: &Cat) -> String {
    format!(
        "{name:<13} {:>10} {:>10} {:>9} {:>9} {:>8} {:>8} {:>6} {:>8.3}%",
        c.total,
        c.exact,
        c.flagged_expected,
        c.flagged_allowed,
        c.over_flagged,
        c.unexpected_exact,
        c.wrong,
        c.exact_pct()
    )
}

fn table(title: &str, s: &Score) {
    println!("\n{title}");
    println!(
        "{:<13} {:>10} {:>10} {:>9} {:>9} {:>8} {:>8} {:>6} {:>9}",
        "", "total", "exact", "must-flag", "may-flag", "overflag", "unexp.ok", "WRONG", "exact %"
    );
    println!("{}", row("videos", &s.videos));
    println!("{}", row("collections", &s.collections));
    println!("{}", row("prices", &s.prices));
    println!("{}", row("members", &s.members));
    println!("{}", row("renewals", &s.renewals));
    println!("{}", row("purchases", &s.purchases));
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let mut bundles: u64 = 2000;
    let mut seed: u64 = 1;
    let mut per_class = false;
    let mut it = args.iter().skip(1);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--bundles" => bundles = it.next().and_then(|v| v.parse().ok()).unwrap_or(bundles),
            "--seed" => seed = it.next().and_then(|v| v.parse().ok()).unwrap_or(seed),
            "--per-class" => per_class = true,
            "--one" => {
                // --one <bundle-seed> <members> [dir]: replay one bundle, print
                // what went wrong, optionally write the bundle to a directory.
                let one_seed: u64 = it.next().and_then(|v| v.parse().ok()).unwrap_or(0);
                let members: usize = it.next().and_then(|v| v.parse().ok()).unwrap_or(10);
                let g = generate(&GenConfig {
                    seed: one_seed,
                    members,
                    corrupt: true,
                });
                println!("classes: {:?}", g.classes);
                if let Some(dir) = it.next() {
                    if let Err(e) = g.bundle.write_to(std::path::Path::new(dir)) {
                        eprintln!("cannot write bundle: {e}");
                    }
                }
                return match run_move(&g.bundle, &g.options) {
                    Ok((plan, rep)) => {
                        let sc = score(&g.truth, &plan, &rep);
                        table("ONE BUNDLE", &sc);
                        println!("by code: {:?}", rep.by_code);
                        for n in &sc.notes {
                            println!("  {n}");
                        }
                        println!("failures: {}", sc.failures());
                        ExitCode::SUCCESS
                    }
                    Err(e) => {
                        eprintln!("{e}");
                        ExitCode::from(1)
                    }
                };
            }
            _ => {
                eprintln!("usage: mover-check [--bundles N] [--seed S] [--per-class]");
                return ExitCode::from(1);
            }
        }
    }
    let started = Instant::now();
    let mut r = Rng(seed);
    let mut all = Score::default();
    let mut by_size: BTreeMap<&'static str, (u64, Score)> = BTreeMap::new();
    let mut by_class: BTreeMap<&'static str, (u64, Score)> = BTreeMap::new();
    let mut failing: Vec<(u64, usize, u64)> = Vec::new();
    let mut overflagging: Vec<(u64, usize, u64)> = Vec::new();
    let mut rows_total = 0u64;
    for i in 0..bundles {
        let members = size_for(i, bundles, &mut r);
        let cfg = GenConfig {
            seed: seed.wrapping_mul(1_000_003).wrapping_add(i),
            members,
            corrupt: true,
        };
        let g = generate(&cfg);
        let (plan, rep) = match run_move(&g.bundle, &g.options) {
            Ok(x) => x,
            Err(e) => {
                eprintln!("bundle {i} (seed {}): I/O error {e}", cfg.seed);
                return ExitCode::from(1);
            }
        };
        rows_total += rep.reconciliation.members.input;
        let sc = score(&g.truth, &plan, &rep);
        if sc.failures() > 0 {
            failing.push((cfg.seed, members, sc.failures()));
        }
        let over = sc.members.over_flagged + sc.renewals.over_flagged + sc.videos.over_flagged;
        if over > 0 && overflagging.len() < 10 {
            overflagging.push((cfg.seed, members, over));
        }
        all.add(&sc);
        let bucket = match members {
            0..=99 => "a: 10-99 members",
            100..=499 => "b: 100-499 members",
            500..=4_999 => "c: 500-4,999 members",
            5_000..=20_000 => "d: 5,000-20,000 members",
            _ => "e: 50,000 members",
        };
        let e = by_size.entry(bucket).or_default();
        e.0 += 1;
        e.1.add(&sc);
        let mut seen = std::collections::BTreeSet::new();
        for c in &g.classes {
            if seen.insert(*c) {
                let e = by_class.entry(c).or_default();
                e.0 += 1;
                e.1.add(&sc);
            }
        }
    }
    println!(
        "mover-check: {bundles} bundles, seed {seed}, {rows_total} customer rows, {:.1}s",
        started.elapsed().as_secs_f64()
    );
    println!(
        "columns: total = things in the truth; exact = in the plan, unflagged, every value right;"
    );
    println!(
        "  must-flag = truth unrecoverable and the mover flagged/reported it; may-flag = damaged row, flagged;"
    );
    println!(
        "  overflag = recoverable but flagged; unexp.ok = expected a flag, got the right value;"
    );
    println!(
        "  WRONG = unflagged wrong value, wrong value under a flag, lost without report, or phantom. Must be 0."
    );
    println!("  exact % = (exact + unexp.ok) / (total - must-flag)");
    table("ALL BUNDLES", &all);
    for (k, (n, s)) in &by_size {
        table(&format!("size {k} ({n} bundles)"), s);
    }
    println!("\nPER DAMAGE CLASS (bundles containing the class; classes overlap)");
    println!(
        "{:<46} {:>7} {:>10} {:>9} {:>9} {:>8} {:>6} {:>9} {:>9} {:>9}",
        "class",
        "bundles",
        "renewals",
        "exact",
        "must-flag",
        "may-flag",
        "WRONG",
        "ren.ex%",
        "mem.ex%",
        "vid.ex%"
    );
    for (k, (n, s)) in &by_class {
        let w = s.failures();
        println!(
            "{k:<46} {n:>7} {:>10} {:>9} {:>9} {:>8} {:>6} {:>8.3}% {:>8.3}% {:>8.3}%",
            s.renewals.total,
            s.renewals.exact,
            s.renewals.flagged_expected,
            s.renewals.flagged_allowed + s.renewals.over_flagged,
            w,
            s.renewals.exact_pct(),
            s.members.exact_pct(),
            s.videos.exact_pct()
        );
        if per_class {
            table(&format!("class {k}"), s);
        }
    }
    println!(
        "\nflagged plan entities without a report entry: {}   unbalanced reconciliations: {}   incomplete export called complete: {}",
        all.unreported_flags, all.unbalanced, all.completeness_wrong
    );
    for (seed, members, n) in &overflagging {
        println!("  bundle with recoverable-but-flagged rows: --one {seed} {members} ({n})");
    }
    if all.failures() == 0 {
        println!("RESULT: PASS - nothing silently wrong in {bundles} bundles");
        ExitCode::SUCCESS
    } else {
        println!("RESULT: FAIL - {} failures", all.failures());
        for n in &all.notes {
            println!("  {n}");
        }
        for (seed, members, f) in failing.iter().take(15) {
            println!("  failing bundle: seed {seed} members {members} failures {f}");
        }
        ExitCode::from(2)
    }
}
