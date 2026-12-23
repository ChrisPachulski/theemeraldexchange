//! The ffmpeg recorder: one supervisor task per recording that keeps a capture
//! running for the whole window.
//!
//! Each ffmpeg attempt writes a new numbered part in `<DVR_DIR>/<id>/` (see
//! `journal`), so a resume after a crash, a deploy or a network fault adds a
//! part and never touches what is already on disk. While the window is open
//! the supervisor treats every ffmpeg exit, clean or not, as a lost
//! connection: it journals the end of the part and dials again with a short
//! backoff. A part that stops growing (an upstream that stalled without
//! closing) is killed and redialled the same way; ffmpeg's own `-rw_timeout`
//! usually gets there first.
//!
//! The capture does not outlive the service. Its provider socket runs through
//! the in-process SSRF egress proxy (`egress.rs`), which closes with the
//! service, and in the container the service is PID 1, so a detached ffmpeg
//! would hold a dead socket. What bounds the loss instead: the scheduler's
//! first tick at boot resumes every open window into a new part.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use sqlx::SqlitePool;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::journal::{self, Event, Journal};
use super::{
    PARTIAL_TOLERANCE_SECS, Recorder, Recording, build_record_args, get_recording, live_url,
};
use crate::concurrency::{Acquire, Kind, Tracker};
use crate::config::Config;
use crate::remux::Remux;
use crate::streams::Streams;
use crate::tuner::{self, Lease, Purpose};
use crate::xtream::{Creds, iso};

pub(crate) type Clock = Box<dyn Fn() -> DateTime<Utc> + Send + Sync>;

/// The supervisor's timings. Production values in `Default`; tests shorten
/// them.
#[derive(Clone, Debug)]
pub(crate) struct Tuning {
    /// SIGTERM, then SIGKILL after this if ffmpeg is still running.
    pub kill_grace: Duration,
    /// How often a part's size is looked at.
    pub watch_every: Duration,
    /// A part that had data and has not grown for this long is stalled.
    pub stall_after: Duration,
    /// A part with no byte at all this long after its spawn is stalled
    /// (ffmpeg probes the input before it writes).
    pub first_byte_after: Duration,
    /// First retry delay after a failed attempt; doubles up to `backoff_max`.
    /// The first reconnect after a part that ran is immediate.
    pub backoff: Duration,
    pub backoff_max: Duration,
    /// A part that lived this long was a working connection: the backoff
    /// starts over.
    pub steady_after: Duration,
    /// How often the growing part is fsync'd, bounding what a power cut can
    /// take from the page cache.
    pub fsync_every: Duration,
}

impl Default for Tuning {
    fn default() -> Self {
        Tuning {
            kill_grace: Duration::from_secs(5),
            watch_every: Duration::from_millis(250),
            stall_after: Duration::from_secs(6),
            first_byte_after: Duration::from_secs(20),
            backoff: Duration::from_millis(250),
            backoff_max: Duration::from_secs(5),
            steady_after: Duration::from_secs(10),
            fsync_every: Duration::from_secs(5),
        }
    }
}

/// A recording handed a running capture starts at least this far back in the
/// shared file, whatever its padding: far enough to open on a keyframe before
/// its programme starts, and to overlap the tail of the one before it, so no
/// picture falls between the two files.
const HANDOVER_PREROLL_MS: i64 = 2_000;

/// A rule builder previews as its fields change: one a second, sustained.
const PREVIEWS_PER_MINUTE: u32 = 60;

/// The tracker session a recording holds while it dials the provider.
pub(crate) fn record_session_id(id: &str) -> String {
    format!("record:{id}")
}

fn signal_name(sig: i32) -> String {
    match sig {
        libc::SIGTERM => "SIGTERM".into(),
        libc::SIGKILL => "SIGKILL".into(),
        libc::SIGINT => "SIGINT".into(),
        n => n.to_string(),
    }
}

#[derive(Clone)]
struct Ctl {
    /// Stop capturing.
    term: CancellationToken,
    /// Cancelled once the supervisor is gone and the outcome is written.
    done: CancellationToken,
    /// The window's end (ms): where reconnecting stops.
    until: Arc<AtomicI64>,
    /// The scheduler closed the window: the stop is the end of the recording,
    /// not an interruption.
    closed: Arc<AtomicBool>,
    /// A request to hand the running capture to the next recording.
    handover: Arc<Mutex<Option<Handover>>>,
    pass: Arc<tokio::sync::Notify>,
}

/// "Give your capture to `to`": see [`FfmpegRecorder::pass`].
struct Handover {
    to: Recording,
    until_ms: i64,
    /// The new recording's directory, or None when it could not be done.
    reply: tokio::sync::oneshot::Sender<Option<String>>,
}

