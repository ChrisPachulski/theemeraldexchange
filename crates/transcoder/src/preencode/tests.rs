//! Worker and route-level tests for the pre-encode feature, against the same
//! kind of shell stub the session tests use in place of ffmpeg.
//!
//! One stub plays every role, told apart by its last argument and by where it
//! is asked to write: a worker encode writes under `<store>/tmp/`, a live
//! session under the scratch root. Every invocation is appended to
//! `spawns.txt`, which is how the tests prove ffmpeg was — or was not — run.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request as HttpRequest, StatusCode};
use media_core::capability::ClientCaps;
use media_core::config::PrincipalMode;
use media_core::room::{FirGain, FirProbe, Layout, RoomWire};
use serde_json::{Value, json};
use tower::ServiceExt;

use super::store::Store;
use super::types::{CapsProfile, Job, PLAY_LOG_FILE_NAME, PlayRecord, QUEUE_FILE_NAME, QueueFile};
use super::worker::{Tick, Window, Worker, WorkerConfig, WorkerEnv};
use super::{Handle, LiveSpec};
use crate::args::HwEncoder;
use crate::concurrency::{Caps, Limiter};
use crate::langid::LangId;
use crate::routes::{AppState, GrantFile, router};
use crate::session::SessionManager;

/// Minute of the day inside the test window (01:00–06:00).
const INSIDE: u32 = 2 * 60;
const OUTSIDE: u32 = 12 * 60;

struct FakeEnv {
    minute: AtomicU32,
    now: AtomicU64,
    load: Mutex<Option<f64>>,
}

impl FakeEnv {
    fn new() -> Arc<Self> {
        Arc::new(FakeEnv {
            minute: AtomicU32::new(INSIDE),
            now: AtomicU64::new(1_000_000),
            load: Mutex::new(Some(0.1)),
        })
    }
    fn set_minute(&self, m: u32) {
        self.minute.store(m, Ordering::SeqCst);
    }
    fn advance(&self, secs: u64) {
        self.now.fetch_add(secs, Ordering::SeqCst);
    }
    fn set_load(&self, l: Option<f64>) {
        *self.load.lock().unwrap() = l;
    }
}

impl WorkerEnv for FakeEnv {
    fn unix_now(&self) -> u64 {
        self.now.load(Ordering::SeqCst)
    }
    fn local_minute_of_day(&self) -> u32 {
        self.minute.load(Ordering::SeqCst)
    }
    fn load1(&self) -> Option<f64> {
        *self.load.lock().unwrap()
    }
    fn process_cpu_secs(&self, _pid: u32) -> Option<f64> {
        None
    }
}

/// Everything one test needs, rooted in a temp dir.
struct Fx {
    tmp: tempfile::TempDir,
    sessions: SessionManager,
    store: Arc<Store>,
    env: Arc<FakeEnv>,
}

/// The stand-in for ffmpeg. See the module docs.
fn write_stub(dir: &Path) -> PathBuf {
    let path = dir.join("ffmpeg_stub.sh");
    let log = dir.join("spawns.txt");
    let mode = dir.join("mode");
    let pid = dir.join("worker.pid");
    let script = format!(
        r#"#!/bin/sh
for a in "$@"; do last="$a"; done
d=$(dirname "$last")
echo "$last" >> "{log}"
case "$last" in
  *subtitles.vtt.partial) printf 'WEBVTT\n\n00:00.000 --> 00:01.000\npre\n' > "$last"; exit 0;;
  *.jpg.*.partial) printf 'JPEG' > "$last"; exit 0;;
  */thumb_index.m3u8) printf 'thumbts' > "$d/thumb_00000.ts"; printf '#EXTM3U\n' > "$last"; exit 0;;
  */index.m3u8) ;;
  *) exit 0;;
