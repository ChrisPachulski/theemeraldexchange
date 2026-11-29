//! Duplicate-episode gate: flags two episode slots of one show whose files
//! hold the same recording.
//!
//! Why here: Sonarr sees only a release name at grab and import time, and a
//! mislabelled post (a copy of S12E02 named S05E02) passes every name check.
//! The first point where the content itself can be compared is after import,
//! when the scanner has indexed the file. So this pass gives every episode file
//! a small perceptual audio fingerprint and compares it with the other episode
//! files of the same show. A match is FLAGGED (a log line, a row in
//! `episode_duplicate_flags`, the admin read endpoint); nothing is ever moved,
//! deleted or unlinked, because only a person can tell which of the two slots
//! holds the wrong file.
//!
//! What it cannot see: a wrong file whose content is unique in the library (a
//! different programme filed under a slot, like a celebrity special imported as
//! S01E01). That needs the episode's text (subtitles or a transcript against
//! the episode overview), not a fingerprint. It also misses a copy whose audio
//! is shifted against the original by more than [`MAX_SHIFT_FRAMES`] (a long
//! extra pre-roll), and files under [`MIN_DURATION_MS`].
//!
//! The fingerprint: two 12 s windows of the first audio stream, decoded by
//! ffmpeg to mono 5512 Hz PCM, at min(4 min, 30 %) and min(8 min, 60 %) of the
//! duration, so both sit past cold opens and theme songs. Each window becomes
//! one 32-bit word per 93 ms hop: the sign of the change, frame to frame, of
//! the energy difference between neighbouring bands of 33 log-spaced bands
//! from 300 Hz to 2 kHz (Haitsma and Kalker's robust hash). A different encode,
//! bitrate or gain of the same recording keeps most bits; unrelated audio
//! differs in about half. Two files match when BOTH windows align with a bit
//! error rate at most [`MAX_BER`] at offsets that agree within
//! [`MAX_OFFSET_DRIFT_MS`], so one shared segment (a theme, a recap) is not enough.
//!
//! Cost on the NAS: about 1 KB stored per file, and 24 s of stream read per
//! file once (input seeking reads only the windows). The pass runs one file at
//! a time with a pause between files, yields to a running scan, and only ever
//! fingerprints files that have none for the current [`FINGERPRINT_RULE`] or whose
//! size or mtime changed, so after the first pass it only touches new imports.

use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::Serialize;
use tokio::process::Command;

use crate::db::Db;

/// Version of the fingerprint recipe. Bumping it re-fingerprints every file
/// once and drops flags found under the old recipe.
pub const FINGERPRINT_RULE: i64 = 1;
/// PCM rate the windows are decoded to.
pub const SAMPLE_RATE: u32 = 5512;
/// Analysis frame (371 ms) and hop (93 ms), in samples.
const FRAME: usize = 2048;
const HOP: usize = 512;
/// Length of each fingerprinted window.
pub const WINDOW_SECS: u32 = 12;
/// Band layout of the hash: 33 bands give 32 neighbour differences per frame.
const BANDS: usize = 33;
const BAND_LO_HZ: f64 = 300.0;
const BAND_HI_HZ: f64 = 2000.0;
/// Window starts as (cap, fraction of duration): the start is the smaller.
const WINDOW_STARTS: [(u64, f64); 2] = [(240_000, 0.3), (480_000, 0.6)];
/// Files shorter than this are not fingerprinted (no room for two windows
/// clear of the opening).
pub const MIN_DURATION_MS: u64 = 60_000;
/// Largest content shift searched between two copies, in hops (about 5.6 s).
pub const MAX_SHIFT_FRAMES: i32 = 60;
/// Fewest aligned words a comparison accepts (about 6 s).
pub const MIN_OVERLAP_FRAMES: usize = 64;
/// Highest bit error rate still read as the same recording. Measured on
/// 231,000 same-show pairs of real library files (nine series, 2026-11-28):
/// every unrelated pair had a worse window at 0.45 or above, copies of one
/// recording from different releases scored 0.00 to 0.28, and the two Bake
/// Off canary copies scored 0.00.
pub const MAX_BER: f32 = 0.32;
/// Most the two windows' content offsets may disagree and still be one copy.
pub const MAX_OFFSET_DRIFT_MS: i64 = 1_000;
/// RMS (full scale 1.0) under which a window counts as silence: a silent
/// window hashes to all zeros and would match every other silent window.
const SILENCE_RMS: f64 = 0.003;
/// Wall-clock cap for one ffmpeg window decode.
const DECODE_TIMEOUT: Duration = Duration::from_secs(90);

/// Wait after boot before the first pass, so the boot scan claims the share
/// first.
pub const BOOT_DELAY: Duration = Duration::from_secs(180);
/// Pause between two files.
pub const PACE: Duration = Duration::from_millis(500);
/// How often a paused pass re-checks whether the scan has finished.
pub const SCAN_POLL: Duration = Duration::from_secs(5);
/// Wait between two passes; a new import is fingerprinted within one idle
/// period of the scan that indexed it.
pub const IDLE: Duration = Duration::from_secs(15 * 60);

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