/// One running ffmpeg attempt and what the supervisor knows of its part.
struct Live {
    child: tokio::process::Child,
    part: u32,
    path: PathBuf,
    spawned: Instant,
    size: u64,
    grew_at: Instant,
    synced_at: Instant,
    /// Wall clock (ms) of the last growth.
    last_wall: i64,
    had_data: bool,
    /// (wall ms, file size) at each look that saw growth.
    samples: Vec<(i64, u64)>,
}

impl Live {
    fn new(child: tokio::process::Child, part: u32, path: PathBuf, now_ms: i64) -> Live {
        let now = Instant::now();
        Live {
            child,
            part,
            path,
            spawned: now,
            size: 0,
            grew_at: now,
            synced_at: now,
            last_wall: now_ms,
            had_data: false,
            samples: Vec::new(),
        }
    }
}

struct Shared {
    pool: SqlitePool,
    dir: PathBuf,
    ffmpeg: PathBuf,
    creds: Result<Creds, String>,
    cap: usize,
    tracker: Arc<Tracker>,
    remux: Remux,
    /// Upstream URLs and the tuner pool.
    streams: Arc<Streams>,
    config: Arc<Config>,
    /// Source group -> tuner device id, refreshed by [`Recorder::refresh`].
    groups: Mutex<HashMap<String, String>>,
    now: Clock,
    tuning: Tuning,
    children: Mutex<HashMap<String, Ctl>>,
    /// Recordings waiting for a free connection, so the wait is logged once
    /// and not on every (per-second) tick.
    deferred: Mutex<HashSet<String>>,
    wake: Arc<tokio::sync::Notify>,
    /// Rule previews: reads that scan the guide, so they have a budget of
    /// their own, apart from the one changes share.
    preview_limit: media_core::rate_limit::RateLimiter,
    /// Tests only: stop and redial instead of handing a capture over, to
    /// measure what the handover saves.
    no_handover: AtomicBool,
}

/// Runs one supervised capture per recording. Cheap to clone; clones share
/// the captures.
#[derive(Clone)]
pub struct FfmpegRecorder(Arc<Shared>);

/// Where a capture's bytes come from: THE seam between the recorder and its
/// upstream. Today it is a URL ffmpeg dials through the egress proxy (an
/// Xtream live URL, or a tuner's `/auto/v<n>` with the tuner held by `lease`).
/// When the in-process hub offers a Record reader for a tuner channel, this
/// is the type that gains a variant for it and [`FfmpegRecorder::spawn_part`]
/// the one place that turns it into ffmpeg's input (a pipe instead of a URL);
/// nothing else in the recorder knows where bytes come from.
struct Feed {
    url: String,
    /// The tuner this capture holds for its whole window, reconnects
    /// included. Dropped (freeing the tuner) when the supervisor ends.
    _lease: Option<Lease>,
}

/// How one ffmpeg attempt ended.
struct PartEnd {
    /// For the journal: `stop`, `stall`, or the exit.
    reason: String,
    /// The exit itself, for the error of a recording that captured nothing.
    exit: String,
    had_data: bool,
    lived: Duration,
}

impl FfmpegRecorder {
    pub fn new(pool: SqlitePool, config: Arc<Config>, streams: Arc<Streams>) -> Self {
        Self::with_clock(pool, config, streams, Box::new(Utc::now), Tuning::default())
    }

    pub(crate) fn with_clock(
        pool: SqlitePool,
        config: Arc<Config>,
        streams: Arc<Streams>,
        now: Clock,
        tuning: Tuning,
    ) -> Self {
        FfmpegRecorder(Arc::new(Shared {
            pool,
            dir: PathBuf::from(&config.dvr_dir),
            ffmpeg: PathBuf::from(&config.iptv_ffmpeg_bin),
            creds: Creds::from_config(&config),
            cap: config.iptv_max_upstream_connections as usize,
            tracker: streams.tracker.clone(),
            remux: streams.live.remux.clone(),
            streams,
            config,
            groups: Mutex::default(),
            now,
            tuning,
            children: Mutex::default(),
            deferred: Mutex::default(),
            wake: Arc::default(),
            preview_limit: media_core::rate_limit::RateLimiter::new(
                PREVIEWS_PER_MINUTE,
                PREVIEWS_PER_MINUTE,
                Duration::from_secs(60),
            ),
            no_handover: AtomicBool::new(false),
        }))
    }

    /// The recording's directory of parts (what `file_path` stores).
    pub fn file_path_for(&self, id: &str) -> PathBuf {
        self.0.dir.join(id)
    }

    pub fn dvr_dir(&self) -> &Path {
        &self.0.dir
    }

    #[cfg(all(test, feature = "requires-ffmpeg"))]
    pub(crate) fn without_handover(&self) {
        self.0.no_handover.store(true, Ordering::Relaxed);
    }

    /// The rule-preview rate limit (per caller).
    pub(crate) fn preview_limit(&self) -> &media_core::rate_limit::RateLimiter {
        &self.0.preview_limit
    }

