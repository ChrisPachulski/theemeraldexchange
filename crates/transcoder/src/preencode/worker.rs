//! The overnight pre-encode worker.
//!
//! One background task in the transcoder process. Inside a configured
//! local-time window it takes the most wanted title from the predictor's
//! queue that is not in the store yet, runs the exact ffmpeg argv a live
//! session would run for that file and client profile (from the start of the
//! title, at full speed — VOD argv has no `-re`), and commits the result to
//! the store. One encode at a time, a bounded number per night.
//!
//! ## Design decisions
//!
//! **No permit: the worker stays outside the concurrency caps and yields.**
//! The [`Limiter`](crate::concurrency::Limiter) has no preemption — a permit
//! the worker held would turn a member's Play into `503 transcoder_busy`
//! until the worker noticed and let go. So the worker never appears in the
//! counters at all: a live start always sees the caps as if the worker did
//! not exist, and can never be refused because of it. The price is that for
//! at most one poll interval (1 s) a new live session shares the box with the
//! worker's ffmpeg, which runs at `nice 19` and idle I/O priority, so the live
//! encoder wins every contended core and disk read in that second.
//!
//! **Yielding.** Before a title starts, and every poll while one runs, the
//! worker checks (a) is any playback session active — a live transcode
//! holding a permit, or any session at all, pre-encoded plays included: a
//! person is watching — and (b) is the 1-minute load average, less the
//! worker's own contribution, above `TRANSCODER_PREENCODE_MAX_LOAD`. If so:
//!
//! * A pure-software pipeline (argv names no GPU device, hwaccel or hardware
//!   codec) is **paused with `SIGSTOP`** and resumed with `SIGCONT` once the
//!   box has been quiet for a while. A stopped software ffmpeg holds only RAM
//!   and open files, and pausing keeps hours of libx264 work.
//! * A pipeline that touches the GPU (VAAPI/QSV/NVENC/Vulkan) is **aborted
//!   and requeued**, never stopped. A `SIGSTOP`ped hardware pipeline keeps
//!   its DRM context, its decode/encode surfaces and its encoder session
//!   allocated while frozen — on the shared iGPU that is exactly the memory
//!   and (on session-limited encoders) the session slot the live viewer's
//!   ffmpeg is about to ask for, and a refused device open is a failed Play.
//!   Killing the process is the only thing that reliably gives all of it
//!   back, and a hardware encode is fast enough that redoing it is cheap.
//! * A pause that lasts longer than `max_pause` becomes an abort: a title
//!   frozen behind a two-hour movie is better restarted tomorrow.
//!
//! **Own load.** A full-speed libx264 encode on its own drives the load
//! average to about the core count, so comparing the raw figure to the
//! threshold would make the worker pause itself. The worker measures its
//! child's CPU use (`/proc/<pid>/stat`), smooths it with the same one-minute
//! time constant the kernel uses for the load average, and subtracts it.
//! When the box is oversubscribed the estimate errs towards pausing: runnable
//! foreign threads count in full, the niced child's share shrinks.
//!
//! **End of window: abort and discard.** At the window's end the in-flight
//! encode is killed and its partial output deleted (no failure is recorded;
//! the title is simply still in the queue tomorrow). The window is a promise
//! to the household about when this box is busy; "finish the current title"
//! would break it by up to the length of a CPU encode. A partial entry is
//! worthless anyway — the store never serves one — and to keep the waste
//! small no new title is started in the last `min_window_left` of a window.
//!
//! **Disk.** Room is made before a title starts, so the store and the encode in
//! progress stay inside the budget together, and an encode that would leave less
//! than the store's reserve free on the disk is not started, or is stopped.
//!
//! **Viewers it cannot see.** A film played directly, live TV and Plex have no
//! session here. The load average covers those that use the CPU; for the rest the
//! source is read no faster than [`READ_BYTES_PER_SEC`]. Plex using the GPU
//! encoder without loading the CPU is not noticed.
//!
//! **Failures never loop hot.** A failed title is not retried until an
//! exponentially growing delay has passed (30 min, doubling, capped at a
//! day), every failure and every yield-abort starts a global cool-down, and
//! attempts per night are capped. Between attempts the task sleeps.

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use media_core::launch::{self, Tool};
use tokio::process::{Child, Command};

use super::LiveSpec;
use super::store::{EntryExtras, EntryKey, SourceIdentity, Store, argv_fingerprint};
use super::types::{Job, QUEUE_FILE_NAME, QUEUE_VERSION, QueueFile};
use crate::plan::TranscodePlan;
use crate::routes::{ResolvedPlan, resolve_plan};
use crate::session::{SessionManager, spawn_retrying_etxtbsy};
use crate::subs::background::bytes_read;

/// Conservative default for `TRANSCODER_PREENCODE_MAX_LOAD` on the 6-thread
/// NAS that also runs Plex: other work using more than a third of the box
/// means someone (or something scheduled) needs it more than tomorrow's
/// episode does.
pub const DEFAULT_MAX_LOAD: f64 = 2.0;
/// Default for `TRANSCODER_PREENCODE_MAX_TITLES` (attempts per night).
pub const DEFAULT_MAX_TITLES: u32 = 6;

/// How fast an encode may read its source, on average. Films are played from
/// the same disks (directly, live TV recordings, Plex), which this service does
/// not see, and a stream copy would otherwise read as fast as a disk can.
const READ_BYTES_PER_SEC: u64 = 50_000_000;
/// How often that is checked.
const READ_TICK: Duration = Duration::from_millis(100);

