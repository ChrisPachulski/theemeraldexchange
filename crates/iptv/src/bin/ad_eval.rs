//! ad-eval: score ad break detection against hand-labelled recordings, with
//! Comskip scored the same way next to it. No server and no database: it runs
//! the service's own `iptv::ad_detect::analyse` on each file.
//!
//! ```text
//! cargo run --release -p iptv --bin ad-eval -- [OPTIONS] <RECORDING>...
//!
//!   --labels FILE            CSV `file,start_secs,end_secs`, one row per ad
//!                            break, fractional seconds from the start of the
//!                            file. Files are matched by name. A row
//!                            `file,,` says "labelled, no breaks". A file with
//!                            no row is analysed and timed but not scored.
//!   --comskip-dir [NAME=]DIR Comskip output for the same recordings:
//!                            `<recording stem>.edl` or `.txt` in DIR. Repeat
//!                            the flag to compare runs, for example
//!                            `--comskip-dir default=out/a --comskip-dir tuned=out/b`.
//!   --channels-holdout FILE  One file name per line: only these are scored
//!                            (every file given is still analysed, so the
//!                            repeat library is what the service would have).
//!   --min-confidence X       Write threshold, default 0.8.
//!   --spot-tolerance SECS    How far from a spot length a segment may be,
//!                            default 0.4.
//!   --no-library             Do not carry ad fingerprints from one file to
//!                            the next. By default each file is matched
//!                            against the breaks accepted in the files before
//!                            it, as the service does across recordings, so
//!                            the order of the files matters.
//!   --ffmpeg PATH            Default: $IPTV_FFMPEG_BIN, else `ffmpeg`.
//!   --timeout-secs N         Per file, default 7200.
//!   --json FILE              Also write the JSON report to FILE.
//!   --json-only              Print only the JSON report.
//!   --verbose                Print every candidate break and its evidence.
//!   --trace DIR              Write DIR/<recording>.trace.csv: per second the
//!                            logo presence, the level, the hard cuts and the
//!                            segment boundaries the breaks were built from.
//! ```
//!
//! Per file and overall it prints: the share of labelled ad seconds found,
//! programme seconds wrongly marked per recorded hour, the median and 95th
//! percentile edge error and the share of edges within 0.5 s (edges of the
//! labelled breaks that were found, against the prediction overlapping each
//! most), and CPU and wall seconds per recorded hour (ffmpeg child plus the
//! analysis threads; at nice 19 with two decode threads, as in the service).
//!
//! Running Comskip on the same files (default, then tuned settings):
//!
//! ```text
//! for f in rec/*.ts; do comskip --output=out/default "$f"; done
//! for f in rec/*.ts; do comskip --ini=tuned.ini --output=out/tuned "$f"; done
//! ad-eval --labels labels.csv --comskip-dir default=out/default \
//!         --comskip-dir tuned=out/tuned rec/*.ts
//! ```

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::Duration;

use iptv::ad_detect::audiofp::Library;
use iptv::ad_detect::breaks::{Params, RULE_VERSION};
use iptv::ad_detect::eval::{self, Score, Span};
use iptv::ad_detect::signal::DecodeOpts;
use iptv::ad_detect::{Analysis, analyse};
use serde_json::{Value, json};

struct Args {
    files: Vec<PathBuf>,
    labels: Option<PathBuf>,
    comskip: Vec<(String, PathBuf)>,
    holdout: Option<PathBuf>,
    params: Params,
    library: bool,
    ffmpeg: String,
    timeout: Duration,
    json: Option<PathBuf>,
    json_only: bool,
    verbose: bool,
    trace: Option<PathBuf>,
}

fn usage() -> ! {
    eprintln!(
        "usage: ad-eval [--labels FILE] [--comskip-dir [NAME=]DIR]... [--channels-holdout FILE]\n\
         \x20              [--min-confidence X] [--spot-tolerance SECS] [--no-library]\n\
         \x20              [--ffmpeg PATH] [--timeout-secs N] [--json FILE] [--json-only]\n\
         \x20              [--verbose] [--trace DIR] <RECORDING>...\n\
         See the top of crates/iptv/src/bin/ad_eval.rs."
    );
    std::process::exit(2)
}