    /// Have the scheduler tick now: the schedule changed.
    pub fn wake(&self) {
        self.0.wake.notify_one();
    }

    /// Provider connections in use: tracker live/remux reservations or the
    /// remux's own count, whichever is higher.
    fn upstream_in_use(&self) -> usize {
        let reserved = self
            .0
            .tracker
            .list()
            .iter()
            .filter(|s| matches!(s.kind, Kind::Live | Kind::Remux))
            // A tuner session holds a tuner, not a provider connection.
            .filter(|s| !tuner::is_tuner_stream(&s.resource_id))
            .count();
        reserved.max(self.0.remux.live_upstream_count())
    }

    fn now_ms(&self) -> i64 {
        (self.0.now)().timestamp_millis()
    }

    /// SIGTERM every capture and wait (bounded) for their exits. A window
    /// still open stays `recording`, so the next boot resumes it into a new
    /// part.
    pub async fn stop_all(&self, grace: Duration) {
        let all: Vec<Ctl> = self.0.children.lock().unwrap().values().cloned().collect();
        for c in &all {
            c.term.cancel();
        }
        let deadline = Instant::now() + grace;
        for c in all {
            let _ = tokio::time::timeout_at(deadline, c.done.cancelled()).await;
        }
    }

    fn log(&self, id: &str, event: Event) {
        let r = Journal::open(&self.file_path_for(id)).and_then(|mut j| j.append(&event));
        if let Err(e) = r {
            // The capture goes on: the parts are the recording, the journal
            // only its timing.
            tracing::warn!(recording_id = id, error = %e, "dvr journal write failed");
        }
    }

