//! Replay grader and queue writer for the pre-encode predictor.
//!
//!   cargo run --release -p transcoder --example preencode-replay -- <mode> [flags]
//!
//!   replay  full report on the tuning side of the split (held-out weeks dropped
//!           at load), with a budget sweep and each signal's contribution
//!   tune    search the predictor's settings on the tuning side; --out-config
//!   grade   score the held-out weeks; prints the aggregate and nothing else
//!   plan    write tonight's job queue from the whole history
//!   synth   write a synthetic household's export (bug-finding only)
//!   demo    tune, replay and grade both synthetic households
//!
//! See docs/operations/preencode-predictor.md.

use std::collections::BTreeMap;
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use transcoder::preencode::history::{Dataset, Record, parse_jsonl, to_jsonl};
use transcoder::preencode::predict::{
    PROFILES, PredictConfig, PredictInput, StoreEntry, Ts, ladder_size_bytes, predict,
};
use transcoder::preencode::replay::{
    GB, RankPredictor, ReplayConfig, Report, SWEEP_GB, ablation, holdout_cutoff, replay, sweep,
    tune,
};
use transcoder::preencode::synth::{Household, SynthConfig, generate};

const USAGE: &str = "\
usage: preencode-replay <replay|tune|grade|plan|synth|demo> [flags]

  --history FILE         watch-history export (JSONL)            replay tune grade plan
  --transcode-log FILE   the store's session log (JSONL)         replay tune grade plan
  --holdout-weeks K      most recent weeks held out (default 4)  replay tune grade
  --config FILE          predictor settings (JSON)               replay grade plan
  --out-config FILE      where tune writes the settings it found tune
  --budget-gb N          disk budget (default 100)               all but synth
  --sweep                grade: also the 25/50/100/200/400 GB hit rates
  --window-hour H        local hour the window opens (default 2)
  --window-hours N       length of the window (default 5)
  --speed X              video seconds encoded per second (default 2)
  --assume-profile NAME  score every member as this client profile
  --now EPOCH            plan: the moment to plan for (default: the clock)
  --store FILE           plan: the store's entries (JSON array)
  --paths FILE           plan: file_id<TAB>path lines, for source_path
  --out FILE             plan, synth: output file (default stdout)
  --household NAME       synth: predictable | unpredictable
  --seed N --weeks N     synth, demo";

type Flags = BTreeMap<String, String>;

fn parse_flags(args: &[String]) -> Result<Flags, String> {
    let mut flags = Flags::new();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let name = arg
            .strip_prefix("--")
            .ok_or_else(|| format!("unexpected argument {arg}"))?;
        let value = if name == "sweep" {
            "1".to_string()
        } else {
            it.next()
                .ok_or_else(|| format!("--{name} needs a value"))?
                .clone()
        };
        flags.insert(name.to_string(), value);
    }
    Ok(flags)
}

fn num<T: std::str::FromStr>(flags: &Flags, name: &str, default: T) -> Result<T, String> {
    match flags.get(name) {
        None => Ok(default),
        Some(v) => v.parse().map_err(|_| format!("--{name}: bad value {v}")),
    }
}

fn read(path: &str) -> Result<String, String> {
    std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))
}

fn write_out(flags: &Flags, text: &str) -> Result<(), String> {
    match flags.get("out") {
        Some(path) => std::fs::write(path, text).map_err(|e| format!("{path}: {e}")),
        None => {
            print!("{text}");
            Ok(())
        }
    }
}

fn load(flags: &Flags) -> Result<Dataset, String> {
    let path = flags.get("history").ok_or("--history is required")?;
    let mut records = parse_jsonl(&read(path)?).map_err(|e| format!("{path}: {e}"))?;
    if let Some(log) = flags.get("transcode-log") {
        let extra = parse_jsonl(&read(log)?).map_err(|e| format!("{log}: {e}"))?;
        records.extend(
            extra
                .into_iter()
                .filter(|r| matches!(r, Record::Transcode { .. })),
        );
    }
    Ok(Dataset::from_records(&records))
}

