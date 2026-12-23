//! Skip-marker detection: the background pass. Decodes each episode file
//! once into a [`marker_detect`] fingerprint, judges every season that gained
//! one, and writes what it is sure of to `media_markers` with
//! `source = 'detected'`.
//!
//! It follows the duplicate gate (`dup_gate`) in how it treats the NAS: one
//! ffmpeg child at a time (the two passes share one decode slot), decoding
//! audio only to mono 5512 Hz PCM on one thread, streamed into the hasher
//! and never held whole; a pause between files; it waits out a running scan;
//! and it only ever decodes a file that has no fingerprint for the current
//! [`marker_detect::FINGERPRINT_RULE`] or whose size or mtime changed. Past
//! the duplicate gate, the child also runs at nice 10.
//!
//! What it writes, and what it never touches: a marker a person set
//! (`source` `manual` or `imported`) is never overwritten or deleted. The
//! pass replaces its own `detected` rows, and removes one when a later
//! judgement no longer supports it. What it concluded for each file, found
//! or not and why, is in `marker_detections`.
//!
//! What it reads: by default only the opening (min(35 %, 12 min)) and the
//! closing (min(30 %, 10 min)) of files, by input seeking, and only in seasons
//! where an episode has no intro or credits from Plex or a person. With
//! `MEDIA_MARKER_RECAP=on` it reads every episode of the library in full,
//! once, because a recap is found by looking the opening up in the whole of
//! the episodes before it. Shows that lack something go first, and each show
//! is judged as soon as its own files are decoded.
//!
//! When: `night` says so. It works in the quiet hours, up to a nightly
//! allowance of minutes and bytes, stands still (ffmpeg stopped) while the box
//! is in use, and carries on the next night.
//!
//! Stored per file: two bytes per 46 ms of both regions, plus two bytes per
//! 186 ms of the whole file with the recap pass on: about 57 KB for a
//! 45-minute episode (85 KB with it on).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::Serialize;

use crate::db::Db;
use crate::dup_gate::{self, PEAK_RSS_LOG_KB, SAMPLE_RATE};
use crate::launch;
use crate::marker_detect::{
    Detector, EpisodeFp, FINGERPRINT_RULE, FullCollector, Outcome, Region, RegionCollector,
    SMALL_SEASON_PARTNERS, Settings, Slot, Verdicts, choose_partners, previous_episodes,
    region_plan, words_from_blob, words_to_blob,
};
use crate::night::Gate;

/// Wait after boot before the first pass: after the boot scan and after the
/// duplicate gate has started.
pub const BOOT_DELAY: Duration = Duration::from_secs(300);
/// Pause between two files, and between two episodes being judged.
pub const PACE: Duration = Duration::from_millis(500);
/// How often a paused pass re-checks whether the scan has finished.
pub const SCAN_POLL: Duration = Duration::from_secs(5);
/// Wait between two passes.
pub const IDLE: Duration = Duration::from_secs(15 * 60);
/// How long Plex has to mark a new file before this pass counts it as missed.
const PLEX_GRACE_HOURS: i64 = 48;
/// Niceness of the ffmpeg child.
const NICE: libc::c_int = 10;
/// Wall-clock caps for one ffmpeg decode: the whole file, and one region.
const FULL_TIMEOUT: Duration = Duration::from_secs(20 * 60);
const REGION_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// Knobs for [`run_pass`]; tests shrink the waits to zero.
#[derive(Debug, Clone, Copy)]
pub struct Pacing {
    pub pace: Duration,
    pub scan_poll: Duration,
}

impl Default for Pacing {
    fn default() -> Self {
        Pacing {
            pace: PACE,
            scan_poll: SCAN_POLL,
        }
    }
}

fn env_is(name: &str, words: [&str; 4]) -> bool {
    let value = std::env::var(name).unwrap_or_default();
    words.contains(&value.trim().to_ascii_lowercase().as_str())
}

/// `MEDIA_MARKER_DETECT=on` (or 1/true/yes) runs the background pass; it is
/// off by default.
pub fn enabled_from_env() -> bool {
    env_is("MEDIA_MARKER_DETECT", ["on", "1", "true", "yes"])
}

/// `MEDIA_MARKER_RECAP=on` adds the recap search, and with it one full read
/// of every episode in the library; `MEDIA_MARKER_MIN_CONFIDENCE` (0 to 1) replaces
/// the confidence a marker needs to be written.
pub fn settings_from_env() -> Settings {
    let default = Settings::default();
    Settings {
        recap: env_is("MEDIA_MARKER_RECAP", ["on", "1", "true", "yes"]),
        min_confidence: std::env::var("MEDIA_MARKER_MIN_CONFIDENCE")
            .ok()
            .and_then(|v| v.trim().parse::<f32>().ok())
            .filter(|v| (0.0..=1.0).contains(v))
            .unwrap_or(default.min_confidence),
    }
}

/// What decoding one file cost.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct DecodeCost {
    /// CPU time of the ffmpeg children, user plus system.
    pub ffmpeg_cpu_ms: u64,
    /// Their highest peak resident memory.
    pub peak_rss_kb: u64,
    pub wall_ms: u64,
}

/// ffmpeg's arguments to decode `path`'s first audio stream to mono PCM, from
/// `from_ms` (default: the start) for `len_ms` (default: to the end).
pub(crate) fn decode_args(path: &Path, from_ms: Option<u64>, len_ms: Option<u64>) -> Vec<OsString> {
    let secs = |ms: u64| OsString::from(format!("{:.3}", ms as f64 / 1000.0));
    let mut args: Vec<OsString> = ["-nostdin", "-v", "error", "-threads", "1"]
        .map(OsString::from)
        .into();
    if let Some(ms) = from_ms {
        args.extend(["-ss".into(), secs(ms)]);
    }
    args.extend(crate::local_input::LOCAL_INPUT.map(OsString::from));
    args.extend(["-i".into(), launch::file_operand(path)]);
    if let Some(ms) = len_ms {
        args.extend(["-t".into(), secs(ms)]);
    }
    args.extend(["-map", "0:a:0", "-vn", "-sn", "-dn", "-ac", "1", "-ar"].map(OsString::from));
    args.push(SAMPLE_RATE.to_string().into());
    args.extend(["-f", "s16le", "pipe:1"].map(OsString::from));
    args
}

fn command(ffmpeg_bin: &str, args: &[OsString]) -> Result<Command, String> {
    let mut cmd = launch::std_command(launch::Tool::Ffmpeg, ffmpeg_bin, args)
        .map_err(|e| format!("ffmpeg spawn failed: {e}"))?;
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    Ok(cmd)
}

/// Run one decode with its PCM streamed into `sink` through `feed`.
async fn decode<T, F>(
    cmd: Command,
    limit: Duration,
    path: &Path,
    pause: Option<&Arc<AtomicBool>>,
    sink: T,
    feed: F,
    cost: &mut DecodeCost,
) -> Result<T, String>
where
    T: Send + 'static,
    F: FnMut(&mut T, &[u8]) + Send + 'static,
{
    let pause = pause.cloned();
    let out = tokio::task::spawn_blocking(move || {
        dup_gate::run_reaped_with(cmd, limit, Some(NICE), pause.as_deref(), sink, feed)
    })
    .await
    .map_err(|e| format!("ffmpeg task failed: {e}"))??;
    cost.ffmpeg_cpu_ms += out.cpu_ms;
    cost.peak_rss_kb = cost.peak_rss_kb.max(out.peak_kb.max(0) as u64);
    if out.peak_kb > PEAK_RSS_LOG_KB {
        tracing::warn!(
            path = %path.display(),
            peak_rss_mb = out.peak_kb / 1024,
            "marker detection: ffmpeg decode peaked high"
        );
    }
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "ffmpeg exited {}: {}",
            out.status,
            err.trim().chars().take(300).collect::<String>()
        ));
    }
    Ok(out.stdout)
}