    /// Spawn ffmpeg on the next part number. The part is a new file every
    /// time; ffmpeg is told never to overwrite as a second guard.
    fn spawn_part(
        &self,
        rec: &Recording,
        until_ms: i64,
        feed: &Feed,
    ) -> Result<(tokio::process::Child, u32, PathBuf), String> {
        let sh = &self.0;
        let proxy = sh.remux.proxy_args().ok_or("egress proxy down")?;
        let dir = self.file_path_for(&rec.id);
        std::fs::create_dir_all(&dir).map_err(|e| format!("dvr dir: {e}"))?;
        // A recording begun before parts wrote `<DVR_DIR>/<id>.ts`. Resumed
        // now, that file becomes its first part instead of being left behind.
        let legacy = sh.dir.join(format!("{}.ts", rec.id));
        if legacy.is_file() && journal::list_parts(&dir).is_empty() {
            let _ = std::fs::rename(&legacy, dir.join(journal::part_name(1)));
        }
        let part = journal::next_part(&dir);
        let path = dir.join(journal::part_name(part));
        let secs = (until_ms - self.now_ms()) as f64 / 1000.0;
        let args = build_record_args(&feed.url, &path.to_string_lossy(), secs, &proxy);
        let mut child = Command::new(&sh.ffmpeg)
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| {
                let detail = sh.remux.scrub(&e.to_string());
                tracing::warn!(recording_id = rec.id, detail, "dvr ffmpeg spawn error");
                format!("ffmpeg spawn error: {detail}")
            })?;
        self.log(
            &rec.id,
            Event::Start {
                part,
                at: self.now_ms(),
                pid: child.id().unwrap_or(0),
                offset: 0,
            },
        );
        if let Some(stderr) = child.stderr.take() {
            let (remux, id) = (sh.remux.clone(), rec.id.clone());
            tokio::spawn(async move {
                let mut r = BufReader::new(stderr);
                let mut raw = Vec::new();
                while r.read_until(b'\n', &mut raw).await.is_ok_and(|n| n > 0) {
                    // ffmpeg echoes the input URL (with creds) on error.
                    let line = remux.scrub(String::from_utf8_lossy(&raw).trim());
                    let lower = line.to_lowercase();
                    if ["error", "failed", "invalid"]
                        .iter()
                        .any(|w| lower.contains(w))
                    {
                        tracing::warn!(recording_id = id, line, "dvr ffmpeg stderr");
                    }
                    raw.clear();
                }
            });
        }
        Ok((child, part, path))
    }

    /// SIGTERM, then SIGKILL after the grace. Returns (code, signal).
    async fn terminate(&self, child: &mut tokio::process::Child) -> (Option<i32>, Option<i32>) {
        #[cfg(unix)]
        if let Some(pid) = child.id() {
            // SAFETY: kill(2) on our own child, not yet reaped (wait() has
            // not returned); no pointers involved.
            unsafe {
                libc::kill(pid as i32, libc::SIGTERM);
            }
        }
        #[cfg(not(unix))]
        let _ = child.start_kill();
        let status = match tokio::time::timeout(self.0.tuning.kill_grace, child.wait()).await {
            Ok(s) => s,
            // Still running past the grace: SIGKILL.
            Err(_) => {
                let _ = child.start_kill();
                child.wait().await
            }
        };
        exit_of(&status)
    }

    /// Watch the running attempt until it exits, stalls or is stopped (its
    /// end is journalled here), or until the scheduler asks for it to be
    /// handed to the next recording (`Err`, with ffmpeg still running).
    async fn watch(&self, id: &str, live: &mut Live, ctl: &Ctl) -> Result<PartEnd, Handover> {
        let sh = &self.0;
        let t = &sh.tuning;
        let describe = |(code, signal): (Option<i32>, Option<i32>)| {
            let code = code.map_or_else(|| "null".into(), |c| c.to_string());
            let signal = signal.map(signal_name).unwrap_or_default();
            format!("ffmpeg exited code={code} signal={signal}")
        };
        let (reason, exit) = loop {
            tokio::select! {
                _ = ctl.term.cancelled() => {
                    let exit = describe(self.terminate(&mut live.child).await);
                    break ("stop".to_string(), exit);
                }
                status = live.child.wait() => {
                    let exit = describe(exit_of(&status));
                    break (exit.clone(), exit);
                }
                _ = ctl.pass.notified() => {
                    if let Some(req) = ctl.handover.lock().unwrap().take() {
                        self.look(id, live, false);
                        return Err(req);
                    }
                }
                _ = tokio::time::sleep(t.watch_every) => {
                    self.look(id, live, false);
                    let quiet = live.grew_at.elapsed();
                    if (live.had_data && quiet >= t.stall_after)
                        || (!live.had_data && quiet >= t.first_byte_after)
                    {
                        // Nothing to flush from a stalled input: do not wait.
                        let _ = live.child.start_kill();
                        let exit = describe(exit_of(&live.child.wait().await));
                        let reason = format!("stall: no data for {}s", quiet.as_secs());
                        break (reason, exit);
                    }
                    if live.had_data && live.synced_at.elapsed() >= t.fsync_every {
                        live.synced_at = Instant::now();
                        sh.tracker.heartbeat(&record_session_id(id));
                        let path = live.path.clone();
                        // Off the runtime: an fsync on a busy disk can take a while.
                        tokio::task::spawn_blocking(move || {
                            if let Ok(f) = std::fs::File::open(path) {
                                let _ = f.sync_data();
                            }
                        });
                    }
                }
            }
        };
        // What ffmpeg flushed on its way out.
        self.look(id, live, true);
        let at = self.now_ms();
        self.log(
            id,
            Event::End {
                part: live.part,
                at,
                last: if live.had_data { live.last_wall } else { at },
                bytes: live.size,
                reason: reason.clone(),
                limit: None,
            },
        );
        Ok(PartEnd {
            reason,
            exit,
            had_data: live.had_data,
            lived: live.spawned.elapsed(),
        })
    }

    /// Note the part's size. `closing`: what ffmpeg flushed as it exited was
    /// read earlier, so it adds bytes without moving the time the part last
    /// grew.
    fn look(&self, id: &str, live: &mut Live, closing: bool) {
        let len = std::fs::metadata(&live.path).map_or(0, |m| m.len());
        if len <= live.size {
            return;
        }
        live.size = len;
        live.grew_at = Instant::now();
        if !(closing && live.had_data) {
            live.last_wall = self.now_ms();
        }
        // Where the file was when: a later recording of this channel can be
        // handed the capture from any of these points.
        live.samples.push((live.last_wall, len));
        if !std::mem::replace(&mut live.had_data, true) {
            self.log(
                id,
                Event::Data {
                    part: live.part,
                    at: live.last_wall,
                },
            );
        }
    }

    /// Hand the running capture from `from` to the next recording of the same
    /// channel without touching ffmpeg: no reconnect, so not a packet of air
    /// time is lost between the two.
    ///
    /// The part file being written becomes a part of both recordings (a hard
    /// link). `from` ends at the bytes on disk now (`limit`); the next one
    /// starts as far back in the same file as its own start padding reaches
    /// (`offset`), so it opens on programme it would otherwise have had to
    /// tune early for, and the overrun of `from` is at its head. Returns the
    /// new recording's directory, or None when the link could not be made
    /// (the caller then stops one and starts the other).
    fn pass(&self, from: &Recording, live: &mut Live, to: &Recording) -> Option<String> {
        let dir = self.file_path_for(&to.id);
        std::fs::create_dir_all(&dir).ok()?;
        let part = journal::next_part(&dir);
        let linked = dir.join(journal::part_name(part));
        std::fs::hard_link(&live.path, &linked).ok()?;
        journal::sync_dir(&dir);
        let packet = journal::TS_PACKET;
        let limit = live.size - live.size % packet;
        // The last look at or before the new recording's padded start.
        let (hard_start, _) = to.hard()?;
        let wanted = hard_start - (to.pad_start_secs.max(0) * 1000).max(HANDOVER_PREROLL_MS);
        let (since, offset) = live
            .samples
            .iter()
            .rev()
            .find(|(at, _)| *at <= wanted)
            .map_or((live.samples.first().map_or(wanted, |s| s.0), 0), |s| *s);
        let offset = (offset - offset % packet).min(limit);
        let at = self.now_ms();
        self.log(
            &from.id,
            Event::End {
                part: live.part,
                at,
                last: live.last_wall,
                bytes: limit,
                reason: format!("handover to {}", to.id),
                limit: Some(limit),
            },
        );
        self.log(
            &to.id,
            Event::Start {
                part,
                at: since,
                pid: live.child.id().unwrap_or(0),
                offset,
            },
        );
        self.log(&to.id, Event::Data { part, at: since });
        live.part = part;
        live.path = linked;
        Some(dir.to_string_lossy().into_owned())
    }

    /// The whole window: attempt after attempt until stopped or the window
    /// closes. A handover swaps the recording under a running attempt.
    async fn supervise(
        self,
        mut rec: Recording,
        first: (tokio::process::Child, u32, PathBuf),
        ctl: Ctl,
        feed: Feed,
    ) {
        let sh = &self.0;
        let t = &sh.tuning;
        let mut next = Some(first);
        let mut failures = 0u32;
        let mut last_exit;
        'window: loop {
            let attempt = match next.take() {
                Some(a) => Ok(a),
                None => self.spawn_part(&rec, ctl.until.load(Ordering::Relaxed), &feed),
            };
            match attempt {
                Ok((child, part, path)) => {
                    let mut live = Live::new(child, part, path, self.now_ms());
                    let end = loop {
                        match self.watch(&rec.id, &mut live, &ctl).await {
                            Ok(end) => break end,
                            Err(req) => {
                                let Some(dir) = self.pass(&rec, &mut live, &req.to) else {
                                    let _ = req.reply.send(None);
                                    continue;
                                };
                                // From here this supervisor records `to`.
                                let from = std::mem::replace(&mut rec, req.to);
                                sh.tracker.release(&record_session_id(&from.id));
                                let _ = sh.tracker.try_acquire(Acquire {
                                    sub: format!("dvr:{}", rec.id),
                                    session_id: record_session_id(&rec.id),
                                    kind: Kind::Live,
                                    resource_id: rec.channel_stream_id.to_string(),
                                    ip: None,
                                    title: Some(rec.channel_name.clone()),
                                    kind_cap: None,
                                    replace_live: false,
                                });
                                if let Some(lease) = &feed._lease {
                                    lease.set_title(Some(rec.title.clone()));
                                }
                                ctl.until.store(req.until_ms, Ordering::Relaxed);
                                {
                                    let mut children = sh.children.lock().unwrap();
                                    children.remove(&from.id);
                                    children.insert(rec.id.clone(), ctl.clone());
                                }
                                if let Err(e) = self.settle(&from.id, true, "").await {
                                    tracing::warn!(recording_id = from.id, error = %e, "dvr finalize failed");
                                }
                                let _ = req.reply.send(Some(dir));
                            }
                        }
                    };
                    last_exit = end.exit;
                    if ctl.term.is_cancelled() {
                        break 'window;
                    }
                    tracing::warn!(
                        recording_id = rec.id,
                        part = live.part,
                        reason = end.reason,
                        "dvr capture interrupted inside its window; reconnecting"
                    );
                    failures = if end.had_data && end.lived >= t.steady_after {
                        0
                    } else {
                        failures + 1
                    };
                }
                Err(e) => {
                    let at = self.now_ms();
                    self.log(
                        &rec.id,
                        Event::End {
                            part: 0,
                            at,
                            last: at,
                            bytes: 0,
                            reason: e.clone(),
                            limit: None,
                        },
                    );
                    last_exit = e;
                    failures += 1;
                }
            }
            // The window is over: nothing left to reconnect for. The
            // scheduler's next tick finishes the recording.
            if self.now_ms() >= ctl.until.load(Ordering::Relaxed) {
                break;
            }
            match self.settle(&rec.id, false, &last_exit).await {
                // Cancelled, deleted or finished under us: nothing to resume.
                Ok(false) => break,
                Ok(true) => {}
                Err(e) => {
                    tracing::warn!(recording_id = rec.id, error = %e, "dvr coverage update failed")
                }
            }
            // 0, backoff, 2x, 4x ... capped.
            let wait = match failures {
                0 => Duration::ZERO,
                n => (t.backoff * 2u32.saturating_pow(n - 1)).min(t.backoff_max),
            };
            tokio::select! {
                _ = ctl.term.cancelled() => break,
                _ = tokio::time::sleep(wait) => {}
            }
        }
        let id = rec.id.clone();
        // A handover asked for as this ended gets its answer: no.
        if let Some(req) = ctl.handover.lock().unwrap().take() {
            let _ = req.reply.send(None);
        }
        // Free the slot (and the tuner) as soon as ffmpeg let go of the socket.
        sh.tracker.release(&record_session_id(&id));
        drop(feed);
        let closed = ctl.closed.load(Ordering::Relaxed);
        if let Err(e) = self.settle(&id, closed, &last_exit).await {
            tracing::warn!(recording_id = id, error = %e, "dvr finalize failed");
        }
        // Only now: until the outcome is written, running() keeps tick from
        // re-spawning this row.
        sh.children.lock().unwrap().remove(&id);
        ctl.done.cancel();
    }

    /// Write what the disk holds to the row. With `closed` (the window is
    /// over) that is the outcome: `completed` when anything was captured,
    /// flagged partial when the programme window has gaps, else `failed`.
    /// Otherwise only the coverage is refreshed and the row stays resumable.
    /// Idempotent, and it reads only the directory, so it gives the same
    /// answer after a crash at any point, finalize included. False when the
    /// row is no longer one to record (cancelled, deleted, already settled).
    pub(crate) async fn settle(
        &self,
        id: &str,
        closed: bool,
        last_exit: &str,
    ) -> sqlx::Result<bool> {
        let sh = &self.0;
        let Some(row) = get_recording(&sh.pool, id).await? else {
            return Ok(false);
        };
        // A DELETE flipped it to cancelled and stopped us: the parts are
        // junk, removed now that ffmpeg released them.
        if row.status == "cancelled" {
            super::remove_files(&sh.dir, &row).await;
            return Ok(false);
        }
        // 'scheduled': the child exited before tick marked it recording.
        if !matches!(row.status.as_str(), "recording" | "scheduled") {
            return Ok(false);
        }
        let dir = self.file_path_for(id);
        let now = (sh.now)();
        let Some(window) = row.hard() else {
            return Ok(false);
        };
        let (events, parts) = (journal::read(&dir), journal::list_parts(&dir));
        let cov = journal::coverage(&events, &parts, window, now.timestamp_millis());
        let partial = cov.gap_secs > PARTIAL_TOLERANCE_SECS;
        let json = serde_json::to_string(&cov).expect("coverage serializes");
        let (status, error) = match (closed, cov.bytes > 0) {
            (false, _) => (row.status.as_str(), row.error.clone()),
            (true, true) => ("completed", None),
            (true, false) => {
                let why = if last_exit.is_empty() {
                    events
                        .iter()
                        .rev()
                        .find_map(|e| match e {
                            Event::End { reason, .. } => Some(reason.as_str()),
                            _ => None,
                        })
                        .unwrap_or("never started")
                } else {
                    last_exit
                };
                ("failed", Some(format!("no data captured: {why}")))
            }
        };
        if closed && cov.bytes > 0 {
            // A portable record beside the parts; the row is the one we serve.
            let manifest = serde_json::json!({
                "id": row.id,
                "title": row.title,
                "channel_name": row.channel_name,
                "start_utc": row.start_utc,
                "stop_utc": row.stop_utc,
                "partial": partial,
                "coverage": cov,
                "files": parts.iter().filter(|p| p.bytes > 0)
                    .map(|p| journal::part_name(p.n)).collect::<Vec<_>>(),
            });
            let bytes = serde_json::to_vec_pretty(&manifest).expect("manifest serializes");
            if let Err(e) = journal::write_atomic(&dir, journal::MANIFEST, &bytes) {
                tracing::warn!(recording_id = id, error = %e, "dvr manifest write failed");
            }
            if !events.iter().any(|e| matches!(e, Event::Final { .. })) {
                self.log(
                    id,
                    Event::Final {
                        at: now.timestamp_millis(),
                    },
                );
            }
        }
        // While it is still on, only the coverage: the status is the
        // scheduler's to write (it may be marking this row `recording` now).
        let sql = if closed {
            "UPDATE dvr_recordings
                SET captured_secs = ?, gap_secs = ?, bytes = ?, coverage_json = ?, updated_at = ?,
                    partial = ?, status = ?, error = ?
              WHERE id = ? AND status IN ('recording','scheduled')"
        } else {
            "UPDATE dvr_recordings
                SET captured_secs = ?, gap_secs = ?, bytes = ?, coverage_json = ?, updated_at = ?
              WHERE id = ? AND status IN ('recording','scheduled')"
        };
        let mut q = sqlx::query(sql)
            .bind(cov.captured_secs)
            .bind(cov.gap_secs)
            .bind(cov.bytes as i64)
            .bind(json)
            .bind(iso(now));
        if closed {
            q = q.bind(partial).bind(status).bind(error);
        }
        q.bind(id).execute(&sh.pool).await?;
        Ok(!closed)
    }
}