fn replay_config(flags: &Flags) -> Result<ReplayConfig, String> {
    let base = ReplayConfig::default();
    let forced = flags.get("assume-profile").cloned();
    if let Some(p) = &forced
        && !PROFILES.contains(&p.as_str())
    {
        return Err(format!("--assume-profile: one of {}", PROFILES.join(", ")));
    }
    Ok(ReplayConfig {
        budget_bytes: num(flags, "budget-gb", 100u64)? * GB,
        window_start_hour: num(flags, "window-hour", base.window_start_hour)?,
        window_hours: num(flags, "window-hours", base.window_hours)?,
        speed: num(flags, "speed", base.speed)?,
        forced_profile: forced,
        ..base
    })
}

fn predict_config(flags: &Flags, ds: &Dataset) -> Result<PredictConfig, String> {
    let mut cfg = match flags.get("config") {
        Some(path) => serde_json::from_str(&read(path)?).map_err(|e| format!("{path}: {e}"))?,
        None => PredictConfig::default(),
    };
    cfg.tz_offset_secs = ds.tz_offset_secs;
    Ok(cfg)
}

fn pct(rate: Option<f64>) -> String {
    rate.map_or_else(|| "n/a".to_string(), |r| format!("{:.1}%", r * 100.0))
}

fn gb(bytes: f64) -> String {
    format!("{:.1} GB", bytes / GB as f64)
}

fn tallies(label: &str, map: &BTreeMap<String, transcoder::preencode::replay::Tally>) {
    let parts: Vec<String> = map
        .iter()
        .map(|(k, t)| format!("{k} {} ({}/{})", pct(t.rate()), t.hits, t.plays))
        .collect();
    println!("  {label}: {}", parts.join(", "));
}

fn print_report(r: &Report) {
    println!(
        "  nights {}, plays {}: {} direct-play (not scored), {} would have transcoded{}",
        r.nights,
        r.plays,
        r.direct_plays,
        r.transcoding.plays,
        if r.unknown_file_plays > 0 {
            format!(
                ", {} of files the export has no facts for",
                r.unknown_file_plays
            )
        } else {
            String::new()
        }
    );
    println!(
        "  HIT RATE {} ({} of {} transcoding plays were ready)",
        pct(r.hit_rate()),
        r.transcoding.hits,
        r.transcoding.plays
    );
    tallies("by member", &r.by_member);
    tallies("by class", &r.by_class);
    tallies("by need", &r.by_need);
    println!(
        "  store: budget {}, peak {}, mean {}",
        gb(r.budget_bytes as f64),
        gb(r.peak_bytes as f64),
        gb(r.mean_bytes)
    );
    println!(
        "  encoded: {} jobs, {} a night on average, {} on the busiest night",
        r.jobs,
        gb(r.encoded_bytes_per_night()),
        gb(r.max_night_encoded_bytes as f64)
    );
    println!(
        "  wasted: {} encodes, {} (evicted or aged out unplayed); {} more, {}, unplayed at the end",
        r.wasted_entries,
        gb(r.wasted_bytes as f64),
        r.pending_entries,
        gb(r.pending_bytes as f64)
    );
    println!(
        "  cap pressure (plays arriving with every session slot taken): {} without pre-encoding, {} with",
        r.cap_pressure_without, r.cap_pressure_with
    );
    println!("  waiting saved: {:.0} s", r.wait_secs_saved);
    if r.budget_violations > 0 {
        println!(
            "  BUG: the store ended {} nights over budget",
            r.budget_violations
        );
    }
}

fn sweep_line(reports: &[Report]) -> String {
    reports
        .iter()
        .map(|r| format!("{} GB {}", r.budget_bytes / GB, pct(r.hit_rate())))
        .collect::<Vec<_>>()
        .join(" | ")
}

/// The dataset with the held-out weeks removed, and where they begin.
fn tuning_side(mut ds: Dataset, flags: &Flags, rcfg: &ReplayConfig) -> Result<Dataset, String> {
    let weeks = num(flags, "holdout-weeks", 4u32)?;
    let cut = holdout_cutoff(&ds, weeks, rcfg).ok_or("the export has no plays")?;
    ds.truncate_before(cut);
    if ds.plays.is_empty() {
        return Err(format!("nothing is left before the {weeks} held-out weeks"));
    }
    Ok(ds)
}

