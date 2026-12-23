//! Recording from a tuner, against the software tuner (`crates/softtuner`)
//! with real ffmpeg. The tuner replays a generated broadcast in real time,
//! one stream per tuner, and logs what it really put on each socket.
//!
//! What each test reports ("made-up broadcast, software tuner"):
//! - `window`: the seconds the recording was scheduled for;
//! - `carried`: seconds the tuner's log says it sent the channel, untouched,
//!   to the recorder's connections;
//! - `on_disk`: seconds of picture in the played-back recording, counted
//!   from its contents (distinct video frames; the tuner's timestamps never
//!   repeat, so a frame recorded twice counts once);
//! - `gaps`: each jump in the recording's own timestamps;
//! - `carried_not_on_disk` = carried - on_disk: signal that reached the
//!   recorder's socket and is not in the file;
//! - `window_not_on_disk` = window - on_disk: everything missing, whatever
//!   the cause (tuner fault, service down, reconnects).

use super::*;
use softtuner::{Fault, FaultPlan, Kind as FaultKind};
use tokio::time::Instant;

const FPS: f64 = 30000.0 / 1001.0;

/// One running service instance on its own runtime.
struct Service {
    rt: Option<tokio::runtime::Runtime>,
    state: AppState,
    pool: SqlitePool,
}