/// The two windows of one file. A `None` window was silent or too short to
/// hash, and such a file is never compared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fingerprint {
    pub starts_ms: [u64; 2],
    pub windows: [Option<Vec<u32>>; 2],
}

/// A comparison that read as the same recording.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Match {
    pub ber: [f32; 2],
    /// Where b's content sits relative to a's (b time minus a time), from the
    /// first window.
    pub offset_ms: i64,
}

/// Window starts for a file of `duration_ms`, or `None` when it is too short.
pub fn window_starts(duration_ms: u64) -> Option<[u64; 2]> {
    if duration_ms < MIN_DURATION_MS {
        return None;
    }
    let start = |(cap, fraction): (u64, f64)| cap.min((duration_ms as f64 * fraction) as u64);
    Some([start(WINDOW_STARTS[0]), start(WINDOW_STARTS[1])])
}

/// In-place iterative radix-2 FFT over `FRAME` points.
struct Fft {
    cos: Vec<f64>,
    sin: Vec<f64>,
    rev: Vec<usize>,
}

impl Fft {
    fn new(n: usize) -> Self {
        let bits = n.trailing_zeros();
        let rev = (0..n)
            .map(|i| i.reverse_bits() >> (usize::BITS - bits))
            .collect();
        let (cos, sin) = (0..n / 2)
            .map(|k| {
                let angle = -2.0 * std::f64::consts::PI * k as f64 / n as f64;
                (angle.cos(), angle.sin())
            })
            .unzip();
        Fft { cos, sin, rev }
    }

    fn run(&self, re: &mut [f64], im: &mut [f64]) {
        let n = re.len();
        for i in 0..n {
            let j = self.rev[i];
            if i < j {
                re.swap(i, j);
                im.swap(i, j);
            }
        }
        let mut len = 2;
        while len <= n {
            let step = n / len;
            for start in (0..n).step_by(len) {
                for k in 0..len / 2 {
                    let (wr, wi) = (self.cos[k * step], self.sin[k * step]);
                    let (a, b) = (start + k, start + k + len / 2);
                    let tr = re[b] * wr - im[b] * wi;
                    let ti = re[b] * wi + im[b] * wr;
                    re[b] = re[a] - tr;
                    im[b] = im[a] - ti;
                    re[a] += tr;
                    im[a] += ti;
                }
            }
            len <<= 1;
        }
    }
}

/// FFT bin edges of the hash bands.
fn band_edges() -> [usize; BANDS + 1] {
    let mut edges = [0usize; BANDS + 1];
    for (k, edge) in edges.iter_mut().enumerate() {
        let hz = BAND_LO_HZ * (BAND_HI_HZ / BAND_LO_HZ).powf(k as f64 / BANDS as f64);
        *edge = (hz * FRAME as f64 / SAMPLE_RATE as f64).round() as usize;
    }
    edges
}

/// Hash one window of mono PCM at [`SAMPLE_RATE`]. `None` for a silent window
/// or one too short for [`MIN_OVERLAP_FRAMES`] words.
pub fn hash_window(pcm: &[i16]) -> Option<Vec<u32>> {
    if pcm.len() < FRAME {
        return None;
    }
    let energy: f64 = pcm.iter().map(|&s| (s as f64 / 32768.0).powi(2)).sum();
    if (energy / pcm.len() as f64).sqrt() < SILENCE_RMS {
        return None;
    }
    let fft = Fft::new(FRAME);
    let hann: Vec<f64> = (0..FRAME)
        .map(|i| 0.5 - 0.5 * (2.0 * std::f64::consts::PI * i as f64 / FRAME as f64).cos())
        .collect();
    let edges = band_edges();
    let (mut re, mut im) = (vec![0.0; FRAME], vec![0.0; FRAME]);
    let mut previous: Option<[f64; BANDS]> = None;
    let mut words = Vec::with_capacity((pcm.len() - FRAME) / HOP + 1);
    for start in (0..=pcm.len() - FRAME).step_by(HOP) {
        for i in 0..FRAME {
            re[i] = pcm[start + i] as f64 * hann[i];
            im[i] = 0.0;
        }
        fft.run(&mut re, &mut im);
        let mut bands = [0.0f64; BANDS];
        for (m, band) in bands.iter_mut().enumerate() {
            *band = (edges[m]..edges[m + 1].max(edges[m] + 1))
                .map(|bin| re[bin] * re[bin] + im[bin] * im[bin])
                .sum();
        }
        if let Some(prev) = previous {
            let mut word = 0u32;
            for m in 0..BANDS - 1 {
                let delta = (bands[m] - bands[m + 1]) - (prev[m] - prev[m + 1]);
                if delta > 0.0 {
                    word |= 1 << m;
                }
            }
            words.push(word);
        }
        previous = Some(bands);
    }
    (words.len() >= MIN_OVERLAP_FRAMES).then_some(words)
}