/// A daily local-time window, minutes of the day; may wrap midnight.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Window {
    start_min: u32,
    end_min: u32,
}

impl Window {
    /// Parse `HH:MM-HH:MM` (24-hour; `24:00` allowed as an end). An empty
    /// window (`start == end`) or anything unparseable is `None`: off.
    pub fn parse(s: &str) -> Option<Window> {
        let (a, b) = s.trim().split_once('-')?;
        let minute = |t: &str| -> Option<u32> {
            let (h, m) = t.trim().split_once(':')?;
            let (h, m) = (h.parse::<u32>().ok()?, m.parse::<u32>().ok()?);
            (m < 60 && (h < 24 || (h == 24 && m == 0))).then_some(h * 60 + m)
        };
        let (start_min, end_min) = (minute(a)?, minute(b)?);
        (start_min != end_min && start_min < 1440).then_some(Window { start_min, end_min })
    }

    /// Is `minute` (of the local day, 0..1440) inside the window?
    pub fn contains(&self, minute: u32) -> bool {
        if self.start_min < self.end_min {
            (self.start_min..self.end_min).contains(&minute)
        } else {
            minute >= self.start_min || minute < self.end_min
        }
    }

    /// Minutes from `minute` to the window's end (0 when outside it).
    pub fn minutes_left(&self, minute: u32) -> u32 {
        if !self.contains(minute) {
            0
        } else if minute < self.end_min {
            self.end_min - minute
        } else {
            1440 - minute + self.end_min
        }
    }
}

/// Worker tuning. Only the first three come from the environment; the rest
/// are fixed in production and shortened in tests.
#[derive(Debug, Clone)]
pub struct WorkerConfig {
    /// `TRANSCODER_PREENCODE_WINDOW`; `None` = the worker never encodes.
    pub window: Option<Window>,
    /// `TRANSCODER_PREENCODE_MAX_LOAD`.
    pub max_load: f64,
    /// `TRANSCODER_PREENCODE_MAX_TITLES`: encode attempts per night.
    pub max_titles_per_night: u32,
    /// How often a running encode is checked for contention / window end.
    pub poll: Duration,
    /// How often a running encode's size is checked against the budget.
    pub size_check: Duration,
    /// Sleep between ticks when there is nothing to do.
    pub idle_poll: Duration,
    /// How long the box must stay quiet before a paused encode resumes.
    pub resume_quiet: Duration,
    /// A pause longer than this becomes an abort + requeue.
    pub max_pause: Duration,
    /// No new title starts with less than this left of the window.
    pub min_window_left: Duration,
    /// Global cool-down after an encode was aborted to yield.
    pub yield_cooldown: Duration,
    /// Global cool-down after a failed encode.
    pub failure_cooldown: Duration,
    /// Per-title retry delay after its first failure; doubles each time.
    pub failure_backoff: Duration,
    pub failure_backoff_max: Duration,
    /// A title aborted to yield this many times is left for another night.
    pub max_yields_per_title: u32,
}

impl Default for WorkerConfig {
    fn default() -> Self {
        WorkerConfig {
            window: None,
            max_load: DEFAULT_MAX_LOAD,
            max_titles_per_night: DEFAULT_MAX_TITLES,
            poll: Duration::from_secs(1),
            size_check: Duration::from_secs(10),
            idle_poll: Duration::from_secs(60),
            resume_quiet: Duration::from_secs(30),
            max_pause: Duration::from_secs(600),
            min_window_left: Duration::from_secs(15 * 60),
            yield_cooldown: Duration::from_secs(5 * 60),
            failure_cooldown: Duration::from_secs(5 * 60),
            failure_backoff: Duration::from_secs(30 * 60),
            failure_backoff_max: Duration::from_secs(24 * 3600),
            max_yields_per_title: 3,
        }
    }
}

impl WorkerConfig {
    pub(crate) fn from_lookup(get: &dyn Fn(&str) -> Option<String>) -> Self {
        let window = get("TRANSCODER_PREENCODE_WINDOW").and_then(|s| {
            let s = s.trim().to_string();
            if s.is_empty() || matches!(s.to_ascii_lowercase().as_str(), "off" | "0" | "false") {
                return None;
            }
            let parsed = Window::parse(&s);
            if parsed.is_none() {
                tracing::warn!(value = %s, "TRANSCODER_PREENCODE_WINDOW is not HH:MM-HH:MM; pre-encode worker stays off");
            }
            parsed
        });
        let max_load = get("TRANSCODER_PREENCODE_MAX_LOAD")
            .and_then(|s| s.trim().parse::<f64>().ok())
            .filter(|l| l.is_finite() && *l > 0.0)
            .unwrap_or(DEFAULT_MAX_LOAD);
        let max_titles_per_night = get("TRANSCODER_PREENCODE_MAX_TITLES")
            .and_then(|s| s.trim().parse::<u32>().ok())
            .unwrap_or(DEFAULT_MAX_TITLES);
        WorkerConfig {
            window,
            max_load,
            max_titles_per_night,
            ..WorkerConfig::default()
        }
    }
}

/// The worker's view of the outside world, injectable so tests control the
/// clock and the load.
pub trait WorkerEnv: Send + Sync + 'static {
    /// Unix seconds (backoff and cool-down bookkeeping).
    fn unix_now(&self) -> u64;
    /// Minute of the LOCAL day, 0..1440 (the window).
    fn local_minute_of_day(&self) -> u32;
    /// 1-minute load average, `None` when the platform cannot say.
    fn load1(&self) -> Option<f64>;
    /// Total CPU seconds (user + system) process `pid` has used so far.
    fn process_cpu_secs(&self, pid: u32) -> Option<f64>;
}

