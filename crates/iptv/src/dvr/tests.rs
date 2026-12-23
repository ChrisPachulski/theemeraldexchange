//! dvrRecordings.test.ts, dvrRecorder.test.ts, routes/dvr.test.ts and
//! routes/dvr.grant.test.ts carried over (the cases whose checks live here;
//! the section, rating and membership gates stay Hono's). ffmpeg is a shell
//! stub that logs its argv and runs a scripted behaviour, so nothing dials.

use super::*;
use crate::api::{AppState, router};
use crate::catalog::tests::pool;
use crate::config::test_config;
use axum::Router;
use axum::http::Method;
use emerald_contracts::internal_principal::{self, InternalClaims};
use std::os::unix::fs::PermissionsExt;
use tower::ServiceExt;

const NOW: &str = "2026-06-17T12:00:00.000Z";
const AFTER_WINDOW: &str = "2026-06-17T13:30:00.000Z";
const PRINCIPAL_SECRET: &str = "pppppppppppppppppppppppppppppppppppppppp";

fn t(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
}

fn input(channel: f64, start: &str, stop: &str) -> NewRecording {
    NewRecording {
        channel_stream_id: channel,
        channel_name: "BBC One".into(),
        title: "The News at Ten".into(),
        start_utc: start.into(),
        stop_utc: stop.into(),
    }
}

fn valid() -> NewRecording {
    input(42.0, "2026-06-17T13:00:00.000Z", "2026-06-17T13:30:00.000Z")
}

#[tokio::test]
async fn recording_soon_sees_a_running_one_and_one_about_to_start() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("iptv.db");
    let path = path.to_str().unwrap();
    assert!(!recording_soon(path).await.unwrap(), "no database, no DVR");
    let pool = crate::db::open(path).await.unwrap();
    assert!(!recording_soon(path).await.unwrap());
    let now = Utc::now();
    let at = |m: i64| iso(now + chrono::TimeDelta::minutes(m));
    let add = async |channel: f64, from: i64, to: i64| {
        schedule(&pool, &input(channel, &at(from), &at(to)), now)
            .await
            .unwrap()
    };
    add(1.0, 60, 90).await;
    assert!(!recording_soon(path).await.unwrap(), "an hour away");
    let soon = add(2.0, 10, 40).await;
    assert!(recording_soon(path).await.unwrap(), "starts in 10 minutes");
    mark_status(&pool, &soon.id, "cancelled", None, None, now)
        .await
        .unwrap();
    assert!(!recording_soon(path).await.unwrap());
    let live = add(3.0, -10, 40).await;
    mark_status(&pool, &live.id, "recording", None, None, now)
        .await
        .unwrap();
    assert!(recording_soon(path).await.unwrap(), "recording now");
}

// ---- validate -----------------------------------------------------------------------

#[test]
fn validate_accepts_and_rejects_like_the_ts() {
    let now = t(NOW);
    assert_eq!(validate(&valid(), now, &[]), None);
    for bad_id in [0.0, 1.5, f64::NAN] {
        let i = NewRecording {
            channel_stream_id: bad_id,
            ..valid()
        };
        assert_eq!(validate(&i, now, &[]), Some("invalid_channel"));
    }
    let blank_name = NewRecording {
        channel_name: "  ".into(),
        ..valid()
    };
    assert_eq!(
        validate(&blank_name, now, &[]),
        Some("missing_channel_name")
    );
    let no_title = NewRecording {
        title: String::new(),
        ..valid()
    };
    assert_eq!(validate(&no_title, now, &[]), Some("missing_title"));
    let nope = NewRecording {
        start_utc: "nope".into(),
        ..valid()
    };
    assert_eq!(validate(&nope, now, &[]), Some("invalid_time"));
    let v = valid();
    assert_eq!(
        validate(&input(42.0, &v.stop_utc, &v.start_utc), now, &[]),
        Some("stop_before_start")
    );
    assert_eq!(
        validate(
            &input(42.0, "2026-06-17T10:00:00.000Z", "2026-06-17T11:00:00.000Z"),
            now,
            &[]
        ),
        Some("already_ended")
    );
}

/// The route's SQL scope: same channel, status scheduled or recording.
fn for_channel(rows: &[(i64, &str, &str, &str)], channel: i64) -> Vec<(String, String)> {
    rows.iter()
        .filter(|(c, st, _, _)| *c == channel && matches!(*st, "scheduled" | "recording"))
        .map(|(_, _, a, b)| (a.to_string(), b.to_string()))
        .collect()
}

#[test]
fn validate_refuses_an_overlap_on_the_same_channel_only() {
    let now = t(NOW);
    // valid() is 13:00-13:30 on channel 42.
    let straddling = (
        42,
        "scheduled",
        "2026-06-17T13:15:00.000Z",
        "2026-06-17T14:00:00.000Z",
    );
    let overlaps = [
        straddling,
        (
            42,
            "scheduled",
            "2026-06-17T12:45:00.000Z",
            "2026-06-17T13:05:00.000Z",
        ),
        (
            42,
            "scheduled",
            "2026-06-17T12:00:00.000Z",
            "2026-06-17T15:00:00.000Z",
        ),
        (
            42,
            "scheduled",
            "2026-06-17T13:10:00.000Z",
            "2026-06-17T13:20:00.000Z",
        ),
        (42, "recording", straddling.2, straddling.3),
    ];
    for row in overlaps {
        assert_eq!(
            validate(&valid(), now, &for_channel(&[row], 42)),
            Some("channel_overlap"),
            "{row:?}"
        );
    }
    // Half-open: ends as we start, starts as we end.
    let back_to_back = [
        (
            42,
            "scheduled",
            "2026-06-17T12:30:00.000Z",
            "2026-06-17T13:00:00.000Z",
        ),
        (
            42,
            "scheduled",
            "2026-06-17T13:30:00.000Z",
            "2026-06-17T14:00:00.000Z",
        ),
    ];
    assert_eq!(
        validate(&valid(), now, &for_channel(&back_to_back, 42)),
        None
    );
    let other_channel = [(99, "scheduled", straddling.2, straddling.3)];
    assert_eq!(
        validate(&valid(), now, &for_channel(&other_channel, 42)),
        None
    );
    let terminal: Vec<_> = ["completed", "cancelled", "failed", "missed"]
        .map(|st| (42, st, straddling.2, straddling.3))
        .into();
    assert_eq!(validate(&valid(), now, &for_channel(&terminal, 42)), None);
}

// ---- plan_transitions ---------------------------------------------------------------

fn row(id: &str, status: &str, start: &str, stop: &str) -> Recording {
    Recording {
        id: id.into(),
        channel_stream_id: 42,
        channel_name: "c".into(),
        title: "t".into(),
        start_utc: start.into(),
        stop_utc: stop.into(),
        status: status.into(),
        file_path: None,
        error: None,
        created_at: NOW.into(),
        updated_at: NOW.into(),
    }
}

fn ids(v: &[Recording]) -> Vec<&str> {
    v.iter().map(|r| r.id.as_str()).collect()
}

#[test]
fn plan_starts_stops_misses_and_ignores_terminal_rows() {
    let now = t(NOW);
    let (s, e) = ("2026-06-17T11:00:00.000Z", "2026-06-17T13:00:00.000Z");
    let p = plan_transitions(now, vec![row("a", "scheduled", s, e)]);
    assert_eq!(
        (ids(&p.to_start), p.to_stop.len(), p.to_miss.len()),
        (vec!["a"], 0, 0)
    );
    let p = plan_transitions(
        now,
        vec![row(
            "b",
            "scheduled",
            "2026-06-17T14:00:00.000Z",
            "2026-06-17T15:00:00.000Z",
        )],
    );
    assert!(p.to_start.is_empty() && p.to_miss.is_empty());
    let p = plan_transitions(
        now,
        vec![row(
            "c",
            "recording",
            "2026-06-17T10:00:00.000Z",
            "2026-06-17T11:30:00.000Z",
        )],
    );
    assert_eq!(ids(&p.to_stop), vec!["c"]);
    let p = plan_transitions(
        now,
        vec![row(
            "d",
            "scheduled",
            "2026-06-17T09:00:00.000Z",
            "2026-06-17T10:00:00.000Z",
        )],
    );
    assert_eq!(ids(&p.to_miss), vec!["d"]);
    assert!(p.to_start.is_empty());
    let p = plan_transitions(
        now,
        vec![row("e", "completed", s, e), row("f", "cancelled", s, e)],
    );
    assert!(p.to_start.is_empty() && p.to_stop.is_empty() && p.to_miss.is_empty());
    // An open 'recording' row (orphaned by a restart) goes back to start.
    let p = plan_transitions(now, vec![row("g", "recording", s, e)]);
    assert_eq!(ids(&p.to_start), vec!["g"]);
}

// ---- CRUD ----------------------------------------------------------------------------

#[tokio::test]
async fn crud_round_trips_cancels_and_deletes() {
    let (pool, _d) = pool().await;
    let now = t(NOW);
    let rec = schedule(&pool, &valid(), now).await.unwrap();
    assert_eq!(rec.status, "scheduled");
    assert_eq!(rec.channel_stream_id, 42);
    assert_eq!(rec.file_path, None);
    assert_eq!(rec.created_at, NOW);
    assert_eq!(ids(&list(&pool).await.unwrap()), vec![rec.id.as_str()]);
    assert_eq!(
        get_recording(&pool, &rec.id).await.unwrap().unwrap().title,
        "The News at Ten"
    );
    assert!(get_recording(&pool, "missing").await.unwrap().is_none());

    assert_eq!(
        cancel(&pool, &rec.id, now).await.unwrap(),
        Some("cancelled")
    );
    let got = get_recording(&pool, &rec.id).await.unwrap().unwrap();
    assert_eq!(got.status, "cancelled");

    let done = schedule(&pool, &valid(), now).await.unwrap();
    mark_status(&pool, &done.id, "completed", Some("/rec/x.ts"), None, now)
        .await
        .unwrap();
    let got = get_recording(&pool, &done.id).await.unwrap().unwrap();
    assert_eq!(got.file_path.as_deref(), Some("/rec/x.ts"));
    assert_eq!(cancel(&pool, &done.id, now).await.unwrap(), Some("deleted"));
    assert!(get_recording(&pool, &done.id).await.unwrap().is_none());
    assert_eq!(cancel(&pool, "nope", now).await.unwrap(), None);
}

// ---- build_record_args / live_url ---------------------------------------------------

fn proxy() -> Vec<String> {
    vec!["-http_proxy".into(), "http://127.0.0.1:9".into()]
}