/// Fingerprint one file the library says is `duration_ms` long. With
/// `with_body` the whole audio is decoded in one read (and the thinned
/// whole-file fingerprint kept); without, only the two regions, by seeking.
/// ffmpeg stands still while `pause` is set. `Err` when the file is too short
/// or a decode failed.
pub async fn fingerprint_file(
    ffmpeg_bin: &str,
    path: &Path,
    duration_ms: u64,
    with_body: bool,
    pause: Option<&Arc<AtomicBool>>,
) -> Result<(EpisodeFp, DecodeCost), String> {
    let (head_ms, tail_ms) =
        region_plan(duration_ms).ok_or_else(|| "too short or no duration".to_string())?;
    let started = std::time::Instant::now();
    let mut cost = DecodeCost::default();
    // One decode at a time across this pass and the duplicate gate.
    let _slot = dup_gate::DECODE_SLOT.lock().await;
    let fp = if with_body {
        let collector = FullCollector::new(duration_ms, true)
            .ok_or_else(|| "too short or no duration".to_string())?;
        decode(
            command(ffmpeg_bin, &decode_args(path, None, None))?,
            FULL_TIMEOUT,
            path,
            pause,
            collector,
            |c: &mut FullCollector, chunk| c.feed(chunk),
            &mut cost,
        )
        .await?
        .finish()?
    } else {
        let feed = |c: &mut RegionCollector, chunk: &[u8]| c.feed(chunk);
        // A second past the region, so its last words have their frames.
        let args = decode_args(path, None, Some(head_ms + 1000));
        let (head, _) = decode(
            command(ffmpeg_bin, &args)?,
            REGION_TIMEOUT,
            path,
            pause,
            RegionCollector::first(head_ms),
            feed,
            &mut cost,
        )
        .await?
        .finish(0);
        let tail_start_ms = duration_ms - tail_ms;
        let args = decode_args(path, Some(tail_start_ms), None);
        let (tail, decoded_ms) = decode(
            command(ffmpeg_bin, &args)?,
            REGION_TIMEOUT,
            path,
            pause,
            RegionCollector::default(),
            feed,
            &mut cost,
        )
        .await?
        .finish(tail_start_ms);
        if head.words.is_empty() {
            return Err("no audio decoded".to_string());
        }
        EpisodeFp {
            // The seek point is exact; where the audio really ends follows
            // from how much was decoded after it.
            duration_ms: tail_start_ms + decoded_ms,
            head,
            tail,
            body: None,
        }
    };
    cost.wall_ms = started.elapsed().as_millis() as u64;
    Ok((fp, cost))
}

/// What one pass did. `candidates` = files selected to fingerprint; each ends
/// up in exactly one of `fingerprinted` / `failed` / `skipped`. `judged`
/// counts files judged; `intro` / `credits` / `recap` the spans found among
/// them, and `kept` those not written because a person's marker stood.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub struct PassReport {
    pub candidates: u64,
    pub fingerprinted: u64,
    pub failed: u64,
    pub skipped: u64,
    pub judged: u64,
    pub intro: u64,
    pub credits: u64,
    pub recap: u64,
    pub kept: u64,
}

impl PassReport {
    pub fn processed(&self) -> u64 {
        self.fingerprinted + self.failed + self.skipped
    }
}

/// `(show_id, file_id, path, size, mtime, duration_secs)`.
type Candidate = (i64, i64, String, i64, String, Option<i64>);

/// Episode files with no current fingerprint (or, with the recap pass on,
/// one that lacks the whole-file part), grouped by show, the shows with a
/// season that lacks something first. A season lacks something when one of its
/// episodes has no intro or no credits from a person or Plex; a file indexed
/// in the last [`PLEX_GRACE_HOURS`] does not count yet, because Plex may still
/// mark it.
///
/// With the recap pass off nothing else has anything to gain, so only those
/// seasons are decoded, and the rest of the show too when one is so small that
/// it borrows partners from its neighbours.
async fn candidates(db: &Db, recap: bool) -> Result<Vec<Candidate>, sqlx::Error> {
    let settled = chrono::Utc::now() - chrono::Duration::hours(PLEX_GRACE_HOURS);
    sqlx::query_as::<_, Candidate>(
        "WITH lacking AS (SELECT DISTINCT l.show_id, l.season FROM episodes l \
           JOIN media_files lf ON lf.id = l.file_id \
           WHERE lf.scanned_at < ?3 AND 2 > ( \
             SELECT COUNT(*) FROM media_markers m WHERE m.media_kind = 'episode' \
               AND m.media_id = l.id AND m.marker_type IN ('intro', 'credits') \
               AND m.source <> 'detected')), \
         small AS (SELECT k.show_id FROM lacking k JOIN episodes s \
           ON s.show_id = k.show_id AND s.season = k.season WHERE k.season > 0 \
           GROUP BY k.show_id, k.season HAVING COUNT(DISTINCT s.file_id) < ?4) \
         SELECT DISTINCT e.show_id, mf.id, mf.path, mf.size_bytes, mf.mtime, mf.duration_secs \
         FROM episodes e JOIN media_files mf ON mf.id = e.file_id \
         LEFT JOIN marker_fingerprints fp ON fp.file_id = mf.id \
         WHERE (fp.file_id IS NULL OR fp.rule <> ?1 \
            OR fp.size_bytes <> mf.size_bytes OR fp.mtime <> mf.mtime \
            OR (?2 AND fp.error IS NULL AND fp.body_fp IS NULL)) \
           AND (?2 OR (e.show_id, e.season) IN (SELECT show_id, season FROM lacking) \
             OR (e.season > 0 AND e.show_id IN (SELECT show_id FROM small))) \
         ORDER BY e.show_id NOT IN (SELECT show_id FROM lacking), e.show_id, mf.id",
    )
    .bind(FINGERPRINT_RULE)
    .bind(recap)
    .bind(settled.to_rfc3339())
    .bind(SMALL_SEASON_PARTNERS as i64)
    .fetch_all(&db.pool)
    .await
}

/// About how much of a file one fingerprint reads: all of it with the recap
/// pass on, else the share its two regions are of the running time.
fn bytes_read(size_bytes: i64, duration_ms: u64, recap: bool) -> u64 {
    let size = size_bytes.max(0) as u64;
    match region_plan(duration_ms) {
        Some((head, tail)) if !recap => {
            (size as f64 * (head + tail) as f64 / duration_ms.max(1) as f64) as u64
        }
        _ => size,
    }
}

fn silence_blob(region: &Region) -> Vec<u8> {
    let flat: Vec<u32> = region.silence.iter().flat_map(|&(s, l)| [s, l]).collect();
    dup_gate::to_blob(&flat)
}