/// The real clock, `getloadavg(3)` and `/proc`.
pub struct SystemEnv;

impl WorkerEnv for SystemEnv {
    fn unix_now(&self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    }

    fn local_minute_of_day(&self) -> u32 {
        let now = self.unix_now() as libc::time_t;
        // SAFETY: localtime_r writes only into the tm we own; `now` is a valid
        // time_t. It honours the process TZ (the container's `TZ`).
        let tm = unsafe {
            let mut tm: libc::tm = std::mem::zeroed();
            if libc::localtime_r(&now, &mut tm).is_null() {
                return ((now.rem_euclid(86_400)) / 60) as u32;
            }
            tm
        };
        (tm.tm_hour as u32) * 60 + tm.tm_min as u32
    }

    fn load1(&self) -> Option<f64> {
        let mut avg = [0f64; 3];
        // SAFETY: getloadavg writes at most `1` doubles into the array.
        let n = unsafe { libc::getloadavg(avg.as_mut_ptr(), 1) };
        (n >= 1).then_some(avg[0])
    }

    fn process_cpu_secs(&self, pid: u32) -> Option<f64> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // Fields after the parenthesized command name; utime and stime are
        // the 14th and 15th of the whole line, i.e. 12th and 13th after it.
        let rest = stat.rsplit_once(')')?.1;
        let mut fields = rest.split_whitespace();
        let utime: f64 = fields.nth(11)?.parse().ok()?;
        let stime: f64 = fields.next()?.parse().ok()?;
        // SAFETY: sysconf with a valid name has no preconditions.
        let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        (hz > 0).then(|| (utime + stime) / hz as f64)
    }
}

/// What one [`Worker::tick`] did.
#[derive(Debug, Clone, PartialEq)]
pub enum Tick {
    /// No window configured: the worker never encodes.
    Disabled,
    OutsideWindow,
    /// This night's attempt budget is spent.
    NightlyCapReached,
    /// Too close to the window's end to start a title.
    WindowClosing,
    /// Waiting out a cool-down after a failure or a yield.
    CoolingDown,
    /// Someone is watching, or the box is loaded: nothing was started.
    Busy(&'static str),
    /// Nothing in the queue that is missing, due and admissible.
    NoWork,
    Encoded {
        entry: String,
    },
    Failed {
        entry: String,
        reason: String,
    },
    /// The encode was aborted to yield (and discarded); the title stays queued.
    Yielded {
        entry: String,
        reason: &'static str,
    },
    /// The window ended mid-encode; the partial output was discarded.
    WindowClosed {
        entry: String,
    },
}

/// How one ffmpeg pass ended.
enum RunEnd {
    Success,
    Failed(String),
    Yielded(&'static str),
    WindowClosed,
    NoRoom,
}

/// Why a run was cut short (anything but success or its own failure).
enum Abort {
    Failed(String),
    Yielded(&'static str),
    WindowClosed,
}

/// A queue job resolved to a plan and a store key.
struct Prepared {
    job: Job,
    key: EntryKey,
    resolved: ResolvedPlan,
}

#[derive(Default)]
struct State {
    in_window: bool,
    attempts_tonight: u32,
    yields_tonight: HashMap<String, u32>,
    /// entry id → (consecutive failures, unix time it may be retried).
    failures: HashMap<String, (u32, u64)>,
    cooldown_until: u64,
    /// job JSON + source identity → its entry id (`None`: not encodable).
    /// Saves re-planning (and re-probing) every queued title on every tick.
    resolved: HashMap<String, Option<String>>,
    /// Smoothed CPU cores the worker's own child is using.
    own_load: f64,
}

/// The worker. Drive it with [`Worker::run`] (or [`Worker::spawn`]); tests
/// call [`Worker::tick`] directly.
pub struct Worker {
    sessions: SessionManager,
    store: Arc<Store>,
    cfg: WorkerConfig,
    env: Arc<dyn WorkerEnv>,
    st: State,
}

/// True when the argv drives any GPU: such a pipeline is aborted, never
/// `SIGSTOP`ped (see the module docs).
pub(crate) fn argv_touches_gpu(argv: &[String]) -> bool {
    const MARKS: &[&str] = &[
        "vaapi",
        "qsv",
        "nvenc",
        "cuda",
        "nvdec",
        "vulkan",
        "videotoolbox",
        "libplacebo",
        "opencl",
        "amf",
        "v4l2m2m",
    ];
    argv.iter().any(|a| {
        let a = a.to_ascii_lowercase();
        a == "-hwaccel" || a == "-init_hw_device" || MARKS.iter().any(|m| a.contains(m))
    })
}

/// Run the child at the lowest CPU and I/O priority, and (Linux) have the
/// kernel kill it if this process dies, so a `SIGSTOP`ped encode can never be
/// orphaned. Uses the syscalls directly rather than `nice`/`ionice` wrappers:
/// they are always available, add no process in between (the pid we signal is
/// ffmpeg itself) and need no capability — lowering priority is unprivileged.
fn lower_priority(cmd: &mut Command) {
    #[cfg(unix)]
    // SAFETY: the closure runs between fork and exec and only makes
    // async-signal-safe syscalls on the child itself; failures are ignored.
    unsafe {
        cmd.pre_exec(|| {
            libc::setpriority(libc::PRIO_PROCESS as _, 0, 19);
            #[cfg(target_os = "linux")]
            {
                // ioprio_set(IOPRIO_WHO_PROCESS, self, IOPRIO_CLASS_IDLE << 13)
                libc::syscall(libc::SYS_ioprio_set, 1, 0, 3 << 13);
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
            }
            Ok(())
        });
    }
    #[cfg(not(unix))]
    let _ = cmd;
}

fn signal(child: &Child, sig: libc::c_int) {
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        // SAFETY: kill(2) on a child we spawned and have not reaped.
        unsafe {
            libc::kill(pid as i32, sig);
        }
    }
}

/// Stop the child for good: wake it if it was stopped, ask politely (ffmpeg
/// releases its devices on SIGTERM), then force.
async fn kill(child: &mut Child) {
    signal(child, libc::SIGCONT);
    signal(child, libc::SIGTERM);
    if tokio::time::timeout(Duration::from_secs(5), child.wait())
        .await
        .is_err()
    {
        let _ = child.start_kill();
        let _ = child.wait().await;
    }
}

impl Worker {
    pub fn new(sessions: SessionManager, store: Arc<Store>, cfg: WorkerConfig) -> Self {
        Self::with_env(sessions, store, cfg, Arc::new(SystemEnv))
    }

