//! The recorder against real ffmpeg and a local "broadcast": one continuous
//! MPEG-TS stream (ffmpeg lavfi, real time) that every connection joins where
//! it is now, like a tuner. What a connection does not read is gone, so the
//! frames missing from a recording are exactly the air time it lost.
//!
//! Each test runs the service (recorder, scheduler, egress proxy) on its own
//! tokio runtime, so a crash is that runtime dropped mid-flight: no journal
//! record, no finalize, ffmpeg SIGKILLed, as when the process dies. The next
//! "boot" is a new runtime on the same database and recordings directory.
//!
//! Loss is measured in source frames (25 fps): every frame the broadcast sent
//! between the recording's first and last frame that the played-back
//! recording does not contain.

use super::*;
use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::io::AsyncReadExt;
use tokio::time::Instant;

const FPS: f64 = 25.0;

struct Fault {
    /// No connection gets a byte until then (a pulled cable).
    silent_until: Mutex<Option<Instant>>,
    /// Bumped to drop every open connection (a reset).
    cut: AtomicU64,
}

impl Fault {
    fn silent(&self) -> Option<Instant> {
        self.silent_until
            .lock()
            .unwrap()
            .filter(|t| *t > Instant::now())
    }
}

struct Broadcast {
    base: String,
    dir: tempfile::TempDir,
    fault: Arc<Fault>,
    _source: tokio::process::Child,
}

async fn live(
    axum::extract::State((tx, fault)): axum::extract::State<(
        tokio::sync::broadcast::Sender<Bytes>,
        Arc<Fault>,
    )>,
) -> Response {
    // A pulled cable answers nothing, not an error.
    while let Some(until) = fault.silent() {
        tokio::time::sleep_until(until).await;
    }
    let rx = tx.subscribe();
    let cut = fault.cut.load(Ordering::SeqCst);
    let body = futures_util::stream::unfold((rx, fault, cut, false), |st| async move {
        let (mut rx, fault, cut, done) = st;
        if done {
            return None;
        }
        loop {
            let chunk = match rx.recv().await {
                Ok(c) => c,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => return None,
            };
            if fault.cut.load(Ordering::SeqCst) != cut {
                let e = std::io::Error::new(std::io::ErrorKind::ConnectionReset, "reset");
                return Some((Err(e), (rx, fault, cut, true)));
            }
            // During an outage the air goes on and nobody hears it.
            if fault.silent().is_some() {
                continue;
            }
            return Some((Ok(chunk), (rx, fault, cut, false)));
        }
    });
    (
        [(header::CONTENT_TYPE, "video/mpeg")],
        Body::from_stream(body),
    )
        .into_response()
}

impl Broadcast {
    async fn start() -> Broadcast {
        let dir = tempfile::tempdir().unwrap();
        let mut source = tokio::process::Command::new("ffmpeg")
            .args("-hide_banner -loglevel error -re -f lavfi -i testsrc2=size=160x90:rate=25 -re -f lavfi -i sine=frequency=440 -c:v mpeg2video -g 12 -bf 0 -b:v 400k -c:a mp2 -b:a 64k -f mpegts pipe:1".split(' '))
            .stdout(std::process::Stdio::piped())
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("ffmpeg on PATH");
        let mut out = source.stdout.take().unwrap();
        let (tx, _) = tokio::sync::broadcast::channel::<Bytes>(4096);
        let reference = dir.path().join("source.ts");
        let sender = tx.clone();
        tokio::spawn(async move {
            use std::io::Write;
            let mut file = std::fs::File::create(reference).unwrap();
            let (mut carry, mut buf) = (Vec::new(), vec![0u8; 64 * 1024]);
            while let Ok(n) = out.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                carry.extend_from_slice(&buf[..n]);
                // Whole TS packets only, so a joining client is aligned.
                let whole = carry.len() - carry.len() % 188;
                let chunk: Vec<u8> = carry.drain(..whole).collect();
                if !chunk.is_empty() {
                    file.write_all(&chunk).unwrap();
                    let _ = sender.send(Bytes::from(chunk));
                }
            }
        });
        let fault = Arc::new(Fault {
            silent_until: Mutex::new(None),
            cut: AtomicU64::new(0),
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new()
            .route("/live/{u}/{p}/{file}", axum::routing::get(live))
            .with_state((tx, fault.clone()));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Broadcast {
            base,
            dir,
            fault,
            _source: source,
        }
    }

    fn outage(&self, d: Duration) {
        *self.fault.silent_until.lock().unwrap() = Some(Instant::now() + d);
    }

    fn reset(&self) {
        self.fault.cut.fetch_add(1, Ordering::SeqCst);
    }

    /// The video frames the broadcast has sent so far, in order.
    async fn frames(&self) -> Vec<String> {
        // A copy: the reference is still being written.
        let snap = self.dir.path().join("snap.ts");
        std::fs::copy(self.dir.path().join("source.ts"), &snap).unwrap();
        frame_hashes(&snap).await
    }
}

/// The hash of each video packet of a TS file, in order (stream copy, so the
/// same frame hashes the same wherever it was recorded).
async fn frame_hashes(file: &std::path::Path) -> Vec<String> {
    let out = tokio::process::Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-copyts", "-i"])
        .arg(file)
        .args(["-map", "0:v", "-c", "copy", "-f", "framemd5", "-"])
        .output()
        .await
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| l.split(',').nth(5).map(|h| h.trim().to_string()))
        .collect()
}

