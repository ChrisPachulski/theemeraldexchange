//! marker-eval: run skip-marker detection over a directory of episode files
//! and, given a reference export, score it. No server, no database: the
//! same fingerprinting and judging code the server's pass runs
//! (`media_core::marker_pass::fingerprint_file`,
//! `media_core::marker_detect::judge_slots`).
//!
//! ```text
//! marker-eval (--dir ROOT | --manifest FILE.csv)
//!             [--reference FILE.csv] [--holdout-shows FILE]
//!             [--json FILE] [--cache DIR] [--no-recap]
//!             [--min-confidence X] [--ffmpeg BIN] [--ffprobe BIN]
//! ```
//!
//! * `--dir ROOT`: every media file under ROOT; the show is the first folder
//!   under ROOT and the season and episode come from an `SxxEyy` (or `1x02`)
//!   in the file name.
//! * `--manifest`: CSV `path,show,season,episode` instead (a header line is
//!   skipped; quote a field that holds a comma).
//! * `--reference`: CSV `path,marker_type,start_secs,end_secs`, the truth to
//!   score against (for example an export of Plex's markers).
//! * `--holdout-shows`: a file of show names, one per line; only those shows
//!   are scored (every show is still detected).
//! * `--cache DIR`: keep each file's fingerprint there, so a second run only
//!   re-judges.
//!
//! The readable table goes to stderr and the JSON to stdout (or to `--json`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use media_core::launch;
use media_core::marker_detect::{
    EpisodeFp, FINGERPRINT_RULE, Outcome, Region, Settings, Slot, judge_slots, words_from_blob,
    words_to_blob,
};
use media_core::marker_pass::{DecodeCost, fingerprint_file};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const MEDIA_EXTENSIONS: &[&str] = &[
    "mkv", "mp4", "m4v", "avi", "mov", "ts", "webm", "mpg", "mpeg", "wmv", "mka", "m4a", "mp3",
    "flac", "ogg", "opus", "ac3", "wav",
];
const KINDS: [&str; 3] = ["intro", "credits", "recap"];
/// An edge counts as right within this many seconds of the reference.
const TOLERANCE_SECS: f64 = 2.0;

#[derive(Debug, Default)]
struct Args {
    dir: Option<PathBuf>,
    manifest: Option<PathBuf>,
    reference: Option<PathBuf>,
    holdout: Option<PathBuf>,
    json: Option<PathBuf>,
    cache: Option<PathBuf>,
    recap: bool,
    min_confidence: Option<f32>,
    ffmpeg: String,
    ffprobe: String,
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args {
        recap: true,
        ffmpeg: "ffmpeg".into(),
        ffprobe: "ffprobe".into(),
        ..Args::default()
    };
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        let mut value = |name: &str| it.next().ok_or_else(|| format!("{name} needs a value"));
        match flag.as_str() {
            "--dir" => args.dir = Some(value("--dir")?.into()),
            "--manifest" => args.manifest = Some(value("--manifest")?.into()),
            "--reference" => args.reference = Some(value("--reference")?.into()),
            "--holdout-shows" => args.holdout = Some(value("--holdout-shows")?.into()),
            "--json" => args.json = Some(value("--json")?.into()),
            "--cache" => args.cache = Some(value("--cache")?.into()),
            "--no-recap" => args.recap = false,
            "--min-confidence" => {
                args.min_confidence = Some(
                    value("--min-confidence")?
                        .parse()
                        .map_err(|_| "--min-confidence takes a number from 0 to 1".to_string())?,
                )
            }
            "--ffmpeg" => args.ffmpeg = value("--ffmpeg")?,
            "--ffprobe" => args.ffprobe = value("--ffprobe")?,
            "-h" | "--help" => return Err(String::new()),
            other => return Err(format!("unknown argument {other}")),
        }
    }
    if args.dir.is_some() == args.manifest.is_some() {
        return Err("give exactly one of --dir and --manifest".into());
    }
    Ok(args)
}

const USAGE: &str = "usage: marker-eval (--dir ROOT | --manifest FILE.csv) [--reference FILE.csv] \
[--holdout-shows FILE] [--json FILE] [--cache DIR] [--no-recap] [--min-confidence X] \
[--ffmpeg BIN] [--ffprobe BIN]";

