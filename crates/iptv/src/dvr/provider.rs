//! The recorder of a provider channel: one ffmpeg per recording that copies the
//! channel to `<DVR_DIR>/<id>.ts`. A recording holds a provider connection like
//! a live viewer, so it takes a tracker slot (kind live) under the upstream cap
//! and defers while the cap is full.
//!
//! An ffmpeg that dies inside the window (killed, crashed, upstream dropped)
//! does not end the recording: the row stays `recording`, the slot is given
//! back, and a later tick dials again after a growing delay ([`retry_delay`],
//! at most [`MAX_DEATHS`] short-lived runs in a row). The new ffmpeg appends
//! to the same file on the same timeline ([`resume_point`]).

use std::collections::{HashMap, HashSet};
use std::io::SeekFrom;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use media_core::launch::{self, Tool};
use sqlx::SqlitePool;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio_util::sync::CancellationToken;

use super::capture::{Clock, record_session_id, signal_name};
use super::{NO_MEDIA, Recorder, Recording, get_recording, mark_status, ms, now_ms};
use crate::concurrency::{Acquire, Kind, Tracker};
use crate::config::Config;
use crate::egress::FFMPEG_PROXIED_PROTOCOLS;
use crate::remux::Remux;
use crate::xtream::Creds;

/// SIGTERM, then SIGKILL after this if ffmpeg is still running.
pub(super) const KILL_GRACE: Duration = Duration::from_secs(5);
/// ffmpeg traps SIGTERM, finishes the file and exits with this code (no
/// signal); measured on ffmpeg 7/8.
const FFMPEG_SIGNALLED_EXIT: i32 = 255;

/// A recorder whose file is still missing or empty this long after its spawn
/// is stuck before its first write (connect and probe take a few seconds): it
/// is stopped and the next tick dials again while the window is open.
pub(super) const FIRST_BYTES: Duration = Duration::from_secs(30);
/// Whether a recording's file exists and holds bytes. ffmpeg writes nothing
/// (not even the mpegts tables) before its first copied packet, so a non-empty
/// file is one with media in it. A resumed recording appends to it, so media
/// recorded before an interruption counts too.
async fn has_media(path: impl AsRef<std::path::Path>) -> bool {
    file_len(path).await > 0
}

async fn file_len(path: impl AsRef<std::path::Path>) -> u64 {
    tokio::fs::metadata(path)
        .await
        .map_or(0, |m| if m.is_file() { m.len() } else { 0 })
}

/// Deaths in a row, none after a healthy run, that end a recording early: the
/// provider blocks accounts that keep reconnecting.
const MAX_DEATHS: u32 = 8;
/// A recorder that ran this long before it died starts the count over.
const HEALTHY_RUN: chrono::Duration = chrono::Duration::minutes(5);
/// A clean exit this close to the end of the window is the end of the
/// recording: ffmpeg counts `-t` in stream time, and a feed that opens with a
/// burst reaches it a little early. Any earlier, the upstream hung up.
const END_SLACK_MS: f64 = 30_000.0;

/// The wait before the redial that follows death number `deaths` (1-based):
/// 10 s doubling to 5 minutes. The scheduler tick rounds it up.
fn retry_delay(deaths: u32) -> chrono::Duration {
    chrono::Duration::seconds((10i64 << deaths.saturating_sub(1).min(5)).min(300))
}

const TS_PACKET: usize = 188;
/// How much of the file's end is searched for its last timestamp: seconds of
/// even a UHD channel.
const PTS_TAIL: u64 = 4 << 20;
/// ffmpeg's mpegts muxer stamps its first packet 1.4 s after the output
/// offset; starting that much earlier leaves a tenth of a second at the join.
const MUX_LEAD_SECS: f64 = 1.3;

/// Where the next ffmpeg continues an interrupted recording.
struct ResumePoint {
    /// Length of what is kept, in whole TS packets.
    len: u64,
    /// `-output_ts_offset` that puts the new packets after the kept ones.
    /// None: the kept part carries no timestamp.
    offset_secs: Option<f64>,
}