/// A service instance on its own runtime, on the database in `db` and the
/// recordings directory `rec_dir`.
async fn boot_service(db: &std::path::Path, rec_dir: &str, extra: &[(&str, &str)]) -> Service {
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
    fn crash(self) {}

    fn rt(&self) -> &tokio::runtime::Runtime {
        self.rt.as_ref().unwrap()
    }

    async fn row(&self, id: &str) -> Recording {
        get_recording(&self.pool, id).await.unwrap().unwrap()
    }

    async fn completed(&self, id: &str) -> Recording {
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
    async fn play(&self, id: &str, range: Option<&str>) -> (StatusCode, Bytes) {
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

/// One short broadcast file per channel, made once per test binary.
fn broadcast(n: usize) -> PathBuf {
    static DIR: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
    static MADE: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
    let dir = DIR.get_or_init(|| tempfile::tempdir().unwrap());
    let mut made = MADE.lock().unwrap();
    while made.len() <= n {
        let k = made.len();
        let file = dir.path().join(format!("ch{k}.ts"));
        // 600 frames at 29.97 (20.02 s): MPEG-2 + AC-3, constant-rate mux.
        let ok = std::process::Command::new("ffmpeg")
            .args("-hide_banner -loglevel error -nostdin -y -f lavfi -i".split(' '))
            .arg(format!(
                "testsrc2=size=320x180:rate=30000/1001,hue=h={}",
                k * 90
            ))
            .args(
                "-f lavfi -i sine=frequency=440:sample_rate=48000 -frames:v 600 -shortest"
                    .split(' '),
            )
            .args("-c:v mpeg2video -g 15 -bf 0 -b:v 1200k -maxrate 1200k -bufsize 600k".split(' '))
            .args("-c:a ac3 -b:a 192k -muxrate 2000k -f mpegts".split(' '))
            .arg(&file)
            .status()
            .expect("ffmpeg on PATH")
            .success();
        assert!(ok, "broadcast {k} generated");
        made.push(file);
    }
    made[n].clone()
}

struct Air {
    tuner: softtuner::Handle,
    db: tempfile::TempDir,
    rec_dir: String,
}

/// A software tuner with `tuners` tuners carrying `channels` (guide numbers),
/// and the fault plan it runs from its start.
async fn air(tuners: usize, channels: &[&str], faults: Vec<Fault>) -> Air {
    let cfg = softtuner::Config {
        channels: channels
            .iter()
            .enumerate()
            .map(|(n, g)| softtuner::Channel::new(g, &format!("TEST-{g}"), broadcast(n)))
            .collect(),
        tuner_count: tuners,
        discovery_port: None,
        faults: FaultPlan { seed: 7, faults },
        ..Default::default()
    };
    let tuner = softtuner::Tuner::start(cfg).await.unwrap();
    let db = tempfile::tempdir().unwrap();
    let rec_dir = db.path().join("rec").to_string_lossy().into_owned();
    Air { tuner, db, rec_dir }
}

impl Air {
    fn host(&self) -> String {
        self.tuner
            .http_base()
            .trim_start_matches("http://")
            .to_string()
    }

    /// Boot the service; the first boot registers the tuner as an admin
    /// adding it by host would.
    async fn boot(&self) -> Service {
        let host = self.host();
        let svc = boot_service(
            self.db.path(),
            &self.rec_dir,
            &[
                ("HDHOMERUN_HOSTS", host.as_str()),
                ("HDHOMERUN_DISCOVER", "0"),
                // No provider at all: antenna only.
                ("XTREAM_HOST", ""),
                ("XTREAM_USERNAME", ""),
                ("XTREAM_PASSWORD", ""),
            ],
        )
        .await;
        let (tuners, pool) = (svc.state.streams.tuners.clone(), svc.pool.clone());
        svc.rt()
            .spawn(async move {
                tuners
                    .add_host(&pool, &host, "configured")
                    .await
                    .map(|_| ())
            })
            .await
            .unwrap()
            .unwrap();
        svc
    }

    /// The stream id the service gave guide number `guide`.
    async fn channel(&self, svc: &Service, guide: &str) -> i64 {
        sqlx::query_scalar("SELECT stream_id FROM tuner_lineup WHERE guide_number = ?")
            .bind(guide)
            .fetch_one(&svc.pool)
            .await
            .unwrap()
    }

    /// A recording of `guide` from `from` to `to` seconds from now.
    async fn record(
        &self,
        svc: &Service,
        guide: &str,
        from: i64,
        to: i64,
        priority: i64,
    ) -> Recording {
        let now = Utc::now();
        let input = NewRecording {
            channel_stream_id: self.channel(svc, guide).await as f64,
            channel_name: format!("TEST-{guide}"),
            title: format!("On {guide}"),
            start_utc: iso(now + chrono::TimeDelta::seconds(from)),
            stop_utc: iso(now + chrono::TimeDelta::seconds(to)),
            pad_start_secs: Some(0),
            pad_stop_secs: Some(0),
            extend_secs: Some(0),
            priority,
            ..NewRecording::default()
        };
        let rec = schedule(&svc.pool, &input, now).await.unwrap();
        svc.state.dvr.as_ref().unwrap().wake();
        rec
    }

    fn dir(&self, id: &str) -> PathBuf {
        PathBuf::from(&self.rec_dir).join(id)
    }

    async fn recording(&self, id: &str, bytes: u64) {
        let start = Instant::now();
        loop {
            let have: u64 = journal::list_parts(&self.dir(id))
                .iter()
                .map(|p| p.bytes)
                .sum();
            if have >= bytes {
                return;
            }
            assert!(
                start.elapsed() < Duration::from_secs(25),
                "only {have} bytes"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

struct Measured {
    window: f64,
    carried: f64,
    on_disk: f64,
    gaps: Vec<f64>,
}

impl Measured {
    fn carried_not_on_disk(&self) -> f64 {
        self.carried - self.on_disk
    }
    fn window_not_on_disk(&self) -> f64 {
        self.window - self.on_disk
    }
    fn longest_gap(&self) -> f64 {
        self.gaps.iter().copied().fold(0.0, f64::max)
    }
}

/// The video timestamps (90 kHz) in a recording's played-back bytes.
async fn video_pts(dir: &std::path::Path, bytes: &[u8]) -> Vec<i64> {
    let file = dir.join("played.ts");
    std::fs::write(&file, bytes).unwrap();
    let out = tokio::process::Command::new("ffprobe")
        .args("-v error -select_streams v:0 -show_entries packet=pts -of csv=p=0".split(' '))
        .arg(&file)
        .output()
        .await
        .unwrap();
    let mut pts: Vec<i64> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.trim().trim_end_matches(',').parse().ok())
        .collect();
    pts.sort_unstable();
    pts.dedup();
    pts
}

/// The decode timestamps (90 kHz) of one stream (`v:0`, `a:0`) of a
/// recording's played-back bytes, in the order they are in the file.
async fn dts_in_file_order(dir: &std::path::Path, bytes: &[u8], stream: &str) -> Vec<i64> {
    let file = dir.join("played-order.ts");
    std::fs::write(&file, bytes).unwrap();
    let out = tokio::process::Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", stream])
        .args("-show_entries packet=dts -of csv=p=0".split(' '))
        .arg(&file)
        .output()
        .await
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.trim().trim_end_matches(',').parse().ok())
        .collect()
}

/// (frames of picture or sound played twice or out of order, the largest
/// step forward in seconds) in the file as a player reads it.
async fn time_in_file(air: &Air, svc: &Service, id: &str) -> (usize, f64) {
    let (_, body) = svc.play(id, None).await;
    let dts = dts_in_file_order(air.db.path(), &body, "v:0").await;
    assert!(dts.len() > 30, "{} pictures", dts.len());
    let sound = dts_in_file_order(air.db.path(), &body, "a:0").await;
    assert!(sound.len() > 30, "{} frames of sound", sound.len());
    let steps = |v: &[i64]| v.windows(2).map(|w| w[1] - w[0]).collect::<Vec<_>>();
    let (video, audio) = (steps(&dts), steps(&sound));
    (
        video.iter().chain(&audio).filter(|d| **d <= 0).count(),
        video.iter().chain(&audio).copied().max().unwrap_or(0) as f64 / 90_000.0,
    )
}

/// Measure a finished recording against the tuner's log.
async fn measure(air: &Air, svc: &Service, name: &str, row: &Recording, guide: &str) -> Measured {
    let (status, body) = svc.play(&row.id, None).await;
    assert_eq!(status, StatusCode::OK, "{name}");
    let pts = video_pts(air.db.path(), &body).await;
    let frame = 90_000.0 / FPS;
    let gaps: Vec<f64> = pts
        .windows(2)
        .map(|w| (w[1] - w[0]) as f64)
        .filter(|d| *d > 1.5 * frame)
        .map(|d| (d - frame) / 90_000.0)
        .collect();
    let (start, stop) = row.hard().unwrap();
    // What the tuner sent, untouched, on this channel to anyone (only the
    // recorder connects in these tests), inside the window.
    let sent: Vec<softtuner::Interval> = air
        .tuner
        .ground_truth()
        .intervals()
        .into_iter()
        .filter(|i| i.channel == guide)
        .map(|mut i| {
            i.start_unix_ms = i.start_unix_ms.max(start as u64);
            i.end_unix_ms = i.end_unix_ms.min(stop as u64).max(i.start_unix_ms);
            i
        })
        .collect();
    let m = Measured {
        window: (stop - start) as f64 / 1000.0,
        carried: softtuner::truth::covered_millis(&sent, guide, softtuner::State::Carried) as f64
            / 1000.0,
        on_disk: pts.len() as f64 / FPS,
        gaps,
    };
    println!(
        "MEASURED antenna {name}: window={:.2}s carried={:.2}s on_disk={:.2}s gaps={:?} \
         carried_not_on_disk={:.2}s window_not_on_disk={:.2}s | row: captured={:?} gap={:?} partial={} parts={}",
        m.window,
        m.carried,
        m.on_disk,
        m.gaps
            .iter()
            .map(|g| (g * 100.0).round() / 100.0)
            .collect::<Vec<_>>(),
        m.carried_not_on_disk(),
        m.window_not_on_disk(),
        row.captured_secs,
        row.gap_secs,
        row.partial,
        journal::list_parts(&air.dir(&row.id))
            .iter()
            .filter(|p| p.bytes > 0)
            .count(),
    );
    m
}

fn fault(kind: FaultKind, at: f64, f: impl FnOnce(&mut Fault)) -> Fault {
    let mut fault = Fault::new(kind, at);
    f(&mut fault);
    fault
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tuner_channel_is_recorded_from_the_tuner_holding_one_of_its_tuners() {
    let air = air(2, &["5.1"], vec![]).await;
    let svc = air.boot().await;
    let rec = air.record(&svc, "5.1", 0, 12, 0).await;
    air.recording(&rec.id, 100_000).await;
    // It dials the device's own stream URL, holds a Record lease on the
    // device for it, and is not counted as a provider connection.
    let pool = &svc.state.streams.tuners.leases;
    let lease = pool
        .lease_of(&format!("record:{}", rec.id))
        .expect("a lease");
    assert_eq!(lease.purpose, crate::tuner::Purpose::Record);
    assert_eq!(lease.channel, rec.channel_stream_id);
    assert_eq!(pool.in_use(&lease.device_id), 1);
    assert_eq!(svc.state.streams.live.remux.live_upstream_count(), 0);
    let busy = air.tuner.tuners();
    assert_eq!(
        busy.iter().filter(|t| t.is_some()).count(),
        1,
        "one tuner in use"
    );
    let row = svc.completed(&rec.id).await;
    let m = measure(&air, &svc, "clean", &row, "5.1").await;
    assert!(m.gaps.is_empty(), "{:?}", m.gaps);
    assert!(
        m.carried_not_on_disk() < 1.5,
        "{:.2}",
        m.carried_not_on_disk()
    );
    assert!(m.on_disk > 9.0);
    // The tuner is given back.
    assert!(pool.lease_of(&format!("record:{}", rec.id)).is_none());
    let start = Instant::now();
    while air.tuner.tuners().iter().any(Option::is_some) {
        assert!(start.elapsed() < Duration::from_secs(5), "tuner still held");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn antenna_killed_ffmpeg() {
    let air = air(2, &["5.1"], vec![]).await;
    let svc = air.boot().await;
    let rec = air.record(&svc, "5.1", 0, 20, 0).await;
    air.recording(&rec.id, 100_000).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    let pid = journal::read(&air.dir(&rec.id))
        .iter()
        .rev()
        .find_map(|e| match e {
            journal::Event::Start { pid, .. } => Some(*pid as i32),
            _ => None,
        })
        .unwrap();
    kill(pid, libc::SIGKILL);
    let row = svc.completed(&rec.id).await;
    let m = measure(&air, &svc, "killed ffmpeg", &row, "5.1").await;
    let (repeated, step) = time_in_file(&air, &svc, &rec.id).await;
    println!(
        "MEASURED antenna killed ffmpeg: gaps={:?} repeated_or_backward={repeated} largest_step={step:.3}s",
        m.gaps
    );
    // The next part goes on from the hub's ring at the first frame that is
    // not on disk: nothing is missing, and nothing is there twice.
    assert!(journal::list_parts(&air.dir(&rec.id)).len() >= 2);
    assert!(m.gaps.is_empty(), "{:?}", m.gaps);
    assert_eq!(repeated, 0);
    assert!(step < 0.1, "{step}");
}

/// The station's clock leaps an hour ahead and then half an hour back. The
/// file's own time runs on as if it had not.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn antenna_clock_jumps_do_not_reach_the_file() {
    let jump = |at: f64, seconds: f64| {
        fault(FaultKind::ClockJump, at, |f| {
            f.clock = softtuner::Clock::Stream;
            f.seconds = Some(seconds);
        })
    };
    let air = air(2, &["5.1"], vec![jump(6.0, 3700.0), jump(12.0, -1800.0)]).await;
    let svc = air.boot().await;
    let rec = air.record(&svc, "5.1", 0, 18, 0).await;
    let row = svc.completed(&rec.id).await;
    let m = measure(&air, &svc, "clock jumps", &row, "5.1").await;
    let (repeated, step) = time_in_file(&air, &svc, &rec.id).await;
    println!(
        "MEASURED antenna clock jumps: gaps={:?} repeated_or_backward={repeated} largest_step={step:.3}s",
        m.gaps
    );
    assert_eq!(repeated, 0);
    assert!(step < 0.1, "{step}");
    assert!(m.gaps.is_empty(), "{:?}", m.gaps);
    // Nothing was dropped to get there.
    assert_eq!(journal::list_parts(&air.dir(&rec.id)).len(), 1);
    assert!(
        m.carried_not_on_disk() < 1.5,
        "{:.2}",
        m.carried_not_on_disk()
    );
}

/// Scheduled ahead with no padding: the tuner is asked for early, so the
/// recording opens on a key picture at its start instead of waiting for the
/// tuner to lock and the next key picture to come by.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn antenna_a_recording_scheduled_ahead_has_its_first_picture_at_its_start() {
    let air = air(2, &["5.1"], vec![]).await;
    let svc = air.boot().await;
    let window = 10.0;
    let rec = air.record(&svc, "5.1", 19, 29, 0).await;
    // Held ahead of the start on a lease any viewer could take.
    let pool = svc.state.streams.tuners.leases.clone();
    let holder = format!("record-lead:{}", rec.id);
    let start = Instant::now();
    while pool.lease_of(&holder).is_none() {
        assert!(start.elapsed() < Duration::from_secs(12), "never asked for");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(
        pool.lease_of(&holder).unwrap().purpose,
        crate::tuner::Purpose::Warm
    );
    assert_eq!(svc.row(&rec.id).await.status, "scheduled");
    let row = svc.completed(&rec.id).await;
    assert!(pool.lease_of(&holder).is_none(), "given back at the start");
    let (_, body) = svc.play(&rec.id, None).await;
    let pts = video_pts(air.db.path(), &body).await;
    // The window's worth of pictures, counted back from the last one.
    let last = *pts.last().unwrap();
    let in_window = pts
        .iter()
        .filter(|p| (last - **p) as f64 <= window * 90_000.0)
        .count() as f64
        / FPS;
    // When its first byte was written, against its start.
    let (hard_start, _) = row.hard().unwrap();
    let first_data = journal::read(&air.dir(&rec.id))
        .iter()
        .find_map(|e| match e {
            journal::Event::Data { at, .. } => Some(*at),
            _ => None,
        })
        .unwrap();
    println!(
        "MEASURED antenna start: window={window:.2}s on_disk={:.2}s in_window={in_window:.2}s          missing={:.2}s first_write_after_start={:.2}s",
        pts.len() as f64 / FPS,
        window - in_window,
        (first_data - hard_start) as f64 / 1000.0,
    );
    let (repeated, step) = time_in_file(&air, &svc, &rec.id).await;
    assert_eq!((repeated, step < 0.1), (0, true), "{step}");
    assert!(window - in_window < 0.15, "{:.2}", window - in_window);
    // No more than the key picture before the start came with it.
    assert!(pts.len() as f64 / FPS < window + 3.0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn antenna_killed_service() {
    let air = air(2, &["5.1"], vec![]).await;
    let svc = air.boot().await;
    let rec = air.record(&svc, "5.1", 0, 20, 0).await;
    air.recording(&rec.id, 100_000).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    svc.crash();
    let svc = air.boot().await;
    let row = svc.completed(&rec.id).await;
    let m = measure(&air, &svc, "killed service", &row, "5.1").await;
    assert_eq!(m.gaps.len(), 1, "{:?}", m.gaps);
    assert!(m.longest_gap() < 4.0);
}

/// The network to the tuner is gone for 6 s: streams are reset, new
/// connections are accepted and never answered.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn antenna_network_pull() {
    let pull = fault(FaultKind::NetworkPull, 9.0, |f| f.duration = Some(6.0));
    let air = air(2, &["5.1"], vec![pull]).await;
    let svc = air.boot().await;
    let rec = air.record(&svc, "5.1", 0, 26, 0).await;
    let row = svc.completed(&rec.id).await;
    let m = measure(&air, &svc, "network pull 6s", &row, "5.1").await;
    assert!(m.longest_gap() >= 5.5, "{:?}", m.gaps);
    assert!(
        m.longest_gap() < 6.0 + 7.0,
        "back soon after the network: {:?}",
        m.gaps
    );
    assert!(row.partial);
}

/// The tuner's stream goes silent for 8 s with the socket open.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn antenna_stall() {
    let stall = fault(FaultKind::Stall, 9.0, |f| f.duration = Some(8.0));
    let air = air(2, &["5.1"], vec![stall]).await;
    let svc = air.boot().await;
    let rec = air.record(&svc, "5.1", 0, 28, 0).await;
    let row = svc.completed(&rec.id).await;
    let m = measure(&air, &svc, "stall 8s", &row, "5.1").await;
    assert!(m.longest_gap() >= 5.0, "{:?}", m.gaps);
    assert!(m.longest_gap() < 8.0 + 3.0, "{:?}", m.gaps);
    assert!(
        m.carried_not_on_disk() < 3.0,
        "{:.2}",
        m.carried_not_on_disk()
    );
}

/// Every tune takes 4 s to lock: nothing at all for that long after connecting.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn antenna_slow_lock() {
    let lock = fault(FaultKind::SlowLock, 0.0, |f| {
        f.clock = softtuner::Clock::Stream;
        f.delay_ms = Some(4000);
    });
    let air = air(2, &["5.1"], vec![lock]).await;
    let svc = air.boot().await;
    let rec = air.record(&svc, "5.1", 0, 16, 0).await;
    let row = svc.completed(&rec.id).await;
    let m = measure(&air, &svc, "slow lock 4s", &row, "5.1").await;
    // One connection, kept: a slow lock is not a stall to redial through.
    assert_eq!(journal::list_parts(&air.dir(&rec.id)).len(), 1);
    assert!(m.gaps.is_empty(), "{:?}", m.gaps);
    assert!(
        m.carried_not_on_disk() < 1.5,
        "{:.2}",
        m.carried_not_on_disk()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn antenna_two_overlapping_recordings_on_two_tuners() {
    let air = air(2, &["5.1", "7.1"], vec![]).await;
    let svc = air.boot().await;
    let a = air.record(&svc, "5.1", 0, 14, 0).await;
    let b = air.record(&svc, "7.1", 3, 17, 0).await;
    let (ra, rb) = (svc.completed(&a.id).await, svc.completed(&b.id).await);
    let ma = measure(&air, &svc, "overlap A (5.1)", &ra, "5.1").await;
    let mb = measure(&air, &svc, "overlap B (7.1)", &rb, "7.1").await;
    for m in [&ma, &mb] {
        assert!(m.gaps.is_empty(), "{:?}", m.gaps);
        assert!(m.carried_not_on_disk() < 1.5);
        assert!(m.on_disk > 11.0);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn antenna_one_tuner_two_recordings_the_higher_priority_records() {
    let air = air(1, &["5.1", "7.1"], vec![]).await;
    let svc = air.boot().await;
    // The winner first: scheduled the other way round, a tick between the
    // two could start the low one and then take the tuner from it.
    let high = air.record(&svc, "7.1", 0, 12, 5).await;
    let low = air.record(&svc, "5.1", 0, 12, 0).await;
    let done = svc.completed(&high.id).await;
    let m = measure(&air, &svc, "one tuner, high priority", &done, "7.1").await;
    assert!(m.gaps.is_empty() && m.on_disk > 9.0, "{:?}", m.gaps);
    // The other never had a tuner: missed, and it says to whom.
    let start = Instant::now();
    let lost = loop {
        let row = svc.row(&low.id).await;
        if row.status != "scheduled" {
            break row;
        }
        assert!(start.elapsed() < Duration::from_secs(10));
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert_eq!(lost.status, "missed");
    assert_eq!(
        lost.error,
        Some(format!("conflict: no_tuner, lost to {}", high.id))
    );
    let sent_to_low = air
        .tuner
        .ground_truth()
        .millis("5.1", softtuner::State::Carried);
    println!(
        "MEASURED antenna one tuner, low priority: window=12.00s carried=0.00s on_disk=0.00s \
         (never tuned: {sent_to_low} ms sent on 5.1) window_not_on_disk=12.00s"
    );
    assert_eq!(sent_to_low, 0);
}

/// A viewer previewing on the only tuner gives it up for a recording.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn antenna_a_preview_gives_its_tuner_to_a_recording() {
    let air = air(1, &["5.1"], vec![]).await;
    let svc = air.boot().await;
    let channel = air.channel(&svc, "5.1").await;
    let pool = svc.state.streams.tuners.leases.clone();
    let device = svc.state.streams.tuners.load(&svc.pool).await.unwrap()[0]
        .device_id
        .clone();
    let preview = pool
        .try_lease(
            &device,
            channel,
            crate::tuner::Purpose::Preview,
            "live:preview",
        )
        .unwrap();
    let rec = air.record(&svc, "5.1", 0, 10, 0).await;
    air.recording(&rec.id, 100_000).await;
    assert_eq!(
        pool.leases(Some(&device))
            .iter()
            .map(|l| l.purpose)
            .collect::<Vec<_>>(),
        [crate::tuner::Purpose::Record]
    );
    drop(preview);
    let row = svc.completed(&rec.id).await;
    measure(&air, &svc, "preview pre-empted", &row, "5.1").await;
}

/// Two programmes back to back on one channel with one tuner. `handover`
/// off is the stop-and-redial this replaced, kept to measure the difference.
async fn back_to_back(handover: bool) -> (f64, Vec<f64>, f64) {
    let air = air(1, &["5.1"], vec![]).await;
    let svc = air.boot().await;
    if !handover {
        svc.state.dvr.as_ref().unwrap().without_handover();
    }
    let a = air.record(&svc, "5.1", 0, 10, 0).await;
    let b = air.record(&svc, "5.1", 10, 20, 0).await;
    let (ra, rb) = (svc.completed(&a.id).await, svc.completed(&b.id).await);
    assert_eq!(air.tuner.tuners().len(), 1);
    let name = if handover { "handover" } else { "stop+redial" };
    let ma = measure(&air, &svc, &format!("back-to-back A ({name})"), &ra, "5.1").await;
    let mb = measure(&air, &svc, &format!("back-to-back B ({name})"), &rb, "5.1").await;
    assert!(
        ma.gaps.is_empty() && mb.gaps.is_empty(),
        "{:?} {:?}",
        ma.gaps,
        mb.gaps
    );
    // The two recordings together, by their own timestamps.
    let mut pts = video_pts(air.db.path(), &svc.play(&a.id, None).await.1).await;
    let first_len = pts.len();
    let second = video_pts(air.db.path(), &svc.play(&b.id, None).await.1).await;
    let overlap = second
        .iter()
        .filter(|p| pts.binary_search(p).is_ok())
        .count();
    pts.extend(second);
    pts.sort_unstable();
    pts.dedup();
    let frame = 90_000.0 / FPS;
    let gaps: Vec<f64> = pts
        .windows(2)
        .map(|w| (w[1] - w[0]) as f64)
        .filter(|d| *d > 1.5 * frame)
        .map(|d| (d - frame) / 90_000.0)
        .collect();
    let together = pts.len() as f64 / FPS;
    let connections = air
        .tuner
        .ground_truth()
        .events()
        .iter()
        .filter(|e| matches!(e, softtuner::Event::Connect { .. }))
        .count();
    println!(
        "MEASURED antenna back-to-back ({name}): together_on_disk={together:.2}s of 20.00s \
         gap_between={:?} frames_in_both={overlap} (A {first_len} frames) tuner_connections={connections}",
        gaps.iter()
            .map(|g| (g * 100.0).round() / 100.0)
            .collect::<Vec<_>>()
    );
    (together, gaps, overlap as f64 / FPS)
}

/// The capture that is running carries straight on into the next recording:
/// one connection to the tuner, nothing lost at the boundary.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn antenna_back_to_back_on_one_tuner_loses_nothing_at_the_boundary() {
    let (together, gaps, overlap) = back_to_back(true).await;
    assert!(gaps.is_empty(), "{gaps:?}");
    assert!(together > 19.0, "{together}");
    // The second file opens before its programme, inside the first one's tail.
    assert!(overlap >= 1.0, "{overlap}");
}

/// Without the handover the first capture stops and the second starts, but
/// both read the same hub, whose connection outlives the change: still no gap.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn antenna_back_to_back_without_handover_keeps_the_tuner_connection() {
    let (_, gaps, _) = back_to_back(false).await;
    assert!(gaps.iter().sum::<f64>() < 1.0, "{gaps:?}");
}

/// A recording and viewers of its channel on a device with one tuner: they
/// share it, and their coming and going costs the recording nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn antenna_viewers_share_the_recordings_tuner_and_cost_it_nothing() {
    use crate::tuner::{Purpose, hub::Join};
    let air = air(1, &["5.1"], vec![]).await;
    let svc = air.boot().await;
    let tuners = svc.state.streams.tuners.clone();
    let ch = tuners
        .candidates(&svc.pool, air.channel(&svc, "5.1").await)
        .await
        .unwrap()
        .remove(0);
    // One viewer is there first and leaves in the middle of the recording.
    let watch = |n: usize| {
        let lease = tuners
            .leases
            .join(
                &ch.device_id,
                ch.stream_id,
                Purpose::Live,
                &format!("live:{n}"),
            )
            .unwrap();
        (lease, tuners.hubs.open(&ch).reader(Join::Latest, false))
    };
    let _rt = svc.rt().enter();
    let (first_lease, mut first) = watch(0);
    assert!(first.next().await.is_some());
    let rec = air.record(&svc, "5.1", 0, 16, 0).await;
    air.recording(&rec.id, 100_000).await;
    for n in 1..5 {
        let (lease, mut r) = watch(n);
        assert!(r.next().await.is_some());
        tokio::time::sleep(Duration::from_millis(700)).await;
        drop((lease, r));
    }
    drop((first_lease, first));
    let row = svc.completed(&rec.id).await;
    let m = measure(&air, &svc, "shared with viewers", &row, "5.1").await;
    assert!(m.gaps.is_empty(), "{:?}", m.gaps);
    assert_eq!(journal::list_parts(&air.dir(&rec.id)).len(), 1);
    assert!(m.on_disk > 14.0, "{}", m.on_disk);
    let connects = air.tuner.ground_truth().events();
    let connects = connects
        .iter()
        .filter(|e| matches!(e, softtuner::Event::Connect { .. }))
        .count();
    assert_eq!(connects, 1, "one connection for all of them");
}
