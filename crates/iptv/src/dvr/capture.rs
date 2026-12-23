//! The ffmpeg recorder: one supervisor task per recording that keeps a capture
//! running for the whole window.
//!
//! Each ffmpeg attempt writes a new numbered part in `<DVR_DIR>/<id>/` (see
//! `journal`), so a resume after a crash, a deploy or a network fault adds a
//! part and never touches what is already on disk. While the window is open
//! the supervisor treats every ffmpeg exit, clean or not, as a lost
//! connection: it journals the end of the part and dials again with a short
//! backoff. The provider is dialled again far more slowly, and not for ever,
//! because it blocks accounts that keep reconnecting ([`Tuning::redial`]). A part that stops growing (an upstream that stalled without
//! closing) is killed and redialled the same way; ffmpeg's own `-rw_timeout`
//! usually gets there first.
//!
//! The capture does not outlive the service. Its provider socket runs through
//! the in-process SSRF egress proxy (`egress.rs`), which closes with the
//! service, and in the container the service is PID 1, so a detached ffmpeg
//! would hold a dead socket. What bounds the loss instead: the scheduler's
//! first tick at boot resumes every open window into a new part.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use media_core::launch::{self, Tool};
use sqlx::SqlitePool;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::journal::{self, Event, Journal};
use super::tsfix;
use super::{
    PARTIAL_TOLERANCE_SECS, Recorder, Recording, build_hub_record_args, build_record_args,
    get_recording, live_url,
};
use crate::concurrency::{Acquire, Kind, Tracker};
use crate::config::Config;
use crate::remux::Remux;
use crate::streams::Streams;
use crate::tuner::hub::{Event as HubEvent, GapReason, Join, Reader};
use crate::tuner::{self, Hub, Lease, Purpose};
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
    /// A tuner's part that had data and has not grown for this long is stalled.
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
    /// The same two limits for the provider, whose feeds pause for seconds and
    /// go on: past ffmpeg's own read timeout.
    pub provider_stall_after: Duration,
    pub provider_first_byte_after: Duration,
    /// The wait before the provider is dialled again; doubles up to
    /// `redial_max`. The connection is given back meanwhile.
    pub redial: Duration,
    pub redial_max: Duration,
    /// A provider part that lived this long starts the waits over.
    pub healthy_after: Duration,
    /// Short-lived provider parts in a row that end the recording with what
    /// it has.
    pub max_deaths: u32,
}

impl Tuning {
    /// The wait after `failures` in a row (0: the part before ran well).
    fn wait(&self, provider: bool, failures: u32) -> Duration {
        let (first, max) = if provider {
            (self.redial, self.redial_max)
        } else {
            (self.backoff, self.backoff_max)
        };
        match failures {
            0 => Duration::ZERO,
            n => (first * 2u32.saturating_pow(n - 1)).min(max),
        }
    }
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
            provider_stall_after: Duration::from_secs(20),
            provider_first_byte_after: Duration::from_secs(30),
            // The tests against real ffmpeg measure what a redial costs.
            redial: if cfg!(test) {
                Duration::from_millis(250)
            } else {
                PROVIDER_REDIAL
            },
            redial_max: Duration::from_secs(300),
            healthy_after: Duration::from_secs(5 * 60),
            max_deaths: 8,
        }
    }
}

pub(crate) const PROVIDER_REDIAL: Duration = Duration::from_secs(10);

/// A recording handed a running capture starts at least this far back in the
/// shared file, whatever its padding: far enough to open on a keyframe before
/// its programme starts, and to overlap the tail of the one before it, so no
/// picture falls between the two files.
const HANDOVER_PREROLL_MS: i64 = 2_000;

/// A rule builder previews as its fields change: one a second, sustained.
const PREVIEWS_PER_MINUTE: u32 = 60;

/// Why a recording scheduled on a tuner that was since removed fails.
pub const TUNER_REMOVED: &str =
    "tuner removed: the tuner this recording was scheduled on is no longer set up";

/// The tracker session a recording holds while it dials the provider.
pub(crate) fn record_session_id(id: &str) -> String {
    format!("record:{id}")
}