fn full_report(ds: &Dataset, pcfg: &PredictConfig, rcfg: &ReplayConfig) {
    let predictor = RankPredictor { cfg: pcfg.clone() };
    print_report(&replay(ds, &predictor, rcfg));
    println!(
        "  budget sweep: {}",
        sweep_line(&sweep(ds, &predictor, rcfg, &SWEEP_GB))
    );
    println!("  signal contribution at {}:", gb(rcfg.budget_bytes as f64));
    for (label, r) in ablation(ds, pcfg, rcfg) {
        println!(
            "    {label:<22} {:>6}   wasted {}",
            pct(r.hit_rate()),
            gb(r.wasted_bytes as f64)
        );
    }
}

fn mode_replay(flags: &Flags) -> Result<(), String> {
    let rcfg = replay_config(flags)?;
    let ds = tuning_side(load(flags)?, flags, &rcfg)?;
    let pcfg = predict_config(flags, &ds)?;
    println!("replay, tuning side only (held-out weeks not loaded):");
    full_report(&ds, &pcfg, &rcfg);
    Ok(())
}

fn mode_tune(flags: &Flags) -> Result<(), String> {
    let rcfg = replay_config(flags)?;
    let ds = tuning_side(load(flags)?, flags, &rcfg)?;
    let base = predict_config(flags, &ds)?;
    let (best, steps) = tune(&ds, &base, &rcfg);
    println!("tune, tuning side only (held-out weeks not loaded):");
    for s in &steps {
        let mark = if s.chosen { "  <- chosen" } else { "" };
        println!(
            "  {:<20} {:>6}  {:.1}%{mark}",
            s.param,
            s.value,
            s.hit_rate * 100.0
        );
    }
    let json = serde_json::to_string_pretty(&best).map_err(|e| e.to_string())?;
    match flags.get("out-config") {
        Some(path) => std::fs::write(path, json + "\n").map_err(|e| format!("{path}: {e}")),
        None => {
            println!("{json}");
            Ok(())
        }
    }
}

fn grade_line(ds: &Dataset, pcfg: &PredictConfig, rcfg: &ReplayConfig, weeks: u32, all: bool) {
    let predictor = RankPredictor { cfg: pcfg.clone() };
    let r = replay(ds, &predictor, rcfg);
    println!(
        "held-out {weeks} weeks: hit rate {} ({} of {} transcoding plays ready) at {} GB",
        pct(r.hit_rate()),
        r.transcoding.hits,
        r.transcoding.plays,
        rcfg.budget_bytes / GB
    );
    if all {
        println!(
            "held-out budget sweep: {}",
            sweep_line(&sweep(ds, &predictor, rcfg, &SWEEP_GB))
        );
    }
}

fn mode_grade(flags: &Flags) -> Result<(), String> {
    let mut rcfg = replay_config(flags)?;
    let ds = load(flags)?;
    let pcfg = predict_config(flags, &ds)?;
    let weeks = num(flags, "holdout-weeks", 4u32)?;
    rcfg.score_from = Some(holdout_cutoff(&ds, weeks, &rcfg).ok_or("the export has no plays")?);
    grade_line(&ds, &pcfg, &rcfg, weeks, flags.contains_key("sweep"));
    Ok(())
}