fn after<'a>(a: &'a [String], flag: &str) -> &'a str {
    &a[a.iter().position(|x| x == flag).unwrap() + 1]
}

#[test]
fn record_args_copy_to_mpegts_bounded_overwriting_and_proxied() {
    let file = Output::File("/rec/r.ts");
    let a = build_record_args("https://x/live/u/p/42.ts", file, 1800.7, &proxy());
    assert_eq!(after(&a, "-i"), "https://x/live/u/p/42.ts");
    assert_eq!(after(&a, "-c"), "copy");
    assert_eq!(after(&a, "-f"), "mpegts");
    assert_eq!(after(&a, "-t"), "1800");
    // An <id>.ts with nothing in it may be there already: overwrite it.
    assert_eq!(&a[a.len() - 2..], ["-y", "/rec/r.ts"]);
    let a = build_record_args("u", Output::File("f"), 0.0, &proxy());
    assert_eq!(after(&a, "-t"), "1");
    let wl = after(&a, "-protocol_whitelist");
    assert!(!wl.contains("file") && !wl.contains("pipe"));
    assert_eq!(after(&a, "-http_proxy"), "http://127.0.0.1:9");
    let pos = |f: &str| a.iter().position(|x| x == f).unwrap();
    assert!(pos("-http_proxy") < pos("-i"));
}

#[test]
fn record_args_of_a_resume_go_on_from_the_offset_on_stdout() {
    let out = Output::Append { offset_secs: 88.7 };
    let a = build_record_args("u", out, 60.0, &proxy());
    assert_eq!(after(&a, "-output_ts_offset"), "88.700");
    assert_eq!(after(&a, "-mpegts_flags"), "+initial_discontinuity");
    assert_eq!(a.last().unwrap(), "pipe:1");
    assert!(!a.contains(&"-y".to_string()));
}

#[test]
fn live_url_is_the_xtream_live_ts_url() {
    let c = Creds {
        host: "https://prov.example".into(),
        username: "u".into(),
        password: "p".into(),
    };
    assert_eq!(live_url(&c, 42), "https://prov.example/live/u/p/42.ts");
}

// ---- tick (fake recorder) -----------------------------------------------------------

#[derive(Clone, Default)]
struct FakeRecorder {
    started: Arc<Mutex<Vec<String>>>,
    stopped: Arc<Mutex<Vec<String>>>,
    run: Arc<Mutex<HashSet<String>>>,
    throw_on_start: bool,
    /// The file `start` reports instead of `/rec/<id>.ts`.
    file: Option<String>,
}

/// A file with a few bytes in it, and its path.
fn media_file() -> (tempfile::TempDir, String) {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("a.ts");
    std::fs::write(&file, "media").unwrap();
    (dir, file.to_string_lossy().into_owned())
}

impl FakeRecorder {
    fn started(&self) -> Vec<String> {
        self.started.lock().unwrap().clone()
    }
    fn stopped(&self) -> Vec<String> {
        self.stopped.lock().unwrap().clone()
    }
}

impl Recorder for FakeRecorder {
    fn start(&self, rec: &Recording) -> Result<Option<String>, String> {
        if self.throw_on_start {
            return Err("spawn_failed".into());
        }
        self.started.lock().unwrap().push(rec.id.clone());
        self.run.lock().unwrap().insert(rec.id.clone());
        Ok(Some(
            self.file
                .clone()
                .unwrap_or_else(|| format!("/rec/{}.ts", rec.id)),
        ))
    }
    fn stop(&self, id: &str) -> impl Future<Output = ()> + Send {
        self.stopped.lock().unwrap().push(id.into());
        self.run.lock().unwrap().remove(id);
        async {}
    }
    fn running(&self) -> HashSet<String> {
        self.run.lock().unwrap().clone()
    }
}

async fn sched(pool: &SqlitePool, channel: i64, start: &str, stop: &str) -> Recording {
    schedule(pool, &input(channel as f64, start, stop), t(NOW))
        .await
        .unwrap()
}

async fn status(pool: &SqlitePool, id: &str) -> Recording {
    get_recording(pool, id).await.unwrap().unwrap()
}

const S11: &str = "2026-06-17T11:00:00.000Z";
const S13: &str = "2026-06-17T13:00:00.000Z";

#[tokio::test]
async fn tick_starts_due_stops_finished_marks_missed() {
    let (pool, _d) = pool().await;
    let a = sched(&pool, 1, S11, S13).await;
    let b = sched(
        &pool,
        1,
        "2026-06-17T10:00:00.000Z",
        "2026-06-17T11:30:00.000Z",
    )
    .await;
    let (_f, file) = media_file();
    mark_status(&pool, &b.id, "recording", Some(&file), None, t(NOW))
        .await
        .unwrap();
    let c = sched(
        &pool,
        1,
        "2026-06-17T09:00:00.000Z",
        "2026-06-17T10:00:00.000Z",
    )
    .await;
    let rec = FakeRecorder::default();
    tick(&pool, &rec, t(NOW)).await.unwrap();
    assert_eq!(rec.started(), vec![a.id.clone()]);
    let got = status(&pool, &a.id).await;
    assert_eq!(got.status, "recording");
    assert_eq!(got.file_path, Some(format!("/rec/{}.ts", a.id)));
    assert_eq!(rec.stopped(), vec![b.id.clone()]);
    assert_eq!(status(&pool, &b.id).await.status, "completed");
    assert_eq!(status(&pool, &c.id).await.status, "missed");
}

#[tokio::test]
async fn tick_does_not_restart_an_in_flight_recording() {
    let (pool, _d) = pool().await;
    let a = sched(&pool, 1, S11, S13).await;
    mark_status(&pool, &a.id, "recording", Some("/rec/a.ts"), None, t(NOW))
        .await
        .unwrap();
    let rec = FakeRecorder::default();
    rec.run.lock().unwrap().insert(a.id.clone());
    tick(&pool, &rec, t(NOW)).await.unwrap();
    assert!(rec.started().is_empty());
}

#[tokio::test]
async fn tick_resumes_an_orphan_then_completes_it_when_the_window_closes() {
    let (pool, _d) = pool().await;
    let a = sched(&pool, 1, S11, S13).await;
    mark_status(&pool, &a.id, "recording", Some("/rec/a.ts"), None, t(NOW))
        .await
        .unwrap();
    // A fresh recorder (running() empty) is what a restart leaves.
    let (_f, file) = media_file();
    let rec = FakeRecorder {
        file: Some(file),
        ..Default::default()
    };
    tick(&pool, &rec, t(NOW)).await.unwrap();
    assert_eq!(rec.started(), vec![a.id.clone()]);
    assert_eq!(status(&pool, &a.id).await.status, "recording");
    tick(&pool, &rec, t(AFTER_WINDOW)).await.unwrap();
    assert_eq!(rec.stopped(), vec![a.id.clone()]);
    assert_eq!(status(&pool, &a.id).await.status, "completed");
}

#[tokio::test]
async fn tick_fails_an_orphan_whose_window_closed_over_no_file() {
    // Missing, empty, and never given a path at all.
    let dir = tempfile::tempdir().unwrap();
    let empty = dir.path().join("empty.ts");
    std::fs::write(&empty, "").unwrap();
    let gone = dir.path().join("gone.ts");
    for path in [gone.to_str(), empty.to_str(), None] {
        let (pool, _d) = pool().await;
        let a = sched(&pool, 1, S11, S13).await;
        mark_status(&pool, &a.id, "recording", path, None, t(NOW))
            .await
            .unwrap();
        tick(&pool, &FakeRecorder::default(), t(AFTER_WINDOW))
            .await
            .unwrap();
        let got = status(&pool, &a.id).await;
        assert_eq!(got.status, "failed", "{path:?}");
        assert_eq!(got.error.as_deref(), Some(NO_MEDIA), "{path:?}");
    }
}

#[tokio::test]
async fn tick_fails_a_recording_whose_start_errors() {
    let (pool, _d) = pool().await;
    let a = sched(&pool, 1, S11, S13).await;
    let rec = FakeRecorder {
        throw_on_start: true,
        ..Default::default()
    };
    tick(&pool, &rec, t(NOW)).await.unwrap();
    let got = status(&pool, &a.id).await;
    assert_eq!(got.status, "failed");
    assert!(got.error.unwrap().contains("spawn_failed"));
}

#[tokio::test]
async fn scheduler_ticks_now_and_on_the_interval_until_aborted() {
    let (pool, _d) = pool().await;
    let open = sched(
        &pool,
        1,
        "2000-01-01T00:00:00.000Z",
        "2099-01-01T00:00:00.000Z",
    )
    .await;
    let rec = FakeRecorder::default();
    let job = spawn_scheduler(pool.clone(), rec.clone(), Duration::from_millis(30));
    // The first tick starts it; later ticks see it running and leave it.
    wait_for(|| !rec.started().is_empty()).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(rec.started(), vec![open.id.clone()]);
    job.abort();
    assert!(job.await.unwrap_err().is_cancelled());
}

pub(crate) async fn wait_for(mut f: impl FnMut() -> bool) {
    for _ in 0..250 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("condition not met in 5 s");
}

// ---- FfmpegRecorder (shell stub) ---------------------------------------------------

// Long-running snippets touch `$c/ready` once their traps are set, so a test
// never signals a shell that has not installed them yet (Rig::ready).

/// Runs until signalled; dies of SIGTERM.
const UNTIL_TERM: &str = "touch \"$c/ready\"\nexec sleep 30\n";
/// Like real ffmpeg: traps SIGTERM, exits 255 (no signal).
const TRAP_255: &str =
    "trap 'kill $! 2>/dev/null; exit 255' TERM\ntouch \"$c/ready\"\nsleep 30 &\nwait\n";
/// ffmpeg flushing the file: on SIGTERM it leaves `$c/term`, then exits 0 only
/// once the test has made `$c/flushed` (Rig::flushing, Rig::flush). A fixed
/// flush time raced the test's own timer: a test thread that woke later than
/// the flush took saw the stop already resolved.
const HELD_TERM: &str = "trap 'kill $! 2>/dev/null; touch \"$c/term\"; \
    while [ ! -e \"$c/flushed\" ] && [ -d \"$c\" ]; do sleep 0.05; done; exit 0' TERM\n\
    touch \"$c/ready\"\nsleep 30 &\nwait\n";

pub(crate) struct Stub {
    dir: tempfile::TempDir,
}