fn exit_of(status: &std::io::Result<std::process::ExitStatus>) -> (Option<i32>, Option<i32>) {
    match status {
        Ok(st) => (st.code(), exit_signal(st)),
        Err(_) => (None, None),
    }
}

impl FfmpegRecorder {
    /// A tuner channel's feed: its device's stream URL and one of that
    /// device's tuners. `Ok(None)` when every tuner is held by an active
    /// watch or another recording (deferred; the next tick asks again).
    async fn tune(&self, rec: &Recording) -> Result<Option<Feed>, String> {
        let sh = &self.0;
        let up = sh
            .streams
            .upstream_for(&sh.pool, &sh.config, &rec.channel_stream_id.to_string())
            .await
            .map_err(|e| format!("tuner channel: {e}"))?;
        let ch = up.tuner.ok_or("tuner channel: not a tuner channel")?;
        let leases = &sh.streams.tuners.leases;
        let holder = record_session_id(&rec.id);
        let lease = || leases.try_lease(&ch.device_id, ch.stream_id, Purpose::Record, &holder);
        let lease = match lease() {
            Ok(l) => l,
            Err(busy) => {
                // A preview or an idle viewer gives its tuner up for a
                // recording; an active watch or another recording does not.
                // The pool's lease is free at once. The device frees the
                // tuner when the viewer's socket closes, about a second
                // later; until then it answers 805 and ffmpeg's attempt
                // fails, which the supervisor retries like any reconnect.
                let freed = leases.preempt_for_record(&busy.device_id).is_some();
                match freed.then(lease) {
                    Some(Ok(l)) => l,
                    _ => {
                        if sh.deferred.lock().unwrap().insert(rec.id.clone()) {
                            tracing::warn!(
                                recording_id = rec.id,
                                device = busy.device_id,
                                holders = busy.holders.len(),
                                "every tuner is busy; deferring recording"
                            );
                        }
                        return Ok(None);
                    }
                }
            }
        };
        lease.set_title(Some(rec.title.clone()));
        Ok(Some(Feed {
            url: up.url,
            _lease: Some(lease),
        }))
    }