fn silence_from_blob(blob: &[u8]) -> Vec<(u32, u32)> {
    dup_gate::from_blob(blob)
        .chunks_exact(2)
        .map(|c| (c[0], c[1]))
        .collect()
}

/// Store a file's fingerprint (or why it has none). What was concluded from
/// its previous fingerprint goes with it: the detections, and the markers
/// this pass itself wrote for its episodes.
async fn store(
    db: &Db,
    file_id: i64,
    size_bytes: i64,
    mtime: &str,
    result: &Result<EpisodeFp, String>,
) -> Result<(), sqlx::Error> {
    let mut tx = db.pool.begin().await?;
    sqlx::query("DELETE FROM marker_detections WHERE file_id = ?")
        .bind(file_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "DELETE FROM media_markers WHERE media_kind = 'episode' AND source = 'detected' \
         AND media_id IN (SELECT id FROM episodes WHERE file_id = ?)",
    )
    .bind(file_id)
    .execute(&mut *tx)
    .await?;
    let fp = result.as_ref().ok();
    sqlx::query(
        "INSERT INTO marker_fingerprints \
         (file_id, rule, size_bytes, mtime, duration_ms, head_fp, head_silence, \
          tail_start_ms, tail_fp, tail_silence, body_fp, error, computed_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
         ON CONFLICT(file_id) DO UPDATE SET rule = excluded.rule, \
         size_bytes = excluded.size_bytes, mtime = excluded.mtime, \
         duration_ms = excluded.duration_ms, head_fp = excluded.head_fp, \
         head_silence = excluded.head_silence, tail_start_ms = excluded.tail_start_ms, \
         tail_fp = excluded.tail_fp, tail_silence = excluded.tail_silence, \
         body_fp = excluded.body_fp, error = excluded.error, \
         computed_at = excluded.computed_at",
    )
    .bind(file_id)
    .bind(FINGERPRINT_RULE)
    .bind(size_bytes)
    .bind(mtime)
    .bind(fp.map(|f| f.duration_ms as i64))
    .bind(fp.map(|f| words_to_blob(&f.head.words)))
    .bind(fp.map(|f| silence_blob(&f.head)))
    .bind(fp.map(|f| f.tail.start_ms as i64))
    .bind(fp.map(|f| words_to_blob(&f.tail.words)))
    .bind(fp.map(|f| silence_blob(&f.tail)))
    .bind(fp.and_then(|f| f.body.as_deref().map(words_to_blob)))
    .bind(result.as_ref().err().map(String::as_str))
    .bind(chrono::Utc::now().to_rfc3339())
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

type FpRow = (
    i64,
    Vec<u8>,
    Vec<u8>,
    i64,
    Vec<u8>,
    Vec<u8>,
    Option<Vec<u8>>,
);

/// A file's stored fingerprint, if it has a current one.
async fn load(db: &Db, file_id: i64) -> Result<Option<EpisodeFp>, sqlx::Error> {
    let row: Option<FpRow> = sqlx::query_as(
        "SELECT fp.duration_ms, fp.head_fp, fp.head_silence, fp.tail_start_ms, fp.tail_fp, \
         fp.tail_silence, fp.body_fp \
         FROM marker_fingerprints fp JOIN media_files mf ON mf.id = fp.file_id \
         WHERE fp.file_id = ? AND fp.rule = ? AND fp.error IS NULL \
           AND fp.size_bytes = mf.size_bytes AND fp.mtime = mf.mtime",
    )
    .bind(file_id)
    .bind(FINGERPRINT_RULE)
    .fetch_optional(&db.pool)
    .await?;
    Ok(row.map(
        |(duration_ms, head, head_silence, tail_start_ms, tail, tail_silence, body)| EpisodeFp {
            duration_ms: duration_ms as u64,
            head: Region::new(0, words_from_blob(&head), silence_from_blob(&head_silence)),
            tail: Region::new(
                tail_start_ms as u64,
                words_from_blob(&tail),
                silence_from_blob(&tail_silence),
            ),
            body: body.as_deref().map(words_from_blob),
        },
    ))
}

/// Every episode slot of a show whose file has a current fingerprint.
async fn show_slots(db: &Db, show_id: i64) -> Result<Vec<Slot>, sqlx::Error> {
    let rows: Vec<(i64, i64, i64)> = sqlx::query_as(
        "SELECT e.file_id, e.season, e.episode \
         FROM episodes e JOIN marker_fingerprints fp ON fp.file_id = e.file_id \
         JOIN media_files mf ON mf.id = e.file_id \
         WHERE e.show_id = ? AND fp.rule = ? AND fp.error IS NULL \
           AND fp.size_bytes = mf.size_bytes AND fp.mtime = mf.mtime \
         ORDER BY e.season, e.episode, e.file_id",
    )
    .bind(show_id)
    .bind(FINGERPRINT_RULE)
    .fetch_all(&db.pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(key, season, episode)| Slot {
            key,
            season,
            episode,
        })
        .collect())
}

/// Seasons that hold a fingerprinted file nobody has judged yet (a pass that
/// stopped between decoding and judging), as `(show_id, season)`.
async fn unjudged_seasons(db: &Db) -> Result<Vec<(i64, i64)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT DISTINCT e.show_id, e.season \
         FROM episodes e JOIN marker_fingerprints fp ON fp.file_id = e.file_id \
         JOIN media_files mf ON mf.id = e.file_id \
         LEFT JOIN marker_detections d \
           ON d.file_id = fp.file_id AND d.marker_type = 'intro' AND d.rule = fp.rule \
         WHERE fp.rule = ? AND fp.error IS NULL AND d.file_id IS NULL \
           AND fp.size_bytes = mf.size_bytes AND fp.mtime = mf.mtime",
    )
    .bind(FINGERPRINT_RULE)
    .fetch_all(&db.pool)
    .await
}

/// An intro a person set for an episode of this file, in ms.
async fn known_intro(db: &Db, file_id: i64) -> Result<Option<(u64, u64)>, sqlx::Error> {
    let row: Option<(i64, i64)> = sqlx::query_as(
        "SELECT COALESCE(m.start_ms, m.start_secs * 1000), COALESCE(m.end_ms, m.end_secs * 1000) \
         FROM media_markers m JOIN episodes e ON e.id = m.media_id \
         WHERE m.media_kind = 'episode' AND m.marker_type = 'intro' \
           AND m.source <> 'detected' AND e.file_id = ? LIMIT 1",
    )
    .bind(file_id)
    .fetch_optional(&db.pool)
    .await?;
    Ok(row.map(|(start, end)| (start.max(0) as u64, end.max(0) as u64)))
}