impl Stub {
    /// `run` is sourced with `$out` set to the output file (the last arg),
    /// which already holds a few bytes, as after ffmpeg's first write (not on
    /// a resume, where `$out` is `pipe:1`).
    /// The argv file is renamed into place: the shell writes it one argument
    /// at a time, and a test that read it mid-write saw a non-empty list
    /// without the upstream URL or `-t` (CI, 2026-10).
    pub(crate) fn new(run: &str) -> Stub {
        let dir = tempfile::tempdir().unwrap();
        let ctl = dir.path().join("ctl");
        std::fs::create_dir_all(&ctl).unwrap();
        std::fs::write(ctl.join("run"), run).unwrap();
        let bin = dir.path().join("ffmpeg");
        std::fs::write(
            &bin,
            format!(
                "#!/bin/sh\n[ \"$1\" = --probe ] && exit 0\nc='{}'\n\
                 for a in \"$@\"; do printf '%s\\n' \"$a\"; done > \"$c/argv.tmp\"\n\
                 mv \"$c/argv.tmp\" \"$c/argv\"\n\
                 echo $$ > \"$c/pid\"\neval \"out=\\${{$#}}\"\n\
                 [ \"$out\" = pipe:1 ] || echo media > \"$out\"\n. \"$c/run\"\n",
                ctl.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        // Linux: a fork while the stub was open for writing makes exec fail
        // ETXTBSY until that child execs. One clean exec settles it.
        for _ in 0..100 {
            match std::process::Command::new(&bin).arg("--probe").status() {
                Err(e) if e.raw_os_error() == Some(26) => {
                    std::thread::sleep(Duration::from_millis(10))
                }
                r => {
                    assert!(r.unwrap().success());
                    break;
                }
            }
        }
        Stub { dir }
    }

    pub(crate) fn bin(&self) -> String {
        self.dir
            .path()
            .join("ffmpeg")
            .to_string_lossy()
            .into_owned()
    }

    fn rec_dir(&self) -> String {
        self.dir.path().join("rec").to_string_lossy().into_owned()
    }

    /// A file the script wrote into `$c`.
    pub(crate) fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.dir.path().join("ctl").join(name)).unwrap_or_default()
    }

    pub(crate) fn argv(&self) -> Vec<String> {
        std::fs::read_to_string(self.dir.path().join("ctl/argv"))
            .unwrap_or_default()
            .lines()
            .map(String::from)
            .collect()
    }