    /// `Recorder::start`.
    async fn begin(self, rec: Recording, until: DateTime<Utc>) -> Result<Option<String>, String> {
        let sh = &self.0;
        if sh.remux.proxy_args().is_none() {
            return Ok(None);
        }
        let feed = if tuner::is_tuner_id(rec.channel_stream_id) {
            // A tuner is not a provider connection: its budget is the
            // device's, and the provider cap below does not apply.
            match self.tune(&rec).await? {
                Some(feed) => feed,
                None => return Ok(None),
            }
        } else {
            if sh.cap > 0 && self.upstream_in_use() >= sh.cap {
                // A feed check's capture never delays a recording past the next tick.
                sh.remux.preempt_aux("dvr");
                if sh.deferred.lock().unwrap().insert(rec.id.clone()) {
                    tracing::warn!(
                        recording_id = rec.id,
                        in_use = self.upstream_in_use(),
                        cap = sh.cap,
                        "upstream busy; deferring recording"
                    );
                }
                return Ok(None);
            }
            Feed {
                url: live_url(&sh.creds.clone()?, rec.channel_stream_id),
                _lease: None,
            }
        };
        // Reserve before dialing; a synthetic sub never dedupes against a real
        // viewer. A refusal (the tracker's own cap) defers like a busy upstream.
        let session = record_session_id(&rec.id);
        if let Err(l) = sh.tracker.try_acquire(Acquire {
            sub: format!("dvr:{}", rec.id),
            session_id: session.clone(),
            kind: Kind::Live,
            resource_id: rec.channel_stream_id.to_string(),
            ip: None,
            title: Some(rec.channel_name.clone()),
            kind_cap: None,
            replace_live: false,
        }) {
            if sh.deferred.lock().unwrap().insert(rec.id.clone()) {
                tracing::warn!(
                    recording_id = rec.id,
                    limit = l.limit,
                    current = l.current,
                    "concurrency slot denied; deferring recording"
                );
            }
            return Ok(None);
        }
        sh.deferred.lock().unwrap().remove(&rec.id);
        let dir = self.file_path_for(&rec.id);
        // A part the journal never closed: the last process died under it.
        // Close it at the file's last write so the gap after it is explained.
        let events = journal::read(&dir);
        if let Some(part) = journal::open_part(&events) {
            let file = journal::list_parts(&dir).into_iter().find(|p| p.n == part);
            let at = self.now_ms();
            self.log(
                &rec.id,
                Event::End {
                    part,
                    at,
                    last: file.as_ref().map_or(at, |f| f.modified_ms),
                    bytes: file.map_or(0, |f| f.bytes),
                    reason: "interrupted".into(),
                    limit: None,
                },
            );
        }
        let until_ms = until.timestamp_millis();
        // The first spawn happens here so an ffmpeg that cannot start at all
        // fails the row instead of retrying for the whole window.
        let first = match self.spawn_part(&rec, until_ms, &feed) {
            Ok(f) => f,
            Err(e) => {
                sh.tracker.release(&session);
                return Err(e);
            }
        };
        let ctl = Ctl {
            term: CancellationToken::new(),
            done: CancellationToken::new(),
            until: Arc::new(AtomicI64::new(until_ms)),
            closed: Arc::new(AtomicBool::new(false)),
            handover: Arc::default(),
            pass: Arc::default(),
        };
        sh.children
            .lock()
            .unwrap()
            .insert(rec.id.clone(), ctl.clone());
        tokio::spawn(self.clone().supervise(rec, first, ctl, feed));
        Ok(Some(dir.to_string_lossy().into_owned()))
    }
}