esac
case "$d" in
  */pre/tmp/*) mode=$(cat "{mode}" 2>/dev/null || echo ok);;
  *) mode=live;;
esac
full() {{
  {{
    printf '#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-PLAYLIST-TYPE:EVENT\n'
    for i in 0 1 2 3 4; do
      printf 'preseg%s' "$i" > "$d/seg_0000$i.ts"
      printf '#EXTINF:2.000000,\nseg_0000%s.ts\n' "$i"
    done
    printf '#EXT-X-ENDLIST\n'
  }} > "$last"
}}
half() {{
  printf 'x' > "$d/seg_00000.ts"
  printf '#EXTM3U\n#EXTINF:2.000000,\nseg_00000.ts\n' > "$last"
}}
case "$mode" in
  live) printf 'liveseg' > "$d/seg_00000.ts"; printf '#EXTM3U\n#EXTINF:2.000000,\nseg_00000.ts\n' > "$last"; exec sleep 30;;
  fail) echo "stub: boom" >&2; exit 1;;
  partial) half; exit 0;;
  hang) half; printf '%s' "$$" > "{pid}"; exec sleep 30;;
  greedy) half; printf '%s' "$$" > "{pid}"; exec sha256sum /dev/zero;;
  slow) half; printf '%s' "$$" > "{pid}"; sleep 0.3; full; exit 0;;
  *) full; exit 0;;
esac
"#,
        log = log.display(),
        mode = mode.display(),
        pid = pid.display(),
    );
    std::fs::write(&path, script).unwrap();
    let mut perms = std::fs::metadata(&path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&path, perms).unwrap();
    path
}

impl Fx {
    fn new(encoder: HwEncoder, caps: Caps) -> Fx {
        let tmp = tempfile::tempdir().unwrap();
        let stub = write_stub(tmp.path());
        std::fs::create_dir_all(tmp.path().join("media")).unwrap();
        // The store MUST be named `pre`: the stub recognizes `<…>/pre/tmp/`.
        let store = Store::open_blocking(&tmp.path().join("pre"), 1 << 30).unwrap();
        let sessions = SessionManager::new(
            Limiter::new(caps),
            stub.to_string_lossy().into_owned(),
            tmp.path().join("sessions"),
            encoder,
        )
        .with_preencode(Handle::new(store.clone()));
        Fx {
            tmp,
            sessions,
            store,
            env: FakeEnv::new(),
        }
    }

    /// A GPU-encoder manager (the argv names a hardware codec): the worker
    /// aborts rather than pauses, and re-encodes do not charge the CPU cap.
    fn gpu() -> Fx {
        Fx::new(
            HwEncoder::VideoToolbox,
            Caps {
                max_total: 4,
                max_cpu: 4,
            },
        )
    }

    /// A software-encoder manager: the worker may pause with SIGSTOP.
    fn cpu() -> Fx {
        Fx::new(
            HwEncoder::Cpu,
            Caps {
                max_total: 4,
                max_cpu: 4,
            },
        )
    }

    fn set_mode(&self, mode: &str) {
        std::fs::write(self.tmp.path().join("mode"), mode).unwrap();
    }

    /// Lines of the spawn log: the last argv element of every stub run.
    fn spawns(&self) -> Vec<String> {
        std::fs::read_to_string(self.tmp.path().join("spawns.txt"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// How many MAIN encodes (worker or live) the stub has been asked for.
    fn main_spawns(&self) -> usize {
        self.spawns()
            .iter()
            .filter(|l| l.ends_with("/index.m3u8"))
            .count()
    }

    /// Create a source file and the grant `file` object describing it.
    fn source(&self, name: &str) -> GrantFile {
        let path = self.tmp.path().join("media").join(name);
        std::fs::write(&path, format!("source bytes of {name}")).unwrap();
        GrantFile {
            id: Some(11),
            path: path.to_string_lossy().into_owned(),
            container: Some("mkv".into()),
            size_bytes: 1_000_000,
            duration_secs: Some(10),
            // 2160p H.264 to a 1080p client: a video RE-ENCODE (thumbnails
            // too), and not HEVC, so planning never shells out to ffprobe for
            // the Dolby Vision back-fill.
            video_codec: Some("h264".into()),
            video_height: Some(2160),
            video_profile: Some("high".into()),
            video_codec_tag: None,
            hdr_format: None,
            audio_tracks_json: "[{\"index\":1,\"codec\":\"aac\"}]".into(),
            subtitle_tracks_json: "[]".into(),
        }
    }

    fn queue(&self, jobs: Vec<Job>) {
        let q = QueueFile {
            version: 1,
            generated_at: 0,
            jobs,
        };
        std::fs::write(
            self.store.root().join(QUEUE_FILE_NAME),
            serde_json::to_vec(&q).unwrap(),
        )
        .unwrap();
    }

    fn worker(&self) -> Worker {
        self.worker_with(|_| {})
    }

    fn worker_with(&self, tweak: impl FnOnce(&mut WorkerConfig)) -> Worker {
        let mut cfg = WorkerConfig {
            window: Window::parse("01:00-06:00"),
            max_load: 2.0,
            max_titles_per_night: 6,
            poll: Duration::from_millis(20),
            idle_poll: Duration::from_millis(20),
            resume_quiet: Duration::ZERO,
            max_pause: Duration::from_secs(30),
            ..WorkerConfig::default()
        };
        tweak(&mut cfg);
        Worker::with_env(
            self.sessions.clone(),
            self.store.clone(),
            cfg,
            self.env.clone(),
        )
    }

    fn state(&self) -> AppState {
        AppState {
            sessions: self.sessions.clone(),
            principal_mode: PrincipalMode::Off,
            internal_principal_secret: None,
            langid: LangId::default(),
            subtext: crate::subtext::Subtext::new("ffmpeg", f64::INFINITY),
            subtitle_tools: Default::default(),
        }
    }

    fn tmp_is_empty(&self) -> bool {
        std::fs::read_dir(self.store.root().join("tmp"))
            .unwrap()
            .next()
            .is_none()
    }

    async fn worker_pid(&self) -> i32 {
        let path = self.tmp.path().join("worker.pid");
        for _ in 0..1000 {
            if let Ok(s) = std::fs::read_to_string(&path)
                && let Ok(pid) = s.trim().parse::<i32>()
            {
                return pid;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("worker stub never wrote its pid");
    }
}

/// The caps the web SPA's grant sends in these tests.
fn web_caps() -> ClientCaps {
    ClientCaps {
        containers: vec!["mp4".into()],
        video_codecs: vec!["h264".into()],
        max_height: Some(1080),
        ..ClientCaps::default()
    }
}

fn caps_json() -> Value {
    json!({ "containers": ["mp4"], "video_codecs": ["h264"], "max_height": 1080, "hdr": false })
}

fn job(file: &GrantFile, priority: i64) -> Job {
    Job {
        file_id: file.id.unwrap_or(0),
        media_kind: "movie".into(),
        priority,
        file: file.clone(),
        profile: CapsProfile::from_request(&web_caps(), false),
    }
}

fn process_alive(pid: i32) -> bool {
    unsafe { libc::kill(pid, 0) == 0 }
}

/// `T` (stopped) / `S` / `R` … from `/proc/<pid>/stat`.
#[cfg(target_os = "linux")]
fn process_state(pid: i32) -> Option<char> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    stat.rsplit_once(')')?.1.trim_start().chars().next()
}

async fn wait_for(mut cond: impl FnMut() -> bool, what: &str) {
    for _ in 0..1000 {
        if cond() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for {what}");
}

// ── worker ────────────────────────────────────────────────────────────────

#[tokio::test]
async fn worker_encodes_a_queued_title_into_the_store_once() {
    let fx = Fx::gpu();
    let file = fx.source("a.mkv");
    fx.queue(vec![job(&file, 5)]);
    let mut w = fx.worker();

    let tick = w.tick().await;
    let Tick::Encoded { entry } = tick else {
        panic!("expected an encode, got {tick:?}");
    };
    assert_eq!(fx.store.stats().entries, 1);
    assert!(fx.tmp_is_empty());
    let dir = fx.store.root().join("entries").join(&entry);
    assert!(dir.join("index.m3u8").exists() && dir.join("seg_00004.ts").exists());
    // The re-encode's trick-play thumbnails were produced with it.
    assert!(dir.join("thumb_00000.ts").exists());
    let meta: super::store::Meta =
        serde_json::from_slice(&std::fs::read(dir.join("meta.json")).unwrap()).unwrap();
    assert!(meta.has_thumbs);
    assert_eq!(meta.file_id, Some(11));
    assert_eq!(meta.priority, 5);
    assert_eq!(meta.segments, 5);
    assert_eq!(meta.plan["kind"], "transcode");
    assert_eq!(
        meta.profile_key.as_deref(),
        Some(job(&file, 0).profile.key().as_str())
    );
    assert_eq!(fx.main_spawns(), 1);

    // Already stored: nothing more to do, and nothing is spawned.
    assert_eq!(w.tick().await, Tick::NoWork);
    assert_eq!(fx.main_spawns(), 1);
    // The worker never holds a transcode slot.
    assert_eq!(fx.sessions.limiter().active(), (0, 0));
}

#[tokio::test]
async fn worker_runs_the_exact_argv_a_live_session_would() {
    // The stub logs only its last argument, so compare through the key: the
    // entry the worker stores must be found under the key computed from a
    // grant's own plan and argv (this is what the Play lookup does).
    let fx = Fx::gpu();
    let file = fx.source("a.mkv");
    fx.queue(vec![job(&file, 0)]);
    assert!(matches!(fx.worker().tick().await, Tick::Encoded { .. }));

    let resolved = crate::routes::resolve_plan(
        &fx.sessions,
        file.clone(),
        &web_caps(),
        false,
        "movie",
        7,
        None,
    )
    .await
    .ok()
    .unwrap();
    let spec = LiveSpec {
        plan: &resolved.plan,
        input: &file.path,
        source_codec: resolved.source_codec.as_deref(),
        source_profile: resolved.source_profile.as_deref(),
        source_odd_size: resolved.source_odd_size,
        source_avg_kbps: resolved.source_avg_kbps,
        client_max_kbps: resolved.client_max_kbps,
        media_kind: "movie",
    };
    let key = fx.sessions.preencode_key(&spec).await.unwrap();
    assert!(fx.store.contains(&key));
    // And the argv is a real VOD encode: from the start, unpaced, with ENDLIST.
    let argv = fx.sessions.live_argv(&spec, "/out");
    assert!(
        !argv
            .iter()
            .any(|a| a == "-re" || a == "-ss" || a.contains("omit_endlist"))
    );
    assert_eq!(argv.last().unwrap(), "/out/index.m3u8");
    // A different client (bitrate cap) is a different key.
    let capped = LiveSpec {
        client_max_kbps: Some(4000),
        ..spec
    };
    assert!(
        !fx.store
            .contains(&fx.sessions.preencode_key(&capped).await.unwrap())
    );
}

#[tokio::test]
async fn worker_only_runs_inside_the_window() {
    let fx = Fx::gpu();
    fx.queue(vec![job(&fx.source("a.mkv"), 0)]);
    let mut w = fx.worker();

    for outside in [0, 59, 6 * 60, 6 * 60 + 1, OUTSIDE, 23 * 60 + 59] {
        fx.env.set_minute(outside);
        assert_eq!(w.tick().await, Tick::OutsideWindow, "minute {outside}");
    }
    // Inside, but too close to the end to start a title (15 min guard).
    for closing in [5 * 60 + 46, 5 * 60 + 59] {
        fx.env.set_minute(closing);
        assert_eq!(w.tick().await, Tick::WindowClosing, "minute {closing}");
    }
    assert_eq!(fx.main_spawns(), 0, "nothing spawned outside / at the edge");

    // The first minute of the window is in.
    fx.env.set_minute(60);
    assert!(matches!(w.tick().await, Tick::Encoded { .. }));
    assert_eq!(fx.main_spawns(), 1);

    // No window configured: the worker never encodes.
    let mut off = fx.worker_with(|c| c.window = None);
    fx.queue(vec![job(&fx.source("b.mkv"), 0)]);
    assert_eq!(off.tick().await, Tick::Disabled);
    assert_eq!(fx.main_spawns(), 1);
}

#[tokio::test]
async fn window_end_aborts_and_discards_the_running_encode() {
    let fx = Fx::gpu();
    fx.queue(vec![job(&fx.source("a.mkv"), 0)]);
    fx.set_mode("hang");
    let mut w = fx.worker();
    let task = tokio::spawn(async move {
        let tick = w.tick().await;
        (w, tick)
    });
    let pid = fx.worker_pid().await;
    assert!(process_alive(pid));
    assert!(!fx.tmp_is_empty(), "the encode is in flight under tmp/");
    assert_eq!(fx.store.stats().entries, 0, "and invisible to lookups");

    // The clock leaves the window: hard stop.
    fx.env.set_minute(6 * 60);
    let (mut w, tick) = task.await.unwrap();
    assert!(matches!(tick, Tick::WindowClosed { .. }), "{tick:?}");
    wait_for(|| !process_alive(pid), "the encoder to die").await;
    assert_eq!(fx.store.stats().entries, 0);
    assert!(fx.tmp_is_empty(), "partial output discarded");

    // Not a failure: the next night it is simply encoded.
    assert_eq!(w.tick().await, Tick::OutsideWindow);
    fx.env.set_minute(INSIDE);
    fx.set_mode("ok");
    assert!(matches!(w.tick().await, Tick::Encoded { .. }));
}

#[tokio::test]
async fn worker_does_not_start_while_someone_is_watching_or_the_box_is_loaded() {
    let fx = Fx::gpu();
    fx.queue(vec![job(&fx.source("a.mkv"), 0)]);
    let mut w = fx.worker();

    // A live transcode holds a slot.
    let live = fx.sessions.limiter().try_acquire(false).unwrap();
    assert!(matches!(w.tick().await, Tick::Busy(_)));
    drop(live);

    // The 1-minute load average is above the threshold (2.0).
    fx.env.set_load(Some(2.5));
    assert!(matches!(w.tick().await, Tick::Busy(_)));
    // Unknown load is treated as loaded.
    fx.env.set_load(None);
    assert!(matches!(w.tick().await, Tick::Busy(_)));
    assert_eq!(fx.main_spawns(), 0);

    fx.env.set_load(Some(1.9));
    assert!(matches!(w.tick().await, Tick::Encoded { .. }));
}

#[tokio::test]
async fn a_gpu_encode_is_aborted_and_requeued_when_a_live_session_starts() {
    let fx = Fx::gpu();
    fx.queue(vec![job(&fx.source("a.mkv"), 0)]);
    fx.set_mode("hang");
    let mut w = fx.worker();
    let task = tokio::spawn(async move {
        let tick = w.tick().await;
        (w, tick)
    });
    let pid = fx.worker_pid().await;

    // A member presses Play on something else: the slot is free for them (the
    // worker holds none)…
    let live = fx.sessions.limiter().try_acquire(false).unwrap();
    // …and the worker gets out of the way by killing its encode.
    let (mut w, tick) = task.await.unwrap();
    assert!(matches!(tick, Tick::Yielded { .. }), "{tick:?}");
    wait_for(|| !process_alive(pid), "the encoder to die").await;
    assert_eq!(fx.store.stats().entries, 0);
    assert!(fx.tmp_is_empty());

    // It does not come straight back, even once the viewer is gone…
    drop(live);
    assert_eq!(w.tick().await, Tick::CoolingDown);
    assert_eq!(fx.main_spawns(), 1);
    // …but after the cool-down the title is encoded (requeued, not failed).
    fx.env.advance(5 * 60 + 1);
    fx.set_mode("ok");
    assert!(matches!(w.tick().await, Tick::Encoded { .. }));
}

#[tokio::test]
async fn a_software_encode_pauses_for_a_live_session_and_resumes() {
    let fx = Fx::cpu();
    fx.queue(vec![job(&fx.source("a.mkv"), 0)]);
    fx.set_mode("hang");
    let mut w = fx.worker();
    let task = tokio::spawn(async move {
        let tick = w.tick().await;
        (w, tick)
    });
    let pid = fx.worker_pid().await;

    let live = fx.sessions.limiter().try_acquire(true).unwrap();
    #[cfg(target_os = "linux")]
    wait_for(|| process_state(pid) == Some('T'), "SIGSTOP").await;
    // Paused, not killed: the work so far is kept.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(process_alive(pid));
    assert!(!task.is_finished());
    assert!(!fx.tmp_is_empty());

    // The viewer leaves: the encode continues.
    drop(live);
    #[cfg(target_os = "linux")]
    wait_for(|| process_state(pid).is_some_and(|s| s != 'T'), "SIGCONT").await;
    assert!(process_alive(pid));

    // Load does the same as a session (and a long pause becomes an abort).
    fx.env.set_load(Some(9.0));
    #[cfg(target_os = "linux")]
    wait_for(|| process_state(pid) == Some('T'), "SIGSTOP on load").await;
    fx.env.set_minute(6 * 60); // let the test end: window closes
    let (_w, tick) = task.await.unwrap();
    assert!(matches!(tick, Tick::WindowClosed { .. }), "{tick:?}");
    wait_for(|| !process_alive(pid), "the paused encoder to be killed").await;
    assert!(fx.tmp_is_empty());
}

#[tokio::test]
async fn a_paused_encode_completes_after_resuming() {
    let fx = Fx::cpu();
    fx.queue(vec![job(&fx.source("a.mkv"), 0)]);
    fx.set_mode("slow");
    let mut w = fx.worker();
    let live = fx.sessions.limiter().try_acquire(false).unwrap();
    drop(live);
    let task = tokio::spawn(async move { w.tick().await });
    let pid = fx.worker_pid().await;
    let live = fx.sessions.limiter().try_acquire(false).unwrap();
    #[cfg(target_os = "linux")]
    wait_for(
        || process_state(pid) == Some('T') || !process_alive(pid),
        "SIGSTOP",
    )
    .await;
    let _ = pid;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        fx.store.stats().entries,
        0,
        "nothing is stored while paused"
    );
    drop(live);
    let tick = task.await.unwrap();
    assert!(matches!(tick, Tick::Encoded { .. }), "{tick:?}");
    assert_eq!(fx.store.stats().entries, 1);
}

#[tokio::test]
async fn a_pause_that_lasts_too_long_becomes_an_abort() {
    let fx = Fx::cpu();
    fx.queue(vec![job(&fx.source("a.mkv"), 0)]);
    fx.set_mode("hang");
    let mut w = fx.worker_with(|c| c.max_pause = Duration::from_millis(150));
    let task = tokio::spawn(async move { w.tick().await });
    let pid = fx.worker_pid().await;
    let _live = fx.sessions.limiter().try_acquire(false).unwrap();
    let tick = task.await.unwrap();
    assert!(matches!(tick, Tick::Yielded { .. }), "{tick:?}");
    wait_for(|| !process_alive(pid), "the encoder to die").await;
    assert!(fx.tmp_is_empty());
}

#[tokio::test]
async fn failures_back_off_and_never_loop_hot() {
    let fx = Fx::gpu();
    fx.queue(vec![job(&fx.source("a.mkv"), 0)]);
    fx.set_mode("fail");
    let mut w = fx.worker();

    let tick = w.tick().await;
    let Tick::Failed { reason, .. } = &tick else {
        panic!("expected a failure, got {tick:?}");
    };
    assert!(
        reason.contains("boom"),
        "ffmpeg's stderr is in the reason: {reason}"
    );
    assert_eq!(fx.main_spawns(), 1);
    assert!(fx.tmp_is_empty());

    // Hammering the worker spawns nothing: global cool-down first…
    for _ in 0..20 {
        assert_eq!(w.tick().await, Tick::CoolingDown);
    }
    // …then the title's own backoff (30 min) keeps it out.
    fx.env.advance(5 * 60 + 1);
    for _ in 0..20 {
        assert_eq!(w.tick().await, Tick::NoWork);
    }
    assert_eq!(fx.main_spawns(), 1);

    // After the backoff it is tried once more, and the delay doubles.
    fx.env.advance(30 * 60);
    assert!(matches!(w.tick().await, Tick::Failed { .. }));
    assert_eq!(fx.main_spawns(), 2);
    fx.env.advance(31 * 60);
    assert_eq!(w.tick().await, Tick::NoWork, "second backoff is 60 min");
    assert_eq!(fx.main_spawns(), 2);
    fx.env.advance(30 * 60);
    // Fixed now: it succeeds and the failure record is cleared.
    fx.set_mode("ok");
    assert!(matches!(w.tick().await, Tick::Encoded { .. }));
    assert_eq!(fx.main_spawns(), 3);
}

#[tokio::test]
async fn an_encode_that_exits_cleanly_but_incomplete_is_not_stored() {
    let fx = Fx::gpu();
    fx.queue(vec![job(&fx.source("a.mkv"), 0)]);
    fx.set_mode("partial");
    let tick = fx.worker().tick().await;
    assert!(matches!(tick, Tick::Failed { .. }), "{tick:?}");
    assert_eq!(fx.store.stats().entries, 0);
    assert!(fx.tmp_is_empty());
    assert!(
        std::fs::read_dir(fx.store.root().join("entries"))
            .unwrap()
            .next()
            .is_none()
    );
}

#[tokio::test]
async fn a_title_cut_short_is_not_stored() {
    // The stub's finished playlist is 10 s long and its exit is clean.
    let fx = Fx::gpu();
    let mut file = fx.source("a.mkv");
    file.duration_secs = Some(3600);
    fx.queue(vec![job(&file, 0)]);
    let tick = fx.worker().tick().await;
    assert!(matches!(tick, Tick::Failed { .. }), "{tick:?}");
    assert_eq!(fx.store.stats().entries, 0);
    assert!(fx.tmp_is_empty());
}

#[tokio::test]
async fn an_encode_stops_at_the_disk_limit_and_when_the_disk_runs_low() {
    const GB: u64 = 1 << 30;
    for low_disk in [false, true] {
        let fx = Fx::gpu();
        fx.queue(vec![job(&fx.source("a.mkv"), 0)]);
        fx.set_mode("hang");
        let mut w = fx.worker_with(|c| c.size_check = Duration::from_millis(20));
        let task = tokio::spawn(async move { w.tick().await });
        let pid = fx.worker_pid().await;
        if low_disk {
            // Somebody's film is filling the disk: 20 GB of 200 must stay free.
            fx.store
                .set_space_probe(Arc::new(|_| Some((19 * GB, 200 * GB))));
        } else {
            // The store may hold 1 GB. Sparse, so nothing is really written.
            let tmp = fx.store.root().join("tmp");
            let dir = std::fs::read_dir(tmp).unwrap().next().unwrap().unwrap();
            let big = std::fs::File::create(dir.path().join("seg_00001.ts")).unwrap();
            big.set_len(2 * GB).unwrap();
        }
        let tick = tokio::time::timeout(Duration::from_secs(20), task)
            .await
            .expect("the encode is stopped")
            .unwrap();
        assert!(matches!(tick, Tick::Failed { .. }), "{low_disk}: {tick:?}");
        wait_for(|| !process_alive(pid), "the encoder to die").await;
        assert!(fx.tmp_is_empty(), "{low_disk}: the partial output is gone");
        // And nothing is started while there is no room.
        if low_disk {
            assert_eq!(fx.worker().tick().await, Tick::NoWork);
            assert_eq!(fx.main_spawns(), 1);
        }
    }
}

/// Films are played from the disk the encode reads, by viewers this service
/// does not see. Counted by /proc, so only on Linux.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn an_encode_is_held_to_its_read_rate() {
    let fx = Fx::gpu();
    fx.queue(vec![job(&fx.source("a.mkv"), 0)]);
    fx.set_mode("greedy");
    let mut w = fx.worker();
    let task = tokio::spawn(async move { w.tick().await });
    let pid = fx.worker_pid().await;
    wait_for(|| process_state(pid) == Some('T'), "the brake").await;
    // A viewer still gets the machine: a stopped GPU encode is killed.
    let _live = fx.sessions.limiter().try_acquire(false).unwrap();
    let tick = task.await.unwrap();
    assert!(matches!(tick, Tick::Yielded { .. }), "{tick:?}");
    wait_for(|| !process_alive(pid), "the encoder to die").await;
}

#[tokio::test]
async fn titles_per_night_are_capped_in_priority_order() {
    let fx = Fx::gpu();
    let (low, high, mid) = (
        fx.source("low.mkv"),
        fx.source("high.mkv"),
        fx.source("mid.mkv"),
    );
    fx.queue(vec![job(&low, 1), job(&high, 9), job(&mid, 5)]);
    let mut w = fx.worker_with(|c| c.max_titles_per_night = 2);

    let key_of = |file: &GrantFile| {
        let sessions = fx.sessions.clone();
        let file = file.clone();
        async move {
            let r = crate::routes::resolve_plan(
                &sessions,
                file.clone(),
                &web_caps(),
                false,
                "movie",
                0,
                None,
            )
            .await
            .ok()
            .unwrap();
            sessions
                .preencode_key(&LiveSpec {
                    plan: &r.plan,
                    input: &file.path,
                    source_codec: r.source_codec.as_deref(),
                    source_profile: r.source_profile.as_deref(),
                    source_odd_size: r.source_odd_size,
                    source_avg_kbps: r.source_avg_kbps,
                    client_max_kbps: r.client_max_kbps,
                    media_kind: "movie",
                })
                .await
                .unwrap()
        }
    };

    assert!(matches!(w.tick().await, Tick::Encoded { .. }));
    assert!(
        fx.store.contains(&key_of(&high).await),
        "highest priority first"
    );
    assert!(matches!(w.tick().await, Tick::Encoded { .. }));
    assert!(fx.store.contains(&key_of(&mid).await));
    // The night's budget is spent.
    assert_eq!(w.tick().await, Tick::NightlyCapReached);
    assert_eq!(w.tick().await, Tick::NightlyCapReached);
    assert!(!fx.store.contains(&key_of(&low).await));
    assert_eq!(fx.main_spawns(), 2);

    // The next night gets a fresh budget.
    fx.env.set_minute(OUTSIDE);
    assert_eq!(w.tick().await, Tick::OutsideWindow);
    fx.env.set_minute(INSIDE);
    assert!(matches!(w.tick().await, Tick::Encoded { .. }));
    assert!(fx.store.contains(&key_of(&low).await));
    // Queue priorities reached the store (eviction order).
    assert_eq!(fx.store.meta(&key_of(&high).await).unwrap().priority, 9);
    assert_eq!(fx.store.meta(&key_of(&low).await).unwrap().priority, 1);
}

#[tokio::test]
async fn unusable_queue_entries_are_skipped_not_fatal() {
    let fx = Fx::gpu();
    let good = fx.source("good.mkv");
    // Direct play for this profile: nothing to encode.
    let mut direct = fx.source("direct.mp4");
    direct.container = Some("mp4".into());
    direct.video_height = Some(1080);
    // Source file missing on disk.
    let mut missing = fx.source("missing.mkv");
    std::fs::remove_file(&missing.path).unwrap();
    missing.id = Some(3);
    // A live kind is never pre-encoded.
    let mut live = job(&fx.source("live.mkv"), 50);
    live.media_kind = "live".into();
    fx.queue(vec![
        job(&direct, 99),
        job(&missing, 98),
        live,
        job(&good, 1),
    ]);
    let mut w = fx.worker();
    assert!(matches!(w.tick().await, Tick::Encoded { .. }));
    assert_eq!(fx.store.stats().entries, 1);
    assert_eq!(w.tick().await, Tick::NoWork);
    assert_eq!(fx.main_spawns(), 1);

    // Garbage and unknown versions are ignored.
    std::fs::write(fx.store.root().join(QUEUE_FILE_NAME), b"{not json").unwrap();
    assert_eq!(w.tick().await, Tick::NoWork);
    std::fs::write(
        fx.store.root().join(QUEUE_FILE_NAME),
        br#"{"version":2,"jobs":[]}"#,
    )
    .unwrap();
    assert_eq!(w.tick().await, Tick::NoWork);
    std::fs::remove_file(fx.store.root().join(QUEUE_FILE_NAME)).unwrap();
    assert_eq!(w.tick().await, Tick::NoWork);
}

// ── routes ────────────────────────────────────────────────────────────────

fn grant_body(file: &GrantFile, caps: Value, start_secs: u64) -> String {
    json!({
        "file": file,
        "caps": caps,
        "media_kind": "movie",
        "media_id": 7,
        "sub": "plex:42",
        "start_secs": start_secs,
    })
    .to_string()
}

async fn post(app: &Router, uri: &str, body: String) -> (StatusCode, Value) {
    let resp = app
        .clone()
        .oneshot(
            HttpRequest::builder()
                .method("POST")
                .uri(uri)
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn get_ua(app: &Router, uri: &str, ua: Option<&str>) -> (StatusCode, String) {
    let mut req = HttpRequest::builder().uri(uri);
    if let Some(ua) = ua {
        req = req.header("user-agent", ua);
    }
    let resp = app
        .clone()
        .oneshot(req.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

async fn get(app: &Router, uri: &str) -> (StatusCode, String) {
    get_ua(app, uri, None).await
}

const APPLE_UA: &str = "AppleCoreMedia/1.0.0.21K79 (Apple TV; U; CPU OS 17_1 like Mac OS X)";

/// Encode `file` for the web profile through the worker, as it would overnight.
async fn pre_encode(fx: &Fx, file: &GrantFile) -> String {
    fx.queue(vec![job(file, 1)]);
    match fx.worker().tick().await {
        Tick::Encoded { entry } => entry,
        other => panic!("pre-encode failed: {other:?}"),
    }
}

#[tokio::test]
async fn a_hit_is_served_with_no_ffmpeg_and_no_permit_even_when_the_cap_is_exhausted() {
    // ONE transcode slot in the whole house.
    let fx = Fx::new(
        HwEncoder::VideoToolbox,
        Caps {
            max_total: 1,
            max_cpu: 1,
        },
    );
    let file = fx.source("a.mkv");
    let entry = pre_encode(&fx, &file).await;
    let entry_dir = fx.store.root().join("entries").join(&entry);
    let spawned_before = fx.spawns().len();

    // …and it is taken.
    let _the_only_slot = fx.sessions.limiter().try_acquire(false).unwrap();
    let app = router(fx.state());

    let (status, v) = post(
        &app,
        "/api/transcode/grant",
        grant_body(&file, caps_json(), 0),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["transcode"], true);
    assert_eq!(v["preencoded"], true);
    let sid = v["sessionId"].as_str().unwrap().to_string();
    assert!(
        sid.starts_with("tx:movie:7:"),
        "same session id shape: {sid}"
    );
    let manifest_url = v["manifestUrl"].as_str().unwrap().to_string();
    assert_eq!(
        manifest_url,
        format!("/api/transcode/session/{sid}/index.m3u8")
    );
    assert_eq!(
        v["heartbeatUrl"],
        format!("/api/transcode/session/{sid}/heartbeat")
    );

    // No permit: the counters still show only the slot we took ourselves.
    assert_eq!(fx.sessions.limiter().active(), (1, 0));
    // The playlist is complete at once: every segment and ENDLIST.
    let (status, m3u8) = get(&app, &manifest_url).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(m3u8.matches("#EXTINF").count(), 5);
    assert!(m3u8.trim_end().ends_with("#EXT-X-ENDLIST"));
    assert_eq!(
        m3u8,
        std::fs::read_to_string(entry_dir.join("index.m3u8")).unwrap(),
        "the web client gets ffmpeg's own finished playlist"
    );
    // Any segment — the last one too, i.e. any seek — is a file read.
    for i in [0, 4] {
        let (status, body) = get(
            &app,
            &format!("/api/transcode/session/{sid}/seg_0000{i}.ts"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, format!("preseg{i}"));
    }
    // Scrub thumbnails come from the entry's samples (the JPEG conversion is
    // the same on-demand one a live session does, into the SESSION's dir).
    let (status, jpg) = get(
        &app,
        &format!("/api/transcode/session/{sid}/thumb_00000.jpg"),
    )
    .await;
    assert_eq!((status, jpg.as_str()), (StatusCode::OK, "JPEG"));
    assert!(
        !entry_dir.join("thumb_00000.jpg").exists(),
        "a session never writes into the entry"
    );
    // Nothing else was spawned: no encoder, no thumbnail or subtitle pass.
    let spawned: Vec<String> = fx.spawns()[spawned_before..].to_vec();
    assert_eq!(spawned.len(), 1, "{spawned:?}");
    assert!(spawned[0].contains(".jpg."), "{spawned:?}");
    // Heartbeat, seek and the inventory work as for any session.
    let (status, _) = post(
        &app,
        &format!("/api/transcode/session/{sid}/heartbeat"),
        String::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, v) = post(
        &app,
        &format!("/api/transcode/session/{sid}/seek?to=4"),
        String::new(),
    )
    .await;
    assert_eq!((status, v["ok"].as_bool()), (StatusCode::OK, Some(true)));
    let (_, sessions) = get(&app, "/api/transcode/sessions").await;
    let sessions: Value = serde_json::from_str(&sessions).unwrap();
    assert_eq!(sessions["sessions"][0]["preencoded"], true);
    assert_eq!(sessions["active"], 1, "only the held slot counts as active");

    // Telemetry: counted as a pre-encoded play, first segment timed.
    let (_, health) = get(&app, "/health").await;
    let health: Value = serde_json::from_str(&health).unwrap();
    assert_eq!(health["preencode"]["plays"]["preencoded"], 1);
    assert_eq!(health["preencode"]["plays"]["live"], 0);
    assert_eq!(
        health["preencode"]["plays"]["first_segment_preencoded"]["count"],
        1
    );
    assert_eq!(health["preencode"]["store"]["entries"], 1);
    assert_eq!(health["preencode"]["store"]["leased"], 1);

    // Stop: the session's scratch dir goes, the entry stays, the lease ends.
    let (status, _) = post(
        &app,
        &format!("/api/transcode/session/{sid}/stop"),
        String::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(fx.sessions.is_empty().await);
    assert!(entry_dir.join("seg_00000.ts").exists() && entry_dir.join("meta.json").exists());
    assert_eq!(fx.store.stats().leased, 0);
    let (status, _) = get(&app, &manifest_url).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn idle_reaping_a_preencoded_session_never_touches_the_store() {
    let fx = Fx::gpu();
    let file = fx.source("a.mkv");
    let entry = pre_encode(&fx, &file).await;
    let entry_dir = fx.store.root().join("entries").join(&entry);
    let before: Vec<_> = {
        let mut v: Vec<String> = std::fs::read_dir(&entry_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            // (the store itself rewrites meta.json when it records the play)
            .filter(|n| !n.starts_with("meta.json"))
            .collect();
        v.sort();
        v
    };
    let app = router(fx.state());
    let (_, v) = post(
        &app,
        "/api/transcode/grant",
        grant_body(&file, caps_json(), 0),
    )
    .await;
    assert_eq!(v["preencoded"], true);
    let sid = v["sessionId"].as_str().unwrap().to_string();
    assert_eq!(fx.store.stats().leased, 1);

    // No heartbeat for longer than the idle timeout.
    fx.sessions.age_for_test(&sid, 31).await;
    assert_eq!(fx.sessions.sweep_idle().await, vec![sid.clone()]);
    assert!(fx.sessions.is_empty().await);

    let mut after: Vec<String> = std::fs::read_dir(&entry_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        // (the store itself rewrites meta.json when it records the play)
        .filter(|n| !n.starts_with("meta.json"))
        .collect();
    after.sort();
    assert_eq!(before, after, "the entry is intact");
    assert_eq!(fx.store.stats().leased, 0, "and evictable again");
    // The next play is a hit again.
    let (_, v) = post(
        &app,
        "/api/transcode/grant",
        grant_body(&file, caps_json(), 0),
    )
    .await;
    assert_eq!(v["preencoded"], true);
}

#[tokio::test]
async fn a_stop_from_one_of_two_devices_keeps_a_preencoded_session_for_the_other() {
    // Identical grants share a pre-encoded session like a live one, so one
    // device's stop must not take its scratch dir and lease from the other.
    let fx = Fx::gpu();
    let file = fx.source("a.mkv");
    pre_encode(&fx, &file).await;
    let app = router(fx.state());
    let grant = || {
        post(
            &app,
            "/api/transcode/grant",
            grant_body(&file, caps_json(), 0),
        )
    };
    let (_, tv) = grant().await;
    let (_, phone) = grant().await;
    assert_eq!(tv["preencoded"], true);
    assert_eq!(phone["sessionId"], tv["sessionId"]);
    let base = format!(
        "/api/transcode/session/{}",
        tv["sessionId"].as_str().unwrap()
    );

    let (status, _) = post(&app, &format!("{base}/stop"), String::new()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(fx.sessions.len().await, 1, "the other device still plays");
    assert_eq!(fx.store.stats().leased, 1, "so the entry stays leased");
    let (status, _) = get(&app, &format!("{base}/seg_00000.ts")).await;
    assert_eq!(status, StatusCode::OK);

    let (status, _) = post(&app, &format!("{base}/stop"), String::new()).await;
    assert_eq!(status, StatusCode::OK);
    assert!(fx.sessions.is_empty().await);
    assert_eq!(fx.store.stats().leased, 0, "the last stop ends the lease");
}

#[tokio::test]
async fn a_miss_falls_through_to_exactly_the_live_path() {
    let fx = Fx::new(
        HwEncoder::VideoToolbox,
        Caps {
            max_total: 1,
            max_cpu: 1,
        },
    );
    let file = fx.source("a.mkv");
    pre_encode(&fx, &file).await;
    let app = router(fx.state());
    let main_before = fx.main_spawns();

    // Same title, but this client caps the bitrate: another argv, another key.
    let mut capped = caps_json();
    capped["max_bitrate"] = json!(4_000_000);
    let (status, v) = post(
        &app,
        "/api/transcode/grant",
        grant_body(&file, capped.clone(), 0),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["preencoded"], false);
    let sid = v["sessionId"].as_str().unwrap().to_string();
    // A real session: ffmpeg spawned, the slot taken.
    wait_for(|| fx.main_spawns() == main_before + 1, "the live ffmpeg").await;
    assert_eq!(fx.sessions.limiter().active().0, 1);
    let (_, sessions) = get(&app, "/api/transcode/sessions").await;
    let sessions: Value = serde_json::from_str(&sessions).unwrap();
    assert_eq!(sessions["sessions"][0]["preencoded"], false);

    // With the only slot busy, a miss for another title is refused as today…
    let mut other = fx.source("b.mkv");
    other.id = Some(12);
    let body = json!({
        "file": other, "caps": caps_json(), "media_kind": "movie", "media_id": 8,
        "sub": "plex:42", "start_secs": 0,
    })
    .to_string();
    let (status, v) = post(&app, "/api/transcode/grant", body).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(v["error"], "transcoder_busy");
    // …while the pre-encoded title still plays for a third viewer.
    let body = json!({
        "file": file, "caps": caps_json(), "media_kind": "movie", "media_id": 7,
        "sub": "plex:43", "start_secs": 0,
    })
    .to_string();
    let (status, v) = post(&app, "/api/transcode/grant", body).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["preencoded"], true);

    let (_, health) = get(&app, "/health").await;
    let health: Value = serde_json::from_str(&health).unwrap();
    assert_eq!(health["preencode"]["plays"]["live"], 1);
    assert_eq!(health["preencode"]["plays"]["preencoded"], 1);
    assert_eq!(health["preencode"]["plays"]["transcoder_busy"], 1);
    fx.sessions.stop(&sid).await;
}

#[tokio::test]
async fn a_play_through_a_room_profile_is_never_served_from_the_store() {
    let mut fx = Fx::gpu();
    let probe = FirProbe::known(FirGain::new(1.0).unwrap());
    fx.sessions = fx.sessions.clone().with_fir_probe(probe);
    let mut file = fx.source("a.mkv");
    file.audio_tracks_json = r#"[{"index":1,"codec":"aac","channels":2}]"#.into();
    let room = RoomWire {
        layout: Layout::Stereo,
        taps: 1,
        latency_samples: 0,
        pairs: vec![[0, 0], [1, 1]],
        filters: "AACAPwAAgD8=".into(), // 1.0, 1.0
    };
    pre_encode(&fx, &file).await;

    // Even an entry under the corrected session's own key stays unused.
    let resolved = crate::routes::resolve_plan(
        &fx.sessions,
        file.clone(),
        &web_caps(),
        false,
        "movie",
        7,
        Some(room.clone()),
    )
    .await
    .ok()
    .unwrap();
    assert!(resolved.plan.plays_corrected());
    let key = fx
        .sessions
        .preencode_key(&LiveSpec {
            plan: &resolved.plan,
            input: &file.path,
            source_codec: resolved.source_codec.as_deref(),
            source_profile: resolved.source_profile.as_deref(),
            source_odd_size: resolved.source_odd_size,
            source_avg_kbps: resolved.source_avg_kbps,
            client_max_kbps: resolved.client_max_kbps,
            media_kind: "movie",
        })
        .await
        .unwrap();
    super::store::testutil::insert(&fx.store, &key, 10, 1).unwrap();
    assert!(fx.store.contains(&key));

    let app = router(fx.state());
    let plain = grant_body(&file, caps_json(), 0);
    let mut corrected: Value = serde_json::from_str(&plain).unwrap();
    corrected["room"] = json!(room);
    let (_, v) = post(&app, "/api/transcode/grant", corrected.to_string()).await;
    assert_eq!(v["roomCorrected"], true, "{v}");
    assert_eq!(v["preencoded"], false, "{v}");
    fx.sessions.stop(v["sessionId"].as_str().unwrap()).await;
    // Nor does the play ask for its title to be encoded.
    assert!(!fx.store.root().join(PLAY_LOG_FILE_NAME).exists());

    // The same request without the profile is the hit it always was.
    let (_, v) = post(&app, "/api/transcode/grant", plain).await;
    assert_eq!(v["preencoded"], true, "{v}");
}

#[tokio::test]
async fn a_changed_source_file_is_a_miss() {
    let fx = Fx::gpu();
    let file = fx.source("a.mkv");
    pre_encode(&fx, &file).await;
    let app = router(fx.state());
    // The file is replaced (a re-grab): same path, other bytes.
    std::fs::write(
        &file.path,
        b"a completely different release of the same title",
    )
    .unwrap();
    let (status, v) = post(
        &app,
        "/api/transcode/grant",
        grant_body(&file, caps_json(), 0),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["preencoded"], false);
    fx.sessions.stop(v["sessionId"].as_str().unwrap()).await;
}

#[tokio::test]
async fn with_the_feature_off_nothing_changes() {
    let fx = Fx::gpu();
    let file = fx.source("a.mkv");
    // A manager with no store at all, over the same stub.
    let sessions = SessionManager::new(
        Limiter::new(Caps::default()),
        fx.tmp
            .path()
            .join("ffmpeg_stub.sh")
            .to_string_lossy()
            .into_owned(),
        fx.tmp.path().join("sessions-off"),
        HwEncoder::VideoToolbox,
    );
    let app = router(AppState {
        sessions: sessions.clone(),
        principal_mode: PrincipalMode::Off,
        internal_principal_secret: None,
        langid: LangId::default(),
        subtext: crate::subtext::Subtext::new("ffmpeg", f64::INFINITY),
        subtitle_tools: Default::default(),
    });
    let (status, v) = post(
        &app,
        "/api/transcode/grant",
        grant_body(&file, caps_json(), 0),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["preencoded"], false);
    assert_eq!(sessions.limiter().active().0, 1);
    let (_, health) = get(&app, "/health").await;
    let health: Value = serde_json::from_str(&health).unwrap();
    assert!(
        health.get("preencode").is_none(),
        "no pre-encode surface when off"
    );
    assert!(
        !fx.store.root().join(PLAY_LOG_FILE_NAME).exists(),
        "no play log when off"
    );
    sessions.stop(v["sessionId"].as_str().unwrap()).await;
}

#[tokio::test]
async fn resume_is_a_playlist_view_for_web_and_ext_x_start_for_native() {
    let fx = Fx::gpu();
    let file = fx.source("a.mkv");
    pre_encode(&fx, &file).await;
    let app = router(fx.state());
    let spawned_before = fx.spawns().len();

    // Web (hls.js) resuming at 5 s: the timeline starts at the segment holding
    // 5 s, exactly like a live `-ss` session — but with the rest of the title
    // already there.
    let (_, v) = post(
        &app,
        "/api/transcode/grant",
        grant_body(&file, caps_json(), 5),
    )
    .await;
    assert_eq!(v["preencoded"], true);
    // Where whole-title subtitles go on that timeline.
    assert_eq!(v["startSecs"], 4.0, "{v}");
    let sid = v["sessionId"].as_str().unwrap().to_string();
    let (status, m3u8) = get(&app, &format!("/api/transcode/session/{sid}/index.m3u8")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(m3u8.contains("#EXT-X-MEDIA-SEQUENCE:2\n"), "{m3u8}");
    assert!(!m3u8.contains("seg_00001.ts") && m3u8.contains("seg_00002.ts"));
    assert_eq!(m3u8.matches("#EXTINF").count(), 3);
    assert!(m3u8.trim_end().ends_with("#EXT-X-ENDLIST"));
    let (status, body) = get(&app, &format!("/api/transcode/session/{sid}/seg_00002.ts")).await;
    assert_eq!((status, body.as_str()), (StatusCode::OK, "preseg2"));
    let (_, sessions) = get(&app, "/api/transcode/sessions").await;
    let sessions: Value = serde_json::from_str(&sessions).unwrap();
    assert_eq!(sessions["sessions"][0]["start_secs"], 5);
    fx.sessions.stop(&sid).await;

    // Native (AVPlayer) resuming at 5 s: a master over the WHOLE title, the
    // media playlist a finished VOD positioned with #EXT-X-START. This title
    // has one audio track, so the native plan (and argv) is the web one and
    // the SAME entry serves both kinds of client.
    let mut native = caps_json();
    native["native_hls"] = json!(true);
    let spawned_before_native = fx.spawns().len();
    let (_, v) = post(&app, "/api/transcode/grant", grant_body(&file, native, 5)).await;
    assert_eq!(v["preencoded"], true, "{v}");
    let sid = v["sessionId"].as_str().unwrap().to_string();
    let base = format!("/api/transcode/session/{sid}");
    let (status, master) = get_ua(&app, &format!("{base}/index.m3u8"), Some(APPLE_UA)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        master.contains("#EXT-X-STREAM-INF") && master.contains("media.m3u8"),
        "{master}"
    );
    assert!(
        master.contains("iframe.m3u8"),
        "trick-play still advertised: {master}"
    );
    let (status, media) = get_ua(&app, &format!("{base}/media.m3u8"), Some(APPLE_UA)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        media.contains("#EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-START:TIME-OFFSET=5.000000\n"),
        "{media}"
    );
    assert_eq!(
        media.matches("#EXTINF").count(),
        5,
        "the whole title: scrub back is a file read"
    );
    assert!(media.trim_end().ends_with("#EXT-X-ENDLIST"));
    let (status, iframe) = get_ua(&app, &format!("{base}/iframe.m3u8"), Some(APPLE_UA)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(iframe.contains("#EXT-X-I-FRAMES-ONLY"));
    // The thumbnail segments it lists are the entry's.
    let (status, thumb) = get_ua(&app, &format!("{base}/thumb_00000.ts"), Some(APPLE_UA)).await;
    assert_eq!((status, thumb.as_str()), (StatusCode::OK, "thumbts"));
    // A native request for a segment far from the resume point needs no
    // backfill and no wait: it is simply there.
    let (status, body) = get_ua(&app, &format!("{base}/seg_00000.ts"), Some(APPLE_UA)).await;
    assert_eq!((status, body.as_str()), (StatusCode::OK, "preseg0"));

    assert_eq!(
        fx.spawns().len(),
        spawned_before_native,
        "no ffmpeg for the native play"
    );
    assert_eq!(spawned_before_native, spawned_before, "nor for the web one");
    assert_eq!(fx.sessions.limiter().active(), (0, 0));
}

#[tokio::test]
async fn subtitles_come_from_the_cache_and_never_from_the_entry() {
    let fx = Fx::gpu();
    let mut file = fx.source("a.mkv");
    file.subtitle_tracks_json =
        "[{\"index\":2,\"codec\":\"subrip\",\"language\":\"eng\",\"forced\":false}]".into();
    let entry = pre_encode(&fx, &file).await;
    let entry_dir = fx.store.root().join("entries").join(&entry);
    assert!(!entry_dir.join("subtitles.vtt").exists());
    let app = router(fx.state());
    let cached = || {
        std::fs::read_dir(fx.sessions.subtitle_cache_root()).is_ok_and(|mut dir| {
            dir.any(|f| f.is_ok_and(|f| f.path().extension().is_some_and(|e| e == "json")))
        })
    };

    // The first play reads them as a live one would; the second has them at
    // once and starts nothing.
    let mut spawned = 0;
    for play in 0..2 {
        let (_, v) = post(
            &app,
            "/api/transcode/grant",
            grant_body(&file, caps_json(), 0),
        )
        .await;
        assert_eq!(v["preencoded"], true);
        let sid = v["sessionId"].as_str().unwrap().to_string();
        let url = format!("/api/transcode/session/{sid}/subtitles.vtt");
        assert_eq!(v["subtitle"]["url"], url);
        if play == 1 {
            assert_eq!(v["subtitles"].as_array().unwrap().len(), 1, "{v}");
        }
        wait_for(cached, "the subtitles to be cached").await;
        let (status, body) = get(&app, &url).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.starts_with("WEBVTT") && body.contains("pre"));
        // The entry's metadata is not an asset.
        let (status, _) = get(&app, &format!("/api/transcode/session/{sid}/meta.json")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        fx.sessions.stop(&sid).await;
        if play == 0 {
            spawned = fx.spawns().len();
        }
    }
    assert_eq!(fx.spawns().len(), spawned, "nothing is read twice");
}

#[tokio::test]
async fn an_entry_without_sidecars_still_gets_them_at_play() {
    // An entry stored without thumbnails (the pass failed, or the flag was off
    // then): the session produces them, and the subtitles, the live way.
    let fx = Fx::gpu();
    let mut file = fx.source("a.mkv");
    file.subtitle_tracks_json =
        "[{\"index\":2,\"codec\":\"subrip\",\"language\":\"eng\",\"forced\":false}]".into();
    let entry = pre_encode(&fx, &file).await;
    let entry_dir = fx.store.root().join("entries").join(&entry);
    // Rewrite the entry as one that carries none.
    let mut meta: super::store::Meta =
        serde_json::from_slice(&std::fs::read(entry_dir.join("meta.json")).unwrap()).unwrap();
    meta.has_thumbs = false;
    std::fs::write(
        entry_dir.join("meta.json"),
        serde_json::to_vec(&meta).unwrap(),
    )
    .unwrap();
    std::fs::remove_file(entry_dir.join("thumb_00000.ts")).unwrap();
    let store = Store::open_blocking(fx.store.root(), 1 << 30).unwrap();
    let sessions = SessionManager::new(
        Limiter::new(Caps::default()),
        fx.tmp
            .path()
            .join("ffmpeg_stub.sh")
            .to_string_lossy()
            .into_owned(),
        fx.tmp.path().join("sessions"),
        HwEncoder::VideoToolbox,
    )
    .with_preencode(Handle::new(store));
    let app = router(AppState {
        sessions: sessions.clone(),
        principal_mode: PrincipalMode::Off,
        internal_principal_secret: None,
        langid: LangId::default(),
        subtext: crate::subtext::Subtext::new("ffmpeg", f64::INFINITY),
        subtitle_tools: Default::default(),
    });
    let main_before = fx.main_spawns();
    let (_, v) = post(
        &app,
        "/api/transcode/grant",
        grant_body(&file, caps_json(), 0),
    )
    .await;
    assert_eq!(v["preencoded"], true);
    let sid = v["sessionId"].as_str().unwrap().to_string();
    // The detached one-shots write into the session's own directory.
    let scratch = sessions.asset_path(&sid, "subtitles.vtt").await.unwrap();
    assert!(!scratch.starts_with(fx.store.root()));
    wait_for(|| scratch.exists(), "the sidecar subtitle").await;
    let thumb = sessions.asset_path(&sid, "thumb_00000.ts").await.unwrap();
    wait_for(|| thumb.exists(), "the thumbnail pass").await;
    assert!(!thumb.starts_with(fx.store.root()));
    // Still no encoder and no slot.
    assert_eq!(fx.main_spawns(), main_before);
    assert_eq!(sessions.limiter().active(), (0, 0));
    assert!(
        !entry_dir.join("subtitles.vtt").exists(),
        "the entry stays read-only"
    );
}

const TEST_SECRET: &str = "0123456789abcdef0123456789abcdef";

fn mint(sub: &str, role: &str) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let claims = emerald_contracts::internal_principal::InternalClaims {
        iss: "eex".into(),
        sub: sub.into(),
        role: role.into(),
        auth_mode: "plex".into(),
        server_id: "srv".into(),
        device_id: None,
        req_id: "req-test".into(),
        iat: now,
        exp: now + 60,
    };
    emerald_contracts::internal_principal::encrypt_with_secret(TEST_SECRET.as_bytes(), &claims)
}

async fn authed(
    app: &Router,
    method: &str,
    uri: &str,
    bearer: Option<&str>,
    body: String,
) -> (StatusCode, Value) {
    let mut req = HttpRequest::builder().method(method).uri(uri);
    if let Some(b) = bearer {
        req = req.header("authorization", format!("Bearer {b}"));
    }
    let resp = app
        .clone()
        .oneshot(
            req.header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn a_preencoded_session_is_owner_bound_like_a_live_one() {
    let fx = Fx::gpu();
    let file = fx.source("a.mkv");
    pre_encode(&fx, &file).await;
    let mut state = fx.state();
    state.principal_mode = PrincipalMode::Enforce;
    state.internal_principal_secret = Some(Arc::new(TEST_SECRET.into()));
    let app = router(state);
    let (alice, bob, admin) = (
        mint("alice", "member"),
        mint("bob", "member"),
        mint("root", "admin"),
    );

    // No principal: no grant.
    let (status, _) = authed(
        &app,
        "POST",
        "/api/transcode/grant",
        None,
        grant_body(&file, caps_json(), 0),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, v) = authed(
        &app,
        "POST",
        "/api/transcode/grant",
        Some(&alice),
        grant_body(&file, caps_json(), 0),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["preencoded"], true);
    let sid = v["sessionId"].as_str().unwrap().to_string();
    let base = format!("/api/transcode/session/{sid}");

    for (uri, method) in [
        (format!("{base}/index.m3u8"), "GET"),
        (format!("{base}/seg_00000.ts"), "GET"),
        (format!("{base}/heartbeat"), "POST"),
        (format!("{base}/seek?to=2"), "POST"),
    ] {
        // Unauthenticated and another member are refused; owner and admin pass.
        let (s, _) = authed(&app, method, &uri, None, String::new()).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED, "{method} {uri}");
        let (s, _) = authed(&app, method, &uri, Some(&bob), String::new()).await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{method} {uri}");
        let (s, _) = authed(&app, method, &uri, Some(&alice), String::new()).await;
        assert_eq!(s, StatusCode::OK, "{method} {uri}");
        let (s, _) = authed(&app, method, &uri, Some(&admin), String::new()).await;
        assert_eq!(s, StatusCode::OK, "{method} {uri}");
    }
    // Another member cannot stop it; the owner can.
    let (s, _) = authed(
        &app,
        "POST",
        &format!("{base}/stop"),
        Some(&bob),
        String::new(),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(fx.sessions.len().await, 1);
    let (s, _) = authed(
        &app,
        "POST",
        &format!("{base}/stop"),
        Some(&alice),
        String::new(),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert!(fx.sessions.is_empty().await);
}

#[tokio::test]
async fn started_sessions_are_logged_for_the_predictor_without_member_ids() {
    let fx = Fx::gpu();
    let file = fx.source("a.mkv");
    let app = router(fx.state());

    // A live (not yet pre-encoded) play is what the predictor learns from.
    let (_, v) = post(
        &app,
        "/api/transcode/grant",
        grant_body(&file, caps_json(), 42),
    )
    .await;
    assert_eq!(v["preencoded"], false);
    fx.sessions.stop(v["sessionId"].as_str().unwrap()).await;

    let text = std::fs::read_to_string(fx.store.root().join(PLAY_LOG_FILE_NAME)).unwrap();
    let records: Vec<PlayRecord> = text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(records.len(), 1);
    let r = &records[0];
    assert_eq!(r.file_id, Some(11));
    assert_eq!(
        (r.media_kind.as_str(), r.media_id, r.start_secs),
        ("movie", 7, 42)
    );
    assert!(!r.preencoded);
    assert_eq!(r.profile, CapsProfile::from_request(&web_caps(), false));
    assert_eq!(r.profile_key, r.profile.key());
    assert_eq!(r.file.path, file.path);
    assert!(
        !text.contains("plex:42"),
        "no member identifier in the log: {text}"
    );

    // The record is enough to pre-encode that exact play: queue it verbatim.
    fx.queue(vec![Job {
        file_id: r.file_id.unwrap(),
        media_kind: r.media_kind.clone(),
        priority: 1,
        file: r.file.clone(),
        profile: r.profile.clone(),
    }]);
    assert!(matches!(fx.worker().tick().await, Tick::Encoded { .. }));
    let (_, v) = post(
        &app,
        "/api/transcode/grant",
        grant_body(&file, caps_json(), 0),
    )
    .await;
    assert_eq!(
        v["preencoded"], true,
        "replaying the logged profile produces a hit"
    );
}

#[tokio::test]
async fn a_store_inside_the_scratch_root_survives_the_boot_sweep() {
    let tmp = tempfile::tempdir().unwrap();
    let scratch = tmp.path().join("scratch");
    let store = Store::open_blocking(&scratch.join("pre"), 1 << 30).unwrap();
    let key = super::store::testutil::key_for(tmp.path(), "a.mkv", "fp");
    super::store::testutil::insert(&store, &key, 10, 0).unwrap();
    std::fs::create_dir_all(scratch.join("tx_stale_session")).unwrap();
    let sessions = SessionManager::new(
        Limiter::new(Caps::default()),
        "ffmpeg".into(),
        scratch.clone(),
        HwEncoder::Cpu,
    )
    .with_preencode(Handle::new(store.clone()));
    sessions.sweep_scratch_on_boot().await;
    assert!(
        !scratch.join("tx_stale_session").exists(),
        "stale session dirs still go"
    );
    assert!(
        store
            .root()
            .join("entries")
            .join(key.id())
            .join("index.m3u8")
            .exists()
    );
}

// ── predictor → queue → worker → Play ─────────────────────────────────────

/// Run `sqlite3 <db> <sql>`; `false` when the binary is not installed.
fn sqlite(db: &Path, sql: &str) -> bool {
    match std::process::Command::new("sqlite3")
        .arg(db)
        .arg(sql)
        .output()
    {
        Ok(out) => {
            assert!(
                out.status.success(),
                "sqlite3: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            true
        }
        Err(_) => false,
    }
}

fn sql_text(v: &Option<String>) -> String {
    v.as_ref().map_or("NULL".to_string(), |s| {
        format!("'{}'", s.replace('\'', "''"))
    })
}

/// `scripts/export-watch-history.sh --grant-rows` against `db`.
fn export_history(db: &Path, scratch: &Path) -> String {
    let script =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/export-watch-history.sh");
    let out = std::process::Command::new(script)
        .arg("--grant-rows")
        .env("MEDIA_DB", db)
        .env("SERVER_DB", scratch.join("no-server.db"))
        .env("PLEX_DB", scratch.join("no-plex.db"))
        .env("PLEX_SYNC_DIR", scratch)
        .output()
        .expect("run the export script");
    assert!(
        out.status.success(),
        "export failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn episode_grant(file: &GrantFile, media_id: i64) -> String {
    json!({
        "file": file,
        "caps": caps_json(),
        "media_kind": "episode",
        "media_id": media_id,
        "sub": "plex:42",
        "start_secs": 0,
    })
    .to_string()
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

/// The whole chain, with nothing hand-built in the middle: a fixture media.db
/// and a real play → the export script → the planner → `queue.json` → the
/// worker → a grant for the predicted episode, with the same caps, is served
/// from the store. If the row the export writes or the caps the planner
/// queues differed in any way from what a grant carries, the entry would be
/// stored under another key and the last grant would start a live encode.
#[tokio::test]
async fn a_predicted_episode_is_queued_encoded_and_served_preencoded() {
    let fx = Fx::gpu();
    let scratch = fx.tmp.path().to_path_buf();
    let db = scratch.join("media.db");
    let files: Vec<GrantFile> = (1..=3)
        .map(|e| GrantFile {
            id: Some(10 + e),
            ..fx.source(&format!("s01e0{e}.mkv"))
        })
        .collect();

    // media.db: one show, three episodes, the rows exactly as media-core
    // would hold them; the member finished episode 1 a few minutes ago.
    let mut sql = String::from(
        "CREATE TABLE media_files (id INTEGER PRIMARY KEY, path TEXT, size_bytes INTEGER, mtime TEXT,
           container TEXT, duration_secs INTEGER, video_codec TEXT, video_height INTEGER,
           video_profile TEXT, video_codec_tag TEXT, hdr_format TEXT, audio_tracks_json TEXT,
           subtitle_tracks_json TEXT, scanned_at TEXT);
         CREATE TABLE movies (id INTEGER PRIMARY KEY, title TEXT, added_at TEXT, file_id INTEGER);
         CREATE TABLE episodes (id INTEGER PRIMARY KEY, show_id INTEGER, season INTEGER,
           episode INTEGER, title TEXT, file_id INTEGER);
         CREATE TABLE media_watch_state (sub TEXT NOT NULL, media_kind TEXT NOT NULL,
           media_id INTEGER NOT NULL, position_secs INTEGER NOT NULL DEFAULT 0, duration_secs INTEGER,
           watched_at TEXT NOT NULL, completed INTEGER NOT NULL DEFAULT 0,
           PRIMARY KEY (sub, media_kind, media_id));",
    );
    for (i, f) in files.iter().enumerate() {
        let id = f.id.unwrap();
        sql.push_str(&format!(
            "INSERT INTO media_files VALUES ({id}, {}, {}, '2026-01-01T00:00:00+00:00', {}, {}, {}, {}, {}, {}, {}, {}, {}, '2026-01-01T00:00:00+00:00');
             INSERT INTO episodes VALUES ({}, 3, 1, {}, 'ep', {id});",
            sql_text(&Some(f.path.clone())),
            f.size_bytes,
            sql_text(&f.container),
            f.duration_secs.unwrap(),
            sql_text(&f.video_codec),
            f.video_height.unwrap(),
            sql_text(&f.video_profile),
            sql_text(&f.video_codec_tag),
            sql_text(&f.hdr_format),
            sql_text(&Some(f.audio_tracks_json.clone())),
            sql_text(&Some(f.subtitle_tracks_json.clone())),
            id + 10,
            i + 1,
        ));
    }
    let watched = |episode_id: i64| {
        format!(
            "INSERT OR REPLACE INTO media_watch_state VALUES ('plex:42', 'episode', {episode_id}, 10, 10,
             strftime('%Y-%m-%dT%H:%M:%S', 'now', '-1 minutes') || '+00:00', 1);"
        )
    };
    sql.push_str(&watched(21));
    if !sqlite(&db, &sql) {
        eprintln!("SKIPPED: sqlite3 is not installed, so the export script cannot run");
        return;
    }

    let app = router(fx.state());
    let root = fx.store.root().to_path_buf();
    let refresh = |history: String, at: i64| {
        super::nightly::refresh(&root, &history, at, 1 << 30, false).unwrap()
    };
    let queued = || -> QueueFile {
        serde_json::from_slice(&std::fs::read(root.join(QUEUE_FILE_NAME)).unwrap()).unwrap()
    };

    // Before any play there is no recorded client profile: nothing is queued.
    let out = refresh(export_history(&db, &scratch), unix_now() + 60);
    assert!(queued().jobs.is_empty());
    assert!(
        out.notes[0].contains("no client profile is known"),
        "{:?}",
        out.notes
    );
    assert_eq!(fx.worker().tick().await, Tick::NoWork);

    // The member's play of episode 1: a live session, logged with its caps.
    let (status, v) = post(&app, "/api/transcode/grant", episode_grant(&files[0], 21)).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["preencoded"], false);
    let sid = v["sessionId"].as_str().unwrap().to_string();
    post(
        &app,
        &format!("/api/transcode/session/{sid}/stop"),
        String::new(),
    )
    .await;
    let log = std::fs::read_to_string(root.join(PLAY_LOG_FILE_NAME)).unwrap();
    let logged: PlayRecord = serde_json::from_str(log.lines().next().unwrap()).unwrap();

    // Export → plan. Episode 2 leads the queue, with the caps that play sent
    // and the row a grant for it would carry.
    refresh(export_history(&db, &scratch), unix_now() + 60);
    let queue = queued();
    assert_eq!(queue.version, 1);
    let top = &queue.jobs[0];
    assert_eq!((top.file_id, top.media_kind.as_str()), (12, "episode"));
    assert_eq!(top.profile, logged.profile);
    assert_eq!(
        serde_json::to_value(&top.file).unwrap(),
        serde_json::to_value(&files[1]).unwrap()
    );
    assert!(
        queue.jobs.iter().all(|j| j.file_id != 11),
        "watched: not queued"
    );

    // The worker encodes it; the member's Play of episode 2 is served from
    // the store, with no encoder started for it.
    let mut w = fx.worker_with(|c| c.max_titles_per_night = 1);
    assert!(matches!(w.tick().await, Tick::Encoded { .. }));
    let encodes = fx.main_spawns();
    let (status, v) = post(&app, "/api/transcode/grant", episode_grant(&files[1], 22)).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["preencoded"], true, "the fingerprints line up: {v}");
    assert_eq!(
        fx.main_spawns(),
        encodes,
        "no ffmpeg for a pre-encoded play"
    );
    let sid = v["sessionId"].as_str().unwrap().to_string();
    post(
        &app,
        &format!("/api/transcode/session/{sid}/stop"),
        String::new(),
    )
    .await;

    // Next night, not yet marked watched: the stored episode is still listed
    // (the store would otherwise rank it last), and is not encoded again.
    let out = refresh(export_history(&db, &scratch), unix_now() + 60);
    assert_eq!(out.kept, 1);
    assert!(queued().jobs.iter().any(|j| j.file_id == 12));
    let entry_priority = |file_id: i64| {
        std::fs::read_dir(root.join("entries"))
            .unwrap()
            .filter_map(|e| std::fs::read(e.unwrap().path().join("meta.json")).ok())
            .filter_map(|b| serde_json::from_slice::<super::store::Meta>(&b).ok())
            .find(|m| m.file_id == Some(file_id))
            .map(|m| m.priority)
    };

    // Watched: it falls out of the queue, episode 3 leads, and once the
    // worker has read that queue the stored episode 2 ranks below it.
    assert!(sqlite(&db, &watched(22)));
    let out = refresh(export_history(&db, &scratch), unix_now() + 60);
    assert_eq!(out.kept, 0);
    let queue = queued();
    assert!(
        queue.jobs.iter().all(|j| j.file_id != 12),
        "watched: fell out"
    );
    assert_eq!(queue.jobs[0].file_id, 13);
    fx.env.set_minute(OUTSIDE);
    assert_eq!(w.tick().await, Tick::OutsideWindow);
    fx.env.set_minute(INSIDE);
    assert!(matches!(w.tick().await, Tick::Encoded { .. }));
    assert_eq!(fx.store.stats().entries, 2);
    assert!(entry_priority(12).unwrap() < entry_priority(13).unwrap());
}
