//! Ad break detection for DVR recordings.
//!
//! After a recording finishes, one niced ffmpeg pass (`signal`) turns the file
//! into compact features; `breaks` finds the ad breaks in them, with the
//! channel logo (`logo`) and repeated audio (`audiofp`) as evidence; one
//! marker per break is stored in `recording_markers` and served by
//! `GET /api/dvr/recordings/{id}/markers` so the player can offer Skip.
//! Marks only: the recording file is opened for reading and never changed.
//!
//! Cost control (the NAS has six threads and also runs Plex): one recording
//! at a time, the ffmpeg child at nice 19 with two decode threads, stopped
//! (SIGSTOP) while a recording or live stream runs, a wall-clock limit, and
//! `AD_DETECT=0` turns it off. Nothing but features is held in memory.
//!
//! When it runs: on a recording reaching `completed`, and at boot for every
//! completed recording with no `recording_ad_state` row at the current
//! `breaks::RULE_VERSION` (a failed analysis leaves an `error` row and is not
//! retried until the rules change).
//!
//! `ad-eval` (src/bin/ad_eval.rs) runs the same `analyse` on files and
//! scores it, and Comskip, against hand-labelled breaks.

pub mod audiofp;
pub mod breaks;
pub mod eval;
pub mod logo;
pub mod signal;

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path as UrlPath, State};
use axum::http::StatusCode;
use axum::routing::{delete, get};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::SqlitePool;
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use crate::api::{ApiResult, AppState, Claims, bad, db, error, js_number, json_ok, require_admin};
use crate::xtream::iso;
use audiofp::{Library, Print};
use breaks::{Detection, Params, RULE_VERSION};
use signal::{DecodeOpts, DecodeStats};

/// A recording shorter than this has no room for a break.
const MIN_RECORDING_SECS: f64 = 120.0;
/// Library prints matched against (the most recently heard) and kept.
const LIBRARY_MATCH_PRINTS: i64 = 1500;
const LIBRARY_KEEP_PRINTS: i64 = 6000;
/// How often the worker looks for finished recordings without being told.
const POLL_EVERY: Duration = Duration::from_secs(300);
/// How often the worker checks whether the box is busy.
const BUSY_POLL: Duration = Duration::from_secs(2);
/// The marker types the table takes.
const MARKER_TYPES: [&str; 4] = ["ad", "intro", "credits", "recap"];

/// What one analysis found.
#[derive(Debug)]
pub struct Analysis {
    pub detection: Detection,
    pub stats: DecodeStats,
    pub duration_secs: f64,
    /// Fingerprints of the spots in the accepted breaks that the library
    /// does not hold yet.
    pub new_prints: Vec<(f64, Print)>,
    /// Indexes into the library of the prints heard in this recording.
    pub matched_prints: Vec<usize>,
    /// Heap held by the features, bytes.
    pub feature_bytes: usize,
    /// What the breaks were assembled from (None for a recording too short
    /// to look at); `ad-eval --trace` writes it out.
    pub timeline: Option<breaks::Timeline>,
}

/// Decode `path` and find its ad breaks. Blocks for the whole decode.
pub fn analyse(
    path: &Path,
    opts: &DecodeOpts,
    library: &Library,
    recording_id: &str,
    params: &Params,
) -> Result<Analysis, String> {
    let (features, stats) = signal::analyse_file(path, opts)?;
    let duration_secs = features.duration_secs();
    if features.luma_mean.is_empty() || features.level_db.is_empty() {
        return Err("no picture or no sound decoded".into());
    }
    let feature_bytes = features.heap_bytes();
    if duration_secs < MIN_RECORDING_SECS {
        return Ok(Analysis {
            detection: Detection {
                quiet_reason: Some("too short"),
                ..Detection::default()
            },
            stats,
            duration_secs,
            new_prints: Vec::new(),
            matched_prints: Vec::new(),
            feature_bytes,
            timeline: None,
        });
    }
    let (timeline, matched_prints) =
        breaks::Timeline::from_features(&features, library, recording_id);
    let detection = breaks::assemble(&timeline, params);
    let lib_hit = &timeline.lib_repeat;
    let mut new_prints = Vec::new();
    for b in &detection.breaks {
        let mut at = vec![b.start_secs];
        at.extend(&b.inner);
        at.push(b.end_secs);
        for w in at.windows(2) {
            // Already known: hearing it again is counted, not stored twice.
            if audiofp::share(lib_hit, w[0], w[1]) >= 0.7 {
                continue;
            }
            let print =
                audiofp::print_of(&features.words, &features.word_ok, w[0], w[1], recording_id);
            if let Some(p) = print {
                new_prints.push((w[0], p));
            }
        }
    }
    Ok(Analysis {
        detection,
        stats,
        duration_secs,
        new_prints,
        matched_prints,
        feature_bytes,
        timeline: Some(timeline),
    })
}