/// One line of CSV into fields; a field in double quotes may hold commas, and
/// `""` inside it is a quote.
fn csv_fields(line: &str) -> Vec<String> {
    let mut fields = Vec::new();
    let mut field = String::new();
    let mut quoted = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' if quoted && chars.peek() == Some(&'"') => {
                field.push('"');
                chars.next();
            }
            '"' => quoted = !quoted,
            ',' if !quoted => fields.push(std::mem::take(&mut field)),
            c => field.push(c),
        }
    }
    fields.push(field);
    fields.into_iter().map(|f| f.trim().to_string()).collect()
}

#[derive(Debug, Clone)]
struct Episode {
    path: PathBuf,
    show: String,
    season: i64,
    episode: i64,
}

/// `(season, episode)` from an `S01E02` or `1x02` in a file name.
fn season_episode(name: &str) -> Option<(i64, i64)> {
    let re = regex::Regex::new(r"(?i)(?:^|[^a-z0-9])s(\d{1,4})[ ._-]?e(\d{1,4})|(?:^|[^0-9])(\d{1,2})x(\d{2,3})(?:[^0-9]|$)")
        .expect("static regex");
    let found = re.captures(name)?;
    let number = |i: usize| found.get(i).and_then(|m| m.as_str().parse::<i64>().ok());
    match (number(1), number(2)) {
        (Some(season), Some(episode)) => Some((season, episode)),
        _ => Some((number(3)?, number(4)?)),
    }
}

fn episodes_from_dir(root: &Path) -> Result<Vec<Episode>, String> {
    let mut episodes = Vec::new();
    for entry in walkdir::WalkDir::new(root).sort_by_file_name() {
        let entry = entry.map_err(|e| format!("walking {}: {e}", root.display()))?;
        let path = entry.path();
        let is_media = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| MEDIA_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()));
        if !entry.file_type().is_file() || !is_media {
            continue;
        }
        let relative = path.strip_prefix(root).unwrap_or(path);
        let show = match relative.components().next() {
            Some(first) if relative.components().count() > 1 => {
                first.as_os_str().to_string_lossy().into_owned()
            }
            _ => root
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
        };
        let name = entry.file_name().to_string_lossy();
        match season_episode(&name) {
            Some((season, episode)) => episodes.push(Episode {
                path: path.to_path_buf(),
                show,
                season,
                episode,
            }),
            None => eprintln!("skipped (no SxxEyy in the name): {}", path.display()),
        }
    }
    Ok(episodes)
}

fn episodes_from_manifest(file: &Path) -> Result<Vec<Episode>, String> {
    let text =
        std::fs::read_to_string(file).map_err(|e| format!("reading {}: {e}", file.display()))?;
    let mut episodes = Vec::new();
    for (n, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let fields = csv_fields(line);
        let numbers = (
            fields.get(2).and_then(|f| f.parse::<i64>().ok()),
            fields.get(3).and_then(|f| f.parse::<i64>().ok()),
        );
        match numbers {
            (Some(season), Some(episode)) if fields.len() >= 4 => episodes.push(Episode {
                path: PathBuf::from(&fields[0]),
                show: fields[1].clone(),
                season,
                episode,
            }),
            _ if n == 0 => {} // header
            _ => {
                return Err(format!(
                    "{}:{}: want path,show,season,episode",
                    file.display(),
                    n + 1
                ));
            }
        }
    }
    Ok(episodes)
}

/// The reference markers: path -> marker type -> `(start, end)` in seconds.
type Reference = HashMap<PathBuf, HashMap<String, (f64, f64)>>;

fn read_reference(file: &Path) -> Result<Reference, String> {
    let text =
        std::fs::read_to_string(file).map_err(|e| format!("reading {}: {e}", file.display()))?;
    let mut reference = Reference::new();
    for (n, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let fields = csv_fields(line);
        let edges = (
            fields.get(2).and_then(|f| f.parse::<f64>().ok()),
            fields.get(3).and_then(|f| f.parse::<f64>().ok()),
        );
        match edges {
            (Some(start), Some(end)) if KINDS.contains(&fields[1].as_str()) => {
                reference
                    .entry(PathBuf::from(&fields[0]))
                    .or_default()
                    .insert(fields[1].clone(), (start, end));
            }
            _ if n == 0 => {} // header
            _ => {
                return Err(format!(
                    "{}:{}: want path,marker_type,start_secs,end_secs",
                    file.display(),
                    n + 1
                ));
            }
        }
    }
    Ok(reference)
}