/// Record the verdicts for one file and bring `media_markers` in line with
/// them for each of its episodes: a found span replaces this pass's own
/// earlier row or fills an empty place, a quiet verdict removes this pass's
/// own earlier row, and a row a person set is left exactly as it is.
async fn write_verdicts(
    db: &Db,
    file_id: i64,
    verdicts: &Verdicts,
    report: &mut PassReport,
) -> Result<(), sqlx::Error> {
    let now = chrono::Utc::now().to_rfc3339();
    let mut tx = db.pool.begin().await?;
    let episodes: Vec<i64> =
        sqlx::query_scalar("SELECT id FROM episodes WHERE file_id = ? ORDER BY id")
            .bind(file_id)
            .fetch_all(&mut *tx)
            .await?;
    for (marker_type, outcome) in verdicts.each() {
        let mut kept: Option<String> = None;
        for episode_id in &episodes {
            match outcome {
                Outcome::Detected(span) => {
                    let start_secs = (span.start_ms as f64 / 1000.0).round() as i64;
                    let end_secs =
                        ((span.end_ms as f64 / 1000.0).round() as i64).max(start_secs + 1);
                    let written = sqlx::query(
                        "INSERT INTO media_markers \
                         (media_kind, media_id, marker_type, start_secs, end_secs, source, \
                          updated_at, start_ms, end_ms) \
                         VALUES ('episode', ?, ?, ?, ?, 'detected', ?, ?, ?) \
                         ON CONFLICT(media_kind, media_id, marker_type) DO UPDATE SET \
                         start_secs = excluded.start_secs, end_secs = excluded.end_secs, \
                         start_ms = excluded.start_ms, end_ms = excluded.end_ms, \
                         updated_at = excluded.updated_at \
                         WHERE media_markers.source = 'detected'",
                    )
                    .bind(episode_id)
                    .bind(marker_type)
                    .bind(start_secs)
                    .bind(end_secs)
                    .bind(&now)
                    .bind(span.start_ms as i64)
                    .bind(span.end_ms as i64)
                    .execute(&mut *tx)
                    .await?;
                    if written.rows_affected() == 0 {
                        let source: Option<String> = sqlx::query_scalar(
                            "SELECT source FROM media_markers WHERE media_kind = 'episode' \
                             AND media_id = ? AND marker_type = ?",
                        )
                        .bind(episode_id)
                        .bind(marker_type)
                        .fetch_optional(&mut *tx)
                        .await?;
                        kept = Some(format!("kept_{}", source.as_deref().unwrap_or("manual")));
                    }
                }
                Outcome::Quiet { .. } => {
                    sqlx::query(
                        "DELETE FROM media_markers WHERE media_kind = 'episode' \
                         AND media_id = ? AND marker_type = ? AND source = 'detected'",
                    )
                    .bind(episode_id)
                    .bind(marker_type)
                    .execute(&mut *tx)
                    .await?;
                }
            }
        }
        let (label, reason, span) = match outcome {
            Outcome::Detected(span) => ("detected", kept.clone(), Some(span)),
            Outcome::Quiet { reason, best } => ("quiet", Some(reason.to_string()), best.as_ref()),
        };
        if matches!(outcome, Outcome::Detected(_)) {
            match marker_type {
                "intro" => report.intro += 1,
                "credits" => report.credits += 1,
                _ => report.recap += 1,
            }
            report.kept += kept.is_some() as u64;
        }
        sqlx::query(
            "INSERT INTO marker_detections \
             (file_id, marker_type, rule, outcome, reason, start_ms, end_ms, confidence, \
              supporters, partners, judged_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT(file_id, marker_type) DO UPDATE SET rule = excluded.rule, \
             outcome = excluded.outcome, reason = excluded.reason, \
             start_ms = excluded.start_ms, end_ms = excluded.end_ms, \
             confidence = excluded.confidence, supporters = excluded.supporters, \
             partners = excluded.partners, judged_at = excluded.judged_at",
        )
        .bind(file_id)
        .bind(marker_type)
        .bind(FINGERPRINT_RULE)
        .bind(label)
        .bind(reason)
        .bind(span.map(|s| s.start_ms as i64))
        .bind(span.map(|s| s.end_ms as i64))
        .bind(span.map(|s| s.confidence as f64))
        .bind(span.map_or(0, |s| s.supporters as i64))
        .bind(span.map_or(0, |s| s.partners as i64))
        .bind(&now)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await
}

/// The fingerprints of one show's files, loaded as they are first needed.
#[derive(Default)]
struct Loaded(HashMap<i64, Option<Arc<EpisodeFp>>>);

impl Loaded {
    async fn get(&mut self, db: &Db, file_id: i64) -> Result<Option<Arc<EpisodeFp>>, sqlx::Error> {
        if let Some(found) = self.0.get(&file_id) {
            return Ok(found.clone());
        }
        let loaded = load(db, file_id).await?.map(Arc::new);
        self.0.insert(file_id, loaded.clone());
        Ok(loaded)
    }
}

/// What every step of one pass works with.
#[derive(Clone, Copy)]
struct Run<'a> {
    db: &'a Db,
    scanning: &'a AtomicBool,
    pacing: Pacing,
    settings: Settings,
    gate: &'a Gate,
}

/// Judge every file of the `seasons` of one show.
async fn judge_show(
    run: Run<'_>,
    show_id: i64,
    seasons: &BTreeSet<i64>,
    report: &mut PassReport,
) -> Result<(), sqlx::Error> {
    let Run {
        db,
        scanning,
        pacing,
        settings,
        gate,
    } = run;
    let slots = show_slots(db, show_id).await?;
    let mut loaded = Loaded::default();
    let mut detector = Detector::default();
    let mut done: HashSet<i64> = HashSet::new();
    for target in slots.iter().filter(|s| seasons.contains(&s.season)) {
        if !done.insert(target.key) {
            continue;
        }
        while scanning.load(Ordering::SeqCst) {
            tokio::time::sleep(pacing.scan_poll).await;
        }
        if done.len() > 1 && !pacing.pace.is_zero() {
            tokio::time::sleep(pacing.pace).await;
        }
        // What is left stays unjudged and is taken up next time.
        if !gate.go_on(pacing.scan_poll).await {
            return Ok(());
        }
        let judging = std::time::Instant::now();
        let Some(fp) = loaded.get(db, target.key).await? else {
            continue;
        };
        let (partner_slots, same_season) = choose_partners(target, &slots);
        let mut partners = Vec::with_capacity(partner_slots.len());
        let mut same = 0;
        for (i, slot) in partner_slots.iter().enumerate() {
            if let Some(partner) = loaded.get(db, slot.key).await? {
                partners.push((slot.key, partner));
                same += (i < same_season) as usize;
            }
        }
        let mut before = Vec::new();
        if settings.recap {
            for slot in previous_episodes(target, &slots) {
                if let Some(earlier) = loaded.get(db, slot.key).await? {
                    before.push(earlier);
                }
            }
        }
        let anchor = known_intro(db, target.key).await?;
        let key = target.key;
        // Aligning a file with two dozen partners is a second or two of one
        // core: off the async threads, and the detector comes back with what
        // it learned about each pair.
        let (returned, verdicts) = tokio::task::spawn_blocking(move || {
            let partner_refs: Vec<(i64, &EpisodeFp)> =
                partners.iter().map(|(k, fp)| (*k, fp.as_ref())).collect();
            let before_refs: Vec<&EpisodeFp> = before.iter().map(Arc::as_ref).collect();
            let verdicts = detector.judge(
                (key, fp.as_ref()),
                &partner_refs,
                same,
                &before_refs,
                anchor,
                settings,
            );
            (detector, verdicts)
        })
        .await
        .map_err(|e| sqlx::Error::Protocol(format!("judging task failed: {e}")))?;
        detector = returned;
        write_verdicts(db, key, &verdicts, report).await?;
        gate.spend(judging.elapsed().as_millis() as u64, 0);
        report.judged += 1;
    }
    Ok(())
}