    fn pid(&self) -> i32 {
        std::fs::read_to_string(self.dir.path().join("ctl/pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    }
}

struct Rig {
    pool: SqlitePool,
    state: AppState,
    rec: FfmpegRecorder,
    /// The recorder's clock, at the time the rig was given until moved.
    clock: Arc<Mutex<DateTime<Utc>>>,
    stub: Stub,
    _db: tempfile::TempDir,
}

/// A recorder on the stub at a fixed clock (`AppState` supplies the tracker,
/// remux and egress proxy, as in prod). No SIGKILL backstop: a stub's trap
/// handler on a busy machine must not race a grace timer in tests that are
/// not about the backstop.
async fn rig(run: &str, now: &'static str, extra: &[(&str, &str)]) -> Rig {
    rig_timed(run, now, extra, NO_BACKSTOP, Duration::from_secs(60)).await
}

const NO_BACKSTOP: Duration = Duration::from_secs(3600);

/// `rig` with the no-first-byte deadline given.
async fn rig_first_bytes(
    run: &str,
    now: &'static str,
    extra: &[(&str, &str)],
    first_bytes: Duration,
) -> Rig {
    rig_timed(run, now, extra, NO_BACKSTOP, first_bytes).await
}

/// `rig` with the SIGKILL backstop given.
async fn rig_with_grace(
    run: &str,
    now: &'static str,
    extra: &[(&str, &str)],
    kill_grace: Duration,
) -> Rig {
    rig_timed(run, now, extra, kill_grace, Duration::from_secs(60)).await
}

async fn rig_timed(
    run: &str,
    now: &'static str,
    extra: &[(&str, &str)],
    kill_grace: Duration,
    first_bytes: Duration,
) -> Rig {
    let stub = Stub::new(run);
    let (pool, db_dir) = pool().await;
    let (bin, dir) = (stub.bin(), stub.rec_dir());
    let mut pairs = vec![
        ("DVR_ENABLED", "1"),
        ("DVR_DIR", dir.as_str()),
        ("IPTV_FFMPEG_BIN", bin.as_str()),
        ("XTREAM_HOST", "https://prov.example"),
        ("XTREAM_USERNAME", "u"),
        ("XTREAM_PASSWORD", "p"),
    ];
    pairs.extend_from_slice(extra);
    let config = Arc::new(test_config(&pairs));
    let state = AppState::new(pool.clone(), config.clone());
    let clock = Arc::new(Mutex::new(t(now)));
    let rec = FfmpegRecorder::with_clock(
        pool.clone(),
        &config,
        state.streams.tracker.clone(),
        state.streams.live.remux.clone(),
        Box::new({
            let clock = clock.clone();
            move || *clock.lock().unwrap()
        }),
        kill_grace,
        first_bytes,
    );
    Rig {
        pool,
        state,
        rec,
        clock,
        stub,
        _db: db_dir,
    }
}

impl Rig {
    /// A due recording (11:00-13:00 on channel 7), started through tick.
    async fn started(&self) -> Recording {
        let r = sched(&self.pool, 7, S11, S13).await;
        tick(&self.pool, &self.rec, t(NOW)).await.unwrap();
        status(&self.pool, &r.id).await
    }

    async fn ready(&self) {
        let f = self.stub.dir.path().join("ctl/ready");
        wait_for(|| f.exists()).await;
    }

    /// HELD_TERM got its SIGTERM and now holds its exit until [`Rig::flush`].
    async fn flushing(&self) {
        let f = self.stub.dir.path().join("ctl/term");
        wait_for(|| f.exists()).await;
    }

    fn flush(&self) {
        std::fs::write(self.stub.dir.path().join("ctl/flushed"), "").unwrap();
    }

    /// Move the clock and run the tick that is due then.
    async fn tick_after(&self, secs: i64) {
        let now = {
            let mut clock = self.clock.lock().unwrap();
            *clock += chrono::Duration::seconds(secs);
            *clock
        };
        tick(&self.pool, &self.rec, now).await.unwrap();
    }

    /// How many ffmpegs a run snippet starting with [`COUNTED`] has seen.
    fn spawns(&self) -> usize {
        std::fs::read_to_string(self.stub.dir.path().join("ctl/spawns"))
            .unwrap_or_default()
            .lines()
            .count()
    }

    async fn exited(&self, id: &str) -> Recording {
        wait_for(|| !self.rec.running().contains(id)).await;
        status(&self.pool, id).await
    }

    fn slot_held(&self, id: &str) -> bool {
        self.state.streams.tracker.has(&record_session_id(id))
    }
}

fn kill(pid: i32, sig: i32) {
    // SAFETY: signalling the stub process this test spawned.
    unsafe {
        libc::kill(pid, sig);
    }
}

#[tokio::test]
async fn recorder_spawns_ffmpeg_on_the_live_url_and_returns_the_file() {
    let r = rig(UNTIL_TERM, NOW, &[]).await;
    let row = r.started().await;
    assert_eq!(row.status, "recording");
    let file = r.rec.file_path_for(&row.id).to_string_lossy().into_owned();
    assert_eq!(row.file_path.as_deref(), Some(file.as_str()));
    assert!(r.rec.running().contains(&row.id));
    wait_for(|| !r.stub.argv().is_empty()).await;
    let argv = r.stub.argv();
    assert!(argv.contains(&"https://prov.example/live/u/p/7.ts".to_string()));
    // 13:00 - 12:00 on the recorder's clock.
    assert_eq!(after(&argv, "-t"), "3600");
    assert!(after(&argv, "-http_proxy").starts_with("http://127.0.0.1:"));
    r.rec.stop(&row.id).await;
}

#[tokio::test]
async fn recorder_completes_on_a_clean_exit_at_the_end_of_the_window() {
    let r = rig("exit 0\n", "2026-06-17T12:59:45.000Z", &[]).await;
    let row = r.started().await;
    assert_eq!(r.exited(&row.id).await.status, "completed");
}

#[tokio::test]
async fn recorder_fails_a_non_zero_exit() {
    let r = rig("exit 1\n", AFTER_WINDOW, &[]).await;
    let row = r.started().await;
    let got = r.exited(&row.id).await;
    assert_eq!(got.status, "failed");
    assert_eq!(got.error.as_deref(), Some("ffmpeg exited code=1 signal="));
}

#[tokio::test]
async fn a_sigterm_inside_the_window_leaves_it_recording_to_resume() {
    // Killed by a SIGTERM from outside (the TS case).
    let r = rig(UNTIL_TERM, NOW, &[]).await;
    let row = r.started().await;
    r.ready().await;
    kill(r.stub.pid(), libc::SIGTERM);
    assert_eq!(r.exited(&row.id).await.status, "recording");
    // Real ffmpeg traps our SIGTERM (shutdown) and exits 255: same verdict.
    let r = rig(TRAP_255, NOW, &[]).await;
    let row = r.started().await;
    r.ready().await;
    r.rec.stop_all(Duration::from_secs(5)).await;
    assert!(!r.rec.running().contains(&row.id));
    assert_eq!(status(&r.pool, &row.id).await.status, "recording");
    // ...and the next tick resumes it.
    tick(&r.pool, &r.rec, t(NOW)).await.unwrap();
    assert!(r.rec.running().contains(&row.id));
    r.rec.stop(&row.id).await;
}

#[tokio::test]
async fn a_sigterm_after_the_window_completes() {
    for run in [UNTIL_TERM, TRAP_255] {
        let r = rig(run, AFTER_WINDOW, &[]).await;
        let row = sched(&r.pool, 7, S11, S13).await;
        // Started mid-window, stopped by a tick past stop_utc.
        tick(&r.pool, &r.rec, t(NOW)).await.unwrap();
        r.ready().await;
        tick(&r.pool, &r.rec, t(AFTER_WINDOW)).await.unwrap();
        let got = status(&r.pool, &row.id).await;
        assert_eq!(got.status, "completed", "{run}");
        assert!(!r.rec.running().contains(&row.id));
    }
}

/// A stub that has written nothing: no file at all.
const NO_FILE: &str = "rm -f \"$out\"\n";
/// A stub that has written nothing: a file of zero bytes.
const EMPTY_FILE: &str = ": > \"$out\"\n";

/// Simulator seed 24: ffmpeg hung before its first write for the whole
/// window, then died of our SIGTERM at stop_utc.
#[tokio::test]
async fn a_recorder_that_wrote_nothing_fails_instead_of_completing() {
    for run in [
        format!("{NO_FILE}{UNTIL_TERM}"),
        format!("{EMPTY_FILE}{UNTIL_TERM}"),
        format!("{EMPTY_FILE}{TRAP_255}"),
        // A clean exit over nothing is no recording either.
        format!("{NO_FILE}touch \"$c/ready\"\nexit 0\n"),
    ] {
        let r = rig(&run, AFTER_WINDOW, &[]).await;
        let row = r.started().await;
        r.ready().await;
        tick(&r.pool, &r.rec, t(AFTER_WINDOW)).await.unwrap();
        let got = r.exited(&row.id).await;
        assert_eq!(got.status, "failed", "{run}");
        assert_eq!(got.error.as_deref(), Some(NO_MEDIA), "{run}");
        assert!(!r.slot_held(&row.id));
    }
}

#[tokio::test]
async fn a_recorder_silent_past_the_deadline_is_stopped_and_redialed_in_the_window() {
    // Hangs before its first write, as long as `$c/hang` exists.
    let run =
        format!("[ -e \"$c/hang\" ] && rm -f \"$out\"\necho x >> \"$c/spawns\"\n{UNTIL_TERM}");
    let r = rig_first_bytes(&run, NOW, &[], Duration::from_millis(300)).await;
    let ctl = r.stub.dir.path().join("ctl");
    std::fs::write(ctl.join("hang"), "").unwrap();
    let row = r.started().await;
    // Stopped, slot freed, the row left for the next tick: the window is open.
    let got = r.exited(&row.id).await;
    assert_eq!((got.status.as_str(), got.error), ("recording", None));
    assert!(!r.slot_held(&row.id));
    // The provider answers again: the redial writes and is left alone.
    std::fs::remove_file(ctl.join("hang")).unwrap();
    r.tick_after(10).await;
    tokio::time::sleep(Duration::from_millis(900)).await;
    assert!(r.rec.running().contains(&row.id));
    assert_eq!(
        std::fs::read_to_string(ctl.join("spawns")).unwrap(),
        "x\nx\n"
    );
    r.rec.stop(&row.id).await;
}

// ---- dying inside the window -------------------------------------------------------

/// Leaves a line in `$c/spawns` per ffmpeg.
const COUNTED: &str = "echo x >> \"$c/spawns\"\n";
/// Copies the test's `$c/media` to the output, then runs until signalled.
const RECORDS: &str = "echo x >> \"$c/spawns\"\n\
    if [ \"$out\" = pipe:1 ]; then cat \"$c/media\"; else cat \"$c/media\" > \"$out\"; fi\n\
    touch \"$c/ready\"\nexec sleep 30\n";

/// One whole TS packet starting a video PES stamped `secs`.
fn ts_packet(secs: u64) -> Vec<u8> {
    let pts = secs * 90_000;
    let mut p = vec![0x47, 0x41, 0x00, 0x10, 0, 0, 1, 0xE0, 0, 0, 0x80, 0x80, 5];
    p.extend([
        0x21 | (pts >> 29) as u8 & 0x0E,
        (pts >> 22) as u8,
        1 | (pts >> 14) as u8,
        (pts >> 7) as u8,
        1 | (pts << 1) as u8,
    ]);
    p.resize(TS_PACKET, 0xFF);
    p
}

/// A rig whose ffmpeg records a packet stamped 90 s and half of another.
async fn recording_rig() -> (Rig, Vec<u8>) {
    let r = rig(RECORDS, NOW, &[]).await;
    let packet = ts_packet(90);
    let torn = [&packet[..], &packet[..100]].concat();
    std::fs::write(r.stub.dir.path().join("ctl/media"), torn).unwrap();
    (r, packet)
}

impl Rig {
    /// The running ffmpeg, once it has written, killed like by a crash; the
    /// row its exit left.
    async fn crash(&self, id: &str) -> Recording {
        self.ready().await;
        std::fs::remove_file(self.stub.dir.path().join("ctl/ready")).unwrap();
        kill(self.stub.pid(), libc::SIGKILL);
        self.exited(id).await
    }
}

/// Simulator seed 131: a `kill -9` 20 s into a 50 s window cost the rest.
#[tokio::test]
async fn a_recorder_killed_inside_the_window_resumes_after_what_it_recorded() {
    let (r, packet) = recording_rig().await;
    let row = r.started().await;
    let file = r.rec.file_path_for(&row.id);
    let got = r.crash(&row.id).await;
    assert_eq!((got.status.as_str(), got.error), ("recording", None));
    // The connection is given back for the wait, and nothing is dialed in it.
    assert!(!r.slot_held(&row.id));
    r.tick_after(9).await;
    assert_eq!(r.spawns(), 1);
    assert!(!r.slot_held(&row.id));

    r.tick_after(1).await;
    r.ready().await;
    assert_eq!(r.spawns(), 2);
    assert!(r.slot_held(&row.id));
    let argv = r.stub.argv();
    // The rest of the window, stamped to follow the 90 s already there.
    assert_eq!(after(&argv, "-t"), "3590");
    assert_eq!(after(&argv, "-output_ts_offset"), "88.700");
    // The half-written packet is gone; the new ones start on a boundary.
    let joined = [&packet[..], &packet[..], &packet[..100]].concat();
    assert_eq!(std::fs::read(&file).unwrap(), joined);

    *r.clock.lock().unwrap() = t(AFTER_WINDOW);
    r.tick_after(0).await;
    let got = status(&r.pool, &row.id).await;
    assert_eq!((got.status.as_str(), got.error), ("completed", None));
    assert_eq!(std::fs::read(&file).unwrap(), joined);
    assert!(!r.slot_held(&row.id));
}

#[tokio::test]
async fn redials_wait_longer_each_time_and_stop_at_the_bound() {
    let r = rig(&format!("{COUNTED}{NO_FILE}exit 1\n"), NOW, &[]).await;
    let row = r.started().await;
    for (n, wait) in [10, 20, 40, 80, 160, 300, 300].into_iter().enumerate() {
        let got = r.exited(&row.id).await;
        assert_eq!((got.status.as_str(), got.error), ("recording", None));
        r.tick_after(wait - 1).await;
        assert_eq!(r.spawns(), n + 1, "dialed before {wait} s");
        r.tick_after(1).await;
        wait_for(|| r.spawns() == n + 2).await;
    }
    let got = r.exited(&row.id).await;
    assert_eq!(got.status, "failed");
    assert_eq!(
        got.error.as_deref(),
        Some("ffmpeg exited code=1 signal= (gave up after 8 tries)")
    );
    r.tick_after(600).await;
    assert_eq!(r.spawns(), 8);
    assert!(!r.slot_held(&row.id));
}

/// Every redial until the recorder gives up, an hour before the window closes.
async fn given_up(r: &Rig) -> Recording {
    let row = r.started().await;
    for deaths in 1..MAX_DEATHS {
        assert_eq!(r.exited(&row.id).await.status, "recording");
        r.tick_after(retry_delay(deaths).num_seconds()).await;
        wait_for(|| r.spawns() == deaths as usize + 1).await;
    }
    r.exited(&row.id).await
}

/// An event channel that goes off air before its padded window closes: every
/// redial is answered and ends at once, with ffmpeg exiting 0.
#[tokio::test]
async fn a_channel_that_goes_off_air_early_leaves_a_playable_recording() {
    // The first ffmpeg records; the redials get nothing more.
    let run = format!("{COUNTED}[ \"$out\" = pipe:1 ] || cat \"$c/media\" > \"$out\"\nexit 0\n");
    let r = rig(&run, NOW, &[]).await;
    std::fs::write(r.stub.dir.path().join("ctl/media"), ts_packet(90)).unwrap();
    let got = given_up(&r).await;
    // No error: the web app shows one on any row that has it.
    assert_eq!((got.status.as_str(), got.error), ("completed", None));
    let file = std::fs::read(got.file_path.unwrap()).unwrap();
    assert_eq!(file, ts_packet(90));
    r.tick_after(600).await;
    assert_eq!(r.spawns(), MAX_DEATHS as usize);
    assert!(!r.slot_held(&got.id));
}

#[tokio::test]
async fn a_channel_that_never_sent_anything_fails_with_the_reason() {
    let r = rig(&format!("{COUNTED}{NO_FILE}exit 0\n"), NOW, &[]).await;
    let got = given_up(&r).await;
    assert_eq!(got.status, "failed");
    assert_eq!(
        got.error.as_deref(),
        Some("the channel's stream ended early (gave up after 8 tries)")
    );
}

#[tokio::test]
async fn a_healthy_run_starts_the_delays_over() {
    let (r, _) = recording_rig().await;
    let row = r.started().await;
    r.crash(&row.id).await;
    r.tick_after(10).await;
    // Dies at once: the second delay. Then lives five minutes: the first.
    r.crash(&row.id).await;
    r.tick_after(19).await;
    assert_eq!(r.spawns(), 2);
    r.tick_after(1).await;
    r.ready().await;
    *r.clock.lock().unwrap() += HEALTHY_RUN;
    r.crash(&row.id).await;
    r.tick_after(10).await;
    r.ready().await;
    assert_eq!(r.spawns(), 4);
    r.rec.stop(&row.id).await;
}

#[tokio::test]
async fn a_stream_that_ends_early_is_an_interruption_not_a_finished_recording() {
    // ffmpeg exits 0 when the provider closes the connection.
    let r = rig(&format!("{COUNTED}exit 0\n"), NOW, &[]).await;
    let row = r.started().await;
    assert_eq!(r.exited(&row.id).await.status, "recording");
    r.tick_after(10).await;
    wait_for(|| r.spawns() == 2).await;
}

#[tokio::test]
async fn a_window_that_closes_in_the_gap_keeps_what_was_recorded() {
    let (r, _) = recording_rig().await;
    let row = r.started().await;
    r.crash(&row.id).await;
    tick(&r.pool, &r.rec, t(AFTER_WINDOW)).await.unwrap();
    let got = status(&r.pool, &row.id).await;
    assert_eq!((got.status.as_str(), got.error), ("completed", None));
    assert_eq!(r.spawns(), 1);
    // With nothing recorded it fails, and says what ffmpeg died of.
    let r = rig(&format!("{NO_FILE}exit 1\n"), NOW, &[]).await;
    let row = r.started().await;
    r.exited(&row.id).await;
    tick(&r.pool, &r.rec, t(AFTER_WINDOW)).await.unwrap();
    let got = status(&r.pool, &row.id).await;
    assert_eq!(got.status, "failed");
    assert_eq!(got.error.as_deref(), Some("ffmpeg exited code=1 signal="));
}

#[tokio::test]
async fn a_service_restarted_in_the_gap_resumes_the_same_file() {
    let (r, packet) = recording_rig().await;
    let row = r.started().await;
    r.crash(&row.id).await;
    // The next process: same database and directory, no memory of the gap.
    let (dir, bin) = (r.stub.rec_dir(), r.stub.bin());
    let config = Arc::new(test_config(&[
        ("DVR_ENABLED", "1"),
        ("DVR_DIR", &dir),
        ("IPTV_FFMPEG_BIN", &bin),
        ("XTREAM_HOST", "https://prov.example"),
        ("XTREAM_USERNAME", "u"),
        ("XTREAM_PASSWORD", "p"),
    ]));
    let state = AppState::new(r.pool.clone(), config.clone());
    let next = FfmpegRecorder::with_clock(
        r.pool.clone(),
        &config,
        state.streams.tracker.clone(),
        state.streams.live.remux.clone(),
        Box::new(|| t(NOW)),
        NO_BACKSTOP,
        Duration::from_secs(60),
    );
    tick(&r.pool, &next, t(NOW)).await.unwrap();
    r.ready().await;
    let kept = std::fs::read(r.rec.file_path_for(&row.id)).unwrap();
    assert_eq!(kept, [&packet[..], &packet[..], &packet[..100]].concat());
    next.stop(&row.id).await;
}

/// Cancels the row from inside `start`, as a DELETE racing the tick does.
struct CancelledWhileStarting(FakeRecorder, SqlitePool);

impl Recorder for CancelledWhileStarting {
    fn start(&self, rec: &Recording) -> Result<Option<String>, String> {
        tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(cancel(&self.1, &rec.id, t(NOW)))
        })
        .unwrap();
        self.0.start(rec)
    }
    fn stop(&self, id: &str) -> impl Future<Output = ()> + Send {
        self.0.stop(id)
    }
    fn running(&self) -> HashSet<String> {
        self.0.running()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_that_races_the_start_stops_what_was_started() {
    let (pool, _d) = pool().await;
    let a = sched(&pool, 1, S11, S13).await;
    let rec = CancelledWhileStarting(FakeRecorder::default(), pool.clone());
    tick(&pool, &rec, t(NOW)).await.unwrap();
    assert_eq!(rec.0.stopped(), vec![a.id.clone()]);
    assert_eq!(status(&pool, &a.id).await.status, "cancelled");
}

#[test]
fn a_resume_point_is_the_last_timestamp_of_the_whole_packets() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("a.ts");
    let at = |bytes: &[u8]| {
        std::fs::write(&file, bytes).unwrap();
        resume_point(&file).unwrap().map(|p| (p.len, p.offset_secs))
    };
    assert!(resume_point(&dir.path().join("none.ts")).unwrap().is_none());
    assert_eq!(at(&[]), None);
    assert_eq!(at(&ts_packet(5)[..187]), None);
    let (a, b) = (ts_packet(50_000), ts_packet(49_999));
    // B-frames: the last packet is not the latest picture.
    assert_eq!(
        at(&[&a[..], &b, &a[..40]].concat()),
        Some((376, Some(49_998.7)))
    );
    // PAT only: nothing stamped.
    let mut pat = vec![0x47, 0x40, 0, 0x10];
    pat.resize(TS_PACKET, 0xFF);
    assert_eq!(at(&pat), Some((188, None)));
    // Longer than the searched tail.
    let mut long = ts_packet(1).repeat(PTS_TAIL as usize / TS_PACKET + 10);
    long.extend(ts_packet(7));
    assert_eq!(at(&long), Some((long.len() as u64, Some(5.7))));
}

/// The real thing: a recording cut mid-packet, continued by ffmpeg with the
/// resume argv, plays through as one file on one timeline.
#[cfg(feature = "requires-ffmpeg")]
#[test]
fn real_ffmpeg_appends_to_an_interrupted_recording_on_one_timeline() {
    let dir = tempfile::tempdir().unwrap();
    let path = |n: &str| dir.path().join(n).to_string_lossy().into_owned();
    let (feed, rec) = (path("feed.ts"), path("rec.ts"));
    let made = std::process::Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=320x180:r=25",
        ])
        .args(["-f", "lavfi", "-i", "sine=sample_rate=48000", "-t", "10"])
        .args(["-c:v", "libx264", "-preset", "ultrafast", "-g", "25"])
        .args(["-bf", "2", "-pix_fmt", "yuv420p", "-c:a", "aac"])
        .args(["-f", "mpegts", &feed])
        .status()
        .unwrap();
    assert!(made.success());
    let record = |out: Output, stdout: Stdio| {
        // The feed is a file here: only the protocol list differs.
        let mut args = build_record_args(&feed, out, 60.0, &[]);
        let list = args
            .iter()
            .position(|a| a == "-protocol_whitelist")
            .unwrap()
            + 1;
        args[list] = "file,pipe".into();
        let mut cmd = std::process::Command::new("ffmpeg");
        assert!(cmd.args(args).stdout(stdout).status().unwrap().success());
    };
    record(Output::File(&rec), Stdio::null());
    let whole = std::fs::metadata(&rec).unwrap().len();
    let f = std::fs::OpenOptions::new().write(true).open(&rec).unwrap();
    f.set_len(whole / 2 + 77).unwrap();