/// None when `path` holds nothing to continue. Only looks; see [`append_to`].
fn resume_point(path: &std::path::Path) -> std::io::Result<Option<ResumePoint>> {
    use std::io::{Read, Seek};
    let mut f = match std::fs::File::open(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        f => f?,
    };
    let len = f.metadata()?.len();
    let len = len - len % TS_PACKET as u64;
    if len == 0 {
        return Ok(None);
    }
    let tail = len.min(PTS_TAIL - PTS_TAIL % TS_PACKET as u64);
    f.seek(SeekFrom::Start(len - tail))?;
    let mut buf = Vec::new();
    f.take(tail).read_to_end(&mut buf)?;
    let last = buf
        .chunks_exact(TS_PACKET)
        .filter_map(packet_pts)
        .reduce(f64::max);
    Ok(Some(ResumePoint {
        len,
        offset_secs: last.map(|pts| (pts - MUX_LEAD_SECS).max(0.0)),
    }))
}

/// The file opened for appending, its half-written last packet cut off.
fn append_to(path: &std::path::Path, len: u64) -> std::io::Result<std::fs::File> {
    let f = std::fs::OpenOptions::new().append(true).open(path)?;
    f.set_len(len)?;
    Ok(f)
}

/// Seconds of the PTS in a TS packet that starts an audio or video PES.
pub(super) fn packet_pts(p: &[u8]) -> Option<f64> {
    // Sync byte, payload_unit_start, payload present.
    if p[0] != 0x47 || p[1] & 0x40 == 0 || p[3] & 0x10 == 0 {
        return None;
    }
    let skip = if p[3] & 0x20 != 0 {
        1 + p[4] as usize
    } else {
        0
    };
    let pes = p.get(4 + skip..)?;
    let av = matches!(pes.get(3)?, 0xBD | 0xC0..=0xEF);
    if pes[..3] != [0, 0, 1] || !av || pes.get(7)? & 0x80 == 0 {
        return None;
    }
    let b: Vec<u64> = pes.get(9..14)?.iter().map(|b| u64::from(*b)).collect();
    let pts = (b[0] >> 1 & 7) << 30 | b[1] << 22 | (b[2] >> 1) << 15 | b[3] << 7 | b[4] >> 1;
    Some(pts as f64 / 90_000.0)
}

/// Where a recorder writes.
pub enum Output<'a> {
    /// Its own file, overwriting whatever is there.
    File(&'a str),
    /// stdout, opened on the end of an interrupted recording. The timestamps
    /// go on from the offset, and the first packets say the counters restart.
    Append { offset_secs: f64 },
}

/// ffmpeg argv copying a live .ts stream to `out`, bounded by `-t`. Every
/// network hop, redirects included, goes through the egress proxy.
pub fn build_record_args(
    upstream: &str,
    out: Output,
    duration_secs: f64,
    proxy: &[String],
) -> Vec<String> {
    let secs = duration_secs.max(1.0).floor() as u64;
    let mut a: Vec<String> = ["-hide_banner", "-nostdin", "-protocol_whitelist"]
        .map(String::from)
        .into();
    a.push(FFMPEG_PROXIED_PROTOCOLS.into());
    a.extend_from_slice(proxy);
    a.extend(["-i", upstream, "-t"].map(String::from));
    a.push(secs.to_string());
    a.extend(["-c", "copy", "-f", "mpegts"].map(String::from));
    // -y: an <id>.ts with nothing worth keeping is overwritten; ffmpeg under
    // -nostdin would otherwise refuse (and still exit 0).
    match out {
        Output::File(file) => a.extend(["-y", file].map(String::from)),
        Output::Append { offset_secs } => {
            a.extend(["-mpegts_flags", "+initial_discontinuity"].map(String::from));
            a.push("-output_ts_offset".into());
            a.push(format!("{offset_secs:.3}"));
            a.push("pipe:1".into());
        }
    }
    a
}

/// The Xtream live .ts URL (the raw live proxy's shape).
pub fn live_url(c: &Creds, stream_id: i64) -> String {
    crate::upstream::xtream_live_url(c, &stream_id.to_string())
}