fn parse_args() -> Args {
    let mut a = Args {
        files: Vec::new(),
        labels: None,
        comskip: Vec::new(),
        holdout: None,
        params: Params::default(),
        library: true,
        ffmpeg: std::env::var("IPTV_FFMPEG_BIN").unwrap_or_else(|_| "ffmpeg".into()),
        timeout: Duration::from_secs(7200),
        json: None,
        json_only: false,
        verbose: false,
        trace: None,
    };
    let mut it = std::env::args().skip(1);
    let number =
        |v: Option<String>| -> f64 { v.and_then(|s| s.parse().ok()).unwrap_or_else(|| usage()) };
    while let Some(arg) = it.next() {
        let mut value = || it.next().unwrap_or_else(|| usage());
        match arg.as_str() {
            "--labels" => a.labels = Some(value().into()),
            "--comskip-dir" => {
                let v = value();
                let (name, dir) = match v.split_once('=') {
                    Some((n, d)) if !n.is_empty() && !n.contains('/') => (n.to_string(), d.into()),
                    _ => (eval::key(v.trim_end_matches('/')), PathBuf::from(&v)),
                };
                a.comskip.push((name, dir));
            }
            "--channels-holdout" => a.holdout = Some(value().into()),
            "--min-confidence" => a.params.min_confidence = number(Some(value())),
            "--spot-tolerance" => a.params.spot_tolerance_secs = number(Some(value())),
            "--no-library" => a.library = false,
            "--ffmpeg" => a.ffmpeg = value(),
            "--timeout-secs" => a.timeout = Duration::from_secs_f64(number(Some(value()))),
            "--json" => a.json = Some(value().into()),
            "--json-only" => a.json_only = true,
            "--verbose" => a.verbose = true,
            "--trace" => a.trace = Some(value().into()),
            "-h" | "--help" => usage(),
            flag if flag.starts_with("--") => usage(),
            _ => a.files.push(arg.into()),
        }
    }
    if a.files.is_empty() {
        usage();
    }
    a
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| {
        eprintln!("ad-eval: {}: {e}", path.display());
        std::process::exit(1)
    })
}

/// Comskip's breaks for `file` from `dir`: `<stem>.edl`, else `<stem>.txt`.
fn comskip_spans(dir: &Path, file: &Path) -> Result<Vec<Span>, String> {
    let stem = file.file_stem().unwrap_or_default();
    let edl = dir.join(stem).with_extension("edl");
    if edl.is_file() {
        return Ok(eval::parse_edl(&read(&edl)));
    }
    let txt = dir.join(stem).with_extension("txt");
    if txt.is_file() {
        return eval::parse_comskip_txt(&read(&txt));
    }
    Err(format!("no {} or .txt", edl.display()))
}

/// Per second: logo presence, level, hard cuts, and the boundaries in it.
fn trace_csv(t: &iptv::ad_detect::breaks::Timeline) -> String {
    use iptv::ad_detect::breaks::boundaries;
    let bounds = boundaries(t);
    let mut out = String::from("sec,logo,level_db,hard_cuts,audio_change,boundaries\n");
    for sec in 0..t.duration.ceil() as usize {
        let inside = |x: f64| x >= sec as f64 && x < sec as f64 + 1.0;
        let logo = t.logo.as_ref().and_then(|l| l.get(sec));
        let marks: Vec<String> = bounds
            .iter()
            .filter(|b| inside(b.secs))
            .map(|b| format!("{:?}@{:.2}[{:.2}..{:.2}]", b.kind, b.secs, b.lo, b.hi))
            .collect();
        out.push_str(&format!(
            "{sec},{},{},{},{:.2},{}\n",
            logo.map_or_else(String::new, |v| format!("{v:.2}")),
            t.second_db
                .get(sec)
                .map_or_else(String::new, |v| format!("{v:.1}")),
            t.hard_cuts.iter().filter(|c| inside(c.secs)).count(),
            t.audio_scores
                .get(2 * sec..(2 * sec + 2).min(t.audio_scores.len()))
                .map_or(0.0, |v| v.iter().copied().fold(0.0, f32::max)),
            marks.join(" "),
        ));
    }
    out
}