/// Best alignment of two hashed windows: `(bit error rate, shift)` where
/// `a[i]` lines up with `b[i + shift]`, over shifts up to [`MAX_SHIFT_FRAMES`]
/// that keep at least [`MIN_OVERLAP_FRAMES`] words.
pub fn best_alignment(a: &[u32], b: &[u32]) -> Option<(f32, i32)> {
    let mut best: Option<(f32, i32)> = None;
    for shift in -MAX_SHIFT_FRAMES..=MAX_SHIFT_FRAMES {
        let (ai, bi) = if shift >= 0 {
            (0, shift as usize)
        } else {
            (shift.unsigned_abs() as usize, 0)
        };
        if ai >= a.len() || bi >= b.len() {
            continue;
        }
        let len = (a.len() - ai).min(b.len() - bi);
        if len < MIN_OVERLAP_FRAMES {
            continue;
        }
        let errors: u32 = a[ai..ai + len]
            .iter()
            .zip(&b[bi..bi + len])
            .map(|(x, y)| (x ^ y).count_ones())
            .sum();
        let ber = errors as f32 / (len * 32) as f32;
        if best.is_none_or(|(b, _)| ber < b) {
            best = Some((ber, shift));
        }
    }
    best
}

/// Milliseconds per hop, as a ratio, for offset arithmetic.
fn shift_ms(shift: i32) -> i64 {
    shift as i64 * HOP as i64 * 1000 / SAMPLE_RATE as i64
}

/// Compare two files. `Some` only when both windows of both files hashed,
/// both align under [`MAX_BER`], and the two content offsets agree.
pub fn compare(a: &Fingerprint, b: &Fingerprint) -> Option<Match> {
    let mut ber = [0.0f32; 2];
    let mut offsets = [0i64; 2];
    for w in 0..2 {
        let (wa, wb) = (a.windows[w].as_ref()?, b.windows[w].as_ref()?);
        let (window_ber, shift) = best_alignment(wa, wb)?;
        if window_ber > MAX_BER {
            return None;
        }
        ber[w] = window_ber;
        offsets[w] = b.starts_ms[w] as i64 - a.starts_ms[w] as i64 + shift_ms(shift);
    }
    ((offsets[0] - offsets[1]).abs() <= MAX_OFFSET_DRIFT_MS).then_some(Match {
        ber,
        offset_ms: offsets[0],
    })
}

/// Little-endian blob of a hashed window, and back.
fn to_blob(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

fn from_blob(blob: &[u8]) -> Vec<u32> {
    blob.chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

/// Decode one window of the first audio stream to mono PCM with `ffmpeg_bin`.
pub async fn decode_window(
    ffmpeg_bin: &str,
    path: &Path,
    start_ms: u64,
) -> Result<Vec<i16>, String> {
    let mut cmd = Command::new(ffmpeg_bin);
    cmd.arg("-nostdin")
        .args(["-v", "error"])
        .args(["-ss", &format!("{:.3}", start_ms as f64 / 1000.0)])
        .arg("-i")
        .arg(path)
        .args(["-t", &WINDOW_SECS.to_string()])
        .args(["-map", "0:a:0", "-vn", "-sn", "-dn", "-ac", "1"])
        .args(["-ar", &SAMPLE_RATE.to_string()])
        .args(["-f", "s16le", "pipe:1"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let out = match tokio::time::timeout(DECODE_TIMEOUT, cmd.output()).await {
        Ok(Ok(out)) => out,
        Ok(Err(e)) => return Err(format!("ffmpeg spawn failed: {e}")),
        Err(_) => {
            return Err(format!(
                "ffmpeg timed out after {}s",
                DECODE_TIMEOUT.as_secs()
            ));
        }
    };
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "ffmpeg exited {}: {}",
            out.status,
            err.trim().chars().take(300).collect::<String>()
        ));
    }
    Ok(out
        .stdout
        .chunks_exact(2)
        .map(|c| i16::from_le_bytes([c[0], c[1]]))
        .collect())
}

/// Fingerprint one file of `duration_ms`. `Err` when it is too short or a decode
/// failed.
pub async fn fingerprint_file(
    ffmpeg_bin: &str,
    path: &Path,
    duration_ms: u64,
) -> Result<Fingerprint, String> {
    let starts =
        window_starts(duration_ms).ok_or_else(|| "too short or no duration".to_string())?;
    let mut windows = [None, None];
    for (w, start) in starts.iter().enumerate() {
        windows[w] = hash_window(&decode_window(ffmpeg_bin, path, *start).await?);
    }
    Ok(Fingerprint {
        starts_ms: starts,
        windows,
    })
}

/// What one pass did. `candidates` = files selected; each ends up in exactly one
/// of `fingerprinted` / `failed` / `skipped`. `flagged` counts pairs newly flagged.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub struct PassReport {
    pub candidates: u64,
    pub fingerprinted: u64,
    pub failed: u64,
    pub skipped: u64,
    pub compared: u64,
    pub flagged: u64,
}