#[derive(Clone)]
struct Child {
    term: CancellationToken,
    /// Cancelled once the child exited and its outcome is written.
    done: CancellationToken,
    /// The window's end (ms).
    until: Arc<AtomicI64>,
}

/// A recording between two ffmpegs: died inside its window, not dialed again
/// yet. Held in memory only, so a restarted service redials at once.
struct Gap {
    deaths: u32,
    not_before: DateTime<Utc>,
    died_of: String,
}

/// How a recorder's ffmpeg ended.
struct Exit {
    code: Option<i32>,
    signal: Option<i32>,
    /// We sent the SIGTERM (stop, shutdown, or a recorder that never wrote).
    termed: bool,
    /// Stopped because it never wrote.
    stalled: bool,
    began: DateTime<Utc>,
}

impl Exit {
    fn describe(&self) -> String {
        if self.stalled {
            return "ffmpeg got nothing from the channel".into();
        }
        if self.code == Some(0) {
            return "the channel's stream ended early".into();
        }
        let code = self.code.map_or_else(|| "null".into(), |c| c.to_string());
        let signal = self.signal.map(signal_name).unwrap_or_default();
        format!("ffmpeg exited code={code} signal={signal}")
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
    now: Clock,
    kill_grace: Duration,
    first_bytes: Duration,
    children: Mutex<HashMap<String, Child>>,
    gaps: Mutex<HashMap<String, Gap>>,
}

/// Spawns one ffmpeg per recording. Cheap to clone; clones share children.
#[derive(Clone)]
pub struct ProviderRecorder(Arc<Shared>);

impl ProviderRecorder {
    pub(crate) fn with_clock(
        pool: SqlitePool,
        config: &Config,
        tracker: Arc<Tracker>,
        remux: Remux,
        now: Clock,
        kill_grace: Duration,
        first_bytes: Duration,
    ) -> Self {
        ProviderRecorder(Arc::new(Shared {
            pool,
            dir: PathBuf::from(&config.dvr_dir),
            ffmpeg: PathBuf::from(&config.iptv_ffmpeg_bin),
            creds: Creds::from_config(config),
            cap: config.iptv_max_upstream_connections as usize,
            tracker,
            remux,
            now,
            kill_grace,
            first_bytes,
            children: Mutex::default(),
            gaps: Mutex::default(),
        }))
    }

    pub fn file_path_for(&self, id: &str) -> PathBuf {
        self.0.dir.join(format!("{id}.ts"))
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
            .filter(|s| !crate::tuner::is_tuner_stream(&s.resource_id))
            .count();
        reserved.max(self.0.remux.live_upstream_count())
    }

    /// SIGTERM every recording and wait (bounded) for their exits. A window
    /// still open stays `recording`, so the next boot resumes it.
    pub async fn stop_all(&self, grace: Duration) {
        let all: Vec<Child> = self.0.children.lock().unwrap().values().cloned().collect();
        for c in &all {
            c.term.cancel();
        }
        let deadline = tokio::time::Instant::now() + grace;
        for c in all {
            let _ = tokio::time::timeout_at(deadline, c.done.cancelled()).await;
        }
    }

    /// A cancelled recording that has no ffmpeg (any more): drop the pending
    /// redial and what it had recorded.
    pub(super) async fn discard(&self, id: &str) {
        self.0.gaps.lock().unwrap().remove(id);
        let _ = tokio::fs::remove_file(self.file_path_for(id)).await;
    }