    let p = resume_point(rec.as_ref()).unwrap().unwrap();
    let offset_secs = p.offset_secs.unwrap();
    assert!((2.0..8.0).contains(&offset_secs), "{offset_secs}");
    let end = append_to(rec.as_ref(), p.len).unwrap();
    record(Output::Append { offset_secs }, end.into());

    let probe = std::process::Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "v:0", "-show_entries"])
        .args(["packet=dts_time", "-of", "csv=p=0", &rec])
        .output()
        .unwrap();
    let dts: Vec<f64> = String::from_utf8(probe.stdout)
        .unwrap()
        .lines()
        .filter_map(|l| l.trim_end_matches(',').parse().ok())
        .collect();
    // Both parts are there: the second alone has 250 pictures.
    assert!(dts.len() > 300, "{}", dts.len());
    for w in dts.windows(2) {
        assert!(w[1] > w[0] && w[1] - w[0] < 0.5, "{w:?}");
    }
}

#[tokio::test]
async fn an_exit_after_a_cancel_keeps_cancelled_and_removes_the_partial() {
    let r = rig(": > \"$out\"\nexec sleep 30\n", NOW, &[]).await;
    let row = r.started().await;
    let file = r.rec.file_path_for(&row.id);
    wait_for(|| file.exists()).await;
    mark_status(&r.pool, &row.id, "cancelled", None, None, t(NOW))
        .await
        .unwrap();
    r.rec.stop(&row.id).await;
    assert_eq!(status(&r.pool, &row.id).await.status, "cancelled");
    assert!(!file.exists());
    // Not double-handled on a failing exit either.
    let r = rig("exit 1\n", NOW, &[]).await;
    let row = sched(&r.pool, 7, S11, S13).await;
    mark_status(&r.pool, &row.id, "cancelled", None, None, t(NOW))
        .await
        .unwrap();
    assert!(r.rec.start(&row).unwrap().is_some());
    assert_eq!(r.exited(&row.id).await.status, "cancelled");
}

#[tokio::test]
async fn stderr_with_creds_is_scrubbed_without_disturbing_the_recording() {
    let r = rig(
        "echo 'error opening https://prov.example/live/u/p/7.ts' >&2\nexit 0\n",
        "2026-06-17T12:59:45.000Z",
        &[],
    )
    .await;
    let row = r.started().await;
    assert_eq!(r.exited(&row.id).await.status, "completed");
}

#[tokio::test]
async fn a_spawn_error_fails_the_row_and_releases_the_slot() {
    let (pool, _d) = pool().await;
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("no-ffmpeg").to_string_lossy().into_owned();
    let rec_dir = dir.path().join("rec").to_string_lossy().into_owned();
    let state = AppState::new(
        pool.clone(),
        Arc::new(test_config(&[
            ("DVR_ENABLED", "1"),
            ("DVR_DIR", rec_dir.as_str()),
            ("IPTV_FFMPEG_BIN", missing.as_str()),
            ("XTREAM_HOST", "https://prov.example"),
            // Not one letter: the scrubber would redact it inside the message.
            ("XTREAM_USERNAME", "user1"),
            ("XTREAM_PASSWORD", "pass1"),
        ])),
    );
    let rec = state.dvr.clone().unwrap();
    let row = sched(
        &pool,
        9,
        "2000-01-01T00:00:00.000Z",
        "2099-01-01T00:00:00.000Z",
    )
    .await;
    tick(&pool, &rec, Utc::now()).await.unwrap();
    let got = status(&pool, &row.id).await;
    assert_eq!(got.status, "failed");
    assert!(got.error.unwrap().contains("No such file"), "ENOENT");
    assert!(!rec.running().contains(&row.id));
    assert!(!state.streams.tracker.has(&record_session_id(&row.id)));
}

#[tokio::test]
async fn stop_resolves_only_once_ffmpeg_has_exited() {
    let r = rig(HELD_TERM, NOW, &[]).await;
    let row = r.started().await;
    r.ready().await;
    let stopping = tokio::spawn({
        let rec = r.rec.clone();
        let id = row.id.clone();
        async move { rec.stop(&id).await }
    });
    r.flushing().await;
    assert!(!stopping.is_finished(), "ffmpeg is still flushing");
    r.flush();
    stopping.await.unwrap();
    assert!(!r.rec.running().contains(&row.id));
    // Unknown and already-exited ids resolve at once.
    tokio::time::timeout(Duration::from_millis(50), r.rec.stop("unknown"))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_millis(50), r.rec.stop(&row.id))
        .await
        .unwrap();
}

#[tokio::test]
async fn sigkill_backstop_fires_only_while_ffmpeg_still_runs() {
    // Ignores SIGTERM: killed after the (test) 1 s grace.
    let r = rig_with_grace(
        "trap '' TERM\ntouch \"$c/ready\"\nexec sleep 30\n",
        AFTER_WINDOW,
        &[],
        Duration::from_secs(1),
    )
    .await;
    let row = r.started().await;
    r.ready().await;
    tokio::time::timeout(Duration::from_secs(3), r.rec.stop(&row.id))
        .await
        .unwrap();
    let got = status(&r.pool, &row.id).await;
    assert_eq!(got.status, "failed");
    assert_eq!(
        got.error.as_deref(),
        Some("ffmpeg exited code=null signal=SIGKILL")
    );
    // Obeys SIGTERM: never escalated.
    let r = rig(UNTIL_TERM, AFTER_WINDOW, &[]).await;
    let row = r.started().await;
    r.ready().await;
    r.rec.stop(&row.id).await;
    let got = status(&r.pool, &row.id).await;
    assert_eq!(got.status, "completed");
    assert_eq!(got.error, None);
}

