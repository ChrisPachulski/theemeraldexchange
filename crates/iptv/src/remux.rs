//! Live remux for AVPlayer (iptvRemux.ts): one ffmpeg per viewer/channel turns
//! the provider's MPEG-TS into a 2 s sliding-window HLS playlist in a temp dir.
//! This is the single place a remux opens a provider connection, so the
//! upstream cap is enforced here: sessions, plus SIGTERMed children that still
//! hold their socket (draining), plus feed-check captures (aux), plus the
//! tracker's raw live and DVR slots. A capture only ever takes a free slot,
//! and whoever needs it preempts it.
//!
//! Each child has one supervisor task that reads its stderr (codec probe,
//! timestamp storm and single-jump detectors, segment-stall watchdog), checks
//! that a copy session's segments still decode once ffmpeg complains, signals
//! it, and on exit tags dead feeds, relaunches in place or cleans up.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::Duration;

use emerald_fetch::Url;
use media_core::launch::{self, Tool};
use regex::Regex;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::Child;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep_until};
use tokio_util::sync::CancellationToken;

use crate::concurrency::{REMUX_IDLE_MS, Tracker};
use crate::config::Config;
use crate::egress::tap::{HANDOVER_URL, Tap};
use crate::egress::{Egress, FFMPEG_PROXIED_PROTOCOLS};
use crate::fingerprint::{FP_FPS, FP_FRAME_BYTES};
use crate::streams::{DEAD_FEED_CLEAN_EOF, DeadFeeds, UPSTREAM_USER_AGENT, encode_uri_component};

pub mod boot_sweep;
mod cadence;
mod delivery;
mod history;
pub(crate) mod memory;
mod picture;
mod repeats;
pub(crate) mod tuner;

/// A channel seen serving non-H.264 video is re-encoded this long.
const REENCODE_MEMORY: Duration = Duration::from_secs(6 * 3600);
/// A channel seen padding film to 30 fps is decimated back to 24 this long.
/// Shorter than a day: a general channel moves on to 30 fps shows.
const FILM_MEMORY: Duration = Duration::from_secs(3 * 3600);

/// A feed the short probe could not describe is opened with the long one for
/// this long.
const PATIENT_MEMORY: Duration = Duration::from_secs(6 * 3600);

/// FFmpeg reads MPEG-TS for this whole time on every feed, however early the
/// codecs are known, so it is the largest part of a channel's start.
const PROBE_FAST: &str = "1M";
/// For feeds that declare a track late. Mapping is fixed once the probe ends:
/// a track it could not describe stays missing for the whole launch.
const PROBE_PATIENT: &str = "10M";
/// Media a feed must have published for an early stall to earn a retry.
const EARLY_RETRY_SECONDS: f64 = 8.0;
/// A provider can send keepalives forever without a single playable frame.
/// Allow the 15 s playlist wait and one Retry-After interval for a slow start.
const FIRST_SEGMENT_LIMIT: Duration = Duration::from_secs(18);
/// How long an exited child's stderr may stay open (held by some other process)
/// before the supervisor stops reading it. A plain exit closes it at once.
const EXIT_DRAIN: Duration = Duration::from_secs(2);
/// Discontinuity bursts and large jumps warrant a progress check even at startup.
pub const TS_STORM_LINES: u32 = 30;
/// Jump large enough to arm the progress watchdog, in microseconds (1 h).
pub const TS_JUMP_RELAUNCH_US: f64 = 3_600_000_000.0;
/// A feed-check capture is killed past this.
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(60);
/// Frames kept per capture (two minutes).
const MAX_FRAME_BYTES: usize = FP_FRAME_BYTES * FP_FPS * 120;

static VIDEO_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"Stream #\d+:\d+.*: Video: (\w+)").unwrap());
static SEG_OPEN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"Opening '[^']*seg_(\d+)\.ts' for writing").unwrap());
static INPUT_STREAM_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*Stream #0:\d+.*?: (Audio|Video): ").unwrap());
/// An input track's index, PID and kind, and the inputs FFmpeg chose to use
/// (av_dump_format and transcode_init in 5.1; the same in 9).
static TRACK_PID_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*Stream #0:(\d+)\[0x([0-9a-f]+)\].*?: (Audio|Video): ").unwrap()
});
static MAPPED_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*Stream #0:(\d+) -> #").unwrap());
static RATE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r", [1-9]\d* Hz\b").unwrap());
/// The H.264 parser of a video-copy session refusing what it is given.
static H264_COMPLAINT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\[(NULL|h264) @ ").unwrap());
/// Closed segments checked after one warning: the one being written when it
/// came may still start with a good picture, the next cannot.
const OUTPUT_CHECKS: u8 = 2;
static JUMP_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"timestamp discontinuity \(stream id=\d+\): (-?\d+)").unwrap());
static HTTP_ERROR_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\[https? @ [^\]]+\] HTTP error (\d{3})\b").unwrap());
/// A parser or decoder only speaks once it has been given bytes.
static MEDIA_COMPLAINT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\[(mpegts|h264|hevc|mpeg2video|aac|ac3|eac3|mp2|mp3)(float)? @ ").unwrap()
});
static PATH_CREDS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(https?://[^/\s]+/[^/\s]+/)([^/\s]+)/([^/\s]+)/").unwrap());
static USER_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"([?&])username=[^&\s]*").unwrap());
static PASS_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"([?&])password=[^&\s]*").unwrap());

/// Watchdog and lifetime constants. Tests shorten them; prod uses `default()`.
#[derive(Clone, Copy)]
pub(crate) struct Timings {
    /// After a segment or a severe clock warning, allow for provider
    /// bursts (gaps of about 10 s) before declaring the muxer stuck.
    pub stall: Duration,
    /// Time between bounded samples of already published segments.
    pub picture_interval: Duration,
    /// Minimum healthy run for repeated in-place retries. A new session
    /// that already supplied its starting window gets one early retry.
    pub relaunch_floor: Duration,
    pub storm_window: Duration,
    /// Time between film-cadence samples of published segments.
    pub cadence_interval: Duration,
    /// A clean EOF sooner than this is a dead-channel placeholder.
    pub dead_lifetime: Duration,
    /// SIGTERM, then SIGKILL after this.
    pub kill_grace: Duration,
    /// Past the 80 s window plus AVPlayer's buffered fetch gaps.
    pub idle: Duration,
    pub sweep_every: Duration,
}

impl Default for Timings {
    fn default() -> Self {
        Timings {
            stall: Duration::from_secs(12),
            picture_interval: Duration::from_secs(16),
            relaunch_floor: Duration::from_secs(20),
            storm_window: Duration::from_secs(10),
            cadence_interval: Duration::from_secs(20),
            dead_lifetime: DEAD_FEED_CLEAN_EOF,
            kill_grace: Duration::from_secs(5),
            idle: Duration::from_millis(REMUX_IDLE_MS),
            sweep_every: Duration::from_secs(5),
        }
    }
}

/// Redact the Xtream creds (literal and percent-encoded), path-style
/// `/live/<user>/<pass>/` segments and query-style creds from a log line.
pub fn scrub(line: &str, user: &str, pass: &str) -> String {
    let mut out = line.to_string();
    for v in [user, pass] {
        if v.is_empty() {
            continue;
        }
        out = out.replace(v, "REDACTED");
        let enc = encode_uri_component(v);
        if enc != v {
            out = out.replace(&enc, "REDACTED");
        }
    }
    let out = PATH_CREDS_RE.replace_all(&out, "${1}REDACTED/REDACTED/");
    let out = USER_RE.replace_all(&out, "${1}username=REDACTED");
    PASS_RE
        .replace_all(&out, "${1}password=REDACTED")
        .into_owned()
}

/// Only http(s) reaches ffmpeg's `-i`; pairs with `-protocol_whitelist`.
fn assert_http(upstream: &str) -> Result<(), String> {
    let u =
        Url::parse(upstream).map_err(|_| "remux upstream URL is not a valid URL".to_string())?;
    match u.scheme() {
        "http" | "https" => Ok(()),
        s => Err(format!("remux upstream protocol not allowed: {s}:")),
    }
}