    pub fn with_env(
        sessions: SessionManager,
        store: Arc<Store>,
        cfg: WorkerConfig,
        env: Arc<dyn WorkerEnv>,
    ) -> Self {
        Worker {
            sessions,
            store,
            cfg,
            env,
            st: State::default(),
        }
    }

    /// Run forever (returns at once when no window is configured).
    pub async fn run(mut self) {
        let Some(window) = self.cfg.window else {
            tracing::info!(
                "pre-encode worker off (no TRANSCODER_PREENCODE_WINDOW); store is serve-only"
            );
            return;
        };
        let minute = self.env.local_minute_of_day();
        tracing::info!(
            ?window,
            // So the operator can check the container's time zone once.
            local_time = %format!("{:02}:{:02}", minute / 60, minute % 60),
            max_load = self.cfg.max_load,
            max_titles_per_night = self.cfg.max_titles_per_night,
            "pre-encode worker started"
        );
        let mut last: Option<Tick> = None;
        loop {
            let tick = self.tick().await;
            if last.as_ref() != Some(&tick) {
                tracing::debug!(?tick, "pre-encode worker");
            }
            let pause = match tick {
                // Straight on to the next title (it re-checks everything).
                Tick::Encoded { .. } => self.cfg.poll,
                _ => self.cfg.idle_poll,
            };
            last = Some(tick);
            tokio::time::sleep(pause).await;
        }
    }

    /// Spawn [`Worker::run`] as a background task.
    pub fn spawn(self) -> tokio::task::JoinHandle<()> {
        tokio::spawn(self.run())
    }

    fn in_window_now(&self) -> bool {
        self.cfg
            .window
            .is_some_and(|w| w.contains(self.env.local_minute_of_day()))
    }

    /// Is anything more important than the worker happening right now?
    async fn contention(&self) -> Option<&'static str> {
        // A permit is a live ffmpeg; any session at all is a person watching.
        if self.sessions.limiter().active().0 > 0 || !self.sessions.is_empty().await {
            return Some("a playback session is active");
        }
        match self.env.load1() {
            Some(load) if load - self.st.own_load <= self.cfg.max_load => None,
            Some(_) => Some("load average above the threshold"),
            // Cannot tell how busy the box is: do not gamble with it.
            None => Some("load average unavailable"),
        }
    }

    /// One step: check every gate, and if all are open encode ONE title.
    pub async fn tick(&mut self) -> Tick {
        let Some(window) = self.cfg.window else {
            return Tick::Disabled;
        };
        let minute = self.env.local_minute_of_day();
        if !window.contains(minute) {
            self.st.in_window = false;
            return Tick::OutsideWindow;
        }
        if !self.st.in_window {
            // A new night: fresh budgets, and drop entries whose source changed.
            self.st.in_window = true;
            self.st.attempts_tonight = 0;
            self.st.yields_tonight.clear();
            let store = Arc::clone(&self.store);
            let _ = tokio::task::spawn_blocking(move || store.prune_stale_blocking()).await;
        }
        if self.st.attempts_tonight >= self.cfg.max_titles_per_night {
            return Tick::NightlyCapReached;
        }
        if u64::from(window.minutes_left(minute)) * 60 < self.cfg.min_window_left.as_secs() {
            return Tick::WindowClosing;
        }
        if self.env.unix_now() < self.st.cooldown_until {
            return Tick::CoolingDown;
        }
        self.st.own_load = 0.0;
        if let Some(reason) = self.contention().await {
            return Tick::Busy(reason);
        }
        match self.next_job().await {
            Some(prepared) => self.encode(prepared).await,
            None => Tick::NoWork,
        }
    }

    async fn read_queue(&self) -> Option<QueueFile> {
        let path = self.store.root().join(QUEUE_FILE_NAME);
        let bytes = match tokio::fs::read(&path).await {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
            Err(e) => {
                tracing::warn!(error = %e, "pre-encode queue unreadable");
                return None;
            }
        };
        match serde_json::from_slice::<QueueFile>(&bytes) {
            Ok(q) if q.version == QUEUE_VERSION => Some(q),
            Ok(q) => {
                tracing::warn!(
                    version = q.version,
                    expected = QUEUE_VERSION,
                    "pre-encode queue has an unknown version; ignoring it"
                );
                None
            }
            Err(e) => {
                tracing::warn!(error = %e, "pre-encode queue is not valid JSON; ignoring it");
                None
            }
        }
    }