/// Episode files with no current fingerprint, as `(show_id, file_id, path, size, mtime, duration_secs)`,
/// grouped by show.
type Candidate = (i64, i64, String, i64, String, Option<i64>);

async fn candidates(db: &Db) -> Result<Vec<Candidate>, sqlx::Error> {
    sqlx::query_as::<_, Candidate>(
        "SELECT DISTINCT e.show_id, mf.id, mf.path, mf.size_bytes, mf.mtime, mf.duration_secs \
         FROM episodes e JOIN media_files mf ON mf.id = e.file_id \
         LEFT JOIN media_fingerprints fp ON fp.file_id = mf.id \
         WHERE fp.file_id IS NULL OR fp.rule <> ? \
            OR fp.size_bytes <> mf.size_bytes OR fp.mtime <> mf.mtime \
         ORDER BY e.show_id, mf.id",
    )
    .bind(FINGERPRINT_RULE)
    .fetch_all(&db.pool)
    .await
}

/// Store a file's fingerprint (or its failure) and drop the flags it was part
/// of, in one transaction, so a re-fingerprinted file is re-judged from scratch.
async fn store(
    db: &Db,
    file_id: i64,
    size_bytes: i64,
    mtime: &str,
    result: &Result<Fingerprint, String>,
) -> Result<(), sqlx::Error> {
    let (starts, blobs, error) = match result {
        Ok(fp) => (
            [Some(fp.starts_ms[0] as i64), Some(fp.starts_ms[1] as i64)],
            [
                fp.windows[0].as_deref().map(to_blob),
                fp.windows[1].as_deref().map(to_blob),
            ],
            None,
        ),
        Err(e) => ([None, None], [None, None], Some(e.as_str())),
    };
    let mut tx = db.pool.begin().await?;
    sqlx::query("DELETE FROM episode_duplicate_flags WHERE file_id = ? OR other_file_id = ?")
        .bind(file_id)
        .bind(file_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO media_fingerprints \
         (file_id, rule, size_bytes, mtime, start_a_ms, fp_a, start_b_ms, fp_b, error, computed_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
         ON CONFLICT(file_id) DO UPDATE SET rule = excluded.rule, \
         size_bytes = excluded.size_bytes, mtime = excluded.mtime, \
         start_a_ms = excluded.start_a_ms, fp_a = excluded.fp_a, \
         start_b_ms = excluded.start_b_ms, fp_b = excluded.fp_b, \
         error = excluded.error, computed_at = excluded.computed_at",
    )
    .bind(file_id)
    .bind(FINGERPRINT_RULE)
    .bind(size_bytes)
    .bind(mtime)
    .bind(starts[0])
    .bind(&blobs[0])
    .bind(starts[1])
    .bind(&blobs[1])
    .bind(error)
    .bind(chrono::Utc::now().to_rfc3339())
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

/// Current, comparable fingerprints of one show's episode files.
async fn show_fingerprints(db: &Db, show_id: i64) -> Result<Vec<(i64, Fingerprint)>, sqlx::Error> {
    let rows = sqlx::query_as::<_, (i64, i64, Vec<u8>, i64, Vec<u8>)>(
        "SELECT DISTINCT fp.file_id, fp.start_a_ms, fp.fp_a, fp.start_b_ms, fp.fp_b \
         FROM media_fingerprints fp \
         JOIN episodes e ON e.file_id = fp.file_id \
         JOIN media_files mf ON mf.id = fp.file_id \
         WHERE e.show_id = ? AND fp.rule = ? \
           AND fp.size_bytes = mf.size_bytes AND fp.mtime = mf.mtime \
           AND fp.fp_a IS NOT NULL AND fp.fp_b IS NOT NULL \
         ORDER BY fp.file_id",
    )
    .bind(show_id)
    .bind(FINGERPRINT_RULE)
    .fetch_all(&db.pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(id, sa, fa, sb, fb)| {
            (
                id,
                Fingerprint {
                    starts_ms: [sa as u64, sb as u64],
                    windows: [Some(from_blob(&fa)), Some(from_blob(&fb))],
                },
            )
        })
        .collect())
}

/// "S05E02" style labels of a file's slots in one show, for the log line.
async fn slot_label(db: &Db, show_id: i64, file_id: i64) -> String {
    let slots: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT season, episode FROM episodes WHERE show_id = ? AND file_id = ? ORDER BY season, episode",
    )
    .bind(show_id)
    .bind(file_id)
    .fetch_all(&db.pool)
    .await
    .unwrap_or_default();
    slots
        .iter()
        .map(|(s, e)| format!("S{s:02}E{e:02}"))
        .collect::<Vec<_>>()
        .join("+")
}