#[tokio::test]
async fn tick_waits_for_the_real_exit_before_completing() {
    let r = rig(HELD_TERM, AFTER_WINDOW, &[]).await;
    let row = r.started().await;
    r.ready().await;
    let ticking = tokio::spawn({
        let (pool, rec) = (r.pool.clone(), r.rec.clone());
        async move { tick(&pool, &rec, t(AFTER_WINDOW)).await.unwrap() }
    });
    r.flushing().await;
    // Signalled but still writing: not completed yet.
    assert_eq!(status(&r.pool, &row.id).await.status, "recording");
    assert!(!ticking.is_finished());
    r.flush();
    ticking.await.unwrap();
    assert_eq!(status(&r.pool, &row.id).await.status, "completed");
    assert!(!r.rec.running().contains(&row.id));
}

#[tokio::test]
async fn a_stopped_recording_that_exits_non_zero_stays_failed() {
    let r = rig(
        "trap 'kill $! 2>/dev/null; exit 1' TERM\ntouch \"$c/ready\"\nsleep 30 &\nwait\n",
        AFTER_WINDOW,
        &[],
    )
    .await;
    let row = r.started().await;
    r.ready().await;
    tick(&r.pool, &r.rec, t(AFTER_WINDOW)).await.unwrap();
    let got = status(&r.pool, &row.id).await;
    assert_eq!(got.status, "failed");
    assert!(got.error.unwrap().contains("code=1"));
}

// ---- upstream accounting ------------------------------------------------------------

#[tokio::test]
async fn defers_while_a_viewer_holds_the_one_upstream_then_records() {
    let r = rig(UNTIL_TERM, NOW, &[("IPTV_MAX_UPSTREAM_CONNECTIONS", "1")]).await;
    let row = sched(&r.pool, 9, S11, S13).await;
    let tracker = &r.state.streams.tracker;
    tracker
        .try_acquire(Acquire {
            sub: "plex:viewer".into(),
            session_id: "live:1:plex:viewer:1".into(),
            kind: Kind::Remux,
            resource_id: "1".into(),
            ip: None,
            title: None,
            kind_cap: None,
            replace_live: false,
        })
        .unwrap();
    tick(&r.pool, &r.rec, t(NOW)).await.unwrap();
    assert!(r.rec.running().is_empty(), "no ffmpeg over the cap");
    assert_eq!(status(&r.pool, &row.id).await.status, "scheduled");

    tracker.release("live:1:plex:viewer:1");
    tick(&r.pool, &r.rec, t(NOW)).await.unwrap();
    assert!(r.rec.running().contains(&row.id));
    assert_eq!(status(&r.pool, &row.id).await.status, "recording");
    let slot = tracker
        .list()
        .into_iter()
        .find(|s| s.session_id == record_session_id(&row.id))
        .unwrap();
    assert_eq!((slot.kind, slot.resource_id.as_str()), (Kind::Live, "9"));
    assert_eq!(slot.sub, format!("dvr:{}", row.id));
    r.rec.stop(&row.id).await;
}

#[tokio::test]
async fn defers_when_the_tracker_is_full_of_vod_sessions() {
    let r = rig(UNTIL_TERM, NOW, &[("IPTV_MAX_UPSTREAM_CONNECTIONS", "1")]).await;
    let row = sched(&r.pool, 9, S11, S13).await;
    let tracker = &r.state.streams.tracker;
    // VOD opens no provider connection, so only tryAcquire stands in the way.
    for i in 0..r.state.config.iptv_max_concurrent_streams {
        tracker
            .try_acquire(Acquire {
                sub: format!("plex:vod{i}"),
                session_id: format!("vod:{i}"),
                kind: Kind::Vod,
                resource_id: format!("v{i}"),
                ip: None,
                title: None,
                kind_cap: None,
                replace_live: false,
            })
            .unwrap();
    }
    tick(&r.pool, &r.rec, t(NOW)).await.unwrap();
    assert!(r.rec.running().is_empty());
    assert_eq!(status(&r.pool, &row.id).await.status, "scheduled");
    assert!(!r.slot_held(&row.id), "no phantom slot");

    tracker.release("vod:0");
    tick(&r.pool, &r.rec, t(NOW)).await.unwrap();
    assert_eq!(status(&r.pool, &row.id).await.status, "recording");
    r.rec.stop(&row.id).await;
}

#[tokio::test]
async fn the_slot_is_released_when_ffmpeg_exits_and_heartbeats_while_it_runs() {
    let r = rig("exit 0\n", NOW, &[]).await;
    let row = sched(&r.pool, 9, S11, S13).await;
    assert!(r.rec.start(&row).unwrap().is_some());
    r.exited(&row.id).await;
    assert!(!r.slot_held(&row.id));

    let r = rig(UNTIL_TERM, NOW, &[]).await;
    let row = r.started().await;
    assert!(r.slot_held(&row.id));
    r.rec.heartbeat();
    r.rec.stop(&row.id).await;
    assert!(!r.slot_held(&row.id));
}

// ---- routes -------------------------------------------------------------------------

pub(crate) struct App {
    pub(crate) app: Router,
    pub(crate) pool: SqlitePool,
    pub(crate) state: AppState,
    pub(crate) dir: tempfile::TempDir,
    pub(crate) stub: Stub,
}

pub(crate) struct Res {
    pub(crate) status: StatusCode,
    headers: HeaderMap,
    body: Bytes,
}

impl Res {
    pub(crate) fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap()
    }
    fn header(&self, k: &str) -> &str {
        self.headers.get(k).unwrap().to_str().unwrap()
    }
}

fn bearer(sub: &str, role: &str) -> String {
    let now = Utc::now().timestamp();
    let claims = InternalClaims {
        iss: "eex".into(),
        sub: sub.into(),
        role: role.into(),
        auth_mode: "plex".into(),
        server_id: "srv".into(),
        device_id: None,
        req_id: "r1".into(),
        iat: now,
        exp: now + 60,
    };
    format!(
        "Bearer {}",
        internal_principal::encrypt_with_secret(PRINCIPAL_SECRET.as_bytes(), &claims)
    )
}

pub(crate) async fn app_with(mode: &str, dvr: &str) -> App {
    let stub = Stub::new(": > \"$out\"\nexec sleep 30\n");
    let (pool, dir) = pool().await;
    let (bin, rec_dir) = (stub.bin(), stub.rec_dir());
    let config = test_config(&[
        ("MEDIA_INTERNAL_PRINCIPAL_MODE", mode),
        ("INTERNAL_PRINCIPAL_SECRET", PRINCIPAL_SECRET),
        ("DVR_ENABLED", dvr),
        ("DVR_DIR", rec_dir.as_str()),
        ("IPTV_FFMPEG_BIN", bin.as_str()),
        ("XTREAM_HOST", "https://prov.example"),
        ("XTREAM_USERNAME", "u"),
        ("XTREAM_PASSWORD", "p"),
    ]);
    let state = AppState::new(pool.clone(), Arc::new(config));
    App {
        app: router(state.clone()),
        pool,
        state,
        dir,
        stub,
    }
}

pub(crate) async fn app() -> App {
    app_with("enforce", "1").await
}

const FUTURE_START: &str = "2099-01-01T10:00:00.000Z";
const FUTURE_STOP: &str = "2099-01-01T11:00:00.000Z";

fn body(channel: i64, start: &str, stop: &str) -> String {
    json!({
        "channel_stream_id": channel,
        "channel_name": "BBC One",
        "title": "News",
        "start_utc": start,
        "stop_utc": stop,
    })
    .to_string()
}

fn valid_body() -> String {
    body(42, FUTURE_START, FUTURE_STOP)
}