    /// Plan one job exactly as a grant would and derive its store key.
    /// `Err` says why the job cannot be pre-encoded.
    async fn prepare(&self, job: &Job) -> Result<Prepared, String> {
        let path = job.file.path.clone();
        if path.trim().is_empty() {
            return Err("empty source path".into());
        }
        if !self.sessions.is_source_path_allowed(&path) {
            return Err("source path is outside the media roots".into());
        }
        let caps = job.profile.canonical().to_caps();
        let resolved = resolve_plan(
            &self.sessions,
            job.file.clone(),
            &caps,
            job.profile.force_transcode,
            &job.media_kind,
            job.file_id,
            None,
        )
        .await
        .map_err(|_| "file has no video stream".to_string())?;
        if !matches!(resolved.plan, TranscodePlan::Transcode { .. }) {
            return Err("direct play for this profile; nothing to encode".into());
        }
        let source = SourceIdentity::of(&path)
            .await
            .ok_or("source file is missing")?;
        let argv = self
            .sessions
            .live_argv(&spec(&resolved, &path, &job.media_kind), "{OUT}");
        // A live kind paces at real time and never ends its playlist.
        if argv
            .iter()
            .any(|a| a == "-re" || a.contains("omit_endlist"))
        {
            return Err("live media kinds are never pre-encoded".into());
        }
        let key = EntryKey {
            source,
            fingerprint: argv_fingerprint(&argv, &path, "{OUT}"),
        };
        Ok(Prepared {
            job: job.clone(),
            key,
            resolved,
        })
    }

    /// Rough size of the encode, for the budget pre-check: a copy-remux is
    /// about the source's size; a re-encode at the top of the ladder is about
    /// 4.6 GB an hour and never larger than its source.
    fn estimate_bytes(p: &Prepared) -> u64 {
        let source = p.key.source.size;
        if !p.resolved.plan.reencodes_video() {
            return source;
        }
        match p.resolved.row.duration_secs {
            Some(d) if d > 0 => source.min((d as u64).saturating_mul(4_600_000_000 / 3600)),
            _ => source,
        }
    }

    /// Read the queue, hand its priorities to the store, and return the most
    /// wanted job that is missing, not backing off and fits the budget.
    async fn next_job(&mut self) -> Option<Prepared> {
        let queue = self.read_queue().await?;
        let mut jobs = queue.jobs;
        // Highest priority first; the queue's own order breaks ties.
        jobs.sort_by_key(|j| std::cmp::Reverse(j.priority));

        let now = self.env.unix_now();
        let mut wanted: HashMap<String, i64> = HashMap::new();
        let mut seen: Vec<String> = Vec::with_capacity(jobs.len());
        let mut candidates: Vec<&Job> = Vec::new();
        for job in &jobs {
            let identity = SourceIdentity::of(&job.file.path).await;
            let cache_key = format!(
                "{}\u{1}{:?}",
                serde_json::to_string(job).unwrap_or_default(),
                identity
            );
            seen.push(cache_key.clone());
            let id = match self.st.resolved.get(&cache_key) {
                Some(id) => id.clone(),
                None => {
                    let id = match self.prepare(job).await {
                        Ok(p) => Some(p.key.id()),
                        Err(why) => {
                            tracing::info!(file_id = job.file_id, %why, "pre-encode: skipping queued title");
                            None
                        }
                    };
                    self.st.resolved.insert(cache_key, id.clone());
                    id
                }
            };
            let Some(id) = id else { continue };
            // The first (highest-priority) job for an entry sets its priority.
            let first_for_entry = !wanted.contains_key(&id);
            wanted.entry(id.clone()).or_insert(job.priority);
            let backing_off = self.st.failures.get(&id).is_some_and(|(_, at)| now < *at);
            let yielded_out = self.st.yields_tonight.get(&id).copied().unwrap_or(0)
                >= self.cfg.max_yields_per_title;
            if first_for_entry && !backing_off && !yielded_out {
                candidates.push(job);
            }
        }
        self.st.resolved.retain(|k, _| seen.contains(k));

        let store = Arc::clone(&self.store);
        let _ = tokio::task::spawn_blocking(move || store.reprioritize_blocking(&wanted)).await;

        for job in candidates {
            let Ok(prepared) = self.prepare(job).await else {
                continue;
            };
            if self.store.contains(&prepared.key) {
                continue;
            }
            if !self
                .store
                .would_admit(&prepared.key, Self::estimate_bytes(&prepared), job.priority)
            {
                tracing::debug!(
                    file_id = job.file_id,
                    "pre-encode: no room in the disk budget for this title"
                );
                continue;
            }
            return Some(prepared);
        }
        None
    }

    fn note_failure(&mut self, id: &str) {
        let now = self.env.unix_now();
        let entry = self.st.failures.entry(id.to_string()).or_insert((0, 0));
        entry.0 += 1;
        let factor = 1u32 << (entry.0 - 1).min(16);
        let delay = self
            .cfg
            .failure_backoff
            .saturating_mul(factor)
            .min(self.cfg.failure_backoff_max);
        entry.1 = now + delay.as_secs();
        self.st.cooldown_until = now + self.cfg.failure_cooldown.as_secs();
    }