/// One running service instance on its own runtime.
pub(super) struct Service {
    rt: Option<tokio::runtime::Runtime>,
    pub(super) state: AppState,
    pub(super) pool: SqlitePool,
}

/// A service instance on its own runtime, on the database in `db` and the
/// recordings directory `rec_dir`.
pub(super) async fn boot_service(
    db: &std::path::Path,
    rec_dir: &str,
    extra: &[(&str, &str)],
) -> Service {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let db_path = db.join("iptv.db").to_string_lossy().into_owned();
    let mut pairs = vec![
        ("MEDIA_INTERNAL_PRINCIPAL_MODE", "enforce"),
        ("INTERNAL_PRINCIPAL_SECRET", PRINCIPAL_SECRET),
        ("DVR_ENABLED", "1"),
        ("DVR_DIR", rec_dir),
        ("IPTV_FFMPEG_BIN", "ffmpeg"),
        ("XTREAM_USERNAME", "u"),
        ("XTREAM_PASSWORD", "p"),
    ];
    pairs.extend_from_slice(extra);
    let config = Arc::new(test_config(&pairs));
    let (state, pool) = rt
        .spawn(async move {
            let pool = crate::db::open(&db_path).await.unwrap();
            let state = AppState::new(pool.clone(), config);
            spawn_scheduler(pool.clone(), state.dvr.clone().unwrap(), TICK_EVERY);
            (state, pool)
        })
        .await
        .unwrap();
    Service {
        rt: Some(rt),
        state,
        pool,
    }
}

struct World {
    air: Broadcast,
    db: tempfile::TempDir,
    rec_dir: String,
}

impl World {
    async fn new() -> World {
        let air = Broadcast::start().await;
        let db = tempfile::tempdir().unwrap();
        let rec_dir = db.path().join("rec").to_string_lossy().into_owned();
        World { air, db, rec_dir }
    }

    /// Boot the service: open the database, start the recorder and the
    /// scheduler (whose first tick resumes anything in flight).
    async fn boot(&self) -> Service {
        boot_service(
            self.db.path(),
            &self.rec_dir,
            &[("XTREAM_HOST", self.air.base.as_str())],
        )
        .await
    }

    /// A recording of the next `secs` seconds, no padding.
    async fn schedule(&self, svc: &Service, secs: i64) -> Recording {
        let now = Utc::now();
        let input = NewRecording {
            channel_stream_id: 7.0,
            channel_name: "Test".into(),
            title: "Programme".into(),
            start_utc: iso(now),
            stop_utc: iso(now + chrono::TimeDelta::seconds(secs)),
            pad_start_secs: Some(0),
            pad_stop_secs: Some(0),
            extend_secs: Some(0),
            ..NewRecording::default()
        };
        let rec = schedule(&svc.pool, &input, now).await.unwrap();
        // As the schedule route does.
        svc.state.dvr.as_ref().unwrap().wake();
        rec
    }

    fn dir(&self, id: &str) -> PathBuf {
        PathBuf::from(&self.rec_dir).join(id)
    }

    /// Bytes on disk for the recording, across parts.
    fn bytes(&self, id: &str) -> u64 {
        journal::list_parts(&self.dir(id))
            .iter()
            .map(|p| p.bytes)
            .sum()
    }