impl App {
    pub(crate) async fn call(
        &self,
        method: Method,
        uri: &str,
        who: Option<(&str, &str)>,
        headers: &[(&str, &str)],
        body: &str,
    ) -> Res {
        let mut req = axum::http::Request::builder().method(method).uri(uri);
        if let Some((sub, role)) = who {
            req = req.header(header::AUTHORIZATION, bearer(sub, role));
        }
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let res = self
            .app
            .clone()
            .oneshot(req.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        Res {
            status: res.status(),
            headers: res.headers().clone(),
            body: axum::body::to_bytes(res.into_body(), usize::MAX)
                .await
                .unwrap(),
        }
    }

    /// As the admin `plex:42`.
    pub(crate) async fn admin(&self, method: Method, uri: &str, body: &str) -> Res {
        self.call(method, uri, Some(("plex:42", "admin")), &[], body)
            .await
    }

    async fn post(&self, body: &str) -> Res {
        self.admin(Method::POST, "/api/dvr/recordings", body).await
    }

    pub(crate) async fn get(&self, uri: &str) -> Res {
        self.call(Method::GET, uri, Some(("plex:42", "user")), &[], "")
            .await
    }

    async fn play(&self, id: &str, range: Option<&str>) -> Res {
        let headers: Vec<(&str, &str)> = range.map(|r| ("range", r)).into_iter().collect();
        self.call(
            Method::GET,
            &format!("/api/dvr/recordings/{id}/play"),
            Some(("plex:42", "user")),
            &headers,
            "",
        )
        .await
    }

    /// A completed recording over a real file of `bytes` bytes.
    pub(crate) async fn completed(&self, bytes: usize) -> (String, PathBuf) {
        let file = self
            .dir
            .path()
            .join(format!("{}.ts", ulid::Ulid::generate()));
        std::fs::write(&file, vec![1u8; bytes]).unwrap();
        let r = schedule(
            &self.pool,
            &input(42.0, FUTURE_START, FUTURE_STOP),
            Utc::now(),
        )
        .await
        .unwrap();
        mark_status(
            &self.pool,
            &r.id,
            "completed",
            Some(file.to_str().unwrap()),
            None,
            Utc::now(),
        )
        .await
        .unwrap();
        (r.id, file)
    }
}

#[tokio::test]
async fn dvr_routes_exist_only_with_dvr_enabled() {
    let a = app_with("enforce", "0").await;
    assert!(a.state.dvr.is_none());
    assert_eq!(
        a.get("/api/dvr/recordings").await.status,
        StatusCode::NOT_FOUND
    );
    let a = app().await;
    assert_eq!(a.get("/api/dvr/recordings").await.status, StatusCode::OK);
    // Behind the principal layer like every /api route.
    let res = a
        .call(Method::GET, "/api/dvr/recordings", None, &[], "")
        .await;
    assert_eq!(res.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn post_schedules_validates_and_refuses_bad_json() {
    let a = app().await;
    let res = a.post(&valid_body()).await;
    assert_eq!(res.status, StatusCode::CREATED);
    assert_eq!(res.json()["recording"]["status"], "scheduled");
    assert_eq!(res.json()["recording"]["title"], "News");

    let res = a
        .post(&body(
            42,
            "2000-01-01T00:00:00.000Z",
            "2000-01-01T01:00:00.000Z",
        ))
        .await;
    assert_eq!(res.status, StatusCode::BAD_REQUEST);
    assert_eq!(res.json()["error"], "already_ended");

    let res = a.post("{not json").await;
    assert_eq!(res.status, StatusCode::BAD_REQUEST);
    assert_eq!(res.json()["error"], "invalid_json");

    // Not an admin.
    let res = a
        .call(
            Method::POST,
            "/api/dvr/recordings",
            Some(("plex:7", "user")),
            &[],
            &valid_body(),
        )
        .await;
    assert_eq!(res.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn post_refuses_an_overlap_on_the_same_channel_but_not_back_to_back() {
    let a = app().await;
    assert_eq!(a.post(&valid_body()).await.status, StatusCode::CREATED);
    let clash = a
        .post(&body(
            42,
            "2099-01-01T10:30:00.000Z",
            "2099-01-01T12:00:00.000Z",
        ))
        .await;
    assert_eq!(clash.status, StatusCode::BAD_REQUEST);
    assert_eq!(clash.json()["error"], "channel_overlap");
    let next_up = a
        .post(&body(42, FUTURE_STOP, "2099-01-01T12:00:00.000Z"))
        .await;
    assert_eq!(next_up.status, StatusCode::CREATED);
    let other_channel = a.post(&body(99, FUTURE_START, FUTURE_STOP)).await;
    assert_eq!(other_channel.status, StatusCode::CREATED);
}

#[tokio::test]
async fn post_may_overlap_a_cancelled_or_completed_recording() {
    let a = app().await;
    let first = a.post(&valid_body()).await.json();
    let id = first["recording"]["id"].as_str().unwrap();
    a.admin(Method::DELETE, &format!("/api/dvr/recordings/{id}"), "")
        .await;
    let done = schedule(&a.pool, &input(42.0, FUTURE_START, FUTURE_STOP), Utc::now())
        .await
        .unwrap();
    mark_status(&a.pool, &done.id, "completed", None, None, Utc::now())
        .await
        .unwrap();
    assert_eq!(a.post(&valid_body()).await.status, StatusCode::CREATED);
}

#[tokio::test]
async fn get_lists_and_fetches_one_or_404s() {
    let a = app().await;
    let created = a.post(&valid_body()).await.json();
    let list = a.get("/api/dvr/recordings").await;
    assert_eq!(list.json()["recordings"].as_array().unwrap().len(), 1);
    let id = created["recording"]["id"].as_str().unwrap();
    let one = a.get(&format!("/api/dvr/recordings/{id}")).await;
    assert_eq!(one.status, StatusCode::OK);
    assert_eq!(one.json()["recording"]["id"], id);
    let missing = a.get("/api/dvr/recordings/nope").await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    assert_eq!(missing.json()["error"], "not_found");
}

#[tokio::test]
async fn delete_cancels_scheduled_and_404s_unknown() {
    let a = app().await;
    let created = a.post(&valid_body()).await.json();
    let id = created["recording"]["id"].as_str().unwrap();
    let del = a
        .admin(Method::DELETE, &format!("/api/dvr/recordings/{id}"), "")
        .await;
    assert_eq!(del.json()["status"], "cancelled");
    let gone = a
        .admin(Method::DELETE, "/api/dvr/recordings/nope", "")
        .await;
    assert_eq!(gone.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn activity_counts_a_running_recording_and_needs_a_principal() {
    let a = app().await;
    let ask = || {
        a.call(
            Method::GET,
            "/internal/activity",
            Some(("service:x", "service")),
            &[],
            "",
        )
    };
    let anon = a
        .call(Method::GET, "/internal/activity", None, &[], "")
        .await;
    assert_eq!(anon.status, StatusCode::UNAUTHORIZED);
    assert_eq!(ask().await.json(), json!({ "active": 0 }));
    let rec = a.state.dvr.clone().unwrap();
    let row = sched(
        &a.pool,
        42,
        "2000-01-01T00:00:00.000Z",
        "2099-01-01T00:00:00.000Z",
    )
    .await;
    tick(&a.pool, &rec, Utc::now()).await.unwrap();
    assert_eq!(ask().await.json(), json!({ "active": 1 }));
    rec.stop(&row.id).await;
    assert_eq!(ask().await.json(), json!({ "active": 0 }));
}

#[tokio::test]
async fn delete_of_an_in_flight_recording_stops_ffmpeg_and_removes_the_partial() {
    let a = app().await;
    let rec = a.state.dvr.clone().unwrap();
    let row = schedule(
        &a.pool,
        &input(42.0, "2000-01-01T00:00:00.000Z", "2099-01-01T00:00:00.000Z"),
        Utc::now(),
    )
    .await
    .unwrap();
    tick(&a.pool, &rec, Utc::now()).await.unwrap();
    assert_eq!(status(&a.pool, &row.id).await.status, "recording");
    let file = rec.file_path_for(&row.id);
    wait_for(|| file.exists()).await;
    assert!(!a.stub.argv().is_empty());

    let del = a
        .admin(
            Method::DELETE,
            &format!("/api/dvr/recordings/{}", row.id),
            "",
        )
        .await;
    assert_eq!(del.json()["status"], "cancelled");
    wait_for(|| !rec.running().contains(&row.id)).await;
    assert!(!file.exists());
    assert!(!a.state.streams.tracker.has(&record_session_id(&row.id)));
}

/// v0.9.0 stored `data/recordings/<id>.ts`, relative to a folder that is gone.
#[tokio::test]
async fn a_recording_from_before_a_move_is_found_by_its_name() {
    let a = app().await;
    let (id, made) = a.completed(1000).await;
    let name = made.file_name().unwrap().to_str().unwrap();
    let file = std::path::Path::new(&a.state.config.dvr_dir).join(name);
    std::fs::create_dir_all(&a.state.config.dvr_dir).unwrap();
    std::fs::rename(&made, &file).unwrap();
    let old = format!("data/recordings/{name}");
    mark_status(&a.pool, &id, "completed", Some(&old), None, Utc::now())
        .await
        .unwrap();
    assert_eq!(a.play(&id, None).await.status, StatusCode::OK);
    a.admin(Method::DELETE, &format!("/api/dvr/recordings/{id}"), "")
        .await;
    assert!(!file.exists());
}

#[tokio::test]
async fn delete_between_two_ffmpegs_removes_the_partial_and_dials_no_more() {
    let a = app().await;
    let rec = a.state.dvr.clone().unwrap();
    let row = schedule(
        &a.pool,
        &input(42.0, "2000-01-01T00:00:00.000Z", "2099-01-01T00:00:00.000Z"),
        Utc::now(),
    )
    .await
    .unwrap();
    tick(&a.pool, &rec, Utc::now()).await.unwrap();
    let file = rec.file_path_for(&row.id);
    wait_for(|| file.exists()).await;
    kill(a.stub.pid(), libc::SIGKILL);
    wait_for(|| !rec.running().contains(&row.id)).await;
    assert_eq!(status(&a.pool, &row.id).await.status, "recording");
    assert!(file.exists());

    let uri = format!("/api/dvr/recordings/{}", row.id);
    let del = a.admin(Method::DELETE, &uri, "").await;
    assert_eq!(del.json()["status"], "cancelled");
    wait_for(|| !file.exists()).await;
    assert!(rec.0.gaps.lock().unwrap().is_empty());
    tick(&a.pool, &rec, Utc::now()).await.unwrap();
    assert!(rec.running().is_empty());
    assert_eq!(status(&a.pool, &row.id).await.status, "cancelled");
}

#[tokio::test]
async fn delete_of_a_completed_recording_removes_the_file() {
    let a = app().await;
    let (id, file) = a.completed(1000).await;
    let del = a
        .admin(Method::DELETE, &format!("/api/dvr/recordings/{id}"), "")
        .await;
    assert_eq!(del.json()["status"], "deleted");
    assert!(!file.exists());
}

#[tokio::test]
async fn delete_and_post_429_past_the_mutate_bucket() {
    let a = app().await;
    let cap = a.state.config.arr_mutate_rate_capacity as usize;
    let mut statuses = Vec::new();
    for _ in 0..=cap {
        statuses.push(
            a.admin(Method::DELETE, "/api/dvr/recordings/nope", "")
                .await
                .status,
        );
    }
    assert!(
        statuses[..cap]
            .iter()
            .all(|s| *s != StatusCode::TOO_MANY_REQUESTS)
    );
    assert_eq!(statuses[cap], StatusCode::TOO_MANY_REQUESTS);

    let a = app().await;
    let mut last = None;
    for i in 0..=cap {
        // Distinct channels so the overlap gate never answers first.
        let res = a
            .post(&body(1000 + i as i64, FUTURE_START, FUTURE_STOP))
            .await;
        if i < cap {
            assert_ne!(res.status, StatusCode::TOO_MANY_REQUESTS);
        }
        last = Some(res);
    }
    let last = last.unwrap();
    assert_eq!(last.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(last.json()["error"], "rate_limited");
    assert!(last.headers.contains_key(header::RETRY_AFTER));
    // The limiter refused before the handler: nothing extra was scheduled.
    let listed = a.get("/api/dvr/recordings").await.json();
    assert_eq!(listed["recordings"].as_array().unwrap().len(), cap);
}

#[tokio::test]
async fn play_404s_until_completed_and_when_the_file_is_missing() {
    let a = app().await;
    let r = schedule(&a.pool, &input(42.0, FUTURE_START, FUTURE_STOP), Utc::now())
        .await
        .unwrap();
    let res = a.play(&r.id, None).await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);
    assert_eq!(res.json()["error"], "not_ready");
    let gone = a.dir.path().join("gone.ts");
    mark_status(
        &a.pool,
        &r.id,
        "completed",
        Some(gone.to_str().unwrap()),
        None,
        Utc::now(),
    )
    .await
    .unwrap();
    let res = a.play(&r.id, None).await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);
    assert_eq!(res.json()["error"], "file_missing");
}

#[tokio::test]
async fn play_serves_full_ranged_and_unsatisfiable() {
    let a = app().await;
    let (id, _) = a.completed(1000).await;
    let full = a.play(&id, None).await;
    assert_eq!(full.status, StatusCode::OK);
    assert_eq!(full.header("content-length"), "1000");
    assert_eq!(full.header("accept-ranges"), "bytes");
    assert_eq!(full.header("content-type"), "video/mp2t");
    assert_eq!(full.body.len(), 1000);

    let ranged = a.play(&id, Some("bytes=0-99")).await;
    assert_eq!(ranged.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(ranged.header("content-range"), "bytes 0-99/1000");
    assert_eq!(ranged.header("content-length"), "100");
    assert_eq!(ranged.body.len(), 100);

    let bad = a.play(&id, Some("bytes=5000-6000")).await;
    assert_eq!(bad.status, StatusCode::RANGE_NOT_SATISFIABLE);
}

#[tokio::test]
async fn play_honours_suffix_open_ended_and_past_eof_ranges() {
    let a = app().await;
    let file = a.dir.path().join("ranges.ts");
    // Distinct bytes, so the served slice can be checked, not just its length.
    std::fs::write(
        &file,
        (0..1000u32).map(|i| (i % 251) as u8).collect::<Vec<_>>(),
    )
    .unwrap();
    let r = schedule(&a.pool, &input(42.0, FUTURE_START, FUTURE_STOP), Utc::now())
        .await
        .unwrap();
    mark_status(
        &a.pool,
        &r.id,
        "completed",
        Some(file.to_str().unwrap()),
        None,
        Utc::now(),
    )
    .await
    .unwrap();
    let expect = |res: &Res, status: StatusCode, range: &str| {
        assert_eq!(res.status, status);
        assert_eq!(res.header("content-range"), range);
    };
    let suffix = a.play(&r.id, Some("bytes=-100")).await;
    expect(&suffix, StatusCode::PARTIAL_CONTENT, "bytes 900-999/1000");
    assert_eq!(suffix.header("content-length"), "100");
    let want: Vec<u8> = (900..1000u32).map(|i| (i % 251) as u8).collect();
    assert_eq!(suffix.body.as_ref(), want.as_slice());

    let big = a.play(&r.id, Some("bytes=-5000")).await;
    expect(&big, StatusCode::PARTIAL_CONTENT, "bytes 0-999/1000");
    let zero = a.play(&r.id, Some("bytes=-0")).await;
    expect(&zero, StatusCode::RANGE_NOT_SATISFIABLE, "bytes */1000");
    let past_eof = a.play(&r.id, Some("bytes=900-999999")).await;
    expect(&past_eof, StatusCode::PARTIAL_CONTENT, "bytes 900-999/1000");
    assert_eq!(past_eof.header("content-length"), "100");
    let open = a.play(&r.id, Some("bytes=900-")).await;
    expect(&open, StatusCode::PARTIAL_CONTENT, "bytes 900-999/1000");
    let at_eof = a.play(&r.id, Some("bytes=1000-")).await;
    expect(&at_eof, StatusCode::RANGE_NOT_SATISFIABLE, "bytes */1000");
    for bogus in ["bytes=-", "bytes=abc-def", "chunks=0-9"] {
        let res = a.play(&r.id, Some(bogus)).await;
        assert_eq!(res.status, StatusCode::OK, "{bogus}");
        assert_eq!(res.header("content-length"), "1000");
    }
}

// ---- grant + token play -------------------------------------------------------------

fn mint(kind: StreamKind, rid: &str) -> String {
    crate::playlist::sign(&"s".repeat(40), kind, rid, "plex:42", 60, None)
}

#[tokio::test]
async fn grant_mints_a_recording_token_bound_to_the_id_and_caller() {
    let a = app().await;
    let (id, _) = a.completed(1000).await;
    let res = a
        .call(
            Method::POST,
            &format!("/api/dvr/recordings/{id}/grant"),
            Some(("plex:42", "user")),
            &[],
            "",
        )
        .await;
    assert_eq!(res.status, StatusCode::OK);
    let b = res.json();
    assert_eq!(b["delivery"], "progressive");
    assert_eq!(b["mime"], "video/mp2t");
    let url = b["url"].as_str().unwrap();
    let prefix = format!("/api/dvr/recordings/{id}/play?t=");
    assert!(url.starts_with(&prefix), "{url}");
    let c = crate::playlist::verify(&"s".repeat(40), &url[prefix.len()..]).unwrap();
    assert_eq!(c.k, StreamKind::Recording);
    assert_eq!(c.rid, id);
    assert_eq!(c.sub, "plex:42");
    // The on-demand TTL, not the 300 s live one.
    assert_eq!(
        c.exp - c.iat,
        a.state.config.iptv_ondemand_token_ttl_secs as i64
    );
    assert!(c.exp - c.iat > 300);
}

#[tokio::test]
async fn grant_404s_missing_or_not_completed() {
    let a = app().await;
    let grant = |id: String| {
        let a = &a;
        async move {
            a.call(
                Method::POST,
                &format!("/api/dvr/recordings/{id}/grant"),
                Some(("plex:42", "user")),
                &[],
                "",
            )
            .await
        }
    };
    let missing = grant("nope".into()).await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    let r = schedule(&a.pool, &input(42.0, FUTURE_START, FUTURE_STOP), Utc::now())
        .await
        .unwrap();
    let not_ready = grant(r.id).await;
    assert_eq!(not_ready.status, StatusCode::NOT_FOUND);
    assert_eq!(not_ready.json()["error"], "not_ready");
}

#[tokio::test]
async fn play_takes_a_recording_token_without_a_principal_and_401s_without_either() {
    // Off posture: nothing forwards a principal, as for a cookieless client.
    let a = app_with("off", "1").await;
    let (id, _) = a.completed(1000).await;
    let uri = format!("/api/dvr/recordings/{id}/play");
    let none = a.call(Method::GET, &uri, None, &[], "").await;
    assert_eq!(none.status, StatusCode::UNAUTHORIZED);

    let tok = mint(StreamKind::Recording, &id);
    let full = a
        .call(Method::GET, &format!("{uri}?t={tok}"), None, &[], "")
        .await;
    assert_eq!(full.status, StatusCode::OK);
    assert_eq!(full.header("content-length"), "1000");
    assert_eq!(full.header("accept-ranges"), "bytes");
    let ranged = a
        .call(
            Method::GET,
            &format!("{uri}?t={tok}"),
            None,
            &[("range", "bytes=0-99")],
            "",
        )
        .await;
    assert_eq!(ranged.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(ranged.header("content-range"), "bytes 0-99/1000");
    assert_eq!(ranged.header("content-length"), "100");
}

#[tokio::test]
async fn play_rejects_a_token_for_another_recording_or_kind_and_a_malformed_one() {
    let a = app_with("off", "1").await;
    let (id, _) = a.completed(1000).await;
    let play = |t: String| {
        let a = &a;
        let uri = format!("/api/dvr/recordings/{id}/play?t={t}");
        async move { a.call(Method::GET, &uri, None, &[], "").await }
    };
    let other = play(mint(StreamKind::Recording, "some-other-id")).await;
    assert_eq!(other.status, StatusCode::UNAUTHORIZED);
    assert_eq!(other.json()["error"], "token_mismatch");
    let vod = play(mint(StreamKind::Vod, &id)).await;
    assert_eq!(vod.status, StatusCode::UNAUTHORIZED);
    assert_eq!(vod.json()["error"], "token_mismatch");
    let junk = play("not-a-real-token".into()).await;
    assert_eq!(junk.status, StatusCode::UNAUTHORIZED);
    assert_eq!(junk.json()["error"], "invalid_token");
}

// ---- parse_range properties (fix ad58b86) -------------------------------------------

mod range_props {
    use crate::dvr::parse_range;
    use proptest::prelude::*;

    /// A digit run as the parser reads it: past u64 it saturates.
    fn num(s: &str) -> u64 {
        s.parse::<u64>().unwrap_or(u64::MAX)
    }

    fn file_size() -> impl Strategy<Value = u64> {
        prop_oneof![Just(0u64), 1u64..4096, 4096u64..(1u64 << 40)]
    }

    proptest! {
        /// Fix ad58b86: a suffix range `bytes=-N` served the FIRST N bytes, a
        /// last-byte-pos past EOF was a 416, and `bytes=-` was a 206. Every
        /// served range now lies inside the file, a suffix range is the file's
        /// last bytes, a first-byte-pos inside the file is where the body starts,
        /// and an end past EOF clamps to the last byte.
        #[test]
        fn a_served_byte_range_lies_inside_the_file_and_honours_the_header(
            size in file_size(),
            a in "[0-9]{0,22}",
            b in "[0-9]{0,22}",
            pad in "[ ]{0,2}",
        ) {
            let header = format!("{pad}bytes={a}-{b}{pad}");
            let got = parse_range(Some(&header), size);
            if a.is_empty() && b.is_empty() {
                prop_assert_eq!(got, None, "{} is ignored, not a 206", header);
                return Ok(());
            }
            let got = got.expect("a digits-only range is never ignored");
            if let Ok((start, end)) = got {
                prop_assert!(start <= end && end < size, "{} on {}: {}-{}", header, size, start, end);
            }
            let want = if size == 0 {
                Err(())
            } else if a.is_empty() {
                // Suffix: the last N bytes, all of a file shorter than N; N = 0 asks for nothing.
                match num(&b) {
                    0 => Err(()),
                    n => Ok((size - n.min(size), size - 1)),
                }
            } else {
                let (start, end) = (num(&a), if b.is_empty() { size - 1 } else { num(&b).min(size - 1) });
                if start >= size || start > end { Err(()) } else { Ok((start, end)) }
            };
            prop_assert_eq!(got, want, "{} on {}", header, size);
        }

        /// Whatever the header, nothing outside the file is ever served.
        #[test]
        fn no_header_serves_a_byte_outside_the_file(
            size in file_size(),
            header in prop_oneof![".{0,30}", "bytes=[0-9 -]{0,12}", "bytes=.{0,12}"],
        ) {
            if let Some(Ok((start, end))) = parse_range(Some(&header), size) {
                prop_assert!(start <= end && end < size, "{:?} on {}: {}-{}", header, size, start, end);
            }
        }
    }
}