    /// Encode one prepared title into the store.
    async fn encode(&mut self, p: Prepared) -> Tick {
        let id = p.key.id();
        let started = Instant::now();
        let room = {
            let (store, key, priority) = (Arc::clone(&self.store), p.key.clone(), p.job.priority);
            let bytes = Self::estimate_bytes(&p);
            tokio::task::spawn_blocking(move || store.make_room_blocking(&key, bytes, priority))
                .await
                .unwrap_or(false)
        };
        if !room {
            self.st.attempts_tonight += 1;
            self.note_failure(&id);
            return Tick::Failed {
                entry: id,
                reason: "no room on the disk".into(),
            };
        }
        let pending = match self.store.begin(&p.key) {
            Ok(pending) => pending,
            Err(e) => {
                self.st.attempts_tonight += 1;
                self.note_failure(&id);
                return Tick::Failed {
                    entry: id,
                    reason: format!("cannot create the encode directory: {e}"),
                };
            }
        };
        tracing::info!(
            entry = %id,
            file_id = p.job.file_id,
            profile = %p.job.profile.key(),
            priority = p.job.priority,
            "pre-encode: starting title"
        );
        self.st.own_load = 0.0;
        let outcome = self.run_all_passes(&p, pending.dir()).await;
        let extras = match outcome {
            Ok(extras) => extras,
            // `pending` drops here: the partial output is deleted.
            Err(Abort::Yielded(reason)) => {
                *self.st.yields_tonight.entry(id.clone()).or_insert(0) += 1;
                self.st.cooldown_until = self.env.unix_now() + self.cfg.yield_cooldown.as_secs();
                tracing::info!(entry = %id, reason, "pre-encode: aborted to yield; title stays queued");
                return Tick::Yielded { entry: id, reason };
            }
            Err(Abort::WindowClosed) => {
                tracing::info!(entry = %id, "pre-encode: window ended mid-encode; partial output discarded");
                return Tick::WindowClosed { entry: id };
            }
            Err(Abort::Failed(reason)) => {
                self.st.attempts_tonight += 1;
                self.note_failure(&id);
                tracing::warn!(entry = %id, %reason, "pre-encode: title failed");
                return Tick::Failed { entry: id, reason };
            }
        };
        let extras = EntryExtras {
            priority: p.job.priority,
            plan: serde_json::to_value(&p.resolved.plan).unwrap_or_default(),
            file_id: Some(p.job.file_id),
            profile_key: Some(p.job.profile.key()),
            encode_secs: Some(started.elapsed().as_secs_f64()),
            source_secs: p.resolved.row.duration_secs.map(|d| d as f64),
            ..extras
        };
        self.st.attempts_tonight += 1;
        match self.store.commit(pending, extras).await {
            Ok(meta) => {
                self.st.failures.remove(&id);
                tracing::info!(
                    entry = %id,
                    bytes = meta.bytes,
                    duration_secs = meta.duration_secs,
                    encode_secs = started.elapsed().as_secs(),
                    "pre-encode: title stored"
                );
                Tick::Encoded { entry: id }
            }
            Err(e) => {
                self.note_failure(&id);
                tracing::warn!(entry = %id, error = %e, "pre-encode: finished encode was not stored");
                Tick::Failed {
                    entry: id,
                    reason: e.to_string(),
                }
            }
        }
    }

    /// The main encode, then the sidecar passes a live session would run
    /// beside it (thumbnails, alternate audio), all into `dir`. Subtitles are
    /// not part of an entry: a play takes them from the subtitle cache.
    async fn run_all_passes(&mut self, p: &Prepared, dir: &Path) -> Result<EntryExtras, Abort> {
        let input = p.job.file.path.as_str();
        let dir_str = dir.to_string_lossy().into_owned();
        let plan = &p.resolved.plan;
        let argv = self
            .sessions
            .live_argv(&spec(&p.resolved, input, &p.job.media_kind), &dir_str);
        let gpu = argv_touches_gpu(&argv);
        let mut extras = EntryExtras::default();

        self.run_pass("encode", argv, dir, gpu)
            .await
            .into_result()?;

        // Trick-play thumbnails: best effort, like the live pass.
        if crate::trickplay::enabled() && plan.reencodes_video() {
            let args = crate::trickplay::thumb_args(
                input,
                &dir_str,
                crate::trickplay::TRICKPLAY_INTERVAL_SECS,
                crate::trickplay::THUMB_WIDTH,
            );
            match self.run_pass("thumbnails", args, dir, false).await {
                RunEnd::Success => extras.has_thumbs = true,
                RunEnd::Failed(why) => {
                    tracing::warn!(%why, "pre-encode: thumbnail pass failed; entry will have none");
                    remove_matching(dir, |n| n.starts_with("thumb_")).await;
                }
                other => other.into_result()?,
            }
        }

        // Alternate audio: REQUIRED when the plan has it — a master would
        // advertise the renditions, so an entry without them is never served.
        if let TranscodePlan::Transcode {
            extra_audio,
            alt_audio,
            ..
        } = plan
        {
            if crate::trickplay::alt_audio_enabled() {
                for (index, op) in extra_audio {
                    let args = crate::trickplay::audio_rendition_args(input, &dir_str, *index, op);
                    self.run_pass("audio rendition", args, dir, false)
                        .await
                        .into_result()?;
                }
            }
            if !alt_audio.is_empty() {
                let args = crate::trickplay::audio_renditions_args(
                    input,
                    &dir_str,
                    alt_audio,
                    crate::args::input_seek(0, 0, None),
                    crate::args::ALT_AUDIO_TS_OFFSET_SECS,
                );
                self.run_pass("web audio renditions", args, dir, false)
                    .await
                    .into_result()?;
            }
            extras.has_audio_renditions = SessionManager::plan_wants_audio_renditions(plan);
        }
        Ok(extras)
    }