/// The running time ffprobe reports, in whole seconds as the library keeps it.
fn probe_duration_ms(ffprobe: &str, path: &Path) -> Result<u64, String> {
    let mut args: Vec<OsString> = ["-v", "error", "-show_entries", "format=duration", "-of"]
        .map(OsString::from)
        .into();
    args.push("default=noprint_wrappers=1:nokey=1".into());
    args.extend(media_core::local_input::LOCAL_INPUT.map(OsString::from));
    args.extend(["-i".into(), launch::file_operand(path)]);
    let out = launch::std_command(launch::Tool::Ffprobe, ffprobe, &args)
        .and_then(|mut cmd| cmd.output())
        .map_err(|e| format!("ffprobe spawn failed: {e}"))?;
    let text = String::from_utf8_lossy(&out.stdout);
    let secs: f64 = text
        .trim()
        .parse()
        .map_err(|_| format!("ffprobe gave no duration ({})", text.trim()))?;
    Ok(secs.max(0.0) as u64 * 1000)
}

/// A fingerprint as one file of the cache: a count-prefixed list of blobs.
fn fp_to_bytes(fp: &EpisodeFp) -> Vec<u8> {
    let silence = |r: &Region| -> Vec<u8> {
        r.silence
            .iter()
            .flat_map(|&(s, l)| [s.to_le_bytes(), l.to_le_bytes()].concat())
            .collect()
    };
    let parts: [Vec<u8>; 7] = [
        fp.duration_ms.to_le_bytes().to_vec(),
        words_to_blob(&fp.head.words),
        silence(&fp.head),
        fp.tail.start_ms.to_le_bytes().to_vec(),
        words_to_blob(&fp.tail.words),
        silence(&fp.tail),
        fp.body.as_deref().map(words_to_blob).unwrap_or_default(),
    ];
    let mut out = vec![fp.body.is_some() as u8];
    for part in parts {
        out.extend((part.len() as u64).to_le_bytes());
        out.extend(part);
    }
    out
}

fn fp_from_bytes(bytes: &[u8]) -> Option<EpisodeFp> {
    let (&has_body, mut rest) = bytes.split_first()?;
    let mut parts: Vec<&[u8]> = Vec::new();
    for _ in 0..7 {
        let (len, after) = rest.split_at_checked(8)?;
        let len = u64::from_le_bytes(len.try_into().ok()?) as usize;
        let (part, after) = after.split_at_checked(len)?;
        parts.push(part);
        rest = after;
    }
    let number = |part: &[u8]| Some(u64::from_le_bytes(part.try_into().ok()?));
    let silence = |part: &[u8]| -> Vec<(u32, u32)> {
        part.chunks_exact(8)
            .map(|c| {
                (
                    u32::from_le_bytes([c[0], c[1], c[2], c[3]]),
                    u32::from_le_bytes([c[4], c[5], c[6], c[7]]),
                )
            })
            .collect()
    };
    Some(EpisodeFp {
        duration_ms: number(parts[0])?,
        head: Region::new(0, words_from_blob(parts[1]), silence(parts[2])),
        tail: Region::new(
            number(parts[3])?,
            words_from_blob(parts[4]),
            silence(parts[5]),
        ),
        body: (has_body == 1).then(|| words_from_blob(parts[6])),
    })
}

fn cache_file(dir: &Path, path: &Path, recap: bool) -> Option<PathBuf> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos();
    let mut hasher = Sha256::new();
    hasher.update(format!(
        "{}|{}|{mtime}|{recap}|{FINGERPRINT_RULE}",
        path.display(),
        meta.len()
    ));
    let name: String = hasher
        .finalize()
        .iter()
        .take(16)
        .map(|b| format!("{b:02x}"))
        .collect();
    Some(dir.join(format!("{name}.fp")))
}

/// CPU time this process has used so far (user plus system), in ms.
fn self_cpu_ms() -> u64 {
    // SAFETY: an all-zero rusage is a valid value of the plain C struct, and
    // the pointer is to a live local.
    let usage = unsafe {
        let mut usage: libc::rusage = std::mem::zeroed();
        libc::getrusage(libc::RUSAGE_SELF, &mut usage);
        usage
    };
    let millis = |t: libc::timeval| t.tv_sec as u64 * 1000 + t.tv_usec as u64 / 1000;
    millis(usage.ru_utime) + millis(usage.ru_stime)
}

