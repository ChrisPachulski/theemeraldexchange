//! `preencode-plan`: refresh the pre-encode queue from a watch-history export.
//!
//!   scripts/export-watch-history.sh --grant-rows | preencode-plan
//!
//! Reads the export on stdin (or `--history FILE`), and `plays.jsonl`, the
//! stored entries and an optional `predict.json` in the store directory
//! (`TRANSCODER_PREENCODE_DIR`, or `--dir`). Replaces `queue.json` there
//! atomically and prints one line per thing worth knowing. Opens no socket,
//! writes nothing else. With the feature off it does nothing and exits 0.

use std::io::Read;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use transcoder::preencode::{Config, DEFAULT_MAX_GB, nightly};

const USAGE: &str = "\
usage: preencode-plan [--history FILE|-] [--dir DIR] [--budget-gb N] [--now EPOCH] [--dry-run]

  --history   watch-history export with grant rows (default: stdin)
  --dir       store directory (default: $TRANSCODER_PREENCODE_DIR)
  --budget-gb disk budget in GiB (default: $TRANSCODER_PREENCODE_MAX_GB)
  --now       plan as of this Unix time (default: the clock)
  --dry-run   print what would be queued; leave queue.json alone";

struct Args {
    history: Option<String>,
    dir: Option<PathBuf>,
    budget_gb: Option<f64>,
    now: Option<i64>,
    dry_run: bool,
}

fn parse(args: &[String]) -> Result<Args, String> {
    let mut out = Args {
        history: None,
        dir: None,
        budget_gb: None,
        now: None,
        dry_run: false,
    };
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let mut value = || {
            it.next()
                .cloned()
                .ok_or_else(|| format!("{arg} needs a value"))
        };
        match arg.as_str() {
            "--history" => out.history = Some(value()?),
            "--dir" => out.dir = Some(PathBuf::from(value()?)),
            "--budget-gb" => {
                let v = value()?;
                let gb: f64 = v
                    .parse()
                    .map_err(|_| format!("--budget-gb: bad value {v}"))?;
                if !gb.is_finite() || gb < 0.0 {
                    return Err(format!("--budget-gb: bad value {v}"));
                }
                out.budget_gb = Some(gb);
            }
            "--now" => {
                let v = value()?;
                out.now = Some(v.parse().map_err(|_| format!("--now: bad value {v}"))?);
            }
            "--dry-run" => out.dry_run = true,
            other => return Err(format!("unexpected argument {other}\n{USAGE}")),
        }
    }
    Ok(out)
}

fn run(args: &Args) -> Result<(), String> {
    let env = Config::from_env();
    let Some(dir) = args.dir.clone().or(env.as_ref().map(|c| c.dir.clone())) else {
        println!(
            "preencode-plan: TRANSCODER_PREENCODE_DIR is not set; pre-encoding is off, nothing to do"
        );
        return Ok(());
    };
    if !dir.is_dir() {
        return Err(format!("{} is not a directory", dir.display()));
    }
    let gib = 1024.0 * 1024.0 * 1024.0;
    let budget_bytes = match (args.budget_gb, &env) {
        (Some(gb), _) => (gb * gib) as u64,
        (None, Some(c)) => c.max_bytes,
        (None, None) => (DEFAULT_MAX_GB * gib) as u64,
    };
    let history = match args.history.as_deref() {
        None | Some("-") => {
            let mut text = String::new();
            std::io::stdin()
                .read_to_string(&mut text)
                .map_err(|e| format!("stdin: {e}"))?;
            text
        }
        Some(path) => std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?,
    };
    let clock = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let now = args.now.unwrap_or(clock);
    let out = nightly::refresh(&dir, &history, now, budget_bytes, args.dry_run)?;
    for note in &out.notes {
        println!("preencode-plan: {note}");
    }
    if args.dry_run {
        for job in &out.queue.jobs {
            println!(
                "  file {} ({}) profile {} priority {}",
                job.file_id,
                job.media_kind,
                job.profile.key(),
                job.priority
            );
        }
    }
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "-h" || a == "--help") {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    match parse(&args).and_then(|a| run(&a)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("preencode-plan: {e}");
            ExitCode::from(1)
        }
    }
}