    /// Fold the child's CPU use since the last poll into the smoothed own-load
    /// figure (same one-minute time constant as the kernel's load average).
    fn track_own_load(
        &mut self,
        pid: Option<u32>,
        last: &mut Option<(Instant, f64)>,
        paused: bool,
    ) {
        let now = Instant::now();
        let sample = pid.and_then(|pid| self.env.process_cpu_secs(pid));
        let cores = match (*last, sample) {
            (Some((at, before)), Some(cpu)) if !paused => {
                let dt = now.duration_since(at).as_secs_f64();
                if dt > 0.0 {
                    ((cpu - before) / dt).max(0.0)
                } else {
                    0.0
                }
            }
            _ => 0.0,
        };
        let dt = last.map_or(0.0, |(at, _)| now.duration_since(at).as_secs_f64());
        let alpha = 1.0 - (-dt / 60.0).exp();
        self.st.own_load += alpha * (cores - self.st.own_load);
        *last = sample.map(|cpu| (now, cpu));
    }

    /// Run one ffmpeg pass under supervision: yield to people and load, stop
    /// at the window's end.
    async fn run_pass(
        &mut self,
        what: &'static str,
        args: Vec<String>,
        cwd: &Path,
        gpu: bool,
    ) -> RunEnd {
        let mut cmd = match launch::command(Tool::Ffmpeg, self.sessions.ffmpeg_bin(), &args) {
            Ok(cmd) => cmd,
            Err(e) => return RunEnd::Failed(format!("could not start ffmpeg for {what}: {e}")),
        };
        cmd.current_dir(cwd)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        lower_priority(&mut cmd);
        let mut child = match spawn_retrying_etxtbsy(&mut cmd).await {
            Ok(child) => child,
            Err(e) => return RunEnd::Failed(format!("could not start ffmpeg for {what}: {e}")),
        };
        // Keep the last few stderr lines for the failure reason; drain the rest
        // so a full pipe never stalls ffmpeg.
        let tail: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(VecDeque::new()));
        let mut drain = None;
        if let Some(stderr) = child.stderr.take() {
            let tail = Arc::clone(&tail);
            drain = Some(tokio::spawn(async move {
                use tokio::io::{AsyncBufReadExt, BufReader};
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let line = line.trim().to_string();
                    if line.is_empty() {
                        continue;
                    }
                    tracing::debug!("pre-encode {what} ffmpeg: {line}");
                    let mut tail = tail.lock().unwrap_or_else(|e| e.into_inner());
                    if tail.len() >= 6 {
                        tail.pop_front();
                    }
                    tail.push_back(line);
                }
            }));
        }
        let pid = child.id();
        let mut cpu_sample = pid
            .and_then(|pid| self.env.process_cpu_secs(pid))
            .map(|cpu| (Instant::now(), cpu));
        // (when the pause began, why)
        let mut paused: Option<(Instant, &'static str)> = None;
        let mut quiet_since: Option<Instant> = None;
        // Reading faster than READ_BYTES_PER_SEC stops the child for a moment;
        // even a GPU pipeline, which a viewer still gets killed within a poll.
        let mut throttled = false;
        let mut running = Duration::ZERO;
        let mut last = Instant::now();
        let mut checked = Instant::now();
        let mut measured = Instant::now();
        loop {
            tokio::select! {
                status = child.wait() => {
                    return match status {
                        Ok(st) if st.success() => RunEnd::Success,
                        Ok(st) => {
                            // Let the reader finish the pipe so the reason
                            // carries ffmpeg's last words.
                            if let Some(drain) = drain.take() {
                                let _ = tokio::time::timeout(Duration::from_secs(2), drain).await;
                            }
                            let tail = tail.lock().unwrap_or_else(|e| e.into_inner());
                            let last = tail.iter().cloned().collect::<Vec<_>>().join(" | ");
                            RunEnd::Failed(format!("{what} ffmpeg {st}: {last}"))
                        }
                        Err(e) => RunEnd::Failed(format!("{what} ffmpeg could not be awaited: {e}")),
                    };
                }
                _ = tokio::time::sleep(self.cfg.poll.min(READ_TICK)) => {}
            }
            let now = Instant::now();
            if paused.is_none() {
                running += now - last;
                let allowed = running.as_secs_f64() * READ_BYTES_PER_SEC as f64;
                let over = pid
                    .and_then(|pid| bytes_read(pid as libc::pid_t))
                    .is_some_and(|read| read as f64 > allowed);
                if over != throttled {
                    signal(&child, if over { libc::SIGSTOP } else { libc::SIGCONT });
                    throttled = over;
                }
            }
            last = now;
            if checked.elapsed() < self.cfg.poll {
                continue;
            }
            checked = now;
            // The window's end is a hard stop, paused or not.
            if !self.in_window_now() {
                kill(&mut child).await;
                return RunEnd::WindowClosed;
            }
            // The disk is shared with live sessions: stop well before it is full.
            let mut full = self.store.spare() == 0;
            if !full && measured.elapsed() >= self.cfg.size_check {
                measured = now;
                let (store, dir) = (Arc::clone(&self.store), cwd.to_path_buf());
                full = tokio::task::spawn_blocking(move || store.over_budget_with(&dir))
                    .await
                    .unwrap_or(true);
            }
            if full {
                kill(&mut child).await;
                return RunEnd::NoRoom;
            }
            self.track_own_load(pid, &mut cpu_sample, paused.is_some());
            match (self.contention().await, paused) {
                (Some(reason), None) => {
                    if gpu {
                        // Never freeze a pipeline that holds GPU state.
                        kill(&mut child).await;
                        return RunEnd::Yielded(reason);
                    }
                    tracing::info!(reason, "pre-encode: pausing {what} (SIGSTOP)");
                    signal(&child, libc::SIGSTOP);
                    paused = Some((Instant::now(), reason));
                    quiet_since = None;
                }
                (Some(_), Some((since, reason))) => {
                    quiet_since = None;
                    if since.elapsed() >= self.cfg.max_pause {
                        kill(&mut child).await;
                        return RunEnd::Yielded(reason);
                    }
                }
                (None, Some(_)) => {
                    let quiet = *quiet_since.get_or_insert_with(Instant::now);
                    if quiet.elapsed() >= self.cfg.resume_quiet {
                        tracing::info!("pre-encode: resuming {what} (SIGCONT)");
                        signal(&child, libc::SIGCONT);
                        throttled = false;
                        paused = None;
                        quiet_since = None;
                    }
                }
                (None, None) => {}
            }
        }
    }
}