fn safe_id_part(v: &str) -> String {
    v.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "_.-".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// What one stderr line asks the supervisor to do.
#[derive(Debug, PartialEq)]
pub(crate) enum Verdict {
    /// Log it; `arm_stall` when ffmpeg opened a new segment.
    Log { arm_stall: bool },
    /// A copy session's input is not H.264: remember the channel, kill.
    Reencode(String),
    /// The short probe left a track undescribed: probe again for longer.
    Patient,
    /// FFmpeg reports corrections too. Only stalled output calls for a redial.
    WatchClock(String),
    /// A copy session's H.264 parser rejects packet after packet: the
    /// provider may have changed codec on the open connection.
    WatchOutput(String),
}

/// The stderr reader's state for one ffmpeg launch.
pub(crate) struct Probe {
    reencode: bool,
    storm_window: Duration,
    pub saw_output: bool,
    codec_decided: bool,
    /// The short probe is in use, and its result has not been judged yet.
    judge_probe: bool,
    audio_described: bool,
    video_described: bool,
    storm_count: u32,
    storm_start: Option<Instant>,
    complaints: u32,
    complaints_start: Option<Instant>,
    input_opened: bool,
    got_bytes: bool,
    http_status: Option<u16>,
    /// Input tracks: index, PID, whether it is sound. Then the indexes in use.
    tracks: Vec<(String, u16, bool)>,
    mapping: bool,
    mapped: Vec<String>,
}

impl Probe {
    pub fn new(reencode: bool, patient: bool, storm_window: Duration) -> Self {
        Probe {
            reencode,
            judge_probe: !patient,
            audio_described: false,
            video_described: false,
            storm_window,
            saw_output: false,
            codec_decided: false,
            storm_count: 0,
            storm_start: None,
            complaints: 0,
            complaints_start: None,
            input_opened: false,
            got_bytes: false,
            http_status: None,
            tracks: Vec::new(),
            mapping: false,
            mapped: Vec::new(),
        }
    }

    /// What the provider sent this launch: `video` ffmpeg could open,
    /// `unreadable` bytes it could not, an HTTP error (`refused`), or
    /// `nothing` (silence or no connection).
    pub fn provider_sent(&self) -> &'static str {
        if self.input_opened {
            "video"
        } else if self.http_status.is_some() {
            "refused"
        } else if self.got_bytes {
            "unreadable"
        } else {
            "nothing"
        }
    }

    /// The PID of the sound this launch plays (None: it plays none), once a
    /// segment opens after the stream mapping was printed. Never when a line
    /// was not what we know: the feed is then left as it is.
    pub fn plays(&self, arm_stall: bool) -> Option<Option<u16>> {
        if !arm_stall || self.mapped.is_empty() {
            return None;
        }
        let track = |i: &String| self.tracks.iter().find(|(n, ..)| n == i);
        let used: Option<Vec<_>> = self.mapped.iter().map(track).collect();
        let sound = used?.into_iter().find(|(.., sound)| *sound);
        Some(sound.map(|(_, pid, _)| *pid))
    }

    /// The launch will not be thrown away for a longer probe.
    pub fn settled(&self) -> bool {
        !self.judge_probe
    }

    /// The input was read as H.264 and is being copied, so every published
    /// segment is promised to hold H.264 pictures.
    pub fn copies_h264(&self) -> bool {
        !self.reencode && self.codec_decided
    }

    pub fn line(&mut self, line: &str, now: Instant) -> Verdict {
        self.input_opened |= line.starts_with("Input #");
        self.got_bytes |= MEDIA_COMPLAINT_RE.is_match(line);
        if let Some(c) = HTTP_ERROR_RE.captures(line) {
            self.http_status = c[1].parse().ok();
        }
        self.mapping |= line.starts_with("Stream mapping:");
        if let Some(c) = TRACK_PID_RE.captures(line) {
            if let Ok(pid) = u16::from_str_radix(&c[2], 16) {
                self.tracks.push((c[1].into(), pid, &c[3] == "Audio"));
            }
        } else if self.mapping
            && let Some(c) = MAPPED_RE.captures(line)
        {
            self.mapped.push(c[1].into());
        }
        if self.judge_probe {
            if let Some(c) = INPUT_STREAM_RE.captures(line) {
                // FFmpeg prints no sample rate for sound it could not
                // describe, and then drops it. Video needs only its codec: a
                // copy carries the rest, a decoder learns it.
                match &c[1] {
                    "Audio" => self.audio_described |= RATE_RE.is_match(line),
                    _ => self.video_described |= !line.contains("Video: none"),
                }
            }
            let mapped = line.starts_with("Stream mapping:")
                || line.starts_with("Output #")
                || SEG_OPEN_RE.is_match(line);
            let unknown = VIDEO_RE.captures(line).is_some_and(|c| &c[1] == "none");
            if mapped || unknown {
                self.judge_probe = false;
                if self.input_opened && !(self.audio_described && self.video_described) {
                    return Verdict::Patient;
                }
            }
        }
        // The Output dump has a "Video:" line too; only the INPUT codec counts.
        if line.starts_with("Output #") {
            self.saw_output = true;
        }
        if !self.codec_decided
            && !self.saw_output
            && !self.reencode
            && let Some(c) = VIDEO_RE.captures(line)
        {
            self.codec_decided = true;
            let codec = c[1].to_lowercase();
            if codec != "h264" && codec != "avc" {
                return Verdict::Reencode(codec);
            }
        }
        let arm_stall = SEG_OPEN_RE.is_match(line);
        // Before the output starts these come from the input probe's decoder
        // joining mid-GOP. A re-encode's decoder conceals its own errors.
        if self.saw_output && self.copies_h264() && H264_COMPLAINT_RE.is_match(line) {
            if self
                .complaints_start
                .is_none_or(|s| now.duration_since(s) > self.storm_window)
            {
                self.complaints_start = Some(now);
                self.complaints = 0;
            }
            self.complaints += 1;
            if self.complaints == TS_STORM_LINES {
                return Verdict::WatchOutput(format!(
                    "H.264 parser rejecting the copied video (lines={})",
                    self.complaints
                ));
            }
        }
        if line.contains("timestamp discontinuity") {
            let jump: f64 = JUMP_RE
                .captures(line)
                .and_then(|c| c[1].parse().ok())
                .unwrap_or(0.0);
            if jump.abs() > TS_JUMP_RELAUNCH_US {
                return Verdict::WatchClock(format!(
                    "single timestamp jump over an hour (jumpHours={:.2})",
                    jump / 3.6e9
                ));
            }
            if self
                .storm_start
                .is_none_or(|s| now.duration_since(s) > self.storm_window)
            {
                self.storm_start = Some(now);
                self.storm_count = 0;
            }
            self.storm_count += 1;
            if self.storm_count == TS_STORM_LINES {
                return Verdict::WatchClock(format!(
                    "timestamp-discontinuity storm (lines={})",
                    self.storm_count
                ));
            }
        }
        Verdict::Log { arm_stall }
    }
}

enum Sig {
    /// SIGTERM now, SIGKILL after the grace.
    Term,
}

struct Session {
    stream_id: String,
    sub: String,
    started_at: Instant,
    last_seen: Instant,
    /// See [`Remux::is_settled`].
    settled: bool,
    child: u64,
    ctl: UnboundedSender<Sig>,
    /// What a tuner session is making, once it is.
    picture: Option<tuner::Picture>,
    /// The channel's other feeds, where a stalled one hands over.
    others: Vec<String>,
}

#[derive(Default)]
struct Inner {
    sessions: HashMap<String, Session>,
    /// Children we signalled that have not exited: each still holds its
    /// provider socket, so the cap counts it until its exit.
    draining: HashSet<u64>,
    /// The draining children that hold a tuner, not a provider socket: they
    /// are in `draining` too, and left out of the provider count.
    draining_tuner: HashSet<u64>,
    /// Feed-check captures holding a provider connection, by child id.
    aux: HashMap<u64, CancellationToken>,
}

/// What a feed-check capture read.
#[derive(Debug, Default)]
pub struct Capture {
    /// ffmpeg exited 0.
    pub ok: bool,
    /// Killed by a signal: preempted by a viewer, or past the timeout.
    pub killed: bool,
    pub frames: Vec<u8>,
}