fn quantile(sorted: &[f64], q: f64) -> Option<f64> {
    if sorted.is_empty() {
        return None;
    }
    let at = ((sorted.len() - 1) as f64 * q).ceil() as usize;
    Some(sorted[at.min(sorted.len() - 1)])
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

#[derive(Default)]
struct KindScore {
    detected: u64,
    reference: u64,
    matched: u64,
    within: u64,
    unreferenced: u64,
    start_errors: Vec<f64>,
    end_errors: Vec<f64>,
    quiet: BTreeMap<String, u64>,
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let args = match parse_args() {
        Ok(args) => args,
        Err(e) => {
            if !e.is_empty() {
                eprintln!("marker-eval: {e}");
            }
            eprintln!("{USAGE}");
            std::process::exit(if e.is_empty() { 0 } else { 2 });
        }
    };
    if let Err(e) = run(args).await {
        eprintln!("marker-eval: {e}");
        std::process::exit(1);
    }
}

async fn run(args: Args) -> Result<(), String> {
    let mut episodes = match (&args.dir, &args.manifest) {
        (Some(dir), _) => episodes_from_dir(dir)?,
        (_, Some(manifest)) => episodes_from_manifest(manifest)?,
        _ => unreachable!("parse_args checked"),
    };
    episodes.sort_by(|a, b| {
        (&a.show, a.season, a.episode, &a.path).cmp(&(&b.show, b.season, b.episode, &b.path))
    });
    if episodes.is_empty() {
        return Err("no episode files found".into());
    }
    let reference = match &args.reference {
        Some(file) => Some(read_reference(file)?),
        None => None,
    };
    let holdout: Option<HashSet<String>> = match &args.holdout {
        Some(file) => Some(
            std::fs::read_to_string(file)
                .map_err(|e| format!("reading {}: {e}", file.display()))?
                .lines()
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty())
                .collect(),
        ),
        None => None,
    };
    if let Some(dir) = &args.cache {
        std::fs::create_dir_all(dir).map_err(|e| format!("creating {}: {e}", dir.display()))?;
    }
    let mut settings = Settings {
        recap: args.recap,
        ..Settings::default()
    };
    if let Some(min) = args.min_confidence {
        settings.min_confidence = min;
    }

    // 1. Fingerprint every file, one at a time.
    let started = std::time::Instant::now();
    let cpu_before = self_cpu_ms();
    let mut fps: HashMap<i64, Arc<EpisodeFp>> = HashMap::new();
    let mut failures: Vec<Value> = Vec::new();
    let mut cost = DecodeCost::default();
    let (mut decoded, mut cached, mut stored_bytes) = (0u64, 0u64, 0u64);
    for (key, episode) in episodes.iter().enumerate() {
        let cache = args
            .cache
            .as_deref()
            .and_then(|dir| cache_file(dir, &episode.path, args.recap));
        let from_cache = cache
            .as_deref()
            .and_then(|file| std::fs::read(file).ok())
            .and_then(|bytes| fp_from_bytes(&bytes));
        let fp = match from_cache {
            Some(fp) => {
                cached += 1;
                Ok(fp)
            }
            None => match probe_duration_ms(&args.ffprobe, &episode.path) {
                Ok(duration_ms) => {
                    fingerprint_file(&args.ffmpeg, &episode.path, duration_ms, args.recap, None)
                        .await
                        .map(|(fp, one)| {
                            decoded += 1;
                            cost.ffmpeg_cpu_ms += one.ffmpeg_cpu_ms;
                            cost.wall_ms += one.wall_ms;
                            cost.peak_rss_kb = cost.peak_rss_kb.max(one.peak_rss_kb);
                            if let Some(file) = &cache {
                                let _ = std::fs::write(file, fp_to_bytes(&fp));
                            }
                            fp
                        })
                }
                Err(e) => Err(e),
            },
        };
        match fp {
            Ok(fp) => {
                stored_bytes += fp.stored_bytes() as u64;
                fps.insert(key as i64, Arc::new(fp));
            }
            Err(e) => {
                eprintln!("no fingerprint: {}: {e}", episode.path.display());
                failures.push(json!({ "path": episode.path, "error": e }));
            }
        }
    }
    let hashing_cpu_ms = self_cpu_ms() - cpu_before;

    // 2. Judge show by show.
    let judge_started = std::time::Instant::now();
    let judge_cpu_before = self_cpu_ms();
    let mut by_show: BTreeMap<&str, Vec<Slot>> = BTreeMap::new();
    for (key, episode) in episodes.iter().enumerate() {
        if fps.contains_key(&(key as i64)) {
            by_show.entry(&episode.show).or_default().push(Slot {
                key: key as i64,
                season: episode.season,
                episode: episode.episode,
            });
        }
    }
    let mut verdicts = HashMap::new();
    for slots in by_show.values() {
        let (slots, fps, settings_copy) = (slots.clone(), fps.clone(), settings);
        let judged =
            tokio::task::spawn_blocking(move || judge_slots(&slots, &slots, &fps, settings_copy))
                .await
                .map_err(|e| format!("judging failed: {e}"))?;
        for (slot, verdict) in judged {
            verdicts.insert(slot.key, verdict);
        }
    }
    let judge_cpu_ms = self_cpu_ms() - judge_cpu_before;
    let judge_wall_ms = judge_started.elapsed().as_millis() as u64;

    // 3. Score.
    let scored = |episode: &Episode| holdout.as_ref().is_none_or(|h| h.contains(&episode.show));
    let mut scores: BTreeMap<&str, KindScore> =
        KINDS.iter().map(|k| (*k, KindScore::default())).collect();
    let mut misses: Vec<Value> = Vec::new();
    let mut details: Vec<Value> = Vec::new();
    let mut scored_episodes = 0u64;
    for (key, episode) in episodes.iter().enumerate() {
        let Some(verdict) = verdicts.get(&(key as i64)) else {
            continue;
        };
        let in_scope = scored(episode);
        scored_episodes += in_scope as u64;
        let mut detail = json!({
            "path": episode.path, "show": episode.show,
            "season": episode.season, "episode": episode.episode, "scored": in_scope,
        });
        for (kind, outcome) in verdict.each() {
            detail[kind] = match outcome {
                Outcome::Detected(span) => json!({
                    "start_secs": span.start_ms as f64 / 1000.0,
                    "end_secs": span.end_ms as f64 / 1000.0,
                    "confidence": round3(span.confidence as f64),
                    "supporters": span.supporters, "partners": span.partners,
                }),
                Outcome::Quiet { reason, best } => json!({
                    "quiet": reason,
                    "best": best.map(|s| json!({
                        "start_secs": s.start_ms as f64 / 1000.0,
                        "end_secs": s.end_ms as f64 / 1000.0,
                        "confidence": round3(s.confidence as f64),
                    })),
                }),
            };
            if !in_scope {
                continue;
            }
            let score = scores.get_mut(kind).expect("every kind has a score");
            let found = outcome
                .span()
                .map(|s| (s.start_ms as f64 / 1000.0, s.end_ms as f64 / 1000.0));
            let truth = reference
                .as_ref()
                .and_then(|r| r.get(&episode.path))
                .and_then(|m| m.get(kind))
                .copied();
            score.detected += found.is_some() as u64;
            score.reference += truth.is_some() as u64;
            if let Some(reason) = outcome.reason() {
                *score.quiet.entry(reason.to_string()).or_default() += 1;
            }
            let miss = |what: &str, extra: Value| {
                let mut miss = json!({
                    "path": episode.path, "show": episode.show, "season": episode.season,
                    "episode": episode.episode, "marker_type": kind, "miss": what,
                });
                miss.as_object_mut()
                    .expect("object")
                    .extend(extra.as_object().expect("object").clone());
                miss
            };
            match (found, truth) {
                (Some(found), Some(truth)) => {
                    let (start, end) = ((found.0 - truth.0).abs(), (found.1 - truth.1).abs());
                    score.matched += 1;
                    score.start_errors.push(start);
                    score.end_errors.push(end);
                    if start <= TOLERANCE_SECS && end <= TOLERANCE_SECS {
                        score.within += 1;
                    } else {
                        misses.push(miss(
                            "off",
                            json!({
                                "reference": [truth.0, truth.1], "detected": [found.0, found.1],
                                "start_error": round3(start), "end_error": round3(end),
                            }),
                        ));
                    }
                }
                (None, Some(truth)) => misses.push(miss(
                    "not_detected",
                    json!({ "reference": [truth.0, truth.1], "reason": outcome.reason() }),
                )),
                (Some(found), None) if reference.is_some() => {
                    score.unreferenced += 1;
                    misses.push(miss(
                        "no_reference",
                        json!({ "detected": [found.0, found.1] }),
                    ));
                }
                _ => {}
            }
        }
        details.push(detail);
    }

    let per = |total: u64, n: u64| round3(total as f64 / 1000.0 / n.max(1) as f64);
    let judged = verdicts.len() as u64;
    let mut types = json!({});
    for (kind, score) in &mut scores {
        score.start_errors.sort_by(|a, b| a.total_cmp(b));
        score.end_errors.sort_by(|a, b| a.total_cmp(b));
        let ratio = |n: u64, d: u64| (d > 0).then(|| round3(n as f64 / d as f64));
        let errors = |sorted: &[f64]| {
            json!({
                "median_secs": quantile(sorted, 0.5).map(round3),
                "p95_secs": quantile(sorted, 0.95).map(round3),
                "max_secs": sorted.last().copied().map(round3),
            })
        };
        types[*kind] = json!({
            "detected": score.detected,
            "coverage": ratio(score.detected, scored_episodes),
            "reference": score.reference,
            "matched": score.matched,
            "within_2s": score.within,
            "within_2s_of_matched": ratio(score.within, score.matched),
            "within_2s_of_reference": ratio(score.within, score.reference),
            "detected_without_reference": score.unreferenced,
            "start_error": errors(&score.start_errors),
            "end_error": errors(&score.end_errors),
            "quiet_reasons": score.quiet,
        });
    }
    let report = json!({
        "rule": FINGERPRINT_RULE,
        "settings": { "recap": settings.recap, "min_confidence": settings.min_confidence },
        "shows": by_show.len(),
        "episodes": episodes.len(),
        "judged_episodes": judged,
        "scored_episodes": scored_episodes,
        "has_reference": reference.is_some(),
        "cost": {
            "decoded": decoded,
            "from_cache": cached,
            "wall_secs_total": round3(started.elapsed().as_secs_f64()),
            "decode_wall_secs_per_episode": per(cost.wall_ms, decoded),
            "ffmpeg_cpu_secs_per_episode": per(cost.ffmpeg_cpu_ms, decoded),
            "hashing_cpu_secs_per_episode": per(hashing_cpu_ms, decoded),
            "judging_cpu_secs_per_episode": per(judge_cpu_ms, judged),
            "judging_wall_secs_per_episode": per(judge_wall_ms, judged),
            "cpu_secs_per_episode": round3(
                per(cost.ffmpeg_cpu_ms + hashing_cpu_ms, decoded) + per(judge_cpu_ms, judged)
            ),
            "wall_secs_per_episode": round3(per(cost.wall_ms, decoded) + per(judge_wall_ms, judged)),
            "ffmpeg_peak_rss_mb": cost.peak_rss_kb / 1024,
            "stored_bytes_per_episode": stored_bytes / (fps.len() as u64).max(1),
        },
        "types": types,
        "misses": misses,
        "failures": failures,
        "episodes_detail": details,
    });

    // The readable table.
    let cost_of = &report["cost"];
    eprintln!(
        "\n{} episodes of {} shows; {} judged, {} scored{}",
        episodes.len(),
        by_show.len(),
        judged,
        scored_episodes,
        if reference.is_some() {
            ""
        } else {
            " (no reference: coverage only)"
        }
    );
    eprintln!(
        "per episode: {} s wall, {} s CPU (ffmpeg {} + hashing {} + judging {}), {} bytes stored; {} decoded, {} from cache",
        cost_of["wall_secs_per_episode"],
        cost_of["cpu_secs_per_episode"],
        cost_of["ffmpeg_cpu_secs_per_episode"],
        cost_of["hashing_cpu_secs_per_episode"],
        cost_of["judging_cpu_secs_per_episode"],
        cost_of["stored_bytes_per_episode"],
        decoded,
        cached,
    );
    eprintln!(
        "\n{:<8} {:>8} {:>8} {:>9} {:>8} {:>9} {:>10} {:>10} {:>10} {:>10} {:>8}",
        "type",
        "detected",
        "coverage",
        "reference",
        "matched",
        "within2s",
        "start med",
        "start p95",
        "end med",
        "end p95",
        "no ref"
    );
    let cell = |v: &Value| match v {
        Value::Null => "-".to_string(),
        other => other.to_string(),
    };
    for kind in KINDS {
        let t = &report["types"][kind];
        eprintln!(
            "{:<8} {:>8} {:>8} {:>9} {:>8} {:>9} {:>10} {:>10} {:>10} {:>10} {:>8}",
            kind,
            cell(&t["detected"]),
            cell(&t["coverage"]),
            cell(&t["reference"]),
            cell(&t["matched"]),
            cell(&t["within_2s_of_reference"]),
            cell(&t["start_error"]["median_secs"]),
            cell(&t["start_error"]["p95_secs"]),
            cell(&t["end_error"]["median_secs"]),
            cell(&t["end_error"]["p95_secs"]),
            cell(&t["detected_without_reference"]),
        );
    }
    for kind in KINDS {
        let quiet = &report["types"][kind]["quiet_reasons"];
        if quiet.as_object().is_some_and(|q| !q.is_empty()) {
            eprintln!("{kind} quiet: {quiet}");
        }
    }
    let listed = report["misses"].as_array().map_or(0, Vec::len);
    if listed > 0 {
        eprintln!("\nmisses ({listed}):");
        for miss in report["misses"].as_array().into_iter().flatten() {
            eprintln!(
                "  {:<7} {:<13} {} S{:02}E{:02}  ref {}  found {}  {}",
                miss["marker_type"].as_str().unwrap_or(""),
                miss["miss"].as_str().unwrap_or(""),
                miss["show"].as_str().unwrap_or(""),
                miss["season"].as_i64().unwrap_or(0),
                miss["episode"].as_i64().unwrap_or(0),
                cell(&miss["reference"]),
                cell(&miss["detected"]),
                miss["reason"].as_str().unwrap_or(""),
            );
        }
    }

    let text = serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?;
    match &args.json {
        Some(file) => {
            std::fs::write(file, text).map_err(|e| format!("writing {}: {e}", file.display()))?
        }
        None => println!("{text}"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csv_fields_split_on_commas_outside_quotes() {
        assert_eq!(
            csv_fields(r#""/tv/Show, The/S01E01.mkv",intro, 12.5 ,90"#),
            ["/tv/Show, The/S01E01.mkv", "intro", "12.5", "90"]
        );
        assert_eq!(csv_fields(r#""a ""b"" c",,x"#), [r#"a "b" c"#, "", "x"]);
    }

    #[test]
    fn season_and_episode_come_from_the_file_name() {
        assert_eq!(season_episode("Show - S02E07 - Title.mkv"), Some((2, 7)));
        assert_eq!(season_episode("show.s01.e03.1080p.mkv"), Some((1, 3)));
        assert_eq!(season_episode("Show 3x12.avi"), Some((3, 12)));
        assert_eq!(season_episode("Show 1920x1080.mkv"), None);
        assert_eq!(season_episode("Movie (2019).mkv"), None);
    }

    #[test]
    fn a_fingerprint_survives_the_cache_format() {
        let fp = EpisodeFp {
            duration_ms: 1_234_567,
            head: Region::new(0, vec![1, 2, 65_535], vec![(1, 2)]),
            tail: Region::new(900_000, vec![7, 8], vec![]),
            body: Some(vec![9, 10, 11]),
        };
        assert_eq!(fp_from_bytes(&fp_to_bytes(&fp)), Some(fp.clone()));
        let bare = EpisodeFp { body: None, ..fp };
        assert_eq!(fp_from_bytes(&fp_to_bytes(&bare)), Some(bare));
        assert_eq!(fp_from_bytes(&[1, 2, 3]), None);
    }

    #[test]
    fn quantiles_take_the_value_at_or_above_the_rank() {
        let sorted = [0.1, 0.2, 0.3, 0.4, 5.0];
        assert_eq!(quantile(&sorted, 0.5), Some(0.3));
        assert_eq!(quantile(&sorted, 0.95), Some(5.0));
        assert_eq!(quantile(&[], 0.5), None);
    }
}