    /// `kept` is the length of the file the recorder started on.
    async fn supervise(
        self,
        id: String,
        mut child: tokio::process::Child,
        ctl: Child,
        kept: u64,
        began: DateTime<Utc>,
    ) {
        let sh = &self.0;
        if let Some(stderr) = child.stderr.take() {
            let (remux, id) = (sh.remux.clone(), id.clone());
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
        let file = self.file_path_for(&id);
        // Resolves only for a recorder that has written nothing by the deadline.
        let silent = async {
            tokio::time::sleep(sh.first_bytes).await;
            if file_len(&file).await > kept {
                std::future::pending::<()>().await;
            }
        };
        let (mut termed, mut stalled) = (false, false);
        let status = tokio::select! {
            s = child.wait() => s,
            _ = ctl.term.cancelled() => {
                termed = true;
                terminate(&mut child, sh.kill_grace).await
            }
            _ = silent => {
                tracing::warn!(
                    recording_id = id,
                    waited_secs = sh.first_bytes.as_secs(),
                    "dvr ffmpeg wrote nothing; stopping it to dial again"
                );
                (termed, stalled) = (true, true);
                terminate(&mut child, sh.kill_grace).await
            }
        };
        let (code, signal) = match &status {
            Ok(st) => (st.code(), exit_signal(st)),
            Err(_) => (None, None),
        };
        // Free the slot as soon as ffmpeg let go of the provider socket.
        sh.tracker.release(&record_session_id(&id));
        let exit = Exit {
            code,
            signal,
            termed,
            stalled,
            began,
        };
        if let Err(e) = self.finalize(&id, exit, &ctl).await {
            tracing::warn!(recording_id = id, error = %e, "dvr finalize failed");
        }
        // Only now: until the outcome is written, running() keeps tick from
        // re-spawning this row.
        sh.children.lock().unwrap().remove(&id);
        ctl.done.cancel();
    }

    async fn finalize(&self, id: &str, exit: Exit, ctl: &Child) -> sqlx::Result<()> {
        let sh = &self.0;
        let Some(row) = get_recording(&sh.pool, id).await? else {
            return Ok(());
        };
        // A DELETE flipped it to cancelled and stopped us: the partial is
        // junk, removed now that ffmpeg released the descriptor.
        if row.status == "cancelled" {
            self.discard(id).await;
            return Ok(());
        }
        // 'scheduled': the child exited before tick marked it recording.
        if !matches!(row.status.as_str(), "recording" | "scheduled") {
            return Ok(());
        }
        let now = (sh.now)();
        // Exited because of a SIGTERM: killed by it, or (real ffmpeg) trapped
        // our SIGTERM and exited 255.
        let sigtermed = exit.signal == Some(libc::SIGTERM)
            || (exit.termed && exit.signal.is_none() && exit.code == Some(FFMPEG_SIGNALLED_EXIT));
        let left_ms = ctl.until.load(Ordering::Relaxed) as f64 - now_ms(now);
        // Our own stop inside the window is a shutdown (a deploy), not a
        // finished recording: leave the row for the next boot to resume.
        if exit.termed && !exit.stalled && left_ms > 0.0 {
            return Ok(());
        }
        let at_the_end = exit.code == Some(0) && left_ms <= END_SLACK_MS;
        if left_ms > 0.0 && !at_the_end {
            return self.interrupted(id, &exit, now).await;
        }
        self.0.gaps.lock().unwrap().remove(id);
        if sigtermed || exit.code == Some(0) {
            // Ending on time is not enough: `completed` is a file to play.
            if has_media(self.file_path_for(id)).await {
                mark_status(&sh.pool, id, "completed", None, None, now).await
            } else {
                tracing::warn!(recording_id = id, "dvr recording ended with no media");
                mark_status(&sh.pool, id, "failed", None, Some(NO_MEDIA), now).await
            }
        } else {
            mark_status(&sh.pool, id, "failed", None, Some(&exit.describe()), now).await
        }
    }

    /// ffmpeg died inside the window. The row stays `recording` and a tick
    /// after the delay dials again, until too many deaths in a row. Then it
    /// ends like one whose window closed: `completed` over the media it has
    /// (an event channel off air before its padded window is over), `failed`
    /// with the reason without any. The reason is only logged for a completed
    /// row: clients show a stored error whatever the status.
    async fn interrupted(&self, id: &str, exit: &Exit, now: DateTime<Utc>) -> sqlx::Result<()> {
        let sh = &self.0;
        let died_of = exit.describe();
        let healthy = !exit.stalled && now - exit.began >= HEALTHY_RUN;
        let deaths = {
            let mut gaps = sh.gaps.lock().unwrap();
            let before = if healthy {
                0
            } else {
                gaps.get(id).map_or(0, |g| g.deaths)
            };
            let deaths = before + 1;
            if deaths < MAX_DEATHS {
                let gap = Gap {
                    deaths,
                    not_before: now + retry_delay(deaths),
                    died_of: died_of.clone(),
                };
                gaps.insert(id.into(), gap);
            } else {
                gaps.remove(id);
            }
            deaths
        };
        if deaths < MAX_DEATHS {
            tracing::warn!(
                recording_id = id,
                died_of,
                deaths,
                retry_in_secs = retry_delay(deaths).num_seconds(),
                "dvr recording interrupted; it resumes while its window is open"
            );
            return Ok(());
        }
        let media = has_media(self.file_path_for(id)).await;
        tracing::warn!(
            recording_id = id,
            died_of,
            deaths,
            media,
            "dvr recording given up"
        );
        if media {
            return mark_status(&sh.pool, id, "completed", None, None, now).await;
        }
        let error = format!("{died_of} (gave up after {deaths} tries)");
        mark_status(&sh.pool, id, "failed", None, Some(&error), now).await
    }
}

impl ProviderRecorder {
    /// Connections the account allows at once (0 is no limit).
    pub(super) fn cap(&self) -> usize {
        self.0.cap
    }

