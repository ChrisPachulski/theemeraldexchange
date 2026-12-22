//! What the pre-encode feature needs measured in real use: how many plays were
//! served pre-encoded, how long a play waits for its first segment either way,
//! and how often a play was refused `transcoder_busy` — plus the bounded play
//! log the predictor learns client profiles from.
//!
//! The counters are process-lifetime atomics, exposed under `preencode.plays`
//! on `/health` when the feature is on, and every first segment is logged
//! (`first segment served`, with `preencoded` and `ttfs_ms`) so the numbers
//! can also be pulled from the container log.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use serde_json::{Value, json};

use super::types::{PLAY_LOG_FILE_NAME, PlayRecord};

/// Sessions tracked while waiting for their first segment. A session that
/// never fetches one (the client went away) is dropped oldest-first here.
const MAX_PENDING: usize = 256;

#[derive(Default)]
struct Latency {
    count: AtomicU64,
    sum_ms: AtomicU64,
    max_ms: AtomicU64,
}

impl Latency {
    fn record(&self, ms: u64) {
        self.count.fetch_add(1, Ordering::Relaxed);
        self.sum_ms.fetch_add(ms, Ordering::Relaxed);
        self.max_ms.fetch_max(ms, Ordering::Relaxed);
    }

    fn json(&self) -> Value {
        let count = self.count.load(Ordering::Relaxed);
        let sum = self.sum_ms.load(Ordering::Relaxed);
        json!({
            "count": count,
            "avg_ms": if count > 0 { Some(sum / count) } else { None },
            "max_ms": if count > 0 { Some(self.max_ms.load(Ordering::Relaxed)) } else { None },
        })
    }
}

/// Play counters. Always present on the session manager (a handful of atomics);
/// only reported when the feature is on.
#[derive(Default)]
pub struct PlayMetrics {
    live: AtomicU64,
    preencoded: AtomicU64,
    busy: AtomicU64,
    busy_cpu: AtomicU64,
    ttfs_live: Latency,
    ttfs_preencoded: Latency,
    /// session id → (grant arrival, served pre-encoded).
    pending: Mutex<HashMap<String, (Instant, bool)>>,
}

impl PlayMetrics {
    /// A grant produced a session. `requested` is when the grant request
    /// arrived, so the first-segment time includes planning and startup.
    pub fn note_started(&self, session_id: &str, requested: Instant, preencoded: bool) {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        if pending.contains_key(session_id) {
            return; // a duplicate grant coalesced onto a session already counted
        }
        if preencoded {
            self.preencoded.fetch_add(1, Ordering::Relaxed);
        } else {
            self.live.fetch_add(1, Ordering::Relaxed);
        }
        if pending.len() >= MAX_PENDING
            && let Some(oldest) = pending
                .iter()
                .min_by_key(|(_, (at, _))| *at)
                .map(|(id, _)| id.clone())
        {
            pending.remove(&oldest);
        }
        pending.insert(session_id.to_string(), (requested, preencoded));
    }