/// A running capture.
pub struct CaptureTask {
    pub kill: CancellationToken,
    pub done: JoinHandle<Capture>,
}

impl CaptureTask {
    /// SIGKILL it; [`CaptureTask::frames`] then reads `killed`.
    pub fn kill(&self) {
        self.kill.cancel();
    }

    pub async fn frames(self) -> Capture {
        // Dropping a JoinHandle detaches the task. An interrupted sweep
        // must also stop the decoder and give back its provider slot.
        let guard = self.kill.drop_guard();
        let result = self.done.await.unwrap_or_default();
        guard.disarm();
        result
    }
}

/// A started session: where its playlist lands.
#[derive(Clone, Debug)]
pub struct Started {
    pub session_id: String,
    pub dir: PathBuf,
    pub manifest_path: PathBuf,
}

/// A session as listed (the stale-entry checks and tests read these).
#[derive(Clone, Debug)]
pub struct Listed {
    pub session_id: String,
    pub stream_id: String,
    pub sub: String,
    pub started_at: Instant,
    pub last_seen: Instant,
}

struct Shared {
    ffmpeg: PathBuf,
    picture_checks: bool,
    early_start: bool,
    picture_slot: tokio::sync::Semaphore,
    history: std::sync::OnceLock<tokio::sync::mpsc::Sender<history::Run>>,
    tmp_dir: PathBuf,
    cap: usize,
    preset: String,
    threads: u64,
    max_height: u64,
    user: String,
    pass: String,
    egress: Egress,
    tracker: Arc<Tracker>,
    dead: Arc<DeadFeeds>,
    t: Timings,
    inner: Mutex<Inner>,
    reencode: Mutex<HashMap<String, Instant>>,
    film: Mutex<HashMap<String, Instant>>,
    delivery: delivery::Delivery,
    /// Threads of a tuner encode. Its input is paced by the broadcast, so more
    /// threads do not cost more CPU; they shorten the burst at the start.
    encoder_threads: u64,
    /// Tuner pictures at most this high; 0: the CPU budget decides.
    tuner_height: u64,
    cpu: tuner::CpuMeter,
    /// Encoders waiting for input.
    spares: Mutex<Vec<tuner::Spare>>,
    /// The stream formats watched last.
    recent: Mutex<Vec<crate::tuner::ts::StreamInfo>>,
    spare_turn: AtomicU64,
    /// When a tuner channel was last started, and with which sound.
    last_tune: Mutex<Instant>,
    last_audio: Mutex<tuner::Audio>,
    /// This ffmpeg's deinterlacers repeat captions (asked once).
    doubles_captions: tokio::sync::OnceCell<bool>,
    /// The dearest tuner encode still tried, after one could not keep up.
    too_dear: Mutex<Option<(tuner::Rung, Instant)>>,
    /// Feeds that declare a track after the short probe has ended.
    patient: Mutex<HashMap<String, Instant>>,
    activity: Mutex<Instant>,
    ids: AtomicU64,
}

/// The remux registry. Cheap to clone; every clone is the same registry.
#[derive(Clone)]
pub struct Remux(Arc<Shared>);

/// What one launch needs; kept by its supervisor for an in-place relaunch.
struct Plan {
    session_id: String,
    stream_id: String,
    dir: PathBuf,
    manifest_path: PathBuf,
    upstream: String,
    reencode: bool,
    /// Re-encode with `decimate`: the channel pads 24 fps film to 30.
    film: bool,
    /// Probe for ten seconds: this feed declares a track late, or has not
    /// earned an early start.
    patient: bool,
    /// Carry on with the provider connection the last ffmpeg had.
    handover: bool,
    proxy: [String; 2],
    /// None when it could not listen: the session has the shared way out.
    tap: Option<Tap>,
}

fn remembered(map: &Mutex<HashMap<String, Instant>>, stream_id: &str) -> bool {
    let mut m = map.lock().unwrap();
    match m.get(stream_id) {
        Some(exp) if *exp > Instant::now() => true,
        Some(_) => {
            m.remove(stream_id);
            false
        }
        None => false,
    }
}

/// Repair only invalid packet times on the video-copy path. A decoder can
/// receive frames in a different order than they are displayed (B-frames).
/// Preserve that difference when advancing a repeated or backwards DTS.
/// For a negative or implausibly large delay, use the initial reorder delay
/// if valid. Do not do arithmetic on a missing decode timestamp.
fn video_clock_filter() -> String {
    let decode = "if(lte(DTS,PREV_OUTDTS),PREV_OUTDTS+max(DURATION,1),DTS)";
    let initial = "if(between((STARTPTS-STARTDTS)*TB,0,1),STARTPTS-STARTDTS,0)";
    let delay = format!("if(between((PTS-DTS)*TB,0,1),PTS-DTS,{initial})");
    format!(
        "setts=dts='if(eq(DTS,NOPTS),DTS,{decode})':pts='if(eq(DTS,NOPTS),PTS,{decode}+{delay})'"
    )
}

impl Remux {
    pub fn new(
        config: &Config,
        tracker: Arc<Tracker>,
        dead: Arc<DeadFeeds>,
        egress: Egress,
    ) -> Self {
        Self::with_timings(config, tracker, dead, egress, Timings::default())
    }