    /// Start or resume it, or leave it to a later tick (`Ok(None)`).
    fn begin(&self, rec: &Recording, until: DateTime<Utc>) -> Result<Option<String>, String> {
        let sh = &self.0;
        let now = (sh.now)();
        // Interrupted a moment ago: the provider blocks reconnect churn.
        if sh
            .gaps
            .lock()
            .unwrap()
            .get(&rec.id)
            .is_some_and(|g| now < g.not_before)
        {
            return Ok(None);
        }
        if sh.cap > 0 && self.upstream_in_use() >= sh.cap {
            // A feed check's capture never delays a recording past the next tick.
            sh.remux.preempt_aux("dvr");
            tracing::warn!(
                recording_id = rec.id,
                in_use = self.upstream_in_use(),
                cap = sh.cap,
                "upstream busy; deferring recording"
            );
            return Ok(None);
        }
        let Some(proxy) = sh.remux.proxy_args() else {
            return Ok(None);
        };
        let creds = sh.creds.clone()?;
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
            tracing::warn!(
                recording_id = rec.id,
                limit = l.limit,
                current = l.current,
                "concurrency slot denied; deferring recording"
            );
            return Ok(None);
        }
        let fail = |e: String| {
            sh.tracker.release(&session);
            Err(e)
        };
        if let Err(e) = std::fs::create_dir_all(&sh.dir) {
            return fail(format!("dvr dir: {e}"));
        }
        let file = self.file_path_for(&rec.id);
        let path = file.to_string_lossy().into_owned();
        // Media from before an interruption (or a restart of this service) is
        // kept: this ffmpeg writes on at the end of it.
        let resumed = resume_point(&file)
            .and_then(|p| p.map(|p| Ok((append_to(&file, p.len)?, p))).transpose());
        let (stdout, out, kept) = match resumed {
            Ok(None) => (Stdio::null(), Output::File(&path), 0),
            Ok(Some((end, p))) => {
                // No timestamp to go on from: the time since the start.
                let offset_secs = p
                    .offset_secs
                    .unwrap_or_else(|| ((now_ms(now) - ms(&rec.start_utc)) / 1000.0).max(0.0));
                tracing::info!(
                    recording_id = rec.id,
                    kept_bytes = p.len,
                    offset_secs,
                    "dvr recording resumed"
                );
                (end.into(), Output::Append { offset_secs }, p.len)
            }
            // Deferred, not failed: overwriting would lose the earlier part.
            Err(e) => {
                tracing::warn!(recording_id = rec.id, error = %e, "dvr file not readable; retrying");
                sh.tracker.release(&session);
                return Ok(None);
            }
        };
        let secs = (now_ms(until) - now_ms(now)) / 1000.0;
        let args = build_record_args(&live_url(&creds, rec.channel_stream_id), out, secs, &proxy);
        let child = launch::command(Tool::Ffmpeg, &sh.ffmpeg, &args).and_then(|mut cmd| {
            cmd.stdin(Stdio::null())
                .stdout(stdout)
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
        });
        let child = match child {
            Ok(c) => c,
            Err(e) => {
                let detail = sh.remux.scrub(&e.to_string());
                tracing::warn!(recording_id = rec.id, detail, "dvr ffmpeg spawn error");
                return fail(format!("ffmpeg spawn error: {detail}"));
            }
        };
        let ctl = Child {
            term: CancellationToken::new(),
            done: CancellationToken::new(),
            until: Arc::new(AtomicI64::new(until.timestamp_millis())),
        };
        sh.children
            .lock()
            .unwrap()
            .insert(rec.id.clone(), ctl.clone());
        tokio::spawn(sh.remux.clone().watch_recording(
            rec.channel_stream_id.to_string(),
            path.clone().into(),
            ctl.done.clone(),
        ));
        tokio::spawn(
            self.clone()
                .supervise(rec.id.clone(), child, ctl, kept, now),
        );
        Ok(Some(path))
    }