impl Recorder for FfmpegRecorder {
    fn start(
        &self,
        rec: &Recording,
        until: DateTime<Utc>,
    ) -> impl Future<Output = Result<Option<String>, String>> + Send {
        self.clone().begin(rec.clone(), until)
    }

    fn stop(&self, id: &str) -> impl Future<Output = ()> + Send {
        let ctl = self.0.children.lock().unwrap().get(id).cloned();
        async move {
            if let Some(c) = ctl {
                c.term.cancel();
                c.done.cancelled().await;
            }
        }
    }

    fn finish(&self, id: &str) -> impl Future<Output = ()> + Send {
        let ctl = self.0.children.lock().unwrap().get(id).cloned();
        let (this, id) = (self.clone(), id.to_string());
        async move {
            if let Some(c) = ctl {
                c.closed.store(true, Ordering::Relaxed);
                c.term.cancel();
                c.done.cancelled().await;
            }
            // Always, from disk: nothing may have been capturing (the service
            // was down when the window closed), or the supervisor was already
            // on its way out as an interruption. A no-op once settled.
            if let Err(e) = this.settle(&id, true, "").await {
                tracing::warn!(recording_id = id, error = %e, "dvr finalize failed");
            }
        }
    }

    async fn hand_over(&self, from: &str, to: &Recording, until: DateTime<Utc>) -> Option<String> {
        if self.0.no_handover.load(Ordering::Relaxed) {
            return None;
        }
        let ctl = self.0.children.lock().unwrap().get(from).cloned()?;
        let (reply, answer) = tokio::sync::oneshot::channel();
        *ctl.handover.lock().unwrap() = Some(Handover {
            to: to.clone(),
            until_ms: until.timestamp_millis(),
            reply,
        });
        ctl.pass.notify_one();
        // The supervisor answers within one look; if it is already gone the
        // request is dropped with it.
        tokio::select! {
            dir = answer => dir.ok().flatten(),
            _ = ctl.done.cancelled() => None,
        }
    }