    /// A grant was refused with `transcoder_busy`.
    pub fn note_busy(&self, cpu_cap: bool) {
        self.busy.fetch_add(1, Ordering::Relaxed);
        if cpu_cap {
            self.busy_cpu.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// A media segment of `session_id` is about to be sent. The first one per
    /// session closes its time-to-first-segment measurement.
    pub fn note_segment(&self, session_id: &str) {
        let entry = {
            let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            if pending.is_empty() {
                return;
            }
            pending.remove(session_id)
        };
        let Some((requested, preencoded)) = entry else {
            return;
        };
        let ms = u64::try_from(requested.elapsed().as_millis()).unwrap_or(u64::MAX);
        if preencoded {
            self.ttfs_preencoded.record(ms);
        } else {
            self.ttfs_live.record(ms);
        }
        tracing::info!(session = %session_id, preencoded, ttfs_ms = ms, "first segment served");
    }

    /// `(live plays, pre-encoded plays, busy refusals)`.
    pub fn counts(&self) -> (u64, u64, u64) {
        (
            self.live.load(Ordering::Relaxed),
            self.preencoded.load(Ordering::Relaxed),
            self.busy.load(Ordering::Relaxed),
        )
    }

    /// The `/health` view.
    pub fn json(&self) -> Value {
        let (live, preencoded, busy) = self.counts();
        let total = live + preencoded;
        json!({
            "live": live,
            "preencoded": preencoded,
            "preencoded_share": if total > 0 { Some(preencoded as f64 / total as f64) } else { None },
            "transcoder_busy": busy,
            "transcoder_busy_cpu_cap": self.busy_cpu.load(Ordering::Relaxed),
            "first_segment_live": self.ttfs_live.json(),
            "first_segment_preencoded": self.ttfs_preencoded.json(),
        })
    }
}

/// One grant as the client sent it, captured before planning consumes it, so
/// a started session can be written to the play log.
pub struct PlayRequest {
    file: crate::routes::GrantFile,
    profile: super::types::CapsProfile,
    media_kind: String,
    media_id: i64,
    start_secs: u64,
}

impl PlayRequest {
    pub fn new(
        file: &crate::routes::GrantFile,
        caps: &media_core::capability::ClientCaps,
        force_transcode: bool,
        media_kind: &str,
        media_id: i64,
        start_secs: u64,
    ) -> Self {
        PlayRequest {
            file: file.clone(),
            profile: super::types::CapsProfile::from_request(caps, force_transcode),
            media_kind: media_kind.to_string(),
            media_id,
            start_secs,
        }
    }

    /// The play-log line for this request, now that its session started.
    pub fn into_record(self, preencoded: bool) -> PlayRecord {
        PlayRecord {
            ts: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
            file_id: self.file.id,
            media_kind: self.media_kind,
            media_id: self.media_id,
            profile_key: self.profile.key(),
            profile: self.profile,
            file: self.file,
            start_secs: self.start_secs,
            preencoded,
        }
    }
}

/// Rewrite the log down to this many of its newest lines once it grows past
/// [`PLAY_LOG_MAX_BYTES`].
const PLAY_LOG_KEEP_LINES: usize = 1000;
/// Size that triggers a trim (a record is 1–3 KB, so a few thousand plays).
const PLAY_LOG_MAX_BYTES: u64 = 4 * 1024 * 1024;
/// The same title, profile and offset again within this many seconds is one
/// play (a retry or a coalesced duplicate grant), not two.
const PLAY_LOG_DEDUP_SECS: u64 = 60;

/// Appender for `plays.jsonl`. Bounded: trimmed to its newest lines when it
/// passes a size cap, so it can never fill the store volume.
pub struct PlayLog {
    path: PathBuf,
    max_bytes: u64,
    keep_lines: usize,
    /// Serializes appends/trims; holds the last record's dedup key.
    last: tokio::sync::Mutex<Option<(String, u64)>>,
}

impl PlayLog {
    pub fn new(store_root: &std::path::Path) -> Self {
        Self::with_limits(store_root, PLAY_LOG_MAX_BYTES, PLAY_LOG_KEEP_LINES)
    }

    pub(crate) fn with_limits(
        store_root: &std::path::Path,
        max_bytes: u64,
        keep_lines: usize,
    ) -> Self {
        PlayLog {
            path: store_root.join(PLAY_LOG_FILE_NAME),
            max_bytes,
            keep_lines,
            last: tokio::sync::Mutex::new(None),
        }
    }

    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    /// Append one record. Best effort: a failure is logged and playback is
    /// unaffected.
    pub async fn append(&self, record: &PlayRecord) {
        use tokio::io::AsyncWriteExt;
        let dedup = format!(
            "{}\u{1}{}\u{1}{}\u{1}{}",
            record.file.path, record.profile_key, record.start_secs, record.preencoded
        );
        let mut last = self.last.lock().await;
        if let Some((key, ts)) = last.as_ref()
            && *key == dedup
            && record.ts.saturating_sub(*ts) < PLAY_LOG_DEDUP_SECS
        {
            return;
        }
        let Ok(mut line) = serde_json::to_vec(record) else {
            return;
        };
        line.push(b'\n');
        let result = async {
            let mut f = tokio::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)
                .await?;
            f.write_all(&line).await?;
            f.flush().await?;
            let len = f.metadata().await?.len();
            drop(f);
            if len > self.max_bytes {
                self.trim().await?;
            }
            Ok::<(), std::io::Error>(())
        }
        .await;
        match result {
            Ok(()) => *last = Some((dedup, record.ts)),
            Err(e) => tracing::warn!(error = %e, "pre-encode play log: append failed"),
        }
    }

    /// Keep the newest lines; replace the file atomically so the predictor
    /// never reads a half-written log.
    async fn trim(&self) -> std::io::Result<()> {
        let text = tokio::fs::read_to_string(&self.path).await?;
        let lines: Vec<&str> = text.lines().collect();
        let keep = &lines[lines.len().saturating_sub(self.keep_lines)..];
        let mut out = keep.join("\n");
        out.push('\n');
        let tmp = self.path.with_extension("jsonl.tmp");
        tokio::fs::write(&tmp, out).await?;
        tokio::fs::rename(&tmp, &self.path).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::preencode::types::CapsProfile;
    use media_core::capability::ClientCaps;

    fn record(path: &str, ts: u64) -> PlayRecord {
        let profile = CapsProfile::from_request(&ClientCaps::default(), false);
        PlayRecord {
            ts,
            file_id: Some(1),
            media_kind: "movie".into(),
            media_id: 9,
            file: crate::routes::GrantFile {
                path: path.into(),
                ..Default::default()
            },
            profile_key: profile.key(),
            profile,
            start_secs: 0,
            preencoded: false,
        }
    }

    #[tokio::test]
    async fn play_log_appends_jsonl_dedups_retries_and_stays_bounded() {
        let tmp = tempfile::tempdir().unwrap();
        let log = PlayLog::with_limits(tmp.path(), 2_000, 3);
        log.append(&record("/m/a.mkv", 100)).await;
        // A retry of the same play a few seconds later is not a second play.
        log.append(&record("/m/a.mkv", 105)).await;
        log.append(&record("/m/b.mkv", 110)).await;
        let text = std::fs::read_to_string(log.path()).unwrap();
        let lines: Vec<PlayRecord> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].file.path, "/m/a.mkv");
        assert_eq!(lines[1].file.path, "/m/b.mkv");
        // No member identifier is recorded.
        assert!(!text.contains("\"sub\"") && !text.contains("owner"));

        // Past the size cap the log is cut back to its newest lines.
        for i in 0..40u64 {
            log.append(&record(&format!("/m/{i}.mkv"), 200 + i)).await;
        }
        let text = std::fs::read_to_string(log.path()).unwrap();
        let n = text.lines().count();
        assert!(n <= 3 + 10, "bounded, got {n} lines");
        assert!(text.len() as u64 <= 2_000 + 1_000);
        let last: PlayRecord = serde_json::from_str(text.lines().last().unwrap()).unwrap();
        assert_eq!(last.file.path, "/m/39.mkv");
    }

    #[test]
    fn metrics_count_plays_once_and_time_the_first_segment_only() {
        let m = PlayMetrics::default();
        let t0 = Instant::now();
        m.note_started("a", t0, false);
        m.note_started("a", t0, false); // coalesced duplicate grant
        m.note_started("b", t0, true);
        m.note_busy(true);
        m.note_busy(false);
        assert_eq!(m.counts(), (1, 1, 2));
        m.note_segment("a");
        m.note_segment("a");
        m.note_segment("b");
        m.note_segment("unknown");
        let j = m.json();
        assert_eq!(j["first_segment_live"]["count"], 1);
        assert_eq!(j["first_segment_preencoded"]["count"], 1);
        assert_eq!(j["transcoder_busy"], 2);
        assert_eq!(j["transcoder_busy_cpu_cap"], 1);
        assert_eq!(j["preencoded_share"], 0.5);
    }
}