    pub(crate) fn with_timings(
        config: &Config,
        tracker: Arc<Tracker>,
        dead: Arc<DeadFeeds>,
        egress: Egress,
        t: Timings,
    ) -> Self {
        let shared = Arc::new(Shared {
            ffmpeg: PathBuf::from(&config.iptv_ffmpeg_bin),
            picture_checks: config.iptv_feed_check,
            early_start: config.iptv_early_start,
            picture_slot: tokio::sync::Semaphore::new(1),
            history: std::sync::OnceLock::new(),
            tmp_dir: PathBuf::from(&config.iptv_remux_tmp_dir),
            cap: config.iptv_max_upstream_connections as usize,
            preset: config.iptv_reencode_preset.clone(),
            threads: config.iptv_reencode_threads,
            max_height: config.iptv_reencode_max_height,
            user: config.xtream_username.clone(),
            pass: config.xtream_password.clone(),
            egress,
            tracker,
            dead,
            t,
            inner: Mutex::default(),
            reencode: Mutex::default(),
            film: Mutex::default(),
            delivery: Default::default(),
            patient: Mutex::default(),
            encoder_threads: std::thread::available_parallelism()
                .map_or(2, |n| n.get() as u64)
                .clamp(1, 4),
            tuner_height: config.iptv_tuner_max_height,
            too_dear: Mutex::default(),
            cpu: Default::default(),
            spares: Mutex::default(),
            recent: Mutex::default(),
            spare_turn: AtomicU64::new(0),
            last_tune: Mutex::new(Instant::now()),
            last_audio: Mutex::new(tuner::Audio::Aac),
            doubles_captions: tokio::sync::OnceCell::new(),
            // A restart can land mid-evening: boot counts as viewer activity.
            activity: Mutex::new(Instant::now()),
            ids: AtomicU64::new(0),
        });
        // The idle reap is the backstop for an app close that skipped the
        // session DELETE; channel switches are freed at grant time.
        let weak: Weak<Shared> = Arc::downgrade(&shared);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(t.sweep_every);
            tick.tick().await;
            loop {
                tick.tick().await;
                let Some(sh) = weak.upgrade() else { return };
                Remux(sh).sweep_idle();
            }
        });
        Remux(shared)
    }

    pub fn scrub(&self, line: &str) -> String {
        scrub(line, &self.0.user, &self.0.pass)
    }

    /// Provider connections right now: sessions, draining children and the
    /// tracker's raw live / DVR slots. This is what the cap bounds.
    pub fn live_upstream_count(&self) -> usize {
        let inner = self.0.inner.lock().unwrap();
        self.count(&inner)
    }

    /// Tuner sessions are not provider connections: their budget is the
    /// device's own (`tuner::TunerPool`).
    fn count(&self, inner: &Inner) -> usize {
        let sessions = inner
            .sessions
            .values()
            .filter(|s| !crate::tuner::is_tuner_stream(&s.stream_id))
            .count();
        sessions + inner.draining.len() - inner.draining_tuner.len()
            + inner.aux.len()
            + self.0.tracker.live_count()
    }

    /// Provider connections viewers hold (remux sessions and raw .ts streams),
    /// leaving out captures and children still draining.
    pub fn viewer_upstream_count(&self) -> usize {
        let inner = self.0.inner.lock().unwrap();
        inner
            .sessions
            .values()
            .filter(|s| !crate::tuner::is_tuner_stream(&s.stream_id))
            .count()
            + self.0.tracker.live_count()
    }

    /// `-http_proxy <egress>`; None while the egress proxy is down.
    pub fn proxy_args(&self) -> Option<[String; 2]> {
        self.0.egress.proxy_args()
    }

    /// Start a feed-check ffmpeg that opens a provider connection, or None when
    /// the upstream cap leaves no free slot. It counts until it exits.
    pub fn capture_aux(&self, args: Vec<String>) -> Option<CaptureTask> {
        if !memory::room_for(1) {
            return None;
        }
        let mut inner = self.0.inner.lock().unwrap();
        if self.0.cap > 0 && self.count(&inner) >= self.0.cap {
            return None;
        }
        Some(self.spawn_capture(args, Some(&mut *inner)))
    }

    /// Start a local ffmpeg capture (a session's segments; no provider connection).
    pub fn capture_local(&self, args: Vec<String>) -> CaptureTask {
        if !memory::room_for(1) {
            return CaptureTask {
                kill: CancellationToken::new(),
                done: tokio::spawn(async {
                    Capture {
                        killed: true,
                        ..Capture::default()
                    }
                }),
            };
        }
        self.spawn_capture(args, None)
    }

    fn spawn_capture(&self, args: Vec<String>, aux: Option<&mut Inner>) -> CaptureTask {
        let kill = CancellationToken::new();
        let _ = std::fs::create_dir_all(&self.0.tmp_dir);
        let child = launch::command(Tool::Ffmpeg, &self.0.ffmpeg, &args).and_then(|mut cmd| {
            cmd.current_dir(&self.0.tmp_dir)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .spawn()
        });
        let child = match child {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(
                    message = self.scrub(&e.to_string()),
                    "feed check ffmpeg error"
                );
                let done = tokio::spawn(async { Capture::default() });
                return CaptureTask { kill, done };
            }
        };
        let id = self.0.ids.fetch_add(1, Ordering::SeqCst);
        if let Some(inner) = aux {
            inner.aux.insert(id, kill.clone());
        }
        let sh = self.0.clone();
        let token = kill.clone();
        let done = tokio::spawn(async move {
            let c = read_frames(child, token, memory::under_pressure()).await;
            let mut inner = sh.inner.lock().unwrap();
            inner.aux.remove(&id);
            inner.draining.remove(&id);
            c
        });
        CaptureTask { kill, done }
    }

    /// Kill every feed-check capture so a viewer or recording gets the slot.
    /// Each stays counted (draining) until it exits. Returns how many it killed.
    pub fn preempt_aux(&self, reason: &str) -> usize {
        let mut inner = self.0.inner.lock().unwrap();
        Self::preempt_locked(&mut inner, reason)
    }

    fn preempt_locked(inner: &mut Inner, reason: &str) -> usize {
        let killed: Vec<(u64, CancellationToken)> = inner.aux.drain().collect();
        for (id, kill) in &killed {
            inner.draining.insert(*id);
            kill.cancel();
        }
        if !killed.is_empty() {
            tracing::info!(
                reason,
                captures = killed.len(),
                "feed check preempted for a viewer"
            );
        }
        killed.len()
    }

    /// A viewer is about to dial: when captures hold the slot it needs,
    /// preempt them and wait (bounded) for their sockets to close.
    pub async fn yield_aux(&self, reason: &str, timeout: Duration) {
        {
            let mut inner = self.0.inner.lock().unwrap();
            if inner.aux.is_empty() || self.0.cap == 0 || self.count(&inner) < self.0.cap {
                return;
            }
            Self::preempt_locked(&mut inner, reason);
        }
        let deadline = Instant::now() + timeout;
        loop {
            {
                let inner = self.0.inner.lock().unwrap();
                if inner.draining.is_empty() || self.count(&inner) < self.0.cap {
                    return;
                }
            }
            if Instant::now() >= deadline {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    pub fn note_activity(&self) {
        let mut a = self.0.activity.lock().unwrap();
        *a = (*a).max(Instant::now());
    }

    /// When a viewer last needed the provider (the idle feed-check sweep's quiet period).
    pub fn last_viewer_activity(&self) -> Instant {
        *self.0.activity.lock().unwrap()
    }

    /// True while this channel was recently seen serving non-H.264 video.
    pub fn needs_reencode(&self, stream_id: &str) -> bool {
        remembered(&self.0.reencode, stream_id)
    }

    /// True while this channel was recently seen padding film to 30 fps.
    pub fn is_film(&self, stream_id: &str) -> bool {
        remembered(&self.0.film, stream_id)
    }

    /// False while the short probe's result is unread: its launch may still be
    /// thrown away, so its playlist must not reach a player.
    pub fn is_settled(&self, session_id: &str) -> bool {
        let inner = self.0.inner.lock().unwrap();
        inner.sessions.get(session_id).is_none_or(|s| s.settled)
    }

    pub fn is_dead(&self, stream_id: &str) -> bool {
        self.0.dead.is_dead(stream_id)
    }

    /// Name the channel's other feeds for a session just started.
    pub fn set_others(&self, session_id: &str, others: Vec<String>) {
        if let Some(s) = self.0.inner.lock().unwrap().sessions.get_mut(session_id) {
            s.others = others;
        }
    }

    /// Whether the channel has another feed that has not lately failed. Then a
    /// feed that stops giving the programme is left at once: of 14 redials of a
    /// stalled feed (2026-12-29 to 2027-01-01) three got nothing in 18 s, and
    /// most of the others stalled again.
    fn has_other(&self, session_id: &str) -> bool {
        let others = {
            let inner = self.0.inner.lock().unwrap();
            inner.sessions.get(session_id).map(|s| s.others.clone())
        };
        others.is_some_and(|o| {
            o.iter()
                .any(|f| !self.0.dead.is_failing(f) && !self.0.dead.is_dead(f))
        })
    }

    /// See [`DeadFeeds::healthy_first`].
    pub fn healthy_first<'a>(&self, feeds: impl Iterator<Item = &'a str>) -> Vec<&'a str> {
        self.0.dead.healthy_first(feeds)
    }

    pub fn list(&self) -> Vec<Listed> {
        let inner = self.0.inner.lock().unwrap();
        let mut v: Vec<Listed> = inner
            .sessions
            .iter()
            .map(|(id, s)| Listed {
                session_id: id.clone(),
                stream_id: s.stream_id.clone(),
                sub: s.sub.clone(),
                started_at: s.started_at,
                last_seen: s.last_seen,
            })
            .collect();
        v.sort_by_key(|s| s.started_at);
        v
    }

    pub fn is_active(&self, session_id: &str) -> bool {
        self.0
            .inner
            .lock()
            .unwrap()
            .sessions
            .contains_key(session_id)
    }

    pub fn heartbeat(&self, session_id: &str) {
        let now = Instant::now();
        if let Some(s) = self.0.inner.lock().unwrap().sessions.get_mut(session_id) {
            s.last_seen = now;
        } else {
            return;
        }
        self.note_activity();
    }

    pub fn stop(&self, session_id: &str, reason: &str) {
        let mut inner = self.0.inner.lock().unwrap();
        self.stop_locked(&mut inner, session_id, reason);
    }

    /// Drop the session and SIGTERM its child, which stays counted (draining)
    /// until it exits. The dir is removed on exit, not here: ffmpeg is still
    /// writing for a beat and a vanished dir makes it abort mid-segment.
    fn stop_locked(&self, inner: &mut Inner, session_id: &str, reason: &str) {
        let Some(s) = inner.sessions.remove(session_id) else {
            return;
        };
        inner.draining.insert(s.child);
        if crate::tuner::is_tuner_stream(&s.stream_id) {
            inner.draining_tuner.insert(s.child);
        }
        let now = Instant::now();
        tracing::info!(
            session_id,
            reason,
            age_ms = now.duration_since(s.started_at).as_millis() as u64,
            since_seen_ms = now.duration_since(s.last_seen).as_millis() as u64,
            "remux session stopped"
        );
        let _ = s.ctl.send(Sig::Term);
        self.note_activity();
    }

    fn sweep_idle(&self) {
        let now = Instant::now();
        let mut inner = self.0.inner.lock().unwrap();
        let idle: Vec<String> = inner
            .sessions
            .iter()
            .filter(|(_, s)| now.duration_since(s.last_seen) > self.0.t.idle)
            .map(|(id, _)| id.clone())
            .collect();
        for id in idle {
            self.stop_locked(&mut inner, &id, "idle-sweep");
        }
    }

    /// SIGTERM every session, then wait (bounded) until every signalled child
    /// has exited, so shutdown does not race an ffmpeg still writing.
    pub async fn drain(&self, grace: Duration) {
        self.drop_spares();
        {
            let mut inner = self.0.inner.lock().unwrap();
            let ids: Vec<String> = inner.sessions.keys().cloned().collect();
            for id in ids {
                self.stop_locked(&mut inner, &id, "drain");
            }
        }
        let deadline = Instant::now() + grace;
        while !self.0.inner.lock().unwrap().draining.is_empty() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Start a remux of `upstream` for (stream_id, sub). `Ok(None)` when the
    /// upstream cap leaves no slot (an idle session may have been evicted; the
    /// next poll dials once its child exits) or the egress proxy is down.
    /// Never dials in the same tick as an eviction: the evicted child still
    /// holds its socket, and cap+1 is the burst the provider punishes.
    pub fn start(
        &self,
        stream_id: &str,
        sub: &str,
        upstream: &str,
        reencode: bool,
    ) -> Result<Option<Started>, String> {
        assert_http(upstream)?;
        self.note_activity();
        let sh = &self.0;
        let mut inner = sh.inner.lock().unwrap();
        // The cap is the provider's connection budget; a tuner channel was
        // admitted against its device's tuners at grant time.
        let capped = !crate::tuner::is_tuner_stream(stream_id);
        if capped && sh.cap > 0 && self.count(&inner) >= sh.cap {
            // A capture never outranks a viewer: kill it and let the next poll
            // dial once its socket has closed (same deferral as an eviction).
            if Self::preempt_locked(&mut inner, "remux") > 0 {
                return Ok(None);
            }
            // Reclaim only a session past the idle deadline (a buffered player
            // is silent for most of the window), and only when nothing is
            // already draining toward a free slot, so retries do not cascade.
            if inner.draining.is_empty() {
                let now = Instant::now();
                let lru = inner
                    .sessions
                    .iter()
                    .min_by_key(|(_, s)| s.last_seen)
                    .map(|(id, s)| (id.clone(), now.duration_since(s.last_seen)));
                if let Some((id, idle)) = lru
                    && idle > sh.t.idle
                {
                    tracing::warn!(
                        cap = sh.cap,
                        evicted_session_id = id,
                        idle_ms = idle.as_millis() as u64,
                        "upstream cap reached; reclaiming idle session, waiting for its provider connection to close"
                    );
                    self.stop_locked(&mut inner, &id, "upstream-cap");
                }
            }
            return Ok(None);
        }
        // Not listening reads like a busy upstream.
        let Some(proxy) = sh.egress.proxy_args() else {
            return Ok(None);
        };
        let tap = sh.egress.tap().ok();
        let film = self.0.picture_checks && self.is_film(stream_id);
        let ms = chrono::Utc::now().timestamp_millis();
        let session_id = format!("remux:{stream_id}:{}:{ms}", safe_id_part(sub));
        let dir = sh.tmp_dir.join(boot_sweep::session_dir_name(&session_id));
        std::fs::create_dir_all(&dir).map_err(|e| format!("remux dir: {e}"))?;
        let plan = Plan {
            session_id: session_id.clone(),
            stream_id: stream_id.into(),
            manifest_path: dir.join("index.m3u8"),
            dir: dir.clone(),
            upstream: upstream.into(),
            reencode: reencode || film,
            film,
            patient: self.full_start(stream_id).is_some() || remembered(&sh.patient, stream_id),
            handover: false,
            proxy: tap.as_ref().map_or(proxy, Tap::proxy_args),
            tap,
        };
        let started = Started {
            session_id: session_id.clone(),
            dir: dir.clone(),
            manifest_path: plan.manifest_path.clone(),
        };
        match self.spawn(&plan, false) {
            Ok((child, id)) => {
                let (tx, rx) = unbounded_channel();
                let now = Instant::now();
                inner.sessions.insert(
                    session_id,
                    Session {
                        stream_id: stream_id.into(),
                        sub: sub.into(),
                        started_at: now,
                        last_seen: now,
                        settled: plan.patient,
                        child: id,
                        ctl: tx,
                        picture: None,
                        others: Vec::new(),
                    },
                );
                drop(inner);
                tokio::spawn(supervise(self.clone(), plan, child, id, rx));
            }
            Err(e) => {
                // Like the TS 'error' event: the session never registers, so
                // the next poll sees it gone (a fast failure).
                tracing::warn!(
                    session_id,
                    message = self.scrub(&e.to_string()),
                    "ffmpeg error"
                );
                let _ = std::fs::remove_dir_all(&dir);
            }
        }
        Ok(Some(started))
    }

    fn args(&self, p: &Plan, resume: bool) -> Vec<String> {
        let sh = &self.0;
        Self::build_args(p, resume, &sh.preset, sh.threads, sh.max_height)
    }

    fn build_args(
        p: &Plan,
        resume: bool,
        preset: &str,
        threads: u64,
        max_height: u64,
    ) -> Vec<String> {
        let s = |v: &str| v.to_string();
        let mut a = vec![
            s("-hide_banner"),
            // info + -nostats: ffmpeg prints the input codec the probe reads.
            s("-loglevel"),
            s("info"),
            s("-nostats"),
            s("-nostdin"),
            s("-protocol_whitelist"),
            format!("file,{FFMPEG_PROXIED_PROTOCOLS}"),
        ];
        a.extend(p.proxy.iter().cloned());
        a.extend(
            [
                // Keep DTS so FFmpeg can remove a source clock jump from
                // both tracks. Ignoring it left a 33-bit wrap in the HLS
                // timeline. Also catch jumps shorter than the 10 s default.
                "-fflags",
                "+discardcorrupt+genpts",
                "-dts_delta_threshold",
                "1",
                "-probesize",
                "10M",
                "-analyzeduration",
                if p.patient && !p.handover {
                    PROBE_PATIENT
                } else {
                    PROBE_FAST
                },
                // Per-read timeout: a half-open socket exits instead of wedging.
                "-rw_timeout",
                "15000000",
                "-user_agent",
                UPSTREAM_USER_AGENT,
                "-i",
            ]
            .map(s),
        );
        a.push(if p.handover {
            s(HANDOVER_URL)
        } else {
            p.upstream.clone()
        });
        if p.reencode {
            a.extend(
                [
                    "-c:v",
                    "libx264",
                    "-preset",
                    preset,
                    "-pix_fmt",
                    "yuv420p",
                    "-g",
                    "48",
                    "-force_key_frames",
                    "expr:gte(t,n_forced*2)",
                    "-threads",
                ]
                .map(s),
            );
            a.push(threads.to_string());
            a.push(s("-vf"));
            // Downscale only; the comma is escaped for the filtergraph parser.
            let scale = format!("scale=-2:min({max_height}\\,ih)");
            // Drop the repeated frame in each five: 30 fps back to 24.
            a.push(if p.film {
                format!("decimate=cycle=5,{scale}")
            } else {
                scale
            });
        } else {
            // Keep the input timebase. Without -copytb 1, FFmpeg 5 can
            // report TB as 1/fps while packets are still in 90 kHz ticks.
            a.extend(["-c:v", "copy", "-copytb", "1", "-bsf:v"].map(s));
            a.push(video_clock_filter());
        }
        a.extend(
            [
                // HE-AAC's SBR delay puts AVPlayer audio behind video: AAC-LC.
                "-c:a",
                "aac",
                "-ac",
                "2",
                "-b:a",
                "160k",
                // A splice can overlap a full AAC packet (~21 ms at 48 kHz).
                // Align samples to the corrected clock instead of accumulating
                // one packet of lip-sync error on every reset.
                "-af",
                "aresample=async=1:min_hard_comp=0.020",
                "-avoid_negative_ts",
                "make_zero",
                "-max_muxing_queue_size",
                "1024",
                "-f",
                "hls",
                "-hls_time",
                "2",
                // About an 80 s window for the provider's irregular keyframes.
                "-hls_list_size",
                "40",
                "-hls_flags",
            ]
            .map(s),
        );
        // discont_start on a relaunch marks the timestamp reset as a seam.
        a.push(s(if resume {
            "delete_segments+append_list+omit_endlist+discont_start"
        } else if p.patient {
            "delete_segments+append_list+omit_endlist"
        } else {
            "delete_segments+omit_endlist"
        }));
        if !p.patient {
            // Until the window first fills, cut at the first keyframe after
            // one second. FFmpeg ignores this with append_list.
            a.extend(["-hls_init_time", "1"].map(s));
        }
        a.extend(["-hls_segment_filename", "seg_%05d.ts"].map(s));
        a.push(p.manifest_path.to_string_lossy().into_owned());
        a
    }

    fn spawn(&self, p: &Plan, resume: bool) -> std::io::Result<(Child, u64)> {
        let child = launch::command(Tool::Ffmpeg, &self.0.ffmpeg, &self.args(p, resume))?
            .current_dir(&p.dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        Ok((child, self.0.ids.fetch_add(1, Ordering::SeqCst)))
    }

    #[cfg(test)]
    pub(crate) fn draining_count(&self) -> usize {
        self.0.inner.lock().unwrap().draining.len()
    }

    /// Test seam: set the viewer-activity clock outright.
    #[cfg(test)]
    pub(crate) fn set_activity(&self, at: Instant) {
        *self.0.activity.lock().unwrap() = at;
    }

    /// Test seam: pretend the session was last polled `by` ago.
    #[cfg(test)]
    pub(crate) fn backdate(&self, session_id: &str, by: Duration) {
        if let Some(s) = self.0.inner.lock().unwrap().sessions.get_mut(session_id) {
            s.last_seen -= by;
        }
    }
}

/// Read a capture's stdout frames (the first two minutes) until it exits.
/// Stop on cancellation, low memory or timeout. Only optional comparisons
/// use this path. A viewer or recording never depends on this budget.
async fn read_frames(
    mut child: Child,
    kill: CancellationToken,
    pressure: impl Future<Output = ()>,
) -> Capture {
    let deadline = Instant::now() + CAPTURE_TIMEOUT;
    let stop = async {
        tokio::select! {
            _ = kill.cancelled() => {}
            _ = sleep_until(deadline) => {}
            _ = pressure => {}
        }
    };
    tokio::pin!(stop);
    let mut frames = Vec::new();
    let mut stopped = false;
    if let Some(mut out) = child.stdout.take() {
        let mut chunk = vec![0u8; 64 * 1024];
        loop {
            tokio::select! {
                r = out.read(&mut chunk) => match r {
                    Ok(0) | Err(_) => break,
                    Ok(n) if frames.len() < MAX_FRAME_BYTES => frames.extend_from_slice(&chunk[..n]),
                    Ok(_) => {}
                },
                _ = &mut stop, if !stopped => {
                    stopped = true;
                    let _ = child.start_kill();
                }
            }
        }
    }
    let status = if stopped {
        child.wait().await
    } else {
        tokio::select! {
            st = child.wait() => st,
            _ = &mut stop => {
                stopped = true;
                let _ = child.start_kill();
                child.wait().await
            }
        }
    };
    match status {
        Ok(st) => Capture {
            ok: !stopped && st.code() == Some(0),
            killed: stopped || exit_signal(&st).is_some(),
            frames,
        },
        Err(_) => Capture {
            frames,
            ..Capture::default()
        },
    }
}

/// Remove what a launch wrote, keeping the directory the next one runs in.
fn clear_dir(dir: &Path) {
    for file in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let _ = std::fs::remove_file(file.path());
    }
}

fn remove_dir(dir: &Path) {
    // Best effort; what a failure leaves is swept at the next boot.
    let _ = std::fs::remove_dir_all(dir);
}

/// One session's children, in order: read stderr, run the watchdogs, take
/// signals, and on exit tag a dead feed, relaunch in place or clean up.
async fn supervise(
    remux: Remux,
    mut plan: Plan,
    mut child: Child,
    mut child_id: u64,
    mut rx: UnboundedReceiver<Sig>,
) {
    let sh = remux.0.clone();
    let t = sh.t;
    let mut rx_open = true;
    let mut initial_launch = true;
    let mut watch_picture = sh.picture_checks;
    // When the provider connection in use was asked for.
    let mut dialed = Instant::now();
    loop {
        let spawned = Instant::now();
        if !plan.handover {
            dialed = spawned;
        }
        let pid = child.id();
        let mut lines = BufReader::new(child.stderr.take().expect("stderr piped")).split(b'\n');
        let mut probe = Probe::new(plan.reencode, plan.patient || plan.handover, t.storm_window);
        let first_segment_deadline = spawned + FIRST_SEGMENT_LIMIT;
        let mut stall: Option<Instant> = None;
        let mut last_segment: Option<Instant> = None;
        let mut beat = delivery::Beat::default();
        let mut term_kill: Option<Instant> = None;
        let mut stderr_open = true;
        let mut killed = false;
        let mut relaunch = false;
        // The exit status, held back while the child's last stderr lines are read.
        let mut exited = None;
        let mut run = history::Run {
            resumed: !initial_launch,
            ..Default::default()
        };
        let static_picture = std::sync::atomic::AtomicBool::new(false);
        let mut watch_cadence = sh.picture_checks && !plan.film;
        let mut film_found = false;
        let mut patient_found = false;
        // Closed segments still to check after a warning on a copy session.
        let mut output_checks = 0u8;
        let mut undecodable = false;
        let mut looping = false;
        // A block, so the watchers' borrows of `plan` end before a relaunch edits it.
        let status = {
            let watch = picture::watch(&remux, &plan, !initial_launch, &static_picture);
            tokio::pin!(watch);
            let cadence = cadence::watch(&remux, &plan, !initial_launch);
            tokio::pin!(cadence);
            let mut output_check = None;
            loop {
                tokio::select! {
                    st = child.wait(), if exited.is_none() => {
                        // The child's last stderr lines can still be in the pipe, and
                        // they say why it died (a refused launch, a codec, a segment):
                        // read stderr to its end before acting on the exit.
                        if !stderr_open || killed {
                            break st;
                        }
                        exited = Some((st, Instant::now() + EXIT_DRAIN));
                    }
                    _ = sleep_until(exited.as_ref().map_or_else(Instant::now, |e: &(_, Instant)| e.1)), if exited.is_some() => {
                        // Something else still holds the pipe open; the exit stands.
                        if let Some((st, _)) = exited.take() {
                            break st;
                        }
                    }
                    _ = &mut cadence, if watch_cadence && !killed && term_kill.is_none() && exited.is_none() => {
                        // Same source, slot and playlist; the next child re-encodes
                        // with decimate, and later tunes start that way.
                        watch_cadence = false;
                        film_found = true;
                        relaunch = true;
                        run.outcome = "film";
                        sh.film
                            .lock()
                            .unwrap()
                            .insert(plan.stream_id.clone(), Instant::now() + FILM_MEMORY);
                        kill(&plan, &mut child, "film padded to 30 fps (one frame in five repeated); re-encoding at 24", true, spawned);
                        killed = true;
                        stall = None;
                    }
                    _ = &mut watch, if watch_picture && !killed && term_kill.is_none() && exited.is_none() => {
                        // One confirmed freeze repair per session. Reuse the
                        // same source, slot and signed window after the old
                        // process exits, exactly like a segment stall.
                        watch_picture = false;
                        relaunch = true;
                        run.outcome = "freeze";
                        kill(&plan, &mut child, "repeated picture and stalled media clock", true, spawned);
                        killed = true;
                        stall = None;
                    }
                    ok = async { output_check.as_mut().expect("guarded").await },
                        if output_check.is_some() && !killed && term_kill.is_none() && exited.is_none() =>
                    {
                        output_check = None;
                        if ok == Some(false) {
                            // Segments keep appearing, so no stall would ever end
                            // this. Same source, slot and playlist; the next child
                            // decodes whatever the provider sends now.
                            output_checks = 0;
                            undecodable = true;
                            relaunch = true;
                            run.outcome = "reencode";
                            kill(&plan, &mut child, "copied segments no longer hold H.264 pictures; re-encoding", true, spawned);
                            killed = true;
                            stall = None;
                        }
                    }
                    seg = lines.next_segment(), if stderr_open => {
                        let Ok(Some(raw)) = seg else {
                            stderr_open = false;
                            if let Some((st, _)) = exited.take() {
                                break st;
                            }
                            continue;
                        };
                        if killed {
                            continue;
                        }
                        // Parse before redacting: short credentials can also
                        // occur in "Output", "Opening" and clock values. Only
                        // scrubbed text may leave this block through tracing.
                        let text = String::from_utf8_lossy(&raw);
                        let line = text.trim();
                        if line.is_empty() {
                            continue;
                        }
                        let judging = !probe.settled();
                        let verdict = probe.line(line, Instant::now());
                        if judging && probe.settled() && verdict != Verdict::Patient
                            && let Some(s) = sh.inner.lock().unwrap().sessions.get_mut(&plan.session_id)
                        {
                            s.settled = true;
                        }
                        match verdict {
                            Verdict::Reencode(codec) => {
                                run.outcome = "reencode";
                                sh.reencode
                                    .lock()
                                    .unwrap()
                                    .insert(plan.stream_id.clone(), Instant::now() + REENCODE_MEMORY);
                                tracing::warn!(session_id = plan.session_id, codec = remux.scrub(&codec), "input video is not H.264; re-encoding");
                                killed = true;
                                stall = None;
                                let _ = child.start_kill();
                            }
                            Verdict::Patient => {
                                // Same source and slot. Nothing is published
                                // yet, so the viewer only waits longer, once.
                                run.outcome = "probe";
                                patient_found = true;
                                relaunch = true;
                                sh.patient
                                    .lock()
                                    .unwrap()
                                    .insert(plan.stream_id.clone(), Instant::now() + PATIENT_MEMORY);
                                kill(&plan, &mut child, "a track was not described by the short probe; probing for longer", true, spawned);
                                killed = true;
                                stall = None;
                            }
                            Verdict::WatchClock(reason) => {
                                run.clock_warning = true;
                                // Only an actual new segment can extend the deadline.
                                // Reopening here can replay the very same damaged packet.
                                stall.get_or_insert_with(|| first_segment_deadline.min(Instant::now() + t.stall));
                                // A new segment is progress only if it still plays.
                                if probe.copies_h264() {
                                    output_checks = OUTPUT_CHECKS;
                                }
                                tracing::warn!(session_id = plan.session_id, "{reason}; watching segment progress");
                            }
                            Verdict::WatchOutput(reason) => {
                                output_checks = OUTPUT_CHECKS;
                                tracing::warn!(session_id = plan.session_id, "{reason}; checking the next segments");
                            }
                            Verdict::Log { arm_stall } => {
                                if let (Some(audio), Some(tap)) = (probe.plays(arm_stall), &plan.tap) {
                                    tap.plays(audio);
                                }
                                if arm_stall {
                                    run.first_segment_ms.get_or_insert_with(|| spawned.elapsed().as_millis() as i64);
                                    run.segments += 1;
                                    if let Some(at) = last_segment.replace(Instant::now()) {
                                        let gap = at.elapsed();
                                        remux.note_gap(&plan.stream_id, gap);
                                        if beat.late(gap, run.segments) {
                                            remux.note_failure(&plan.stream_id);
                                        }
                                    }
                                    // Opening the second file lists the first.
                                    if run.segments == 2 {
                                        run.first_listed_ms = Some(spawned.elapsed().as_millis() as i64);
                                    }
                                    stall = Some(Instant::now() + t.stall);
                                    // One silent clip over and over: segments keep
                                    // coming, so no stall would ever end this.
                                    if probe.plays(true) == Some(None)
                                        && remux.has_other(&plan.session_id)
                                        && repeats::stuck(&plan).await
                                    {
                                        looping = true;
                                        run.outcome = "freeze";
                                        kill(&plan, &mut child, "the feed repeats one clip without sound", false, spawned);
                                        killed = true;
                                        stall = None;
                                        continue;
                                    }
                                    // Opening segment N closed segment N-1.
                                    if output_checks > 0 && output_check.is_none()
                                        && let Some(closed) = opened_segment(line).and_then(|n| n.checked_sub(1))
                                    {
                                        output_checks -= 1;
                                        output_check = Some(Box::pin(picture::decodes(&remux, &plan, closed)));
                                    }
                                }
                                tracing::warn!(session_id = plan.session_id, "{}", remux.scrub(line));
                            }
                        }
                    }
                    _ = sleep_until(stall.unwrap_or(first_segment_deadline)), if !killed && term_kill.is_none() && exited.is_none() => {
                        run.outcome = if run.segments == 0 { "startup_timeout" } else { "stall" };
                        if let Some(at) = last_segment {
                            remux.note_gap(&plan.stream_id, at.elapsed());
                        }
                        let reason = if stall.is_none() {
                            format!("no first segment (startupMs={})", FIRST_SEGMENT_LIMIT.as_millis())
                        } else {
                            format!("no new segment (stallMs={})", t.stall.as_millis())
                        };
                        // A provider can send a whole window in one burst, then
                        // stall. Preserve the signed segments the player is still
                        // reading through one same-feed retry. An inherited playlist
                        // must never qualify the next short-lived child for a retry.
                        // With another feed to go to, there is no retry.
                        relaunch = stall.is_some() && probe.saw_output
                            && !remux.has_other(&plan.session_id)
                            && (dialed.elapsed() >= t.relaunch_floor
                                || (initial_launch && if plan.patient {
                                    crate::remux_map::manifest_ready(
                                        &plan.manifest_path, crate::streams::START_SEGMENTS,
                                    )
                                } else {
                                    crate::remux_map::listed_seconds(&plan.manifest_path)
                                        >= EARLY_RETRY_SECONDS
                                }));
                        kill(&plan, &mut child, &reason, relaunch, spawned);
                        killed = true;
                        stall = None;
                    }
                    _ = sleep_until(term_kill.unwrap_or_else(Instant::now)), if term_kill.is_some() => {
                        term_kill = None;
                        let _ = child.start_kill();
                    }
                    sig = rx.recv(), if rx_open => match sig {
                        Some(Sig::Term) => {
                            #[cfg(unix)]
                            if let Some(pid) = pid.filter(|_| exited.is_none()) {
                                // SAFETY: kill(2) on our own child, not yet reaped
                                // (wait() has not returned: `exited` is empty); no pointers involved.
                                unsafe {
                                    libc::kill(pid as i32, libc::SIGTERM);
                                }
                            }
                            #[cfg(not(unix))]
                            let _ = (pid, child.start_kill());
                            term_kill.get_or_insert(Instant::now() + t.kill_grace);
                        }
                        None => rx_open = false,
                    },
                }
            }
        };
        if film_found {
            plan.film = true;
            plan.reencode = true;
        }
        if undecodable {
            plan.reencode = true;
            // The short probe may not describe the new codec.
            plan.patient = true;
        }
        // The tap ended this ffmpeg's input to start another on the same
        // connection: no failure of the feed, whatever ffmpeg made of it.
        plan.handover = plan.tap.as_ref().is_some_and(Tap::parked);
        if plan.handover {
            relaunch = true;
            run.outcome = "probe";
        }
        let lived = spawned.elapsed();
        let (code, signal) = match &status {
            Ok(st) => (st.code(), exit_signal(st)),
            Err(_) => (None, None),
        };
        if patient_found {
            plan.patient = true;
            if signal.is_none() {
                // It had ended by itself before the kill: the feed's own exit.
                patient_found = false;
                relaunch = false;
                run.outcome = "";
            }
        }
        let next = {
            let mut inner = sh.inner.lock().unwrap();
            // ffmpeg traps SIGTERM and exits (0, none), the same shape as a
            // provider EOF; draining holds exactly the children we signalled.
            let torn_down = inner.draining.remove(&child_id);
            inner.draining_tuner.remove(&child_id);
            if torn_down {
                run.outcome = "stop";
            } else if run.outcome.is_empty() {
                run.outcome = if code == Some(0) { "eof" } else { "error" };
            }
            if code == Some(0)
                && signal.is_none()
                && !torn_down
                && !plan.handover
                && dialed.elapsed() < t.dead_lifetime
            {
                sh.dead.strike(&plan.stream_id);
                tracing::warn!(
                    session_id = plan.session_id,
                    stream_id = plan.stream_id,
                    lived_ms = lived.as_millis() as u64,
                    "clean EOF; tagging stream as a dead feed (fail over to a sibling)"
                );
            }
            tracing::info!(
                session_id = plan.session_id,
                code,
                signal,
                lived_ms = lived.as_millis() as u64,
                provider_sent = probe.provider_sent(),
                http_status = probe.http_status,
                "ffmpeg exited"
            );
            if matches!(
                run.outcome,
                "stall" | "freeze" | "startup_timeout" | "eof" | "error"
            ) {
                remux.note_failure(&plan.stream_id);
                // The retry is a full start's too.
                plan.patient = true;
            }
            let live = inner
                .sessions
                .get(&plan.session_id)
                .is_some_and(|s| s.child == child_id);
            if relaunch && live {
                if patient_found && initial_launch {
                    // The short probe's launch can have listed a segment that
                    // lacks a track. No player was given it; none may be. After
                    // a restart in place a viewer is playing from this playlist.
                    clear_dir(&plan.dir);
                }
                if plan.handover {
                    tracing::warn!(
                        session_id = plan.session_id,
                        stream_id = plan.stream_id,
                        "the feed's sound outgrew this ffmpeg; starting another on the same connection"
                    );
                }
                // Same dir and manifest: append_list continues the playlist.
                match remux.spawn(&plan, !patient_found || !initial_launch) {
                    Ok((c, id)) => {
                        if let Some(s) = inner.sessions.get_mut(&plan.session_id) {
                            s.child = id;
                            s.settled = true;
                        }
                        Some((c, id))
                    }
                    Err(e) => {
                        tracing::warn!(
                            session_id = plan.session_id,
                            message = remux.scrub(&e.to_string()),
                            "ffmpeg error"
                        );
                        inner.sessions.remove(&plan.session_id);
                        None
                    }
                }
            } else {
                if live {
                    // Before the session goes, so the next poll sees it. A stall
                    // that ends the session, a clip on repeat, or a start with no
                    // segment, is the feed's failure; our own stops and re-encodes
                    // are not.
                    if looping
                        || run.outcome == "stall"
                        || (run.segments == 0 && matches!(run.outcome, "startup_timeout" | "error"))
                    {
                        sh.dead.fail(&plan.stream_id);
                    }
                    inner.sessions.remove(&plan.session_id);
                }
                None
            }
        };
        if let Some(tx) = sh.history.get() {
            run.ended_ms = chrono::Utc::now().timestamp_millis();
            run.lived_ms = lived.as_millis() as i64;
            run.retry_spawned = next.is_some();
            run.static_picture = static_picture.load(Ordering::Relaxed);
            run.provider_sent = probe.provider_sent();
            run.http_status = probe.http_status;
            if tx.try_send(run).is_err() {
                tracing::warn!("remux summary queue unavailable");
            }
        }
        match next {
            Some((c, id)) => {
                // Nothing was published before a longer probe.
                initial_launch &= patient_found;
                child = c;
                child_id = id;
            }
            None => {
                remove_dir(&plan.dir);
                return;
            }
        }
    }
}

/// The sequence number in ffmpeg's "Opening 'seg_00012.ts' for writing".
fn opened_segment(line: &str) -> Option<u64> {
    SEG_OPEN_RE.captures(line)?[1].parse().ok()
}

/// Stop the stalled process. Its replacement, if any, waits for it to exit.
fn kill(plan: &Plan, child: &mut Child, reason: &str, relaunch: bool, spawned: Instant) {
    tracing::warn!(
        session_id = plan.session_id,
        stream_id = plan.stream_id,
        lived_ms = spawned.elapsed().as_millis() as u64,
        "{reason}; {}",
        if relaunch {
            "relaunching ffmpeg in place on the same feed"
        } else {
            "ending the session"
        }
    );
    let _ = child.start_kill();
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

/// Fuzz entry points for this module's private parsers (see `crate::fuzz_api`).
#[doc(hidden)]
pub mod fuzz {
    use super::*;

    /// Every argv this module starts ffmpeg with, `v` standing in for each
    /// value from outside: the member, the provider URL's last part.
    pub fn launch_sites(v: &str) -> Vec<launch::Site> {
        let dir = PathBuf::from(format!("/tmp/remux_1_{}_1", safe_id_part(v)));
        let site = |name, args: Vec<String>| launch::Site::new(name, Some(Tool::Ffmpeg), &args);
        let mut out = Vec::new();
        for (reencode, film) in [(false, false), (true, false), (true, true)] {
            let mut plan = Plan {
                session_id: format!("remux:1:{}:1", safe_id_part(v)),
                stream_id: "1".into(),
                manifest_path: dir.join("index.m3u8"),
                dir: dir.clone(),
                upstream: format!("http://host.example.test/live/{v}/1.ts"),
                reencode,
                film,
                patient: false,
                handover: false,
                proxy: ["-http_proxy".into(), "http://127.0.0.1:1".into()],
                tap: None,
            };
            for (resume, patient, handover) in [
                (false, false, false),
                (false, true, false),
                (true, true, false),
                (true, true, true),
            ] {
                plan.patient = patient;
                plan.handover = handover;
                out.push(site(
                    "iptv remux",
                    Remux::build_args(&plan, resume, "veryfast", 2, 1080),
                ));
            }
        }
        // Nothing from outside is in these: the broadcast comes through a pipe.
        out.extend(tuner::fuzz_args().map(|a| site("iptv tuner encode", a)));
        let files = vec![dir.join("seg_00001.ts").to_string_lossy().into_owned()];
        out.extend(cadence::args(&files).map(|a| site("iptv cadence", a)));
        out.extend(picture::args(&files).map(|a| site("iptv picture", a)));
        out.push(launch::Site::new(
            "iptv segment decode",
            Some(Tool::Ffmpeg),
            &picture::decode_args(Path::new(&files[0])),
        ));
        out
    }

    pub fn picture(data: &[u8]) {
        picture::fuzz(data);
    }

    pub fn cadence(data: &[u8]) {
        cadence::fuzz(data);
    }

    /// ffmpeg's stderr, line by line, through the launch probe in both modes,
    /// and the credential scrubber. The first line is `user`, the second `pass`.
    pub fn stderr(data: &[u8]) {
        let text = String::from_utf8_lossy(data);
        let mut lines = text.split('\n');
        let user = lines.next().unwrap_or("");
        let pass = lines.next().unwrap_or("");
        let now = Instant::now();
        for (reencode, patient) in [(false, false), (false, true), (true, false), (true, true)] {
            let mut probe = Probe::new(reencode, patient, Duration::from_secs(10));
            for (i, line) in text.split('\n').enumerate() {
                let line = line.strip_suffix('\r').unwrap_or(line);
                let _ = probe.line(line, now + Duration::from_millis(i as u64));
                let _ = probe.provider_sent();
            }
        }
        for line in text.split('\n').take(64) {
            let out = scrub(line, user, pass);
            // A secret long enough not to sit inside the marker never survives.
            for v in [user, pass] {
                if v.len() >= 4 && !"REDACTED/".contains(v) && !v.contains("REDACTED") {
                    assert!(!out.contains(v), "scrub left a credential in the line");
                }
            }
        }
        let _ = assert_http(user);
        let id = safe_id_part(pass);
        assert!(
            id.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
        );
    }
}

#[cfg(test)]
pub(crate) mod tests;