/// Compare the files fingerprinted this pass against every comparable file of
/// `show_id`, and record each match as a flag. Pairs of two old files were
/// judged on an earlier pass and are not compared again.
async fn judge_show(
    db: &Db,
    show_id: i64,
    fresh: &HashSet<i64>,
    report: &mut PassReport,
) -> Result<(), sqlx::Error> {
    let fps = show_fingerprints(db, show_id).await?;
    for (i, (a_id, a)) in fps.iter().enumerate() {
        for (b_id, b) in &fps[i + 1..] {
            if !fresh.contains(a_id) && !fresh.contains(b_id) {
                continue;
            }
            report.compared += 1;
            let Some(m) = compare(a, b) else {
                continue;
            };
            let inserted = sqlx::query(
                "INSERT OR IGNORE INTO episode_duplicate_flags \
                 (file_id, other_file_id, show_id, rule, ber_a, ber_b, offset_ms, detected_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(a_id)
            .bind(b_id)
            .bind(show_id)
            .bind(FINGERPRINT_RULE)
            .bind(m.ber[0] as f64)
            .bind(m.ber[1] as f64)
            .bind(m.offset_ms)
            .bind(chrono::Utc::now().to_rfc3339())
            .execute(&db.pool)
            .await?;
            if inserted.rows_affected() == 1 {
                report.flagged += 1;
                let show: String = sqlx::query_scalar("SELECT title FROM shows WHERE id = ?")
                    .bind(show_id)
                    .fetch_one(&db.pool)
                    .await
                    .unwrap_or_default();
                let slot_a = slot_label(db, show_id, *a_id).await;
                let slot_b = slot_label(db, show_id, *b_id).await;
                tracing::warn!(
                    show_id,
                    show = %show,
                    slot_a = %slot_a,
                    slot_b = %slot_b,
                    file_a = a_id,
                    file_b = b_id,
                    ber_a = m.ber[0],
                    ber_b = m.ber[1],
                    offset_ms = m.offset_ms,
                    "duplicate episode content: two slots of one show hold the same recording (flagged, not removed)"
                );
            }
        }
    }
    Ok(())
}

/// One pass: fingerprint every episode file lacking a current fingerprint,
/// serially, then judge each touched show. Never errors and never deletes a
/// file or an episode row: failures are counted and logged.
pub async fn run_pass(
    db: &Db,
    ffmpeg_bin: &str,
    scanning: &AtomicBool,
    pacing: Pacing,
) -> PassReport {
    let mut report = PassReport::default();
    let rows = match candidates(db).await {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!(error = %e, "duplicate gate: candidate query failed");
            return report;
        }
    };
    let unique: HashSet<i64> = rows.iter().map(|r| r.1).collect();
    report.candidates = unique.len() as u64;
    if rows.is_empty() {
        return report;
    }
    tracing::info!(
        candidates = report.candidates,
        "duplicate gate pass starting"
    );

    let mut done: HashSet<i64> = HashSet::new();
    let mut idx = 0;
    while idx < rows.len() {
        let show_id = rows[idx].0;
        let mut fresh = HashSet::new();
        while idx < rows.len() && rows[idx].0 == show_id {
            let (_, file_id, ref path, size_bytes, ref mtime, duration_secs) = rows[idx];
            idx += 1;
            if !done.insert(file_id) {
                fresh.insert(file_id);
                continue;
            }
            while scanning.load(Ordering::SeqCst) {
                tokio::time::sleep(pacing.scan_poll).await;
            }
            if done.len() > 1 && !pacing.pace.is_zero() {
                tokio::time::sleep(pacing.pace).await;
            }
            // A missing or resized file is the scanner's to re-index first.
            match tokio::fs::metadata(path).await {
                Ok(meta) if meta.len() as i64 == size_bytes => {}
                _ => {
                    report.skipped += 1;
                    continue;
                }
            }
            let duration_ms = duration_secs.unwrap_or(0).max(0) as u64 * 1000;
            let result = fingerprint_file(ffmpeg_bin, Path::new(path), duration_ms).await;
            if let Err(e) = &result {
                tracing::debug!(file_id, path = %path, error = %e, "duplicate gate: fingerprint failed");
            }
            match store(db, file_id, size_bytes, mtime, &result).await {
                Ok(()) if result.is_ok() => {
                    report.fingerprinted += 1;
                    fresh.insert(file_id);
                }
                Ok(()) => report.failed += 1,
                Err(e) => {
                    tracing::warn!(file_id, error = %e, "duplicate gate: write failed");
                    report.failed += 1;
                }
            }
        }
        if !fresh.is_empty()
            && let Err(e) = judge_show(db, show_id, &fresh, &mut report).await
        {
            tracing::warn!(show_id, error = %e, "duplicate gate: judging failed");
        }
    }

    tracing::info!(
        candidates = report.candidates,
        fingerprinted = report.fingerprinted,
        failed = report.failed,
        skipped = report.skipped,
        compared = report.compared,
        flagged = report.flagged,
        "duplicate gate pass complete"
    );
    report
}