/// Add every season holding a fingerprinted file nobody has judged yet.
async fn collect_unjudged(db: &Db, touched: &mut HashMap<i64, BTreeSet<i64>>) {
    match unjudged_seasons(db).await {
        Ok(seasons) => {
            for (show_id, season) in seasons {
                touched.entry(show_id).or_default().insert(season);
            }
        }
        Err(e) => tracing::warn!(error = %e, "marker detection: unjudged query failed"),
    }
}

/// Judge what is waiting for one show, if anything.
async fn judge_touched(
    run: Run<'_>,
    show_id: i64,
    touched: &mut HashMap<i64, BTreeSet<i64>>,
    report: &mut PassReport,
) {
    let Some(seasons) = touched.remove(&show_id) else {
        return;
    };
    if let Err(e) = judge_show(run, show_id, &seasons, report).await {
        tracing::warn!(show_id, error = %e, "marker detection: judging failed");
    }
}

/// One pass, a show at a time: fingerprint its episode files that lack a
/// current fingerprint, serially, then judge its seasons that gained one, so
/// a show has its markers as soon as its own files are read and not when the
/// whole library is. Stops early, to carry on
/// next time, when `gate` has no room left tonight. Never errors: failures are
/// counted and logged. Never touches a file, and never a marker a person set.
pub async fn run_pass(
    db: &Db,
    ffmpeg_bin: &str,
    scanning: &AtomicBool,
    pacing: Pacing,
    settings: Settings,
    gate: &Gate,
) -> PassReport {
    let run = Run {
        db,
        scanning,
        pacing,
        settings,
        gate,
    };
    let mut report = PassReport::default();
    // What an older recipe concluded says nothing under this one.
    if let Err(e) = sqlx::query("DELETE FROM marker_detections WHERE rule <> ?")
        .bind(FINGERPRINT_RULE)
        .execute(&db.pool)
        .await
    {
        tracing::warn!(error = %e, "marker detection: stale verdict purge failed");
    }
    let rows = match candidates(db, settings.recap).await {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!(error = %e, "marker detection: candidate query failed");
            return report;
        }
    };
    let unique: HashSet<i64> = rows.iter().map(|r| r.1).collect();
    report.candidates = unique.len() as u64;
    // show -> seasons to judge, starting with what an earlier pass decoded and
    // did not get to judge.
    let mut touched: HashMap<i64, BTreeSet<i64>> = HashMap::new();
    collect_unjudged(db, &mut touched).await;
    if rows.is_empty() && touched.is_empty() {
        return report;
    }
    tracing::info!(
        candidates = report.candidates,
        recap = settings.recap,
        "marker detection pass starting"
    );
    let started = std::time::Instant::now();

    let mut done: HashSet<i64> = HashSet::new();
    let waiting: HashSet<i64> = rows.iter().map(|r| r.0).collect();
    let mut ready: Vec<i64> = touched.keys().copied().collect();
    ready.retain(|show| !waiting.contains(show));
    ready.sort_unstable();
    for show_id in ready {
        judge_touched(run, show_id, &mut touched, &mut report).await;
    }
    for (at, (show_id, file_id, path, size_bytes, mtime, duration_secs)) in rows.iter().enumerate()
    {
        // The rows are grouped by show: a new one means the last is decoded.
        if at > 0 && rows[at - 1].0 != *show_id {
            let show = rows[at - 1].0;
            collect_unjudged(db, &mut touched).await;
            judge_touched(run, show, &mut touched, &mut report).await;
        }
        if !done.insert(*file_id) {
            continue;
        }
        let processed = report.processed();
        if dup_gate::progress_due(processed) {
            let (per_min, eta_mins) =
                dup_gate::pass_rate(processed, report.candidates, started.elapsed())
                    .unwrap_or_default();
            tracing::info!(
                done = processed,
                total = report.candidates,
                fingerprinted = report.fingerprinted,
                failed = report.failed,
                skipped = report.skipped,
                per_min,
                eta_mins,
                "marker detection pass progress"
            );
        }
        while scanning.load(Ordering::SeqCst) {
            tokio::time::sleep(pacing.scan_poll).await;
        }
        if done.len() > 1 && !pacing.pace.is_zero() {
            tokio::time::sleep(pacing.pace).await;
        }
        // A missing or resized file is the scanner's to re-index first.
        match tokio::fs::metadata(path).await {
            Ok(meta) if meta.len() as i64 == *size_bytes => {}
            _ => {
                report.skipped += 1;
                continue;
            }
        }
        if !gate.go_on(pacing.scan_poll).await {
            let (work_ms, bytes) = gate.spent();
            tracing::info!(
                done = report.processed(),
                total = report.candidates,
                minutes = work_ms / 60_000,
                gb = bytes / 1_000_000_000,
                "marker detection stops for tonight"
            );
            return report;
        }
        let duration_ms = duration_secs.unwrap_or(0).max(0) as u64 * 1000;
        let began = std::time::Instant::now();
        let result = fingerprint_file(
            ffmpeg_bin,
            Path::new(path),
            duration_ms,
            settings.recap,
            Some(&gate.paused),
        )
        .await
        .map(|(fp, _)| fp);
        // A decode that failed or timed out was read and worked on too.
        if region_plan(duration_ms).is_some() {
            gate.spend(
                began.elapsed().as_millis() as u64,
                bytes_read(*size_bytes, duration_ms, settings.recap),
            );
        }
        if let Err(e) = &result {
            tracing::debug!(file_id, path = %path, error = %e, "marker detection: fingerprint failed");
        }
        match store(db, *file_id, *size_bytes, mtime, &result).await {
            Ok(()) if result.is_ok() => report.fingerprinted += 1,
            Ok(()) => report.failed += 1,
            Err(e) => {
                tracing::warn!(file_id, error = %e, "marker detection: write failed");
                report.failed += 1;
            }
        }
    }
    // The last show, and any other that shares a file with one judged above.
    collect_unjudged(db, &mut touched).await;
    let mut left: Vec<i64> = touched.keys().copied().collect();
    left.sort_unstable();
    for show_id in left {
        judge_touched(run, show_id, &mut touched, &mut report).await;
    }

    tracing::info!(
        candidates = report.candidates,
        fingerprinted = report.fingerprinted,
        failed = report.failed,
        skipped = report.skipped,
        judged = report.judged,
        intro = report.intro,
        credits = report.credits,
        recap = report.recap,
        kept = report.kept,
        elapsed_secs = started.elapsed().as_secs(),
        "marker detection pass complete"
    );
    report
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::dup_gate::testaudio::{programme, reencode};
    use std::os::unix::fs::PermissionsExt;

    const NO_WAIT: Pacing = Pacing {
        pace: Duration::ZERO,
        scan_poll: Duration::from_millis(10),
    };

    /// Stand-in ffmpeg: the "media file" IS raw s16le PCM at SAMPLE_RATE, and
    /// the stub prints it from the -ss second (default 0) for -t seconds
    /// (default: to the end), both truncated to whole seconds.
    fn stub_ffmpeg(dir: &Path) -> String {
        let p = dir.join("ffmpeg_stub.sh");
        let bytes_per_sec = SAMPLE_RATE * 2;
        std::fs::write(
            &p,
            format!(
                "#!/bin/sh\nss=0; t=\n\
                 while [ $# -gt 0 ]; do case \"$1\" in \
                 -ss) ss=\"${{2%.*}}\"; shift 2;; -t) t=\"${{2%.*}}\"; shift 2;; \
                 -i) in=\"$2\"; shift 2;; *) shift;; esac; done\n\
                 if [ -n \"$t\" ]; then \
                 exec dd if=\"$in\" bs={bytes_per_sec} skip=\"$ss\" count=\"$t\" 2>/dev/null; fi\n\
                 exec dd if=\"$in\" bs={bytes_per_sec} skip=\"$ss\" 2>/dev/null\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p.to_str().unwrap().to_string()
    }

    fn write_pcm(path: &Path, pcm: &[i16]) -> i64 {
        let bytes: Vec<u8> = pcm.iter().flat_map(|s| s.to_le_bytes()).collect();
        std::fs::write(path, &bytes).unwrap();
        bytes.len() as i64
    }

    async fn seed_show(db: &Db, title: &str) -> i64 {
        sqlx::query("INSERT INTO shows (title, added_at) VALUES (?, 't')")
            .bind(title)
            .execute(&db.pool)
            .await
            .unwrap()
            .last_insert_rowid()
    }

    /// Index pcm as the file of one episode slot; returns `(episode id, file id)`.
    async fn seed_episode(
        db: &Db,
        dir: &Path,
        show_id: i64,
        season: i64,
        episode: i64,
        pcm: &[i16],
    ) -> (i64, i64) {
        let path = dir.join(format!("show{show_id}-s{season}e{episode}.pcm"));
        let size = write_pcm(&path, pcm);
        let file_id = sqlx::query(
            "INSERT INTO media_files (path, size_bytes, mtime, duration_secs, \
             audio_tracks_json, subtitle_tracks_json, scanned_at) \
             VALUES (?, ?, 'm1', ?, '[]', '[]', '2026-01-01T00:00:00Z')",
        )
        .bind(path.to_str().unwrap())
        .bind(size)
        .bind((pcm.len() / SAMPLE_RATE as usize) as i64)
        .execute(&db.pool)
        .await
        .unwrap()
        .last_insert_rowid();
        let episode_id = sqlx::query(
            "INSERT INTO episodes (show_id, season, episode, file_id) VALUES (?, ?, ?, ?)",
        )
        .bind(show_id)
        .bind(season)
        .bind(episode)
        .bind(file_id)
        .execute(&db.pool)
        .await
        .unwrap()
        .last_insert_rowid();
        (episode_id, file_id)
    }

    async fn seed_marker(db: &Db, episode_id: i64, kind: &str, start: i64, end: i64, source: &str) {
        sqlx::query(
            "INSERT INTO media_markers (media_kind, media_id, marker_type, start_secs, end_secs, \
             source, updated_at, start_ms, end_ms) VALUES ('episode', ?, ?, ?, ?, ?, 'before', ?, ?)",
        )
        .bind(episode_id)
        .bind(kind)
        .bind(start)
        .bind(end)
        .bind(source)
        .bind(start * 1000)
        .bind(end * 1000)
        .execute(&db.pool)
        .await
        .unwrap();
    }

    /// `(start_ms, end_ms, start_secs, end_secs, source, updated_at)` of a marker.
    type Marker = (i64, i64, i64, i64, String, String);

    async fn marker(db: &Db, episode_id: i64, kind: &str) -> Option<Marker> {
        sqlx::query_as(
            "SELECT start_ms, end_ms, start_secs, end_secs, source, updated_at FROM media_markers \
             WHERE media_kind = 'episode' AND media_id = ? AND marker_type = ?",
        )
        .bind(episode_id)
        .bind(kind)
        .fetch_optional(&db.pool)
        .await
        .unwrap()
    }

    async fn detection(db: &Db, file_id: i64, kind: &str) -> (String, Option<String>) {
        sqlx::query_as(
            "SELECT outcome, reason FROM marker_detections WHERE file_id = ? AND marker_type = ?",
        )
        .bind(file_id)
        .bind(kind)
        .fetch_one(&db.pool)
        .await
        .unwrap()
    }

    /// A 185 s episode: `cold` seconds of its own audio, the 20 s theme,
    /// its own programme, and the 25 s end theme.
    fn episode_pcm(seed: u64, cold: f64, theme: &[i16], end_theme: &[i16]) -> Vec<i16> {
        let rate = SAMPLE_RATE as f64;
        let mut pcm = programme(seed, cold + 1.0);
        pcm.truncate((cold * rate) as usize);
        pcm.extend(reencode(theme, 0.6 + (seed % 4) as f64 * 0.1, seed + 500));
        let rest = 185.0 - cold - 20.0 - 25.0;
        let mut body = programme(seed + 1000, rest + 1.0);
        body.truncate((rest * rate) as usize);
        pcm.extend(body);
        pcm.extend(reencode(end_theme, 0.7, seed + 600));
        pcm
    }

    const COLD: [f64; 4] = [3.0, 17.4, 9.2, 31.7];

    async fn seed_season(db: &Db, dir: &Path, show: i64) -> Vec<(i64, i64)> {
        let (theme, end_theme) = (programme(1, 20.0), programme(2, 25.0));
        let mut ids = Vec::new();
        for (i, cold) in COLD.iter().enumerate() {
            let pcm = episode_pcm(10 + i as u64, *cold, &theme, &end_theme);
            ids.push(seed_episode(db, dir, show, 1, i as i64 + 1, &pcm).await);
        }
        ids
    }

    #[tokio::test]
    async fn the_show_missing_markers_is_finished_before_another_is_decoded() {
        let db = Db::connect_memory().await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let ffmpeg = stub_ffmpeg(dir.path());
        let scanning = AtomicBool::new(false);
        // Plex has marked every episode of the first show, none of the second.
        let complete = seed_show(&db, "Complete").await;
        for (episode, _) in seed_season(&db, dir.path(), complete).await {
            seed_marker(&db, episode, "intro", 1, 50, "imported").await;
            seed_marker(&db, episode, "credits", 100, 150, "imported").await;
        }
        let lacking = seed_show(&db, "Lacking").await;
        seed_season(&db, dir.path(), lacking).await;

        // Without the recap search the first show has nothing to gain.
        let off = Settings {
            recap: false,
            ..Settings::default()
        };
        let found = candidates(&db, off.recap).await.unwrap();
        assert!(!found.is_empty() && found.iter().all(|c| c.0 == lacking));

        let report = run_pass(
            &db,
            &ffmpeg,
            &scanning,
            NO_WAIT,
            Settings::default(),
            &Gate::open(),
        )
        .await;
        assert_eq!((report.fingerprinted, report.judged), (8, 8), "{report:?}");
        let stamp = |sql: &'static str, show: i64| {
            let pool = db.pool.clone();
            async move {
                sqlx::query_scalar::<_, String>(sql)
                    .bind(show)
                    .fetch_one(&pool)
                    .await
                    .unwrap()
            }
        };
        let judged = stamp(
            "SELECT MAX(d.judged_at) FROM marker_detections d \
             JOIN episodes e ON e.file_id = d.file_id WHERE e.show_id = ?",
            lacking,
        )
        .await;
        let decoded = stamp(
            "SELECT MIN(f.computed_at) FROM marker_fingerprints f \
             JOIN episodes e ON e.file_id = f.file_id WHERE e.show_id = ?",
            complete,
        )
        .await;
        assert!(judged < decoded, "judged {judged}, then decoded {decoded}");
    }

    #[tokio::test]
    async fn without_recaps_only_seasons_plex_left_short_are_read() {
        let db = Db::connect_memory().await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let pcm = vec![0i16; 1000];
        let mut wanted = HashSet::new();
        let show = seed_show(&db, "Long").await;
        for season in 1..=2 {
            for number in 1..=8 {
                let (episode, file) =
                    seed_episode(&db, dir.path(), show, season, number, &pcm).await;
                seed_marker(&db, episode, "credits", 100, 150, "imported").await;
                // Plex missed one intro, in season 2.
                if (season, number) != (2, 3) {
                    seed_marker(&db, episode, "intro", 1, 50, "imported").await;
                }
                if season == 2 {
                    wanted.insert(file);
                }
            }
        }
        // Indexed just now: Plex may not have got to it yet.
        let fresh = seed_show(&db, "Fresh").await;
        let (_, file) = seed_episode(&db, dir.path(), fresh, 1, 1, &pcm).await;
        sqlx::query("UPDATE media_files SET scanned_at = ? WHERE id = ?")
            .bind(chrono::Utc::now().to_rfc3339())
            .bind(file)
            .execute(&db.pool)
            .await
            .unwrap();
        let read = |rows: Vec<Candidate>| rows.iter().map(|r| r.1).collect::<HashSet<i64>>();
        assert_eq!(read(candidates(&db, false).await.unwrap()), wanted);
        assert_eq!(read(candidates(&db, true).await.unwrap()).len(), 17);
        // The opening 35 % and closing 30 % of a 20-minute file.
        assert_eq!(bytes_read(1000, 1_200_000, false), 650);
        assert_eq!(bytes_read(1000, 1_200_000, true), 1000);
    }

    #[tokio::test]
    async fn a_night_out_of_room_stops_and_the_next_one_finishes() {
        let db = Db::connect_memory().await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let ffmpeg = stub_ffmpeg(dir.path());
        let scanning = AtomicBool::new(false);
        let show = seed_show(&db, "Show").await;
        seed_season(&db, dir.path(), show).await;
        let settings = Settings {
            recap: false,
            ..Settings::default()
        };
        // Always open, and one byte: the first file spends it.
        let tonight = Gate::tonight(crate::night::Limits {
            hours: (0, 24),
            work: Duration::from_secs(3600),
            bytes: 1,
        });
        let first = run_pass(&db, &ffmpeg, &scanning, NO_WAIT, settings, &tonight).await;
        assert_eq!((first.fingerprinted, first.judged), (1, 0), "{first:?}");
        let next = run_pass(&db, &ffmpeg, &scanning, NO_WAIT, settings, &Gate::open()).await;
        assert_eq!((next.fingerprinted, next.judged), (3, 4), "{next:?}");
        assert_eq!((next.intro, next.credits), (4, 4), "{next:?}");
    }

    #[tokio::test]
    async fn a_file_that_fails_to_decode_spends_the_night_too() {
        let db = Db::connect_memory().await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let ffmpeg = dir.path().join("broken.sh");
        std::fs::write(&ffmpeg, "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(&ffmpeg, std::fs::Permissions::from_mode(0o755)).unwrap();
        let show = seed_show(&db, "Show").await;
        seed_season(&db, dir.path(), show).await;
        let settings = Settings {
            recap: false,
            ..Settings::default()
        };
        let tonight = Gate::tonight(crate::night::Limits {
            hours: (0, 24),
            work: Duration::from_secs(3600),
            bytes: 1,
        });
        let report = run_pass(
            &db,
            ffmpeg.to_str().unwrap(),
            &AtomicBool::new(false),
            NO_WAIT,
            settings,
            &tonight,
        )
        .await;
        assert_eq!((report.candidates, report.failed), (4, 1), "{report:?}");
    }

    #[tokio::test]
    async fn a_season_gets_markers_and_a_persons_markers_are_never_touched() {
        let db = Db::connect_memory().await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let ffmpeg = stub_ffmpeg(dir.path());
        let scanning = AtomicBool::new(false);
        let show = seed_show(&db, "Show").await;
        let ids = seed_season(&db, dir.path(), show).await;
        // Episode 1 has an intro a person set, episode 2 credits imported
        // from elsewhere, episode 3 an intro an earlier pass detected.
        seed_marker(&db, ids[0].0, "intro", 1, 50, "manual").await;
        seed_marker(&db, ids[1].0, "credits", 100, 150, "imported").await;
        seed_marker(&db, ids[2].0, "intro", 90, 95, "detected").await;

        let settings = Settings::default();
        let report = run_pass(&db, &ffmpeg, &scanning, NO_WAIT, settings, &Gate::open()).await;
        assert_eq!(
            (report.candidates, report.fingerprinted, report.judged),
            (4, 4, 4),
            "{report:?}"
        );
        assert_eq!(
            (report.intro, report.credits, report.recap, report.kept),
            (4, 4, 0, 2),
            "{report:?}"
        );

        for (i, (episode_id, file_id)) in ids.iter().enumerate() {
            let truth = (
                (COLD[i] * 1000.0) as i64,
                ((COLD[i] + 20.0) * 1000.0) as i64,
            );
            let intro = marker(&db, *episode_id, "intro").await.unwrap();
            let credits = marker(&db, *episode_id, "credits").await.unwrap();
            if i == 0 {
                assert_eq!(
                    intro,
                    (1000, 50_000, 1, 50, "manual".into(), "before".into())
                );
                assert_eq!(
                    detection(&db, *file_id, "intro").await,
                    ("detected".into(), Some("kept_manual".into()))
                );
            } else {
                assert_eq!(intro.4, "detected");
                assert!(
                    (intro.0 - truth.0).abs() < 400 && (intro.1 - truth.1).abs() < 400,
                    "episode {i}: {intro:?} vs {truth:?}"
                );
                assert_eq!(intro.2, (intro.0 as f64 / 1000.0).round() as i64);
                assert_ne!(intro.5, "before");
                assert_eq!(
                    detection(&db, *file_id, "intro").await,
                    ("detected".into(), None)
                );
            }
            if i == 1 {
                assert_eq!(
                    credits,
                    (
                        100_000,
                        150_000,
                        100,
                        150,
                        "imported".into(),
                        "before".into()
                    )
                );
                assert_eq!(
                    detection(&db, *file_id, "credits").await,
                    ("detected".into(), Some("kept_imported".into()))
                );
            } else {
                assert_eq!(credits.4, "detected");
                assert!((credits.0 - 160_000).abs() < 400, "{credits:?}");
                assert!(
                    (184_990..=185_000).contains(&credits.1),
                    "credits run to the end of the file: {credits:?}"
                );
            }
            assert_eq!(marker(&db, *episode_id, "recap").await, None);
            assert_eq!(detection(&db, *file_id, "recap").await.0, "quiet");
        }

        // Incremental: nothing new, nothing done.
        let again = run_pass(&db, &ffmpeg, &scanning, NO_WAIT, settings, &Gate::open()).await;
        assert_eq!(again, PassReport::default());

        // A fifth episode arrives: only it is decoded, the season is judged
        // again, and the person's markers still stand.
        let (theme, end_theme) = (programme(1, 20.0), programme(2, 25.0));
        let pcm = episode_pcm(20, 24.6, &theme, &end_theme);
        let (new_episode, _) = seed_episode(&db, dir.path(), show, 1, 5, &pcm).await;
        let third = run_pass(&db, &ffmpeg, &scanning, NO_WAIT, settings, &Gate::open()).await;
        assert_eq!(
            (third.candidates, third.fingerprinted, third.judged),
            (1, 1, 5)
        );
        let intro = marker(&db, new_episode, "intro").await.unwrap();
        assert!((intro.0 - 24_600).abs() < 400, "{intro:?}");
        assert_eq!(marker(&db, ids[0].0, "intro").await.unwrap().4, "manual");
        assert_eq!(
            marker(&db, ids[1].0, "credits").await.unwrap().4,
            "imported"
        );
    }

    #[tokio::test]
    async fn a_quiet_verdict_removes_only_the_passes_own_marker() {
        let db = Db::connect_memory().await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let ffmpeg = stub_ffmpeg(dir.path());
        let show = seed_show(&db, "No Theme").await;
        let mut ids = Vec::new();
        for i in 0..3 {
            let pcm = programme(40 + i, 181.0);
            ids.push(seed_episode(&db, dir.path(), show, 1, i as i64 + 1, &pcm).await);
        }
        // A lone episode of another season, and a file too short to judge.
        let lone = seed_episode(&db, dir.path(), show, 0, 1, &programme(50, 181.0)).await;
        let short = seed_episode(&db, dir.path(), show, 1, 9, &programme(51, 60.0)).await;
        seed_marker(&db, ids[0].0, "intro", 5, 30, "detected").await;
        seed_marker(&db, ids[1].0, "intro", 5, 30, "manual").await;

        let report = run_pass(
            &db,
            &ffmpeg,
            &AtomicBool::new(false),
            NO_WAIT,
            Settings::default(),
            &Gate::open(),
        )
        .await;
        assert_eq!(
            (
                report.candidates,
                report.fingerprinted,
                report.failed,
                report.judged
            ),
            (5, 4, 1, 4),
            "{report:?}"
        );
        assert_eq!((report.intro, report.credits, report.recap), (0, 0, 0));
        assert_eq!(marker(&db, ids[0].0, "intro").await, None);
        assert_eq!(marker(&db, ids[1].0, "intro").await.unwrap().4, "manual");
        assert_eq!(
            detection(&db, ids[0].1, "intro").await,
            ("quiet".into(), Some("no_shared_audio".into()))
        );
        assert_eq!(
            detection(&db, lone.1, "intro").await,
            ("quiet".into(), Some("too_few_partners".into()))
        );
        let error: Option<String> =
            sqlx::query_scalar("SELECT error FROM marker_fingerprints WHERE file_id = ?")
                .bind(short.1)
                .fetch_one(&db.pool)
                .await
                .unwrap();
        assert!(error.unwrap().contains("too short"));
    }

    #[tokio::test]
    async fn the_seeked_decode_matches_the_whole_one_and_turning_recap_on_redoes_it() {
        let db = Db::connect_memory().await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let ffmpeg = stub_ffmpeg(dir.path());
        let show = seed_show(&db, "Show").await;
        let pcm = programme(60, 200.0);
        let (_, file_id) = seed_episode(&db, dir.path(), show, 1, 1, &pcm).await;
        let path: String = sqlx::query_scalar("SELECT path FROM media_files WHERE id = ?")
            .bind(file_id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
        let (seeked, _) = fingerprint_file(&ffmpeg, Path::new(&path), 200_000, false, None)
            .await
            .unwrap();
        let (whole, cost) = fingerprint_file(&ffmpeg, Path::new(&path), 200_000, true, None)
            .await
            .unwrap();
        assert_eq!(
            (seeked.duration_ms, &seeked.head, &seeked.tail),
            (whole.duration_ms, &whole.head, &whole.tail)
        );
        assert_eq!(whole.duration_ms, 200_000);
        assert_eq!(
            whole.head.words.len(),
            crate::marker_detect::words_in(70_000)
        );
        assert!(seeked.body.is_none() && whole.body.is_some());
        assert!(cost.peak_rss_kb > 0);

        let scanning = AtomicBool::new(false);
        let off = Settings {
            recap: false,
            ..Settings::default()
        };
        let first = run_pass(&db, &ffmpeg, &scanning, NO_WAIT, off, &Gate::open()).await;
        assert_eq!((first.fingerprinted, first.judged), (1, 1));
        assert_eq!(load(&db, file_id).await.unwrap().unwrap(), seeked);
        assert_eq!(
            detection(&db, file_id, "recap").await,
            ("quiet".into(), Some("recap_off".into()))
        );
        assert_eq!(
            run_pass(&db, &ffmpeg, &scanning, NO_WAIT, off, &Gate::open()).await,
            PassReport::default()
        );
        let on = run_pass(
            &db,
            &ffmpeg,
            &scanning,
            NO_WAIT,
            Settings::default(),
            &Gate::open(),
        )
        .await;
        assert_eq!((on.candidates, on.fingerprinted), (1, 1));
        assert_eq!(load(&db, file_id).await.unwrap().unwrap(), whole);
    }

    #[tokio::test]
    async fn a_file_resized_since_the_scan_is_left_for_the_scanner() {
        let db = Db::connect_memory().await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let ffmpeg = stub_ffmpeg(dir.path());
        let show = seed_show(&db, "Show").await;
        let (_, id) = seed_episode(&db, dir.path(), show, 1, 1, &programme(30, 181.0)).await;
        sqlx::query("UPDATE media_files SET size_bytes = size_bytes + 1 WHERE id = ?")
            .bind(id)
            .execute(&db.pool)
            .await
            .unwrap();
        let report = run_pass(
            &db,
            &ffmpeg,
            &AtomicBool::new(false),
            NO_WAIT,
            Settings::default(),
            &Gate::open(),
        )
        .await;
        assert_eq!(
            (
                report.candidates,
                report.skipped,
                report.fingerprinted,
                report.judged
            ),
            (1, 1, 0, 0)
        );
    }

    #[test]
    fn settings_read_the_environment() {
        // Only this test touches these variables.
        unsafe { std::env::remove_var("MEDIA_MARKER_DETECT") };
        assert!(!enabled_from_env(), "background decoding is opt-in");
        unsafe { std::env::set_var("MEDIA_MARKER_DETECT", "on") };
        assert!(enabled_from_env());
        unsafe {
            std::env::remove_var("MEDIA_MARKER_DETECT");
            std::env::set_var("MEDIA_MARKER_RECAP", "on");
            std::env::set_var("MEDIA_MARKER_MIN_CONFIDENCE", "0.8");
        }
        let settings = settings_from_env();
        assert!(settings.recap);
        assert_eq!(settings.min_confidence, 0.8);
        unsafe {
            std::env::set_var("MEDIA_MARKER_MIN_CONFIDENCE", "7");
            std::env::remove_var("MEDIA_MARKER_RECAP");
        }
        let settings = settings_from_env();
        assert!(!settings.recap, "reading the whole library is opt-in");
        assert_eq!(settings.min_confidence, Settings::default().min_confidence);
        unsafe { std::env::remove_var("MEDIA_MARKER_MIN_CONFIDENCE") };
    }
}