fn mode_plan(flags: &Flags) -> Result<(), String> {
    let rcfg = replay_config(flags)?;
    let clock = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as Ts);
    let now: Ts = num(flags, "now", clock)?;
    let ds = load(flags)?.view_before(now);
    let pcfg = predict_config(flags, &ds)?;
    let store: Vec<StoreEntry> = match flags.get("store") {
        Some(path) => serde_json::from_str(&read(path)?).map_err(|e| format!("{path}: {e}"))?,
        None => Vec::new(),
    };
    let mut paths = BTreeMap::new();
    if let Some(path) = flags.get("paths") {
        for line in read(path)?.lines() {
            if let Some((id, p)) = line.split_once('\t')
                && let Ok(id) = id.trim().parse()
            {
                paths.insert(id, p.to_string());
            }
        }
    }
    let mut profiles = ds.member_profiles.clone();
    if let Some(forced) = &rcfg.forced_profile {
        profiles.values_mut().for_each(|p| p.clone_from(forced));
    }
    let plan = predict(
        &PredictInput {
            now,
            files: &ds.files,
            history: &ds.plays,
            member_profiles: &profiles,
            default_profile: rcfg
                .forced_profile
                .as_deref()
                .unwrap_or(&rcfg.default_profile),
            store: &store,
            external: &[],
            budget_bytes: rcfg.budget_bytes,
            capacity_video_secs: rcfg.capacity_video_secs(),
        },
        &pcfg,
        &ladder_size_bytes,
    );
    let queue = serde_json::json!({
        "schema": 1,
        "generated_at": now,
        "budget_bytes": rcfg.budget_bytes,
        "jobs": plan.to_jobs(&paths),
        "keep": plan.keep,
        "evict": plan.evict,
    });
    let text = serde_json::to_string_pretty(&queue).map_err(|e| e.to_string())?;
    write_out(flags, &(text + "\n"))
}

fn household(name: &str) -> Result<Household, String> {
    match name {
        "predictable" => Ok(Household::Predictable),
        "unpredictable" => Ok(Household::Unpredictable),
        other => Err(format!(
            "--household: predictable or unpredictable, not {other}"
        )),
    }
}

fn synth_config(flags: &Flags, household: Household) -> Result<SynthConfig, String> {
    let base = SynthConfig::default();
    Ok(SynthConfig {
        seed: num(flags, "seed", base.seed)?,
        weeks: num(flags, "weeks", base.weeks)?,
        household,
        ..base
    })
}

fn mode_synth(flags: &Flags) -> Result<(), String> {
    let kind = household(flags.get("household").map_or("predictable", String::as_str))?;
    let ds = generate(&synth_config(flags, kind)?);
    let at = ds.last_event().unwrap_or(0);
    write_out(flags, &to_jsonl(&ds.to_records(at)))
}

fn mode_demo(flags: &Flags) -> Result<(), String> {
    let rcfg = replay_config(flags)?;
    let weeks = num(flags, "holdout-weeks", 4u32)?;
    println!("SYNTHETIC DATA. These numbers exercise the code. They are not a result,");
    println!("and say nothing about how a real household would score.");
    for (name, kind) in [
        ("predictable", Household::Predictable),
        ("unpredictable", Household::Unpredictable),
    ] {
        let scfg = synth_config(flags, kind)?;
        let ds = generate(&scfg);
        println!();
        println!(
            "=== SYNTHETIC {name} household (seed {}, {} weeks, {} files, {} plays) ===",
            scfg.seed,
            scfg.weeks,
            ds.files.len(),
            ds.plays.len()
        );
        let cut = holdout_cutoff(&ds, weeks, &rcfg).ok_or("no plays")?;
        let mut train = ds.clone();
        train.truncate_before(cut);
        let (pcfg, _) = tune(&train, &PredictConfig::default(), &rcfg);
        println!("[synthetic] tuning side, tuned settings:");
        full_report(&train, &pcfg, &rcfg);
        print!("[synthetic] ");
        let held = ReplayConfig {
            score_from: Some(cut),
            ..rcfg.clone()
        };
        grade_line(&ds, &pcfg, &held, weeks, true);
    }
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some((mode, rest)) = args.split_first() else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    let result = parse_flags(rest).and_then(|flags| match mode.as_str() {
        "replay" => mode_replay(&flags),
        "tune" => mode_tune(&flags),
        "grade" => mode_grade(&flags),
        "plan" => mode_plan(&flags),
        "synth" => mode_synth(&flags),
        "demo" => mode_demo(&flags),
        "-h" | "--help" | "help" => {
            println!("{USAGE}");
            Ok(())
        }
        other => Err(format!("unknown mode {other}\n{USAGE}")),
    });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("preencode-replay: {e}");
            ExitCode::from(2)
        }
    }
}
