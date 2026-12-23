//! `studio-mover`: turn a Vimeo OTT export bundle into an import plan.

use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use studio_mover::apply::plan_ops;
use studio_mover::{DirBundle, ImportPlan, MoveReport, Options, run_move};

// Output that does not panic when the reader goes away (`| head`).
macro_rules! println {
    ($($t:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stdout(), $($t)*);
    }};
}
macro_rules! print {
    ($($t:tt)*) => {{
        use std::io::Write as _;
        let _ = write!(std::io::stdout(), $($t)*);
    }};
}

const USAGE: &str = "\
studio-mover plan <bundle-dir> --tenant <slug> [options]
studio-mover diff <old-plan.json> <new-plan.json>

plan options:
  --out <dir>                    where to write import-plan.json, move-report.json
                                 and apply-ops.json (default: <bundle-dir>/out)
  --dry-run                      print the summary, write nothing
  --previous <import-plan.json>  plan of an earlier pass; apply-ops.json then says
                                 create / update / unchanged per entity
  --customers-naive-tz <zone>    IANA zone for times without a zone in customers files
  --transactions-naive-tz <zone> same for transactions files (Vimeo documents ET:
                                 America/New_York)
  --as-of <RFC 3339 time>        when the export was taken

Exit status: 0 done, 2 the reconciliation does not balance, 1 usage or I/O error.
";

fn summary(plan: &ImportPlan, rep: &MoveReport) -> String {
    let r = &rep.reconciliation;
    let mut s = String::new();
    let mut line = |name: &str, t: &studio_mover::report::Tally| {
        s.push_str(&format!(
            "{name:<12} in {:>9}  planned {:>9} (needing a person {:>7})  merged {:>8}  not moved {:>7}  {}\n",
            t.input,
            t.planned,
            t.planned_needing_human,
            t.merged,
            t.not_moved,
            if t.balanced { "balanced" } else { "DOES NOT BALANCE" }
        ));
    };
    line("videos", &r.videos);
    line("collections", &r.collections);
    line("products", &r.products);
    line("members", &r.members);
    let e = &r.entitlements;
    s.push_str(&format!(
        "entitlements in {:>9}  subscriptions {:>9} (needing a person {:>7}, exact renewals {:>9})  purchases {:>7}  merged {:>7}  no entitlement {:>7}  not moved {:>7}  {}\n",
        e.input_rows,
        e.subscriptions_planned,
        e.subscriptions_needing_human,
        e.renewals_exact,
        e.purchases_planned,
        e.rows_merged,
        e.rows_without_entitlement,
        e.not_moved,
        if e.balanced { "balanced" } else { "DOES NOT BALANCE" }
    ));
    s.push_str(&format!(
        "billing not movable (app-store billing or no provider customer id): {}\n",
        e.billing_not_movable
    ));
    s.push_str(&format!(
        "export complete: {}   plan entities: {} videos, {} members, {} subscriptions\n",
        rep.complete,
        plan.videos.len(),
        plan.members.len(),
        plan.subscriptions.len()
    ));
    s.push_str("report entries by outcome:\n");
    for (k, v) in &rep.by_outcome {
        s.push_str(&format!("  {k:<12} {v}\n"));
    }
    s.push_str("report entries by code:\n");
    for (k, v) in &rep.by_code {
        s.push_str(&format!("  {k:<48} {v}\n"));
    }
    s
}

fn write_json<T: serde::Serialize>(path: &std::path::Path, value: &T) -> std::io::Result<()> {
    let mut w = BufWriter::new(std::fs::File::create(path)?);
    serde_json::to_writer_pretty(&mut w, value).map_err(std::io::Error::other)?;
    w.write_all(b"\n")?;
    w.flush()
}

fn read_plan(path: &str) -> Result<ImportPlan, String> {
    let f = std::fs::File::open(path).map_err(|e| format!("{path}: {e}"))?;
    serde_json::from_reader(std::io::BufReader::new(f)).map_err(|e| format!("{path}: {e}"))
}

fn run() -> Result<ExitCode, String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("plan") => {
            let mut bundle: Option<PathBuf> = None;
            let mut out: Option<PathBuf> = None;
            let mut dry = false;
            let mut previous: Option<String> = None;
            let mut opts = Options::default();
            let mut it = args[1..].iter();
            while let Some(a) = it.next() {
                let mut need =
                    |what: &str| it.next().cloned().ok_or(format!("{what} needs a value"));
                match a.as_str() {
                    "--tenant" => opts.tenant = need("--tenant")?,
                    "--out" => out = Some(need("--out")?.into()),
                    "--dry-run" => dry = true,
                    "--previous" => previous = Some(need("--previous")?),
                    "--customers-naive-tz" => {
                        let z = need("--customers-naive-tz")?;
                        opts.customers_naive_tz =
                            Some(z.parse().map_err(|_| format!("unknown time zone {z}"))?);
                    }
                    "--transactions-naive-tz" => {
                        let z = need("--transactions-naive-tz")?;
                        opts.transactions_naive_tz =
                            Some(z.parse().map_err(|_| format!("unknown time zone {z}"))?);
                    }
                    "--as-of" => {
                        let t = need("--as-of")?;
                        opts.as_of = Some(
                            studio_mover::dates::parse_utc(&t)
                                .ok_or(format!("--as-of {t}: not an exact time with a zone"))?,
                        );
                    }
                    other if other.starts_with("--") => {
                        return Err(format!("unknown option {other}"));
                    }
                    other => bundle = Some(other.into()),
                }
            }
            let bundle = bundle.ok_or("missing <bundle-dir>")?;
            if opts.tenant.trim().is_empty() {
                return Err("--tenant is required (it is part of every id)".into());
            }
            let (plan, rep) =
                run_move(&DirBundle(bundle.clone()), &opts).map_err(|e| e.to_string())?;
            print!("{}", summary(&plan, &rep));
            let prev = previous.as_deref().map(read_plan).transpose()?;
            let ops = plan_ops(prev.as_ref(), &plan);
            println!("apply: {:?}", ops.summary);
            if dry {
                println!("dry run: nothing written");
            } else {
                let out = out.unwrap_or_else(|| bundle.join("out"));
                std::fs::create_dir_all(&out).map_err(|e| e.to_string())?;
                write_json(&out.join("import-plan.json"), &plan).map_err(|e| e.to_string())?;
                write_json(&out.join("move-report.json"), &rep).map_err(|e| e.to_string())?;
                write_json(&out.join("apply-ops.json"), &ops).map_err(|e| e.to_string())?;
                println!("written to {}", out.display());
            }
            Ok(if rep.reconciliation.all_balanced {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(2)
            })
        }
        Some("diff") if args.len() == 3 => {
            let old = read_plan(&args[1])?;
            let new = read_plan(&args[2])?;
            let ops = plan_ops(Some(&old), &new);
            println!("{:?}", ops.summary);
            for op in ops.ops.iter().filter(|o| o.change != "unchanged") {
                println!("{} {} {}", op.change, op.kind, op.id);
            }
            for (k, id) in &ops.absent {
                println!("absent {k} {id}");
            }
            Ok(ExitCode::SUCCESS)
        }
        _ => {
            print!("{USAGE}");
            Ok(ExitCode::from(1))
        }
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("studio-mover: {e}");
            ExitCode::from(1)
        }
    }
}