// ---- store ---------------------------------------------------------------------------

/// The oldest completed recording not analysed at the current rule version:
/// (id, file path, channel).
pub async fn next_pending(pool: &SqlitePool) -> sqlx::Result<Option<(String, String, i64)>> {
    sqlx::query_as(
        "SELECT r.id, r.file_path, r.channel_stream_id
           FROM dvr_recordings r
           LEFT JOIN recording_ad_state s ON s.recording_id = r.id
          WHERE r.status = 'completed' AND r.file_path IS NOT NULL
            AND (s.recording_id IS NULL OR s.rule_version < ?)
          ORDER BY r.stop_utc, r.id LIMIT 1",
    )
    .bind(RULE_VERSION)
    .fetch_optional(pool)
    .await
}

/// The prints to match a recording against: the most recently heard ones
/// from other recordings.
pub async fn load_library(pool: &SqlitePool, recording_id: &str) -> sqlx::Result<Library> {
    let rows: Vec<(i64, String, Vec<u8>)> = sqlx::query_as(
        "SELECT id, recording_id, words FROM ad_audio_prints
          WHERE recording_id <> ? ORDER BY last_seen DESC, id DESC LIMIT ?",
    )
    .bind(recording_id)
    .bind(LIBRARY_MATCH_PRINTS)
    .fetch_all(pool)
    .await?;
    Ok(Library::new(
        rows.into_iter()
            .map(|(id, recording_id, blob)| Print {
                id,
                recording_id,
                words: audiofp::from_blob(&blob),
            })
            .collect(),
    ))
}

fn ms(secs: f64) -> i64 {
    (secs * 1000.0).round() as i64
}