pub(crate) fn signal_name(sig: i32) -> String {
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

impl Ctl {
    /// Wait between two attempts; false when stopped. A handover asked for
    /// meanwhile is answered (no: nothing is running), because the scheduler
    /// waits for that answer.
    async fn pause(&self, wait: Duration) -> bool {
        let over = tokio::time::sleep(wait);
        tokio::pin!(over);
        loop {
            tokio::select! {
                _ = self.term.cancelled() => return false,
                _ = self.pass.notified() => {
                    if let Some(req) = self.handover.lock().unwrap().take() {
                        let _ = req.reply.send(None);
                    }
                }
                _ = &mut over => return true,
            }
        }
    }
}

/// How often a recording that lost its connection asks for one again.
const RESERVE_AGAIN: Duration = Duration::from_secs(5);

/// The last timestamp (seconds) of the newest part that has any, for the next
/// one to go on from. B-frames: the last packet is not the latest picture.
fn last_pts(dir: &Path) -> Option<f64> {
    /// Seconds of even a UHD channel.
    const TAIL: u64 = 4 << 20;
    let packet = journal::TS_PACKET;
    journal::list_parts(dir).iter().rev().find_map(|p| {
        let len = p.bytes - p.bytes % packet;
        let tail = len.min(TAIL - TAIL % packet);
        let mut f = std::fs::File::open(&p.path).ok()?;
        f.seek(SeekFrom::Start(len - tail)).ok()?;
        let mut buf = Vec::new();
        f.take(tail).read_to_end(&mut buf).ok()?;
        buf.chunks_exact(packet as usize)
            .filter_map(packet_pts)
            .reduce(f64::max)
    })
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
    let pts = ((b[0] >> 1) & 7) << 30 | b[1] << 22 | (b[2] >> 1) << 15 | b[3] << 7 | b[4] >> 1;
    Some(pts as f64 / 90_000.0)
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
    /// Bytes of the part that another recording counts on (a handover).
    floor: u64,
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
            floor: 0,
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
    /// Recording id -> the channel held tuned ahead of its start.
    leads: Mutex<HashMap<String, Lead>>,
    /// Antenna recordings being watched.
    players: super::watch::Players,
}

/// A channel kept tuned for a recording that starts soon. The lease is a
/// [`Purpose::Warm`] one: the pool gives its tuner to any viewer or recording
/// that needs it.
struct Lead {
    _lease: Lease,
    _hub: Arc<Hub>,
}

fn lead_holder(id: &str) -> String {
    format!("record-lead:{id}")
}

/// A first part starts at a key picture up to this long before the
/// recording's start, when the channel was tuned by then.
const KEY_BEFORE_START: Duration = Duration::from_secs(2);
/// How late a start can be and still reach back to its scheduled time.
const LATE_START_MS: i64 = 4_000;

/// Runs one supervised capture per recording. Cheap to clone; clones share
/// the captures.
#[derive(Clone)]
pub struct FfmpegRecorder(Arc<Shared>);

/// Where a capture's bytes come from: THE seam between the recorder and its
/// upstream. [`FfmpegRecorder::spawn_part`] is the one place that turns it
/// into ffmpeg's input; nothing else in the recorder knows.
enum Feed {
    /// An Xtream live URL ffmpeg dials through the egress proxy.
    Url(String),
    /// A tuner channel, read from the hub that holds its one connection.
    Hub(HubFeed),
}

/// One reader for the whole window, whatever happens to ffmpeg or to the
/// connection: each part goes on where the one before it stopped reading.
struct HubFeed {
    reader: Arc<tokio::sync::Mutex<HubReader>>,
    hub: Arc<Hub>,
    /// Why the feed ended the part it was on, for the journal.
    ended: Arc<Mutex<Option<String>>>,
    /// Where the part ffmpeg died under really ends: the next part goes on
    /// from there (see [`HubReader::go_back`]).
    resume: Arc<Mutex<Option<tsfix::Cut>>>,
    /// The tuner, shared with whoever watches the channel. Dropped when the
    /// supervisor ends.
    lease: Lease,
}

struct HubReader {
    reader: Reader,
    /// Read from the hub and not (completely) taken by ffmpeg.
    unsent: Option<axum::body::Bytes>,
    /// One clock for the whole recording, whatever the broadcast's does.
    timeline: tsfix::Timeline,
    /// After ffmpeg died: what of the input the part before already holds.
    skip: Option<tsfix::Skip>,
    /// (when, stream offset) of what was last handed to ffmpeg, oldest first.
    sent: VecDeque<(Instant, u64)>,
}

/// Bytes handed to an ffmpeg that then died may not be in its file: they sat
/// in the pipe or in ffmpeg. The next part is fed again from a key picture
/// at least this long before the last byte handed over; what the file does
/// hold is left out of it by its timestamps.
const GO_BACK: Duration = Duration::from_secs(3);
/// How much of what was handed over is remembered.
const SENT_KEPT: Duration = Duration::from_secs(8);

impl HubReader {
    fn new(reader: Reader) -> HubReader {
        HubReader {
            reader,
            unsent: None,
            timeline: tsfix::Timeline::default(),
            skip: None,
            sent: VecDeque::new(),
        }
    }

    /// Continue a recording whose ffmpeg died with the part's real end at
    /// `cut`: from the hub's ring, far enough back that nothing ffmpeg took
    /// with it is missing, and without what is on disk.
    fn go_back(&mut self, cut: tsfix::Cut) {
        self.skip = Some(tsfix::Skip::new(cut));
        let (Some(&(newest, _)), Some(pos)) = (self.sent.back(), self.reader.position()) else {
            return;
        };
        let aged = |age: Duration| {
            self.sent
                .iter()
                .rev()
                .find(|(at, _)| newest.duration_since(*at) >= age)
                .or(self.sent.front())
                .map(|(_, off)| *off)
        };
        let (Some(from), Some(to)) = (aged(GO_BACK * 2), aged(GO_BACK)) else {
            return;
        };
        // The newest key picture at or before `to`.
        let hub = self.reader.hub().clone();
        let Some(mut key) = hub.key_from(from) else {
            return;
        };
        while let Some(next) = hub.key_from(key.offset + 1)
            && next.offset <= to
        {
            key = next;
        }
        if key.offset >= pos {
            return;
        }
        self.reader.seek(key.offset);
        self.unsent = None;
    }
}

/// A channel whose pictures never announce themselves is recorded from
/// wherever it is after this long.
const NO_START_AFTER: Duration = Duration::from_secs(5);

/// Copy the hub into one part's ffmpeg. A gap in the stream ends the part
/// (ffmpeg sees the end of its input and closes the file), so that the journal
/// knows of it; the next part starts with the first byte after the gap.
async fn pipe(
    feed: Arc<tokio::sync::Mutex<HubReader>>,
    ended: Arc<Mutex<Option<String>>>,
    resume: Arc<Mutex<Option<tsfix::Cut>>>,
    mut stdin: tokio::process::ChildStdin,
) {
    let mut feed = feed.lock().await;
    let feed = &mut *feed;
    feed.skip = None;
    let cut = resume.lock().unwrap().take();
    if let Some(cut) = cut {
        feed.go_back(cut);
    }
    let mut wrote = false;
    loop {
        let bytes = match feed.unsent.clone() {
            Some(b) => b,
            None => {
                let before = feed.reader.position();
                let next = if feed.reader.started() {
                    feed.reader.next().await
                } else {
                    let hub = feed.reader.hub().clone();
                    match tokio::time::timeout(NO_START_AFTER, feed.reader.next()).await {
                        Ok(ev) => ev,
                        Err(_) => {
                            if hub.last_data().is_some() {
                                feed.reader.rejoin(Join::Oldest);
                            }
                            continue;
                        }
                    }
                };
                match next {
                    Some(HubEvent::Data(d)) => {
                        // Stream (not the tables put in front of it) moves
                        // the reader on by its own length.
                        let len = d.bytes.len() as u64;
                        let off = before.filter(|b| feed.reader.position() == Some(b + len));
                        if let Some(off) = off {
                            let now = Instant::now();
                            feed.sent.push_back((now, off));
                            while feed
                                .sent
                                .front()
                                .is_some_and(|(at, _)| now.duration_since(*at) > SENT_KEPT)
                            {
                                feed.sent.pop_front();
                            }
                        }
                        let bytes = feed.timeline.apply(off, d.at, d.bytes);
                        let bytes = match &mut feed.skip {
                            Some(skip) => skip.filter(bytes),
                            None => bytes,
                        };
                        if bytes.is_empty() {
                            continue;
                        }
                        bytes
                    }
                    Some(HubEvent::Format(_)) => continue,
                    Some(HubEvent::Gap(g)) => {
                        if !wrote {
                            continue;
                        }
                        let ms = g.to.duration_since(g.from).unwrap_or_default().as_millis();
                        *ended.lock().unwrap() = Some(match g.reason {
                            GapReason::Upstream => {
                                format!("tuner connection lost for {ms} ms")
                            }
                            GapReason::Overrun => {
                                format!("recorder too slow: {} bytes lost", g.lost_bytes)
                            }
                        });
                        return;
                    }
                    // Only when the lease is gone, which is when we end.
                    None => return,
                }
            }
        };
        // Kept until it is through: ffmpeg can die under the write.
        feed.unsent = Some(bytes.clone());
        if stdin.write_all(&bytes).await.is_err() {
            return;
        }
        feed.unsent = None;
        wrote = true;
    }
}

/// How one ffmpeg attempt ended.
struct PartEnd {
    /// For the journal: `stop`, `stall`, or the exit.
    reason: String,
    /// The exit itself, for the error of a recording that captured nothing.
    exit: String,
    had_data: bool,
    lived: Duration,
    /// A tuner part that ffmpeg died under: where it really ends.
    cut: Option<tsfix::Cut>,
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
        let players = super::watch::Players::new(
            Path::new(&config.dvr_dir),
            super::watch::Encoder {
                ffmpeg: PathBuf::from(&config.iptv_ffmpeg_bin),
                preset: config.iptv_reencode_preset.clone(),
                threads: config.iptv_reencode_threads,
                max_height: config.iptv_reencode_max_height,
            },
        );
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
            leads: Mutex::default(),
            players,
        }))
    }

    /// The recording's directory of parts (what `file_path` stores).
    pub fn file_path_for(&self, id: &str) -> PathBuf {
        self.0.dir.join(id)
    }

    pub(crate) fn players(&self) -> &super::watch::Players {
        &self.0.players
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

    /// A recording begun before parts wrote `<DVR_DIR>/<id>.ts`. That file
    /// becomes the recording's first part, wherever the recording is next
    /// touched: resumed into a new part, or settled because its window closed
    /// before any new part started (the first boot after the upgrade). Left
    /// where it was it would be a "failed: no data captured" recording with
    /// its whole programme on disk.
    fn adopt_legacy(&self, id: &str) {
        let plain_id = !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric());
        let legacy = self.0.dir.join(format!("{id}.ts"));
        if !plain_id || !legacy.is_file() {
            return;
        }
        let dir = self.file_path_for(id);
        if !journal::list_parts(&dir).is_empty() || std::fs::create_dir_all(&dir).is_err() {
            return;
        }
        if std::fs::rename(&legacy, dir.join(journal::part_name(1))).is_ok() {
            journal::sync_dir(&dir);
            journal::sync_dir(&self.0.dir);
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
        let dir = self.file_path_for(&rec.id);
        std::fs::create_dir_all(&dir).map_err(|e| format!("dvr dir: {e}"))?;
        self.adopt_legacy(&rec.id);
        let part = journal::next_part(&dir);
        let path = dir.join(journal::part_name(part));
        let secs = (until_ms - self.now_ms()) as f64 / 1000.0;
        let file = path.to_string_lossy();
        let (args, stdin) = match feed {
            Feed::Url(url) => {
                let proxy = sh.remux.proxy_args().ok_or("egress proxy down")?;
                let resume_at = last_pts(&dir);
                (
                    build_record_args(url, &file, secs, resume_at, &proxy),
                    Stdio::null(),
                )
            }
            Feed::Hub(_) => (build_hub_record_args(&file, secs), Stdio::piped()),
        };
        let mut child = launch::command(Tool::Ffmpeg, &sh.ffmpeg, &args)
            .and_then(|mut cmd| {
                cmd.stdin(stdin)
                    .stdout(Stdio::null())
                    .stderr(Stdio::piped())
                    .kill_on_drop(true)
                    .spawn()
            })
            .map_err(|e| {
                let detail = sh.remux.scrub(&e.to_string());
                tracing::warn!(recording_id = rec.id, detail, "dvr ffmpeg spawn error");
                format!("ffmpeg spawn error: {detail}")
            })?;
        if let (Feed::Hub(h), Some(stdin)) = (feed, child.stdin.take()) {
            *h.ended.lock().unwrap() = None;
            tokio::spawn(pipe(
                h.reader.clone(),
                h.ended.clone(),
                h.resume.clone(),
                stdin,
            ));
        }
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
    async fn watch(
        &self,
        id: &str,
        live: &mut Live,
        ctl: &Ctl,
        feed: &Feed,
    ) -> Result<PartEnd, Handover> {
        let sh = &self.0;
        let t = &sh.tuning;
        let (stall_after, first_byte_after) = match feed {
            Feed::Url(_) => (t.provider_stall_after, t.provider_first_byte_after),
            Feed::Hub(_) => (t.stall_after, t.first_byte_after),
        };
        let describe = |(code, signal): (Option<i32>, Option<i32>)| {
            let code = code.map_or_else(|| "null".into(), |c| c.to_string());
            let signal = signal.map(signal_name).unwrap_or_default();
            format!("ffmpeg exited code={code} signal={signal}")
        };
        let mut died = false;
        let (reason, exit) = loop {
            tokio::select! {
                _ = ctl.term.cancelled() => {
                    let exit = describe(self.terminate(&mut live.child).await);
                    break ("stop".to_string(), exit);
                }
                status = live.child.wait() => {
                    let exit = describe(exit_of(&status));
                    let ended = match feed {
                        Feed::Hub(h) => h.ended.lock().unwrap().take(),
                        Feed::Url(_) => None,
                    };
                    died = ended.is_none();
                    break (ended.unwrap_or_else(|| exit.clone()), exit);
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
                    if (live.had_data && quiet >= stall_after)
                        || (!live.had_data && quiet >= first_byte_after)
                    {
                        // Nothing to flush from a stalled input: do not wait.
                        let _ = live.child.start_kill();
                        let exit = describe(exit_of(&live.child.wait().await));
                        let refusal = match feed {
                            Feed::Hub(h) => h.hub.refusal(),
                            Feed::Url(_) => None,
                        };
                        if let Some(why) = refusal {
                            break (format!("tuner refused: {why:?}"), format!("tuner refused: {why:?}"));
                        }
                        died = true;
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
        // ffmpeg went without being asked to and without its input ending:
        // it took what it had not written with it, and may have stopped in
        // the middle of a frame. The part is cut back to its last whole
        // frame, and the next one goes on from exactly there.
        let mut cut = None;
        if let Feed::Hub(_) = feed
            && died
            && live.had_data
        {
            cut = tsfix::tail(&live.path, live.floor);
            if cut.is_some() {
                live.size = std::fs::metadata(&live.path).map_or(live.size, |m| m.len());
            }
        }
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
            cut,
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
        live.floor = limit;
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
        let provider = matches!(feed, Feed::Url(_));
        let mut failures = 0u32;
        let mut gave_up = false;
        let mut last_exit;
        'window: loop {
            let attempt = match next.take() {
                Some(a) => Ok(a),
                None => self.spawn_part(&rec, ctl.until.load(Ordering::Relaxed), &feed),
            };
            match attempt {
                Ok((child, part, path)) => {
                    let mut live = Live::new(child, part, path, self.now_ms());
                    // How evenly the feed delivers is learned from recordings
                    // too (see `remux::delivery`).
                    let _learning = provider.then(|| {
                        let done = CancellationToken::new();
                        tokio::spawn(sh.remux.clone().watch_recording(
                            rec.channel_stream_id.to_string(),
                            live.path.clone(),
                            done.clone(),
                        ));
                        done.drop_guard()
                    });
                    let end = loop {
                        match self.watch(&rec.id, &mut live, &ctl, &feed).await {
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
                                if let Feed::Hub(h) = &feed {
                                    h.lease.set_title(Some(rec.title.clone()));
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
                    if let (Feed::Hub(h), Some(cut)) = (&feed, end.cut) {
                        *h.resume.lock().unwrap() = Some(cut);
                    }
                    tracing::warn!(
                        recording_id = rec.id,
                        part = live.part,
                        reason = end.reason,
                        "dvr capture interrupted inside its window; reconnecting"
                    );
                    failures = if provider && end.had_data && end.lived >= t.healthy_after {
                        1
                    } else if !provider && end.had_data && end.lived >= t.steady_after {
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
            if provider {
                if failures >= t.max_deaths {
                    tracing::warn!(recording_id = rec.id, failures, "dvr recording given up");
                    last_exit = format!("{last_exit} (gave up after {failures} tries)");
                    gave_up = true;
                    break;
                }
                // Nothing is dialled while it waits: a viewer can have the
                // connection.
                sh.tracker.release(&record_session_id(&rec.id));
            }
            if !ctl.pause(t.wait(provider, failures)).await {
                break;
            }
            while provider && !self.reserve(&rec) {
                if self.now_ms() >= ctl.until.load(Ordering::Relaxed)
                    || !ctl.pause(t.redial.min(RESERVE_AGAIN)).await
                {
                    break 'window;
                }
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
        let closed = gave_up || ctl.closed.load(Ordering::Relaxed);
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
            // Deleted while it was being captured (a cancel and a delete in
            // quick succession): nothing refers to its parts any more.
            let gone = Recording {
                id: id.to_string(),
                ..Recording::default()
            };
            super::remove_files(&sh.dir, &gone).await;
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
        self.adopt_legacy(id);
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
                    partial = ?, status = ?, error = ?, file_path = COALESCE(?, file_path)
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
            // What is on disk is the directory of parts, whatever the row
            // said before (the single file of a recording begun before parts).
            let path = (cov.bytes > 0).then(|| dir.to_string_lossy().into_owned());
            q = q.bind(partial).bind(status).bind(error).bind(path);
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
    /// A tuner channel's feed: a reader on the channel's hub and a Record
    /// lease, which shares the tuner of whoever watches the channel already
    /// and otherwise takes one (a warm one if need be). `Ok(None)` when every tuner is held by an active
    /// watch or another recording (deferred; the next tick asks again).
    async fn tune(&self, rec: &Recording) -> Result<Option<Feed>, String> {
        let sh = &self.0;
        // A lookup that fails now (the database busy, a device whose address
        // is not known at the moment, a channel being re-imported) may work
        // on the next tick: deferred while the window is open, never the end
        // of the recording.
        let looked_up = sh
            .streams
            .upstream_for(&sh.pool, &sh.config, &rec.channel_stream_id.to_string())
            .await;
        let ch = match looked_up.map(|up| up.tuner) {
            Ok(Some(ch)) => ch,
            Ok(None) => return Err("tuner channel: not a tuner channel".into()),
            Err(e) => {
                // The one lookup failure that waiting does not mend: the
                // device this was scheduled on is no longer set up. A slot is
                // never given to another device, so no row for it is final.
                let slot = (rec.channel_stream_id - tuner::TUNER_ID_BASE) / tuner::DEVICE_SPAN;
                let device: Result<Option<i64>, _> =
                    sqlx::query_scalar("SELECT slot FROM tuner_devices WHERE slot = ?")
                        .bind(slot)
                        .fetch_optional(&sh.pool)
                        .await;
                if matches!(device, Ok(None)) {
                    return Err(TUNER_REMOVED.into());
                }
                if sh.deferred.lock().unwrap().insert(rec.id.clone()) {
                    tracing::warn!(
                        recording_id = rec.id,
                        error = %e,
                        "tuner channel not resolvable now; deferring recording"
                    );
                }
                return Ok(None);
            }
        };
        let leases = &sh.streams.tuners.leases;
        let holder = record_session_id(&rec.id);
        let lease = || leases.join(&ch.device_id, ch.stream_id, Purpose::Record, &holder);
        let lease = match lease() {
            Ok(l) => l,
            Err(busy) => {
                // A preview or an idle viewer gives its tuner up for a
                // recording; an active watch or another recording does not.
                // The hub waits for the old socket to close before it dials.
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
        let hub = sh.streams.tuners.hubs.open(&ch);
        // The recorder's own lease holds the channel from here on.
        sh.leads.lock().unwrap().remove(&rec.id);
        // A recording's first part opens on the key picture at (just before)
        // its start: the channel was tuned ahead of time, so the hub's ring
        // holds it. A later part (the service came back) must not repeat
        // what the parts before it hold: from the newest key picture on.
        let first = journal::list_parts(&self.file_path_for(&rec.id))
            .iter()
            .all(|p| p.bytes == 0);
        let join = match rec.hard() {
            Some((start, _)) if first => {
                let begin = start - rec.pad_start_secs.max(0) * 1000;
                let late = (self.now_ms() - begin).clamp(0, LATE_START_MS) as u64;
                Join::Within(Duration::from_millis(late) + KEY_BEFORE_START)
            }
            _ => Join::Latest,
        };
        Ok(Some(Feed::Hub(HubFeed {
            // Every byte from the newest picture on: what is before it could
            // not be shown.
            reader: Arc::new(tokio::sync::Mutex::new(HubReader::new(
                hub.reader(join, true),
            ))),
            resume: Arc::default(),
            hub,
            ended: Arc::default(),
            lease,
        })))
    }

    /// Take the tracker slot this recording captures under, or say why not
    /// (once) and return false. The provider's connections are capped; a tuner
    /// is not one of them, its budget is the device's.
    fn reserve(&self, rec: &Recording) -> bool {
        let sh = &self.0;
        let provider = !tuner::is_tuner_id(rec.channel_stream_id);
        if provider && sh.cap > 0 && self.upstream_in_use() >= sh.cap {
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
            return false;
        }
        // Reserve before dialing; a synthetic sub never dedupes against a real
        // viewer. A refusal (the tracker's own cap) defers like a busy upstream.
        if let Err(l) = sh.tracker.try_acquire(Acquire {
            sub: format!("dvr:{}", rec.id),
            session_id: record_session_id(&rec.id),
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
            return false;
        }
        sh.deferred.lock().unwrap().remove(&rec.id);
        true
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
            Feed::Url(live_url(&sh.creds.clone()?, rec.channel_stream_id))
        };
        if !self.reserve(&rec) {
            return Ok(None);
        }
        let session = record_session_id(&rec.id);
        let dir = self.file_path_for(&rec.id);
        self.adopt_legacy(&rec.id);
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

    async fn prepare(&self, soon: &[Recording]) {
        let sh = &self.0;
        let pool = &sh.streams.tuners.leases;
        // Held for a recording that started, was cancelled or moved away, or
        // a hold the pool gave to somebody who needed the tuner.
        sh.leads.lock().unwrap().retain(|id, _| {
            soon.iter().any(|r| &r.id == id) && pool.lease_of(&lead_holder(id)).is_some()
        });
        for rec in soon {
            if sh.leads.lock().unwrap().contains_key(&rec.id) {
                continue;
            }
            let looked_up = sh
                .streams
                .upstream_for(&sh.pool, &sh.config, &rec.channel_stream_id.to_string())
                .await;
            let Some(ch) = looked_up.ok().and_then(|up| up.tuner) else {
                continue;
            };
            // Only a tuner nobody holds: a busy device is left as it is, and
            // the recording starts as it would have.
            let holder = lead_holder(&rec.id);
            let Ok(lease) = pool.join(&ch.device_id, ch.stream_id, Purpose::Warm, &holder) else {
                continue;
            };
            lease.set_title(Some(rec.title.clone()));
            let hub = sh.streams.tuners.hubs.open(&ch);
            sh.leads.lock().unwrap().insert(
                rec.id.clone(),
                Lead {
                    _lease: lease,
                    _hub: hub,
                },
            );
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