/// `MEDIA_DUPLICATE_GATE=off` (or 0/false) disables the background pass; it is on
/// by default.
pub fn enabled_from_env() -> bool {
    !matches!(
        std::env::var("MEDIA_DUPLICATE_GATE")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "off" | "0" | "false" | "no"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deterministic stand-in for programme audio: 250 ms notes of a seeded
    /// pseudo-random pitch (with a harmonic) over a little noise, so the
    /// spectrum moves the way speech and music do.
    fn programme(seed: u64, secs: f64) -> Vec<i16> {
        let mut state = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let mut next = move || {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (state >> 33) as f64 / (1u64 << 31) as f64
        };
        let n = (secs * SAMPLE_RATE as f64) as usize;
        let note = SAMPLE_RATE as usize / 4;
        let mut out = Vec::with_capacity(n);
        let (mut f1, mut f2, mut amp) = (0.0, 0.0, 0.0);
        for i in 0..n {
            if i % note == 0 {
                f1 = 250.0 + next() * 1500.0;
                f2 = 250.0 + next() * 1500.0;
                amp = 0.2 + next() * 0.5;
            }
            let t = i as f64 / SAMPLE_RATE as f64;
            let tone = (2.0 * std::f64::consts::PI * f1 * t).sin()
                + 0.6 * (2.0 * std::f64::consts::PI * f2 * t).sin();
            let noise = (next() - 0.5) * 0.02;
            out.push(((tone * 0.5 * amp + noise) * 20000.0) as i16);
        }
        out
    }

    /// A second encode of the same recording: quieter, with its own noise.
    fn reencode(pcm: &[i16], gain: f64, noise_seed: u64) -> Vec<i16> {
        let noise = programme(noise_seed, pcm.len() as f64 / SAMPLE_RATE as f64);
        pcm.iter()
            .zip(&noise)
            .map(|(&s, &n)| (s as f64 * gain + n as f64 * 0.03) as i16)
            .collect()
    }

    fn window_of(pcm: &[i16], start_secs: f64) -> Vec<i16> {
        let start = (start_secs * SAMPLE_RATE as f64) as usize;
        pcm[start..start + (WINDOW_SECS * SAMPLE_RATE) as usize].to_vec()
    }

    #[test]
    fn a_reencode_of_the_same_recording_aligns_with_few_bit_errors() {
        let original = programme(1, WINDOW_SECS as f64);
        let copy = reencode(&original, 0.55, 99);
        let (a, b) = (hash_window(&original).unwrap(), hash_window(&copy).unwrap());
        let (ber, shift) = best_alignment(&a, &b).unwrap();
        assert_eq!(shift, 0);
        assert!(ber < 0.12, "same recording read as different: ber {ber}");
    }

    #[test]
    fn unrelated_programmes_differ_in_about_half_the_bits() {
        let a = hash_window(&programme(1, WINDOW_SECS as f64)).unwrap();
        let b = hash_window(&programme(2, WINDOW_SECS as f64)).unwrap();
        let (ber, _) = best_alignment(&a, &b).unwrap();
        assert!(ber > 0.38, "unrelated audio read as a copy: ber {ber}");
    }

    #[test]
    fn a_shifted_copy_is_found_at_its_shift() {
        // The copy carries 1.3 s more pre-roll, so its window starts 1.3 s
        // earlier in the content: a[i] lines up with b[i + 14].
        let long = programme(3, 40.0);
        let a = hash_window(&window_of(&long, 10.0)).unwrap();
        let b = hash_window(&reencode(&window_of(&long, 8.7), 0.8, 7)).unwrap();
        let (ber, shift) = best_alignment(&a, &b).unwrap();
        assert!(ber < 0.15, "shifted copy missed: ber {ber}");
        assert!((13..=15).contains(&shift), "shift {shift}");
    }

    #[test]
    fn silence_and_short_windows_do_not_hash() {
        assert_eq!(
            hash_window(&vec![0i16; (WINDOW_SECS * SAMPLE_RATE) as usize]),
            None
        );
        assert_eq!(
            hash_window(&vec![3i16; (WINDOW_SECS * SAMPLE_RATE) as usize]),
            None
        );
        assert_eq!(hash_window(&programme(4, 2.0)), None);
    }

    #[test]
    fn window_starts_clear_the_opening_and_scale_for_short_files() {
        assert_eq!(window_starts(44 * 60_000), Some([240_000, 480_000]));
        assert_eq!(window_starts(10 * 60_000), Some([180_000, 360_000]));
        assert_eq!(window_starts(MIN_DURATION_MS - 1), None);
    }

    fn fingerprint_of(pcm: &[i16], starts_secs: [f64; 2]) -> Fingerprint {
        Fingerprint {
            starts_ms: [
                (starts_secs[0] * 1000.0) as u64,
                (starts_secs[1] * 1000.0) as u64,
            ],
            windows: [
                hash_window(&window_of(pcm, starts_secs[0])),
                hash_window(&window_of(pcm, starts_secs[1])),
            ],
        }
    }

    #[test]
    fn compare_needs_both_windows_at_one_offset() {
        let episode = programme(5, 120.0);
        let copy = reencode(&episode, 0.7, 11);
        let other = programme(6, 120.0);
        let a = fingerprint_of(&episode, [36.0, 72.0]);

        let m = compare(&a, &fingerprint_of(&copy, [36.0, 72.0])).expect("copy not matched");
        assert!(m.ber.iter().all(|b| *b < 0.15), "{m:?}");
        assert_eq!(m.offset_ms, 0);

        // Same theme in the first window, a different episode in the second.
        let mut shared_theme = episode.clone();
        let tail = (50.0 * SAMPLE_RATE as f64) as usize;
        shared_theme[tail..].copy_from_slice(&other[tail..]);
        assert_eq!(
            compare(&a, &fingerprint_of(&shared_theme, [36.0, 72.0])),
            None
        );

        // Both windows match, but at offsets 3 s apart: two different cuts.
        let drifted = Fingerprint {
            starts_ms: [36_000, 75_000],
            windows: [
                hash_window(&window_of(&copy, 36.0)),
                hash_window(&window_of(&copy, 72.0)),
            ],
        };
        assert_eq!(compare(&a, &drifted), None);

        // A silent window is never evidence.
        let silent = Fingerprint {
            starts_ms: a.starts_ms,
            windows: [a.windows[0].clone(), None],
        };
        assert_eq!(compare(&a, &silent), None);
    }

    #[test]
    fn blobs_round_trip() {
        let words = vec![0u32, 1, 0xdead_beef, u32::MAX];
        assert_eq!(from_blob(&to_blob(&words)), words);
    }

    #[cfg(unix)]
    mod pass {
        use super::*;
        use std::os::unix::fs::PermissionsExt;

        const NO_WAIT: Pacing = Pacing {
            pace: Duration::ZERO,
            scan_poll: Duration::from_millis(10),
        };

        /// Stand-in ffmpeg: the "media file" IS raw s16le PCM at SAMPLE_RATE,
        /// and the stub prints the WINDOW_SECS that start at the -ss second.
        fn stub_ffmpeg(dir: &Path) -> String {
            let p = dir.join("ffmpeg_stub.sh");
            let bytes_per_sec = SAMPLE_RATE * 2;
            std::fs::write(
                &p,
                format!(
                    "#!/bin/sh\n\
                     while [ $# -gt 0 ]; do case \"$1\" in \
                     -ss) ss=\"${{2%.*}}\"; shift 2;; -i) in=\"$2\"; shift 2;; *) shift;; esac; done\n\
                     exec dd if=\"$in\" bs={bytes_per_sec} skip=\"$ss\" count={WINDOW_SECS} 2>/dev/null\n"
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

        /// Index pcm as the file of one episode slot of show_id.
        async fn seed_episode(
            db: &Db,
            dir: &Path,
            show_id: i64,
            season: i64,
            episode: i64,
            pcm: &[i16],
        ) -> i64 {
            let path = dir.join(format!("show{show_id}-s{season}e{episode}.pcm"));
            let size = write_pcm(&path, pcm);
            let file_id = sqlx::query(
                "INSERT INTO media_files (path, size_bytes, mtime, duration_secs, \
                 audio_tracks_json, subtitle_tracks_json, scanned_at) \
                 VALUES (?, ?, 'm1', ?, '[]', '[]', 't')",
            )
            .bind(path.to_str().unwrap())
            .bind(size)
            .bind((pcm.len() / SAMPLE_RATE as usize) as i64)
            .execute(&db.pool)
            .await
            .unwrap()
            .last_insert_rowid();
            sqlx::query(
                "INSERT INTO episodes (show_id, season, episode, file_id) VALUES (?, ?, ?, ?)",
            )
            .bind(show_id)
            .bind(season)
            .bind(episode)
            .bind(file_id)
            .execute(&db.pool)
            .await
            .unwrap();
            file_id
        }

        async fn flags(db: &Db) -> Vec<(i64, i64, i64)> {
            sqlx::query_as(
                "SELECT file_id, other_file_id, show_id FROM episode_duplicate_flags ORDER BY 1, 2",
            )
            .fetch_all(&db.pool)
            .await
            .unwrap()
        }

        async fn count(db: &Db, table: &str) -> i64 {
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {table}")))
                .fetch_one(&db.pool)
                .await
                .unwrap()
        }

        #[tokio::test]
        async fn a_copy_in_another_slot_is_flagged_once_and_nothing_is_removed() {
            let db = Db::connect_memory().await.unwrap();
            let dir = tempfile::tempdir().unwrap();
            let d = dir.path();
            let ffmpeg = stub_ffmpeg(d);
            let scanning = AtomicBool::new(false);

            let bake = seed_show(&db, "Bake Off").await;
            let other_show = seed_show(&db, "Another Show").await;
            let s12e02 = programme(20, 120.0);
            let real = seed_episode(&db, d, bake, 12, 2, &s12e02).await;
            // The mislabelled post: S12E02 again, re-encoded, filed as S05E02.
            let mislabelled = seed_episode(&db, d, bake, 5, 2, &reencode(&s12e02, 0.6, 21)).await;
            seed_episode(&db, d, bake, 5, 3, &programme(22, 120.0)).await;
            let silent =
                seed_episode(&db, d, bake, 5, 4, &vec![0i16; 120 * SAMPLE_RATE as usize]).await;
            let short = seed_episode(&db, d, bake, 0, 1, &programme(23, 30.0)).await;
            // The same recording in ANOTHER show is not this gate's business.
            seed_episode(&db, d, other_show, 1, 1, &s12e02).await;

            let report = run_pass(&db, &ffmpeg, &scanning, NO_WAIT).await;
            assert_eq!(report.candidates, 6);
            assert_eq!(report.fingerprinted, 5, "{report:?}");
            assert_eq!(
                report.failed, 1,
                "the 30 s file has no room for two windows"
            );
            assert_eq!(report.flagged, 1);
            assert_eq!(flags(&db).await, vec![(real, mislabelled, bake)]);

            let rows: Vec<(i64, Option<String>, bool)> = sqlx::query_as(
                "SELECT file_id, error, fp_b IS NULL FROM media_fingerprints \
                 WHERE file_id IN (?, ?) ORDER BY file_id",
            )
            .bind(silent)
            .bind(short)
            .fetch_all(&db.pool)
            .await
            .unwrap();
            assert_eq!(
                rows[0],
                (silent, None, true),
                "silence stored as an empty window"
            );
            assert_eq!(rows[1].0, short);
            assert!(rows[1].1.as_deref().unwrap().contains("too short"));

            // Incremental: nothing new, nothing done, the flag stays.
            let again = run_pass(&db, &ffmpeg, &scanning, NO_WAIT).await;
            assert_eq!(again, PassReport::default());
            assert_eq!(flags(&db).await.len(), 1);

            // Flags only: every file and episode row is still there.
            assert_eq!(
                (
                    count(&db, "media_files").await,
                    count(&db, "episodes").await
                ),
                (6, 6)
            );
            let paths: Vec<(String,)> = sqlx::query_as("SELECT path FROM media_files")
                .fetch_all(&db.pool)
                .await
                .unwrap();
            for (path,) in paths {
                assert!(Path::new(&path).exists(), "{path} was removed");
            }

            // The owner replaces S05E02 with the right episode: the scanner
            // records the new size and mtime, the next pass re-fingerprints
            // only that file and the flag clears.
            let (path,): (String,) = sqlx::query_as("SELECT path FROM media_files WHERE id = ?")
                .bind(mislabelled)
                .fetch_one(&db.pool)
                .await
                .unwrap();
            let size = write_pcm(Path::new(&path), &programme(24, 121.0));
            sqlx::query("UPDATE media_files SET size_bytes = ?, mtime = 'm2', duration_secs = 121 WHERE id = ?")
                .bind(size)
                .bind(mislabelled)
                .execute(&db.pool)
                .await
                .unwrap();
            let fixed = run_pass(&db, &ffmpeg, &scanning, NO_WAIT).await;
            assert_eq!(
                (fixed.candidates, fixed.fingerprinted, fixed.flagged),
                (1, 1, 0)
            );
            assert!(flags(&db).await.is_empty());
        }

        #[tokio::test]
        async fn a_file_resized_since_the_scan_is_left_for_the_scanner() {
            let db = Db::connect_memory().await.unwrap();
            let dir = tempfile::tempdir().unwrap();
            let ffmpeg = stub_ffmpeg(dir.path());
            let show = seed_show(&db, "Show").await;
            let id = seed_episode(&db, dir.path(), show, 1, 1, &programme(30, 120.0)).await;
            sqlx::query("UPDATE media_files SET size_bytes = size_bytes + 1 WHERE id = ?")
                .bind(id)
                .execute(&db.pool)
                .await
                .unwrap();
            let report = run_pass(&db, &ffmpeg, &AtomicBool::new(false), NO_WAIT).await;
            assert_eq!(
                (report.candidates, report.skipped, report.fingerprinted),
                (1, 1, 0)
            );
            assert_eq!(count(&db, "media_fingerprints").await, 0);
        }
    }
}
