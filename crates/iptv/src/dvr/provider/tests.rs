//! dvrRecorder.test.ts carried over: the provider recorder on a shell stub that
//! logs its argv and runs a scripted behaviour, so nothing dials.

use super::*;
use crate::api::AppState;
use crate::catalog::tests::pool;
use crate::config::test_config;
use crate::dvr::tests::{
    AFTER_WINDOW, NOW, S11, S13, after, kill, proxy, status, t, ts_packet, wait_for,
};
use crate::dvr::{NewRecording, schedule, tick};
use std::os::unix::fs::PermissionsExt;

/// No padding, as a provider channel gets unless the client asks for some.
async fn sched(pool: &SqlitePool, channel: i64, start: &str, stop: &str) -> Recording {
    let input = NewRecording {
        channel_stream_id: channel as f64,
        channel_name: "BBC One".into(),
        title: "The News at Ten".into(),
        start_utc: start.into(),
        stop_utc: stop.into(),
        ..NewRecording::default()
    };
    schedule(pool, &input, t(NOW)).await.unwrap()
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

// ---- ProviderRecorder (shell stub) ---------------------------------------------------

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

struct Stub {
    dir: tempfile::TempDir,
}

impl Stub {
    /// `run` is sourced with `$out` set to the output file (the last arg),
    /// which already holds a few bytes, as after ffmpeg's first write (not on
    /// a resume, where `$out` is `pipe:1`).
    /// The argv file is renamed into place: the shell writes it one argument
    /// at a time, and a test that read it mid-write saw a non-empty list
    /// without the upstream URL or `-t` (CI, 2026-10).
    fn new(run: &str) -> Stub {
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

    fn bin(&self) -> String {
        self.dir
            .path()
            .join("ffmpeg")
            .to_string_lossy()
            .into_owned()
    }

    fn rec_dir(&self) -> String {
        self.dir.path().join("rec").to_string_lossy().into_owned()
    }

    fn argv(&self) -> Vec<String> {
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
    rec: ProviderRecorder,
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
    let rec = ProviderRecorder::with_clock(
        pool.clone(),
        &config,
        state.streams.tracker.clone(),
        state.streams.live.remux.clone(),
        Arc::new({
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
    let next = ProviderRecorder::with_clock(
        r.pool.clone(),
        &config,
        state.streams.tracker.clone(),
        state.streams.live.remux.clone(),
        Arc::new(|| t(NOW)),
        NO_BACKSTOP,
        Duration::from_secs(60),
    );
    tick(&r.pool, &next, t(NOW)).await.unwrap();
    r.ready().await;
    let kept = std::fs::read(r.rec.file_path_for(&row.id)).unwrap();
    assert_eq!(kept, [&packet[..], &packet[..], &packet[..100]].concat());
    next.stop(&row.id).await;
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
    assert!(r.rec.start(&row, t(S13)).await.unwrap().is_some());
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
    assert!(r.rec.start(&row, t(S13)).await.unwrap().is_some());
    r.exited(&row.id).await;
    assert!(!r.slot_held(&row.id));

    let r = rig(UNTIL_TERM, NOW, &[]).await;
    let row = r.started().await;
    assert!(r.slot_held(&row.id));
    r.rec.heartbeat();
    r.rec.stop(&row.id).await;
    assert!(!r.slot_held(&row.id));
}