    async fn recorded(&self, id: &str, at_least: u64) {
        let start = Instant::now();
        while self.bytes(id) < at_least {
            assert!(
                start.elapsed() < Duration::from_secs(25),
                "only {} bytes recorded",
                self.bytes(id)
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

impl Drop for Service {
    /// A runtime may not be dropped inside another; this abandons it, tasks
    /// cut off where they stand.
    fn drop(&mut self) {
        if let Some(rt) = self.rt.take() {
            rt.shutdown_background();
        }
    }
}

impl Service {
    /// The process dies: nothing runs again, ffmpeg is SIGKILLed.
    pub(super) fn crash(self) {}

    pub(super) fn rt(&self) -> &tokio::runtime::Runtime {
        self.rt.as_ref().unwrap()
    }

    pub(super) async fn row(&self, id: &str) -> Recording {
        get_recording(&self.pool, id).await.unwrap().unwrap()
    }

    pub(super) async fn completed(&self, id: &str) -> Recording {
        let start = Instant::now();
        loop {
            let row = self.row(id).await;
            if !matches!(row.status.as_str(), "scheduled" | "recording") {
                assert_eq!(row.status, "completed", "{:?}", row.error);
                return row;
            }
            assert!(start.elapsed() < Duration::from_secs(60), "never finished");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// GET the play route (optionally a byte range) through the router.
    pub(super) async fn play(&self, id: &str, range: Option<&str>) -> (StatusCode, Bytes) {
        let mut req = axum::http::Request::builder()
            .uri(format!("/api/dvr/recordings/{id}/play"))
            .header(header::AUTHORIZATION, bearer("plex:42", "user"));
        if let Some(r) = range {
            req = req.header(header::RANGE, r);
        }
        let app = router(self.state.clone());
        self.rt()
            .spawn(async move {
                let res = app.oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
                let status = res.status();
                (
                    status,
                    axum::body::to_bytes(res.into_body(), usize::MAX)
                        .await
                        .unwrap(),
                )
            })
            .await
            .unwrap()
    }
}

struct Loss {
    /// Frames of the broadcast inside the recording's span.
    span: usize,
    /// Of those, frames the recording lacks.
    lost: usize,
    /// The longest run of consecutive lost frames.
    longest: usize,
    /// Each run of lost frames, in seconds.
    gaps: Vec<f64>,
}

/// Compare the played-back recording with what the broadcast sent.
async fn loss(world: &World, svc: &Service, id: &str) -> Loss {
    let (status, body) = svc.play(id, None).await;
    assert_eq!(status, StatusCode::OK);
    let played = world.db.path().join("played.ts");
    std::fs::write(&played, &body).unwrap();
    let recorded: HashSet<String> = frame_hashes(&played).await.into_iter().collect();
    let sent = world.air.frames().await;
    assert_eq!(
        sent.iter().collect::<HashSet<_>>().len(),
        sent.len(),
        "every broadcast frame is distinct"
    );
    let first = sent
        .iter()
        .position(|h| recorded.contains(h))
        .expect("recorded something");
    let last = sent.iter().rposition(|h| recorded.contains(h)).unwrap();
    let mut gaps = Vec::new();
    let (mut run, mut lost, mut longest) = (0usize, 0usize, 0usize);
    for h in &sent[first..=last] {
        if recorded.contains(h) {
            if run > 0 {
                gaps.push(run as f64 / FPS);
            }
            run = 0;
        } else {
            run += 1;
            lost += 1;
            longest = longest.max(run);
        }
    }
    Loss {
        span: last - first + 1,
        lost,
        longest,
        gaps,
    }
}

fn report(name: &str, l: &Loss, row: &Recording) {
    println!(
        "MEASURED {name}: span={:.2}s lost={:.2}s longest_gap={:.2}s gaps={:?} | row: captured_secs={:?} gap_secs={:?} partial={} parts={}",
        l.span as f64 / FPS,
        l.lost as f64 / FPS,
        l.longest as f64 / FPS,
        l.gaps,
        row.captured_secs,
        row.gap_secs,
        row.partial,
        parts_of(row).len(),
    );
}

fn parts_of(row: &Recording) -> Vec<journal::Interval> {
    serde_json::from_str::<journal::Coverage>(row.coverage_json.as_deref().unwrap_or("{}"))
        .map(|c| c.parts)
        .unwrap_or_default()
}

/// The pid of the ffmpeg capturing `id` right now.
fn capture_pid(world: &World, id: &str) -> i32 {
    journal::read(&world.dir(id))
        .iter()
        .rev()
        .find_map(|e| match e {
            journal::Event::Start { pid, .. } => Some(*pid as i32),
            _ => None,
        })
        .unwrap()
}

/// The undisturbed case: nothing between the first and last frame is lost,
/// and the played file is one continuous stream.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_clean_recording_loses_nothing_and_plays_as_one_ranged_resource() {
    let world = World::new().await;
    let svc = world.boot().await;
    let rec = world.schedule(&svc, 8).await;
    let row = svc.completed(&rec.id).await;
    let l = loss(&world, &svc, &rec.id).await;
    report("clean", &l, &row);
    assert_eq!(l.lost, 0);
    assert!(l.span as f64 / FPS > 5.0, "most of the 8 s window");
    assert_eq!(parts_of(&row).len(), 1);
    // A range in the middle is the same bytes as the whole.
    let (_, whole) = svc.play(&rec.id, None).await;
    let (status, part) = svc.play(&rec.id, Some("bytes=1880-3759")).await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(part[..], whole[1880..3760]);
    assert_eq!(whole.len() % 188, 0);
}

/// The baseline scenario of the overwrite regression, on real ffmpeg: record,
/// the service is shut down (SIGTERM to ffmpeg) mid-window, the next boot
/// resumes. Before parts, everything recorded before the shutdown was gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_shutdown_and_resume_keeps_everything_recorded_before_it() {
    let world = World::new().await;
    let svc = world.boot().await;
    let rec = world.schedule(&svc, 18).await;
    world.recorded(&rec.id, 200_000).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    let before = world.bytes(&rec.id);
    // Graceful shutdown, as main.rs does it.
    let dvr = svc.state.dvr.clone().unwrap();
    svc.rt()
        .spawn(async move { dvr.stop_all(Duration::from_secs(6)).await })
        .await
        .unwrap();
    let first_part = std::fs::read(world.dir(&rec.id).join("part-0001.ts")).unwrap();
    assert!(first_part.len() as u64 >= before);
    svc.crash();
    let svc = world.boot().await;
    let row = svc.completed(&rec.id).await;
    // The first part is byte for byte what it was at shutdown.
    assert_eq!(
        std::fs::read(world.dir(&rec.id).join("part-0001.ts")).unwrap(),
        first_part
    );
    let l = loss(&world, &svc, &rec.id).await;
    report("shutdown+resume", &l, &row);
    let (_, played) = svc.play(&rec.id, None).await;
    assert!(played.starts_with(&first_part[..first_part.len() - first_part.len() % 188]));
    assert_eq!(parts_of(&row).len(), 2);
    assert!(l.longest as f64 / FPS < 4.0, "gap {:?}", l.gaps);
    assert_eq!(l.gaps.len(), 1, "one gap, at the restart: {:?}", l.gaps);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_killed_ffmpeg_is_redialled_within_seconds() {
    let world = World::new().await;
    let svc = world.boot().await;
    let rec = world.schedule(&svc, 18).await;
    world.recorded(&rec.id, 200_000).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    kill(capture_pid(&world, &rec.id), libc::SIGKILL);
    let row = svc.completed(&rec.id).await;
    let l = loss(&world, &svc, &rec.id).await;
    report("ffmpeg SIGKILL", &l, &row);
    assert_eq!(parts_of(&row).len(), 2);
    assert_eq!(l.gaps.len(), 1, "{:?}", l.gaps);
    assert!(l.longest as f64 / FPS < 3.0, "gap {:?}", l.gaps);
}

/// The service process dies (no journal record, no finalize, ffmpeg killed)
/// and comes straight back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_service_crash_resumes_on_the_first_tick_after_boot() {
    let world = World::new().await;
    let svc = world.boot().await;
    let rec = world.schedule(&svc, 18).await;
    world.recorded(&rec.id, 200_000).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    svc.crash();
    // Dead: the journal has an open part and the row still says recording.
    assert_eq!(
        journal::open_part(&journal::read(&world.dir(&rec.id))),
        Some(1)
    );
    let died = Instant::now();
    let svc = world.boot().await;
    assert_eq!(svc.row(&rec.id).await.status, "recording");
    // Resumed by the boot tick, not a 20 s interval later.
    let start = Instant::now();
    while journal::list_parts(&world.dir(&rec.id)).len() < 2 {
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "not resumed at boot"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    println!(
        "MEASURED service crash: part 2 spawned {:?} after the crash",
        died.elapsed()
    );
    let row = svc.completed(&rec.id).await;
    let l = loss(&world, &svc, &rec.id).await;
    report("service crash", &l, &row);
    assert_eq!(parts_of(&row).len(), 2);
    assert!(l.longest as f64 / FPS < 3.0, "gap {:?}", l.gaps);
    // The interrupted part is explained in the coverage.
    let cov: journal::Coverage =
        serde_json::from_str(row.coverage_json.as_deref().unwrap()).unwrap();
    assert!(
        cov.gaps.iter().any(|g| g.reason == "interrupted"),
        "{:?}",
        cov.gaps
    );
}

/// The host goes down for a while (here 4 s) with the recording in flight.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_host_restart_loses_the_downtime_and_no_more() {
    let world = World::new().await;
    let svc = world.boot().await;
    let rec = world.schedule(&svc, 20).await;
    world.recorded(&rec.id, 200_000).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    svc.crash();
    let down = Duration::from_secs(4);
    tokio::time::sleep(down).await;
    let svc = world.boot().await;
    let row = svc.completed(&rec.id).await;
    let l = loss(&world, &svc, &rec.id).await;
    report("host down 4s", &l, &row);
    let gap = l.longest as f64 / FPS;
    assert!(
        gap >= down.as_secs_f64() - 0.5,
        "the downtime itself is lost: {gap}"
    );
    assert!(gap < down.as_secs_f64() + 3.0, "and little more: {gap}");
    // Completed, and honest about it.
    assert!(row.partial, "gap_secs {:?}", row.gap_secs);
    assert!(row.gap_secs.unwrap() >= 3.0);
}

/// The upstream closes the connection (a provider reset, a tuner retune).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_upstream_reset_is_a_reconnect() {
    let world = World::new().await;
    let svc = world.boot().await;
    let rec = world.schedule(&svc, 18).await;
    world.recorded(&rec.id, 200_000).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    world.air.reset();
    let row = svc.completed(&rec.id).await;
    let l = loss(&world, &svc, &rec.id).await;
    report("upstream reset", &l, &row);
    assert_eq!(parts_of(&row).len(), 2, "an early exit is not the end");
    assert!(l.longest as f64 / FPS < 3.0, "gap {:?}", l.gaps);
}

/// The cable is pulled for 9 s: the socket goes silent without closing.
/// ffmpeg's read timeout ends the attempt after 5 s, the redial waits out
/// the rest of the outage, and recording continues when the signal is back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stalled_upstream_is_detected_and_recording_continues_when_it_returns() {
    let world = World::new().await;
    let svc = world.boot().await;
    let rec = world.schedule(&svc, 26).await;
    world.recorded(&rec.id, 200_000).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    let outage = Duration::from_secs(9);
    world.air.outage(outage);
    let stalled = Instant::now();
    // Detected: the first part is closed well before the outage ends.
    while journal::open_part(&journal::read(&world.dir(&rec.id))) == Some(1) {
        assert!(
            stalled.elapsed() < Duration::from_secs(8),
            "stall not detected"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    println!("MEASURED stall: detected after {:?}", stalled.elapsed());
    let row = svc.completed(&rec.id).await;
    let l = loss(&world, &svc, &rec.id).await;
    report("upstream stall 9s", &l, &row);
    println!("coverage {}", row.coverage_json.as_deref().unwrap_or(""));
    let gap = l.longest as f64 / FPS;
    assert!(gap >= outage.as_secs_f64() - 0.5, "{gap}");
    assert!(
        gap < outage.as_secs_f64() + 3.0,
        "back within seconds of the signal: {gap}"
    );
    assert!(parts_of(&row).len() >= 2);
    assert!(row.partial);
}

/// A stall shorter than the read timeout: the same connection carries on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_brief_stall_does_not_drop_the_connection() {
    let world = World::new().await;
    let svc = world.boot().await;
    let rec = world.schedule(&svc, 16).await;
    world.recorded(&rec.id, 200_000).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    world.air.outage(Duration::from_secs(2));
    let row = svc.completed(&rec.id).await;
    let l = loss(&world, &svc, &rec.id).await;
    report("upstream stall 2s", &l, &row);
    assert_eq!(parts_of(&row).len(), 1);
    assert!(l.longest as f64 / FPS < 3.0, "gap {:?}", l.gaps);
}