fn fmt(v: Option<f64>, digits: usize) -> String {
    v.map_or_else(|| "-".into(), |x| format!("{x:.digits$}"))
}

fn row(file: &str, who: &str, s: &Score, cpu: Option<f64>, wall: Option<f64>) -> String {
    format!(
        "{:<28.28} {:<14.14} {:>5.2} {:>7} {:>9.2} {:>7} {:>7} {:>7} {:>3}/{:<3} {:>4} {:>5} {:>7} {:>7}",
        file,
        who,
        s.duration_secs / 3600.0,
        fmt(s.ad_found_pct, 1),
        s.programme_marked_per_hour,
        fmt(s.edge_median_secs, 2),
        fmt(s.edge_p95_secs, 2),
        fmt(s.edges_within_half_sec_pct, 0),
        s.breaks_predicted,
        s.breaks_labelled,
        s.breaks_missed,
        s.breaks_false,
        fmt(cpu, 1),
        fmt(wall, 1),
    )
}

fn main() {
    let args = parse_args();
    let labels: HashMap<String, Vec<Span>> =
        args.labels.as_deref().map_or_else(HashMap::new, |p| {
            eval::parse_labels(&read(p)).unwrap_or_else(|e| {
                eprintln!("ad-eval: {e}");
                std::process::exit(1)
            })
        });
    let holdout = args
        .holdout
        .as_deref()
        .map(|p| eval::parse_holdout(&read(p)));

    let mut library = Library::default();
    let mut files_json = Vec::new();
    let mut lines = Vec::new();
    let mut ours: Vec<Score> = Vec::new();
    let mut theirs: BTreeMap<String, Vec<Score>> = BTreeMap::new();
    let (mut cpu_total, mut wall_total, mut secs_total) = (0.0, 0.0, 0.0);
    let mut failed = false;

    for file in &args.files {
        let name = eval::key(&file.to_string_lossy());
        let opts = DecodeOpts::new(&args.ffmpeg, args.timeout);
        if !args.json_only {
            eprintln!("analysing {name} ...");
        }
        let a: Analysis = match analyse(file, &opts, &library, &name, &args.params) {
            Ok(a) => a,
            Err(e) => {
                eprintln!("ad-eval: {name}: {e}");
                files_json.push(json!({ "file": name, "error": e }));
                failed = true;
                continue;
            }
        };
        if let (Some(dir), Some(t)) = (&args.trace, &a.timeline) {
            let _ = std::fs::create_dir_all(dir);
            let path = dir.join(format!("{name}.trace.csv"));
            if let Err(e) = std::fs::write(&path, trace_csv(t)) {
                eprintln!("ad-eval: {}: {e}", path.display());
            }
        }
        let hours = a.duration_secs / 3600.0;
        let (cpu, wall) = (a.stats.cpu_secs / hours, a.stats.wall_secs / hours);
        cpu_total += a.stats.cpu_secs;
        wall_total += a.stats.wall_secs;
        secs_total += a.duration_secs;
        let predicted: Vec<Span> = a
            .detection
            .breaks
            .iter()
            .map(|b| (b.start_secs, b.end_secs))
            .collect();
        let scored = holdout.as_ref().is_none_or(|h| h.contains(&name));
        let truth = labels.get(&name).filter(|_| scored);
        let mut entry = json!({
            "file": name,
            "duration_secs": a.duration_secs,
            "cpu_secs": a.stats.cpu_secs,
            "wall_secs": a.stats.wall_secs,
            "cpu_secs_per_hour": cpu,
            "wall_secs_per_hour": wall,
            "ffmpeg_peak_mb": a.stats.child_peak_kb as f64 / 1024.0,
            "feature_mb": a.feature_bytes as f64 / 1048576.0,
            "library_prints": library.len(),
            "library_prints_heard": a.matched_prints.len(),
            "detected": a.detection.breaks,
            "rejected": a.detection.rejected,
            "quiet_reason": a.detection.quiet_reason,
            "cut_points": a.detection.cut_points,
            "has_logo": a.detection.has_logo,
            "scored": truth.is_some(),
        });
        if args.verbose && !args.json_only {
            for (what, list) in [
                ("break", &a.detection.breaks),
                ("rejected", &a.detection.rejected),
            ] {
                for b in list {
                    eprintln!(
                        "  {what} {:.2}-{:.2} conf {:.2} {}",
                        b.start_secs,
                        b.end_secs,
                        b.confidence,
                        serde_json::to_string(&b.evidence).unwrap_or_default()
                    );
                }
            }
        }
        match truth {
            Some(truth) => {
                let s = eval::score(truth, &predicted, a.duration_secs);
                lines.push(row(&name, "detector", &s, Some(cpu), Some(wall)));
                entry["detector"] = json!(s);
                ours.push(s);
                let mut by_run = serde_json::Map::new();
                for (run, dir) in &args.comskip {
                    match comskip_spans(dir, file) {
                        Ok(spans) => {
                            let s = eval::score(truth, &spans, a.duration_secs);
                            lines.push(row("", &format!("comskip:{run}"), &s, None, None));
                            by_run.insert(run.clone(), json!(s));
                            theirs.entry(run.clone()).or_default().push(s);
                        }
                        Err(e) => {
                            lines.push(format!("{:<28} comskip:{run}: {e}", ""));
                            by_run.insert(run.clone(), json!({ "error": e }));
                        }
                    }
                }
                entry["comskip"] = Value::Object(by_run);
            }
            None => {
                let s = eval::score(&[], &[], a.duration_secs);
                let who = format!("unscored ({} found)", predicted.len());
                lines.push(row(&name, &who, &s, Some(cpu), Some(wall)));
            }
        }
        files_json.push(entry);
        if args.library {
            library.extend(a.new_prints.into_iter().map(|(_, p)| p).collect());
        }
    }

    let hours = secs_total / 3600.0;
    let per_hour = |x: f64| (hours > 0.0).then(|| x / hours);
    let overall = Score::pooled(ours.iter());
    let overall_comskip: BTreeMap<&String, Score> = theirs
        .iter()
        .map(|(run, scores)| (run, Score::pooled(scores.iter())))
        .collect();
    let report = json!({
        "rule_version": RULE_VERSION,
        "min_confidence": args.params.min_confidence,
        "spot_tolerance_secs": args.params.spot_tolerance_secs,
        "files": files_json,
        "overall": {
            "files_scored": ours.len(),
            "detector": overall,
            "comskip": overall_comskip,
            "cpu_secs_per_hour": per_hour(cpu_total),
            "wall_secs_per_hour": per_hour(wall_total),
        },
    });
    let text = serde_json::to_string_pretty(&report).expect("report serializes");
    // The file first: a closed pipe on stdout must not lose it.
    if let Some(path) = &args.json
        && let Err(e) = std::fs::write(path, &text)
    {
        eprintln!("ad-eval: {}: {e}", path.display());
        failed = true;
    }
    if !args.json_only {
        println!(
            "{:<28} {:<14} {:>5} {:>7} {:>9} {:>7} {:>7} {:>7} {:>7} {:>4} {:>5} {:>7} {:>7}",
            "file",
            "who",
            "hours",
            "found%",
            "wrong s/h",
            "edge50",
            "edge95",
            "<=0.5s%",
            "brk p/l",
            "miss",
            "false",
            "cpu s/h",
            "wall s/h"
        );
        for l in &lines {
            println!("{l}");
        }
        println!(
            "{}",
            row(
                &format!("OVERALL ({} scored)", ours.len()),
                "detector",
                &overall,
                per_hour(cpu_total),
                per_hour(wall_total)
            )
        );
        for (run, s) in &overall_comskip {
            println!("{}", row("", &format!("comskip:{run}"), s, None, None));
        }
        println!();
    }
    println!("{text}");
    if failed {
        std::process::exit(1);
    }
}