impl RunEnd {
    fn into_result(self) -> Result<(), Abort> {
        match self {
            RunEnd::Success => Ok(()),
            RunEnd::Failed(why) => Err(Abort::Failed(why)),
            RunEnd::Yielded(reason) => Err(Abort::Yielded(reason)),
            RunEnd::WindowClosed => Err(Abort::WindowClosed),
            RunEnd::NoRoom => Err(Abort::Failed("stopped at the disk limit".into())),
        }
    }
}

fn spec<'a>(resolved: &'a ResolvedPlan, input: &'a str, media_kind: &'a str) -> LiveSpec<'a> {
    LiveSpec {
        plan: &resolved.plan,
        input,
        source_codec: resolved.source_codec.as_deref(),
        source_profile: resolved.source_profile.as_deref(),
        source_odd_size: resolved.source_odd_size,
        source_avg_kbps: resolved.source_avg_kbps,
        client_max_kbps: resolved.client_max_kbps,
        media_kind,
    }
}

async fn remove_matching(dir: &Path, pred: impl Fn(&str) -> bool) {
    let Ok(mut rd) = tokio::fs::read_dir(dir).await else {
        return;
    };
    while let Ok(Some(entry)) = rd.next_entry().await {
        if pred(&entry.file_name().to_string_lossy()) {
            let _ = tokio::fs::remove_file(entry.path()).await;
        }
    }
}

#[cfg(test)]
mod unit {
    use super::*;

    #[test]
    fn window_parses_and_bounds() {
        let w = Window::parse("01:00-06:00").unwrap();
        assert!(!w.contains(59));
        assert!(w.contains(60));
        assert!(w.contains(359));
        assert!(!w.contains(360), "the end minute is outside");
        assert_eq!(w.minutes_left(60), 300);
        assert_eq!(w.minutes_left(359), 1);
        assert_eq!(w.minutes_left(360), 0);
        assert_eq!(w.minutes_left(0), 0);
    }

    #[test]
    fn window_wraps_midnight() {
        let w = Window::parse("22:30-05:00").unwrap();
        assert!(w.contains(22 * 60 + 30));
        assert!(w.contains(23 * 60 + 59));
        assert!(w.contains(0));
        assert!(w.contains(4 * 60 + 59));
        assert!(!w.contains(5 * 60));
        assert!(!w.contains(12 * 60));
        assert_eq!(w.minutes_left(23 * 60), 60 + 300);
        assert_eq!(w.minutes_left(4 * 60), 60);
    }

    #[test]
    fn window_rejects_nonsense_and_empty() {
        for bad in [
            "",
            "1-6",
            "01:00",
            "25:00-26:00",
            "01:60-02:00",
            "03:00-03:00",
            "a:b-c:d",
            "24:00-01:00",
        ] {
            assert!(Window::parse(bad).is_none(), "{bad:?}");
        }
        // The whole day.
        let all = Window::parse("00:00-24:00").unwrap();
        assert!(all.contains(0) && all.contains(1439));
    }

    #[test]
    fn gpu_argv_is_recognized() {
        let s = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(!argv_touches_gpu(&s(&[
            "-i", "/m/a.mkv", "-c:v", "libx264", "-c:a", "aac"
        ])));
        assert!(!argv_touches_gpu(&s(&["-i", "/m/a.mkv", "-c:v", "copy"])));
        assert!(argv_touches_gpu(&s(&["-i", "a", "-c:v", "h264_vaapi"])));
        assert!(argv_touches_gpu(&s(&["-hwaccel", "auto", "-i", "a"])));
        assert!(argv_touches_gpu(&s(&[
            "-init_hw_device",
            "vulkan",
            "-i",
            "a",
            "-c:v",
            "libx264"
        ])));
        assert!(argv_touches_gpu(&s(&[
            "-vf",
            "hwupload,libplacebo=tonemapping=bt.2390",
            "-c:v",
            "libx264"
        ])));
        assert!(argv_touches_gpu(&s(&["-c:v", "h264_nvenc"])));
    }

    #[test]
    fn system_env_reads_this_machine() {
        let env = SystemEnv;
        assert!(env.local_minute_of_day() < 1440);
        assert!(env.unix_now() > 1_700_000_000);
        #[cfg(target_os = "linux")]
        {
            assert!(env.load1().is_some());
            assert!(env.process_cpu_secs(std::process::id()).is_some());
        }
    }
}
