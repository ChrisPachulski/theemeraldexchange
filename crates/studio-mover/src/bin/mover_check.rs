//! `mover-check`: generate broken export bundles with known truth, run the
//! mover on each, and print how much came out exactly right, how much was
//! flagged, and how much was silently wrong (which must be zero).

use std::collections::BTreeMap;
use std::process::ExitCode;
use std::time::Instant;
use studio_mover::check::{Cat, GenConfig, Rng, Score, generate, score};
use studio_mover::run_move;

// Output that does not panic when the reader goes away (`| head`).
macro_rules! println {
    ($($t:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stdout(), $($t)*);
    }};
}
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
    let d = |c: &Cat| {
        format!(
            "{} of {}",
            c.damaged_total - c.flagged_allowed,
            c.damaged_total
        )
    };
    println!(
        "rows damaged in a way that is repairable only sometimes, repaired exactly: members {}, renewals {}",
        d(&s.members),
        d(&s.renewals)
    );
}

const BIG_T0: i64 = 1_800_000_000;

fn big_date(i: u64) -> i64 {
    BIG_T0 + ((i * 7919) % (400 * 86_400)) as i64
}

/// Write an export of `n` members straight to disk, run the mover on it from
/// disk, and check every member and renewal by recomputing what was written.
fn big(n: u64, dir: &std::path::Path) -> ExitCode {
    use std::io::Write;
    let run = || -> std::io::Result<ExitCode> {
        std::fs::create_dir_all(dir)?;
        std::fs::write(
            dir.join("products.json"),
            br#"{"_embedded":{"products":[{"id":111,"name":"Big Pass","price":{"monthly":{"cents":900,"currency":"USD","formatted":"$9"},"yearly":{"cents":9000,"currency":"USD","formatted":"$90"}}}]},"total":1}"#,
        )?;
        let started = Instant::now();
        let mut w = std::io::BufWriter::new(std::fs::File::create(dir.join("customers.csv"))?);
        w.write_all(b"customer_id,email,first_name,last_name,product_id,product_name,action,action_type,status,frequency,platform,event_created_at,customer_created_at,expiration_date,marketing_opt_in,converted_to_paid\r\n")?;
        let mut rows = 0u64;
        for i in 0..n {
            let t = big_date(i);
            let utc = chrono::DateTime::from_timestamp(t, 0).unwrap_or_default();
            let date = match i % 4 {
                _ if i % 33_333 == 5 => utc.format("%-m/%-d/%y").to_string(),
                0 => utc.format("%Y-%m-%dT%H:%M:%SZ").to_string(),
                1 => utc.format("%Y-%m-%d %H:%M:%S UTC").to_string(),
                2 => (utc + chrono::Duration::hours(2))
                    .format("%Y-%m-%dT%H:%M:%S+02:00")
                    .to_string(),
                _ => utc.format("\"%b %-d, %Y %-I:%M:%S %p UTC\"").to_string(),
            };
            let email = if i % 50_001 == 9 {
                String::new()
            } else if i % 1000 == 7 {
                format!("  USER{i}@Example.COM ")
            } else {
                format!("user{i}@example.com")
            };
            let status = [
                "enabled",
                "enabled",
                "enabled",
                "enabled",
                "enabled",
                "enabled",
                "enabled",
                "canceled",
                "free_trial",
                "disabled",
            ][(i % 10) as usize];
            let line = format!(
                "{},{email},Zo\u{eb} {i},\"M\u{fc}ller, \u{674e} \u{1F600}\",111,Big Pass,subscription,paid,{status},{},{},2020-01-01T00:00:00Z,2020-01-01T00:00:00Z,{date},{},true{}",
                5_000_000 + i,
                if i % 2 == 0 { "monthly" } else { "yearly" },
                ["web", "ios", "roku", "android"][(i % 4) as usize],
                i % 3 == 0,
                if i % 5 == 0 { "\r\n" } else { "\n" }
            );
            w.write_all(line.as_bytes())?;
            rows += 1;
            if i % 100_000 == 3 {
                w.write_all(line.as_bytes())?;
                rows += 1;
            }
        }
        w.flush()?;
        drop(w);
        let size = std::fs::metadata(dir.join("customers.csv"))?.len();
        let written = started.elapsed();
        let started = Instant::now();
        let (plan, rep) = run_move(
            &studio_mover::DirBundle(dir.to_path_buf()),
            &studio_mover::Options {
                tenant: "big".into(),
                ..Default::default()
            },
        )?;
        let moved = started.elapsed();
        let (mut exact, mut flagged, mut wrong) = (0u64, 0u64, 0u64);
        let mut seen = 0u64;
        for sub in &plan.subscriptions {
            let Some(i) = sub
                .member_email
                .strip_prefix("user")
                .and_then(|x| x.strip_suffix("@example.com"))
                .and_then(|x| x.parse::<u64>().ok())
            else {
                wrong += 1;
                continue;
            };
            seen += 1;
            let want = studio_mover::dates::fmt_utc(big_date(i));
            let renews = matches!(i % 10, 0..=6 | 8);
            let expect_flag = i % 33_333 == 5;
            if !sub.needs_human.is_empty() {
                if expect_flag && sub.next_renewal_at.is_none() && sub.access_until.is_none() {
                    flagged += 1;
                } else {
                    wrong += 1;
                }
            } else if !expect_flag
                && sub.access_until.as_deref() == Some(want.as_str())
                && sub.next_renewal_at.as_deref() == if renews { Some(want.as_str()) } else { None }
            {
                exact += 1;
            } else {
                wrong += 1;
            }
        }
        let no_email = (0..n).filter(|i| i % 50_001 == 9).count() as u64;
        let members_ok = plan.members.len() as u64 == n - no_email && seen == n - no_email;
        let hwm = std::fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|s| {
                s.lines()
                    .find(|l| l.starts_with("VmHWM"))
                    .map(|l| l.split_whitespace().nth(1).unwrap_or("?").to_string())
            })
            .unwrap_or_else(|| "?".into());
        println!(
            "big file: {n} members, {rows} rows, {:.1} MB, written in {:.1}s",
            size as f64 / 1e6,
            written.as_secs_f64()
        );
        println!(
            "mover: {:.1}s, peak resident memory {} kB (includes the whole plan and report held in memory)",
            moved.as_secs_f64(),
            hwm
        );
        println!(
            "members planned {} (expected {}), rows without email not moved {} (expected {}), duplicate rows merged {}",
            plan.members.len(),
            n - no_email,
            rep.reconciliation.members.not_moved,
            no_email,
            rep.reconciliation.entitlements.rows_merged
        );
        println!(
            "renewals: exact {exact}, flagged as expected {flagged}, WRONG {wrong}; reconciliation balanced: {}",
            rep.reconciliation.all_balanced
        );
        Ok(
            if wrong == 0 && members_ok && rep.reconciliation.all_balanced {
                println!("RESULT: PASS");
                ExitCode::SUCCESS
            } else {
                println!("RESULT: FAIL");
                ExitCode::from(2)
            },
        )
    };
    match run() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::from(1)
        }
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let mut bundles: u64 = 2000;
    let mut seed: u64 = 1;
    let mut per_class = false;
    let mut max_members: Option<i64> = None;
    let mut it = args.iter().skip(1);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--bundles" => bundles = it.next().and_then(|v| v.parse().ok()).unwrap_or(bundles),
            "--seed" => seed = it.next().and_then(|v| v.parse().ok()).unwrap_or(seed),
            "--per-class" => per_class = true,
            "--max-members" => max_members = it.next().and_then(|v| v.parse().ok()),
            "--big" => {
                let n: u64 = it.next().and_then(|v| v.parse().ok()).unwrap_or(1_000_000);
                let dir = it.next().cloned().unwrap_or_else(|| "big-bundle".into());
                return big(n, std::path::Path::new(&dir));
            }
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
                if let Some(dir) = it.next()
                    && let Err(e) = g.bundle.write_to(std::path::Path::new(dir))
                {
                    eprintln!("cannot write bundle: {e}");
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
                eprintln!(
                    "usage: mover-check [--bundles N] [--seed S] [--per-class] [--max-members M] | --one <bundle-seed> <members> [dir] | --big <members> <dir>"
                );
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
    let mut codes: BTreeMap<String, u64> = BTreeMap::new();
    for i in 0..bundles {
        let members = match max_members {
            Some(m) => r.range(1, m.max(1)) as usize,
            None => size_for(i, bundles, &mut r),
        };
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
        for (k, v) in &rep.by_code {
            *codes.entry(k.clone()).or_insert(0) += v;
        }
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
    println!("\nREPORT ENTRIES ACROSS ALL BUNDLES (what the mover said it did)");
    for (k, v) in &codes {
        println!("  {k:<52} {v:>10}");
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