    /// The window closed: the outcome of a row its recorder did not settle (an
    /// orphan whose window closed while the service was down, or one that was
    /// waiting to dial again).
    async fn settle(&self, id: &str) -> sqlx::Result<()> {
        let died_of = self.0.gaps.lock().unwrap().remove(id).map(|g| g.died_of);
        let pool = &self.0.pool;
        let Some(row) = get_recording(pool, id).await? else {
            return Ok(());
        };
        if row.status != "recording" {
            return Ok(());
        }
        let now = (self.0.now)();
        match &row.file_path {
            Some(path) if has_media(path).await => {
                mark_status(pool, id, "completed", None, None, now).await
            }
            _ => {
                let error = died_of.as_deref().unwrap_or(NO_MEDIA);
                mark_status(pool, id, "failed", None, Some(error), now).await
            }
        }
    }
}

impl Recorder for ProviderRecorder {
    async fn start(&self, rec: &Recording, until: DateTime<Utc>) -> Result<Option<String>, String> {
        self.begin(rec, until)
    }

    async fn finish(&self, id: &str) {
        self.stop(id).await;
        if let Err(e) = self.settle(id).await {
            tracing::warn!(recording_id = id, error = %e, "dvr finalize failed");
        }
    }

    /// ffmpeg's own `-t` stays: one that reaches it before a later end is
    /// resumed like any other.
    fn extend(&self, id: &str, until: DateTime<Utc>) {
        if let Some(c) = self.0.children.lock().unwrap().get(id) {
            c.until.store(until.timestamp_millis(), Ordering::Relaxed);
        }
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

    fn running(&self) -> HashSet<String> {
        self.0.children.lock().unwrap().keys().cloned().collect()
    }

    fn heartbeat(&self) {
        for id in self.0.children.lock().unwrap().keys() {
            self.0.tracker.heartbeat(&record_session_id(id));
        }
    }
}

/// SIGTERM (ffmpeg finishes the file), SIGKILL if it is still running after
/// `grace`; the exit status either way.
async fn terminate(
    child: &mut tokio::process::Child,
    grace: Duration,
) -> std::io::Result<std::process::ExitStatus> {
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        // SAFETY: kill(2) on our own child, not yet reaped (id() is None once
        // wait() returned); no pointers involved.
        unsafe {
            libc::kill(pid as i32, libc::SIGTERM);
        }
    }
    #[cfg(not(unix))]
    let _ = child.start_kill();
    match tokio::time::timeout(grace, child.wait()).await {
        Ok(s) => s,
        // Still running past the grace: SIGKILL.
        Err(_) => {
            let _ = child.start_kill();
            child.wait().await
        }
    }
}

#[cfg(unix)]
pub(super) fn exit_signal(st: &std::process::ExitStatus) -> Option<i32> {
    use std::os::unix::process::ExitStatusExt;
    st.signal()
}

#[cfg(not(unix))]
pub(super) fn exit_signal(_: &std::process::ExitStatus) -> Option<i32> {
    None
}

#[cfg(test)]
mod tests;