/// Write one analysis: the detected markers replace the recording's earlier
/// detected ones (manual rows, and stretches an admin removed, are left
/// alone and win over a detected marker that overlaps them), the state row,
/// and the library's new prints and sightings. A recording deleted meanwhile
/// is a no-op.
pub async fn save(
    pool: &SqlitePool,
    recording_id: &str,
    channel: i64,
    outcome: &Result<Analysis, String>,
    library: &Library,
    now: DateTime<Utc>,
) -> sqlx::Result<()> {
    let now = iso(now);
    let mut tx = pool.begin().await?;
    let exists: Option<i64> = sqlx::query_scalar("SELECT 1 FROM dvr_recordings WHERE id = ?")
        .bind(recording_id)
        .fetch_optional(&mut *tx)
        .await?;
    if exists.is_none() {
        return Ok(());
    }
    sqlx::query("DELETE FROM recording_markers WHERE recording_id = ? AND source = 'detected'")
        .bind(recording_id)
        .execute(&mut *tx)
        .await?;
    let mut written = 0i64;
    if let Ok(a) = outcome {
        let manual: Vec<(i64, i64)> = sqlx::query_as(
            "SELECT start_ms, end_ms FROM recording_markers
              WHERE recording_id = ? AND marker_type = 'ad' AND source <> 'detected'",
        )
        .bind(recording_id)
        .fetch_all(&mut *tx)
        .await?;
        for b in &a.detection.breaks {
            let (start, end) = (ms(b.start_secs), ms(b.end_secs));
            if manual.iter().any(|&(s, e)| s < end && start < e) {
                continue;
            }
            sqlx::query(
                "INSERT INTO recording_markers
                   (recording_id, marker_type, start_ms, end_ms, confidence, source, rule_version, updated_at)
                 VALUES (?, 'ad', ?, ?, ?, 'detected', ?, ?)",
            )
            .bind(recording_id)
            .bind(start)
            .bind(end)
            .bind(b.confidence)
            .bind(RULE_VERSION)
            .bind(&now)
            .execute(&mut *tx)
            .await?;
            written += 1;
        }
    }
    let (status, reason, duration, cpu, wall, detail) = match outcome {
        Ok(a) => (
            if written > 0 { "done" } else { "quiet" },
            if written > 0 {
                None
            } else {
                Some(
                    a.detection
                        .quiet_reason
                        .unwrap_or("a manual marker covers every break")
                        .to_string(),
                )
            },
            Some(ms(a.duration_secs)),
            Some(a.stats.cpu_secs),
            Some(a.stats.wall_secs),
            serde_json::to_string(&a.detection).ok(),
        ),
        Err(e) => (
            "error",
            Some(e.chars().take(500).collect()),
            None,
            None,
            None,
            None,
        ),
    };
    sqlx::query(
        "INSERT INTO recording_ad_state
           (recording_id, status, reason, rule_version, markers, duration_ms, cpu_secs, wall_secs, detail, analysed_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT(recording_id) DO UPDATE SET
           status = excluded.status, reason = excluded.reason, rule_version = excluded.rule_version,
           markers = excluded.markers, duration_ms = excluded.duration_ms, cpu_secs = excluded.cpu_secs,
           wall_secs = excluded.wall_secs, detail = excluded.detail, analysed_at = excluded.analysed_at",
    )
    .bind(recording_id)
    .bind(status)
    .bind(reason)
    .bind(RULE_VERSION)
    .bind(written)
    .bind(duration)
    .bind(cpu)
    .bind(wall)
    .bind(detail)
    .bind(&now)
    .execute(&mut *tx)
    .await?;

    // The library: this recording's earlier prints go, its new ones come,
    // and every print heard again is counted.
    sqlx::query("DELETE FROM ad_audio_prints WHERE recording_id = ?")
        .bind(recording_id)
        .execute(&mut *tx)
        .await?;
    if let Ok(a) = outcome {
        for (start, print) in &a.new_prints {
            sqlx::query(
                "INSERT INTO ad_audio_prints
                   (recording_id, channel_stream_id, start_ms, duration_ms, words, first_seen, last_seen)
                 VALUES (?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(recording_id)
            .bind(channel)
            .bind(ms(*start))
            .bind(ms(print.words.len() as f64 * signal::HK_HOP_SECS))
            .bind(audiofp::to_blob(&print.words))
            .bind(&now)
            .bind(&now)
            .execute(&mut *tx)
            .await?;
        }
        for &i in &a.matched_prints {
            sqlx::query(
                "UPDATE ad_audio_prints SET seen_count = seen_count + 1, last_seen = ? WHERE id = ?",
            )
            .bind(&now)
            .bind(library.prints()[i].id)
            .execute(&mut *tx)
            .await?;
        }
        sqlx::query(
            "DELETE FROM ad_audio_prints WHERE id NOT IN
               (SELECT id FROM ad_audio_prints ORDER BY last_seen DESC, id DESC LIMIT ?)",
        )
        .bind(LIBRARY_KEEP_PRINTS)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await
}

// ---- worker --------------------------------------------------------------------------

/// The running detector: abort it with `stop`.
pub struct Worker {
    task: JoinHandle<()>,
    cancel: Arc<AtomicBool>,
}

impl Worker {
    /// Kill the decode in flight (its recording has no state row yet, so the
    /// next boot analyses it) and end the worker.
    pub async fn stop(self) {
        self.cancel.store(true, Ordering::Relaxed);
        self.task.abort();
        // The decode thread polls the flag every 100 ms.
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

struct Job {
    pool: SqlitePool,
    ffmpeg: String,
    timeout: Duration,
    params: Params,
    /// True while a recording, a live stream or a feed check runs.
    busy: Arc<dyn Fn() -> bool + Send + Sync>,
    cancel: Arc<AtomicBool>,
}

impl Job {
    /// Analyse one recording and store the outcome. False when the decode
    /// was cancelled (nothing stored).
    async fn run_one(&self, id: &str, file: &str, channel: i64) -> sqlx::Result<bool> {
        let library = Arc::new(load_library(&self.pool, id).await?);
        let mut opts = DecodeOpts::new(&self.ffmpeg, self.timeout);
        opts.cancel = self.cancel.clone();
        // Keep the child stopped while the box is busy.
        let (pause, busy) = (opts.pause.clone(), self.busy.clone());
        pause.store(busy(), Ordering::Relaxed);
        let watcher = tokio::spawn(async move {
            loop {
                tokio::time::sleep(BUSY_POLL).await;
                pause.store(busy(), Ordering::Relaxed);
            }
        });
        let (path, rec, params, lib) = (
            std::path::PathBuf::from(file),
            id.to_string(),
            self.params.clone(),
            library.clone(),
        );
        let outcome = tokio::task::spawn_blocking(move || {
            if !path.is_file() {
                return Err("recording file is missing".to_string());
            }
            analyse(&path, &opts, &lib, &rec, &params)
        })
        .await
        .unwrap_or_else(|e| Err(format!("analysis task failed: {e}")));
        watcher.abort();
        if self.cancel.load(Ordering::Relaxed) {
            return Ok(false);
        }
        match &outcome {
            Ok(a) => tracing::info!(
                recording_id = id,
                breaks = a.detection.breaks.len(),
                rejected = a.detection.rejected.len(),
                quiet = a.detection.quiet_reason,
                recorded_secs = a.duration_secs as u64,
                cpu_secs = a.stats.cpu_secs as u64,
                wall_secs = a.stats.wall_secs as u64,
                "ad detection finished"
            ),
            Err(e) => tracing::warn!(recording_id = id, error = e, "ad detection failed"),
        }
        save(&self.pool, id, channel, &outcome, &library, Utc::now()).await?;
        Ok(true)
    }

    async fn drain(&self) -> sqlx::Result<()> {
        while let Some((id, file, channel)) = next_pending(&self.pool).await? {
            // Start nothing while the box is busy.
            while (self.busy)() {
                tokio::time::sleep(BUSY_POLL).await;
            }
            if !self.run_one(&id, &file, channel).await? {
                break;
            }
        }
        Ok(())
    }
}

/// Start the detector: the boot catch-up now, then on every finished
/// recording (`wake`) and every five minutes. One recording at a time.
pub fn spawn_worker(
    pool: SqlitePool,
    ffmpeg: String,
    timeout: Duration,
    params: Params,
    busy: Arc<dyn Fn() -> bool + Send + Sync>,
    wake: Arc<Notify>,
) -> Worker {
    let cancel = Arc::new(AtomicBool::new(false));
    let job = Job {
        pool,
        ffmpeg,
        timeout,
        params,
        busy,
        cancel: cancel.clone(),
    };
    let task = tokio::spawn(async move {
        loop {
            if let Err(e) = job.drain().await {
                tracing::error!(error = %e, "ad detection pass failed");
            }
            tokio::select! {
                _ = wake.notified() => {}
                _ = tokio::time::sleep(POLL_EVERY) => {}
            }
        }
    });
    Worker { task, cancel }
}

/// The detector for this service, or None when DVR is off or `AD_DETECT=0`.
pub fn spawn(state: &AppState) -> Option<Worker> {
    let recorder = state.dvr.clone()?;
    if !state.config.ad_detect {
        tracing::info!("ad detection off (AD_DETECT=0)");
        return None;
    }
    let remux = state.streams.live.remux.clone();
    let wake = recorder.finished();
    let busy = {
        use crate::dvr::Recorder;
        // Recordings and raw live streams hold tracker live slots; remux
        // sessions and feed-check captures are the remux's own count.
        Arc::new(move || !recorder.running().is_empty() || remux.live_upstream_count() > 0)
    };
    Some(spawn_worker(
        state.pool.clone(),
        state.config.iptv_ffmpeg_bin.clone(),
        Duration::from_secs(state.config.ad_detect_timeout_secs),
        Params {
            min_confidence: state.config.ad_detect_min_confidence,
            ..Params::default()
        },
        busy,
        wake,
    ))
}

// ---- routes --------------------------------------------------------------------------

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/dvr/recordings/{id}/markers",
            get(get_markers).put(put_marker),
        )
        .route(
            "/api/dvr/recordings/{id}/markers/{marker_id}",
            delete(delete_marker),
        )
}

#[derive(sqlx::FromRow)]
struct MarkerRow {
    id: i64,
    marker_type: String,
    start_ms: i64,
    end_ms: i64,
    confidence: f64,
    source: String,
    updated_at: String,
}

impl MarkerRow {
    /// The item shape of media-core's `/api/media/markers`, plus the
    /// millisecond times, the confidence and the row id.
    fn json(&self) -> Value {
        let secs = |ms: i64| (ms as f64 / 1000.0).round() as i64;
        json!({
            "id": self.id,
            "marker_type": self.marker_type,
            "start_secs": secs(self.start_ms),
            "end_secs": secs(self.end_ms),
            "start_ms": self.start_ms,
            "end_ms": self.end_ms,
            "source": self.source,
            "confidence": self.confidence,
            "updated_at": self.updated_at,
        })
    }
}

async fn recording_exists(pool: &SqlitePool, id: &str) -> Result<(), crate::api::ApiError> {
    crate::dvr::get_recording(pool, id)
        .await
        .map_err(db)?
        .map(|_| ())
        .ok_or_else(|| error(StatusCode::NOT_FOUND, "not_found"))
}

/// The markers of one recording, in order. Readable by any member (the
/// gateway keeps the live-section gates, as for the recording itself).
/// `analysis` is null until the recording was analysed.
async fn get_markers(State(s): State<AppState>, UrlPath(id): UrlPath<String>) -> ApiResult {
    recording_exists(&s.pool, &id).await?;
    let rows: Vec<MarkerRow> = sqlx::query_as(
        "SELECT id, marker_type, start_ms, end_ms, confidence, source, updated_at
           FROM recording_markers WHERE recording_id = ? AND suppressed = 0
          ORDER BY start_ms, id",
    )
    .bind(&id)
    .fetch_all(&s.pool)
    .await
    .map_err(db)?;
    let state: Option<(String, Option<String>, i64, String)> = sqlx::query_as(
        "SELECT status, reason, rule_version, analysed_at FROM recording_ad_state WHERE recording_id = ?",
    )
    .bind(&id)
    .fetch_optional(&s.pool)
    .await
    .map_err(db)?;
    let items: Vec<Value> = rows.iter().map(MarkerRow::json).collect();
    Ok(json_ok(&json!({
        "items": items,
        "analysis": state.map(|(status, reason, rule_version, analysed_at)| json!({
            "status": status,
            "reason": reason,
            "rule_version": rule_version,
            "analysed_at": analysed_at,
        })),
    })))
}

/// Milliseconds from `<name>_ms`, or `<name>_secs` (fractions allowed).
fn body_ms(body: &Value, name: &str) -> Option<i64> {
    let ms = match body.get(format!("{name}_ms")) {
        Some(v) if !v.is_null() => js_number(v),
        _ => js_number(body.get(format!("{name}_secs"))?) * 1000.0,
    };
    (ms.is_finite() && (0.0..=1e12).contains(&ms)).then_some(ms.round() as i64)
}

/// Add a manual marker, or with `id` correct an existing one (which becomes
/// manual). Admin. The detector never touches a manual row.
async fn put_marker(
    State(s): State<AppState>,
    claims: Claims,
    UrlPath(id): UrlPath<String>,
    body: Bytes,
) -> ApiResult {
    require_admin(&s, &claims)?;
    if let Err(r) = s.dvr_limit.check(&crate::api::limit_key(&claims)) {
        return Ok(r);
    }
    let body: Value = serde_json::from_slice(&body).map_err(|_| bad("invalid_json"))?;
    let marker_type = match body.get("marker_type") {
        None | Some(Value::Null) => "ad",
        Some(Value::String(t)) if MARKER_TYPES.contains(&t.as_str()) => t.as_str(),
        _ => return Err(bad("invalid_marker_type")),
    };
    let (Some(start), Some(end)) = (body_ms(&body, "start"), body_ms(&body, "end")) else {
        return Err(bad("invalid_range"));
    };
    if end <= start {
        return Err(bad("invalid_range"));
    }
    recording_exists(&s.pool, &id).await?;
    let now = iso(Utc::now());
    let marker_id = match body.get("id").filter(|v| !v.is_null()) {
        Some(v) => {
            let marker_id = v.as_i64().ok_or_else(|| bad("invalid_id"))?;
            let done = sqlx::query(
                "UPDATE recording_markers
                    SET marker_type = ?, start_ms = ?, end_ms = ?, confidence = 1.0,
                        source = 'manual', suppressed = 0, updated_at = ?
                  WHERE id = ? AND recording_id = ?",
            )
            .bind(marker_type)
            .bind(start)
            .bind(end)
            .bind(&now)
            .bind(marker_id)
            .bind(&id)
            .execute(&s.pool)
            .await
            .map_err(db)?;
            if done.rows_affected() == 0 {
                return Err(error(StatusCode::NOT_FOUND, "not_found"));
            }
            marker_id
        }
        None => sqlx::query(
            "INSERT INTO recording_markers
               (recording_id, marker_type, start_ms, end_ms, confidence, source, updated_at)
             VALUES (?, ?, ?, ?, 1.0, 'manual', ?)",
        )
        .bind(&id)
        .bind(marker_type)
        .bind(start)
        .bind(end)
        .bind(&now)
        .execute(&s.pool)
        .await
        .map_err(db)?
        .last_insert_rowid(),
    };
    let row: MarkerRow = sqlx::query_as(
        "SELECT id, marker_type, start_ms, end_ms, confidence, source, updated_at
           FROM recording_markers WHERE id = ?",
    )
    .bind(marker_id)
    .fetch_one(&s.pool)
    .await
    .map_err(db)?;
    Ok(json_ok(&json!({ "ok": true, "item": row.json() })))
}

/// Remove a marker. Admin. A manual one is deleted; a detected one becomes a
/// hidden manual row, so a later analysis does not mark that stretch again.
async fn delete_marker(
    State(s): State<AppState>,
    claims: Claims,
    UrlPath((id, marker_id)): UrlPath<(String, i64)>,
) -> ApiResult {
    require_admin(&s, &claims)?;
    if let Err(r) = s.dvr_limit.check(&crate::api::limit_key(&claims)) {
        return Ok(r);
    }
    let source: Option<String> = sqlx::query_scalar(
        "SELECT source FROM recording_markers WHERE id = ? AND recording_id = ? AND suppressed = 0",
    )
    .bind(marker_id)
    .bind(&id)
    .fetch_optional(&s.pool)
    .await
    .map_err(db)?;
    let sql = match source.as_deref() {
        None => return Err(error(StatusCode::NOT_FOUND, "not_found")),
        Some("detected") => {
            "UPDATE recording_markers SET source = 'manual', suppressed = 1, updated_at = ?2 WHERE id = ?1"
        }
        Some(_) => "DELETE FROM recording_markers WHERE id = ?1 AND ?2 IS NOT NULL",
    };
    sqlx::query(sql)
        .bind(marker_id)
        .bind(iso(Utc::now()))
        .execute(&s.pool)
        .await
        .map_err(db)?;
    Ok(json_ok(&json!({ "ok": true, "deleted": 1 })))
}

#[cfg(test)]
mod tests;