    fn extend(&self, id: &str, until: DateTime<Utc>) {
        if let Some(c) = self.0.children.lock().unwrap().get(id) {
            c.until.store(until.timestamp_millis(), Ordering::Relaxed);
        }
    }

    fn running(&self) -> HashSet<String> {
        self.0.children.lock().unwrap().keys().cloned().collect()
    }

    fn heartbeat(&self) {
        for id in self.0.children.lock().unwrap().keys() {
            self.0.tracker.heartbeat(&record_session_id(id));
        }
    }

    /// A tuner device's group has its tuner count; the provider group the
    /// connections the account allows (0 is no limit).
    fn capacity(&self, group: &str) -> usize {
        if group == super::PROVIDER_GROUP {
            return match self.0.cap {
                0 => usize::MAX,
                n => n,
            };
        }
        match self.0.groups.lock().unwrap().get(group) {
            Some(device) => self.0.streams.tuners.leases.capacity(device),
            // A device that is gone: nothing can be recorded from it.
            None => 0,
        }
    }

    async fn refresh(&self) {
        let sh = &self.0;
        match sh.streams.tuners.load(&sh.pool).await {
            Ok(devices) => {
                *sh.groups.lock().unwrap() = devices
                    .into_iter()
                    .map(|d| (super::device_group(d.slot), d.device_id))
                    .collect();
            }
            Err(e) => tracing::warn!("tuner registry read failed: {e}"),
        }
    }

    async fn elsewhere(&self, stream_id: i64) -> Vec<(i64, String)> {
        if !tuner::is_tuner_id(stream_id) {
            return Vec::new();
        }
        let sh = &self.0;
        match sh.streams.tuners.candidates(&sh.pool, stream_id).await {
            Ok(list) => list
                .into_iter()
                .filter(|c| c.stream_id != stream_id)
                .map(|c| (c.stream_id, c.name))
                .collect(),
            Err(_) => Vec::new(),
        }
    }

    fn dvr_dir(&self) -> Option<PathBuf> {
        Some(self.0.dir.clone())
    }

    fn woken(&self) -> impl Future<Output = ()> + Send {
        let wake = self.0.wake.clone();
        async move { wake.notified().await }
    }
}

#[cfg(unix)]
fn exit_signal(st: &std::process::ExitStatus) -> Option<i32> {
    use std::os::unix::process::ExitStatusExt;
    st.signal()
}

#[cfg(not(unix))]
fn exit_signal(_: &std::process::ExitStatus) -> Option<i32> {
    None
}
