//! The tuner over real sockets on 127.0.0.1: the HDHomeRun and Xtream shapes,
//! tuner allocation, real-time pacing, each fault as a client sees it, and
//! the ground-truth record of it all.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use softtuner::fault::{Clock, Fault, FaultPlan, Kind, PullMode};
use softtuner::synth::{self, Spec, VIDEO_PID};
use softtuner::truth::{self, Event, State};
use softtuner::{Channel, Config, Handle, Join, Tuner, discovery, ts};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

struct Rig {
    handle: Handle,
    dir: tempfile::TempDir,
}

/// A tuner with two playable channels (5.1, 7.1) and a DRM entry (9.9),
/// each a one-second 1 Mb/s synthetic loop.
async fn rig(edit: impl FnOnce(&mut Config)) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("synth.ts");
    std::fs::write(&file, synth::build(&Spec::default())).unwrap();
    let mut sd = Channel::new("7.1", "TEST-SD", &file);
    sd.hd = false;
    let drm = Channel {
        file: None,
        drm: true,
        ..Channel::new("9.9", "TEST-DRM", "")
    };
    let mut cfg = Config {
        discovery_port: Some(0),
        channels: vec![Channel::new("5.1", "TEST-HD", &file), sd, drm],
        ..Config::default()
    };
    edit(&mut cfg);
    Rig {
        handle: Tuner::start(cfg).await.unwrap(),
        dir,
    }
}

fn plan(faults: Vec<Fault>) -> FaultPlan {
    FaultPlan { seed: 1, faults }
}

fn fault(kind: Kind, at: f64, set: impl FnOnce(&mut Fault)) -> Fault {
    let mut f = Fault::new(kind, at);
    set(&mut f);
    f
}

struct Response {
    status: u16,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

impl Response {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap()
    }
}

/// An open response whose body is still arriving.
struct Open {
    status: u16,
    headers: HashMap<String, String>,
    sock: TcpStream,
    /// Body bytes that came with the head.
    early: Vec<u8>,
}

async fn open(port: u16, method: &str, path: &str) -> std::io::Result<Open> {
    let mut sock = TcpStream::connect(("127.0.0.1", port)).await?;
    sock.write_all(
        format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n").as_bytes(),
    )
    .await?;
    let mut buf = Vec::new();
    let end = loop {
        if let Some(at) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break at;
        }
        let mut chunk = [0u8; 4096];
        match sock.read(&mut chunk).await? {
            0 => return Err(std::io::ErrorKind::UnexpectedEof.into()),
            n => buf.extend_from_slice(&chunk[..n]),
        }
    };
    let head = String::from_utf8_lossy(&buf[..end]).into_owned();
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .unwrap()
        .split(' ')
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let headers = lines
        .filter_map(|l| l.split_once(": "))
        .map(|(k, v)| (k.to_ascii_lowercase(), v.to_string()))
        .collect();
    Ok(Open {
        status,
        headers,
        sock,
        early: buf[end + 4..].to_vec(),
    })
}

async fn send(port: u16, method: &str, path: &str) -> std::io::Result<Response> {
    let mut o = open(port, method, path).await?;
    let mut body = o.early;
    o.sock.read_to_end(&mut body).await?;
    Ok(Response {
        status: o.status,
        headers: o.headers,
        body,
    })
}

async fn get(port: u16, path: &str) -> Response {
    send(port, "GET", path).await.unwrap()
}

struct Capture {
    data: Vec<u8>,
    /// When each read returned, seconds since the capture began, and how much.
    arrivals: Vec<(f64, usize)>,
    /// How the stream ended, if it did inside the capture.
    ended: Option<Result<(), std::io::ErrorKind>>,
}

impl Capture {
    fn longest_gap(&self) -> f64 {
        self.arrivals
            .windows(2)
            .map(|w| w[1].0 - w[0].0)
            .fold(0.0, f64::max)
    }
    fn packets(&self) -> &[u8] {
        &self.data[..self.data.len() - self.data.len() % ts::PACKET]
    }
}

async fn capture(o: &mut Open, secs: f64) -> Capture {
    let began = Instant::now();
    let mut c = Capture {
        data: std::mem::take(&mut o.early),
        arrivals: Vec::new(),
        ended: None,
    };
    if !c.data.is_empty() {
        c.arrivals.push((0.0, c.data.len()));
    }
    let mut chunk = vec![0u8; 64 * 1024];
    while began.elapsed().as_secs_f64() < secs {
        let left = Duration::from_secs_f64(secs).saturating_sub(began.elapsed());
        match tokio::time::timeout(left, o.sock.read(&mut chunk)).await {
            Err(_) => break,
            Ok(Ok(0)) => {
                c.ended = Some(Ok(()));
                break;
            }
            Ok(Ok(n)) => {
                c.arrivals.push((began.elapsed().as_secs_f64(), n));
                c.data.extend_from_slice(&chunk[..n]);
            }
            Ok(Err(e)) => {
                c.ended = Some(Err(e.kind()));
                break;
            }
        }
    }
    c
}

async fn eventually(what: &str, mut check: impl AsyncFnMut() -> bool) {
    let began = Instant::now();
    while !check().await {
        assert!(
            began.elapsed() < Duration::from_secs(5),
            "never happened: {what}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_device_endpoints_have_the_hdhomerun_shapes() {
    let rig = rig(|c| c.scan_seconds = 0.8).await;
    let (http, stream) = (rig.handle.http_port(), rig.handle.stream_port());
    assert_ne!(http, 0);
    assert_ne!(stream, 0);

    let base = format!("http://127.0.0.1:{http}");
    let r = get(http, "/discover.json").await;
    assert_eq!(r.headers["content-type"], "application/json");
    assert_eq!(
        r.json(),
        json!({
            "FriendlyName": "softtuner (software test tuner)",
            "ModelNumber": "SOFTTUNER",
            "FirmwareName": "softtuner",
            "FirmwareVersion": env!("CARGO_PKG_VERSION"),
            "DeviceID": "50F7C0DE",
            "DeviceAuth": "softtuner",
            "BaseURL": base,
            "LineupURL": format!("{base}/lineup.json"),
            "TunerCount": 2,
        })
    );
    assert_eq!(rig.handle.http_base(), base);

    assert_eq!(
        get(http, "/lineup.json").await.json(),
        json!([
            {"GuideNumber": "5.1", "GuideName": "TEST-HD", "VideoCodec": "MPEG2", "AudioCodec": "AC3", "HD": 1,
             "URL": format!("http://127.0.0.1:{stream}/auto/v5.1")},
            {"GuideNumber": "7.1", "GuideName": "TEST-SD", "VideoCodec": "MPEG2", "AudioCodec": "AC3",
             "URL": format!("http://127.0.0.1:{stream}/auto/v7.1")},
            {"GuideNumber": "9.9", "GuideName": "TEST-DRM", "VideoCodec": "MPEG2", "AudioCodec": "AC3", "HD": 1, "DRM": 1,
             "URL": format!("http://127.0.0.1:{stream}/auto/v9.9")},
        ])
    );
    assert_eq!(
        rig.handle.stream_url("5.1"),
        format!("http://127.0.0.1:{stream}/auto/v5.1")
    );

    let idle = json!({"ScanInProgress": 0, "ScanPossible": 1, "Source": "Antenna", "SourceList": ["Antenna", "Cable"]});
    assert_eq!(get(http, "/lineup_status.json").await.json(), idle);
    assert_eq!(
        send(http, "GET", "/lineup.post?scan=start")
            .await
            .unwrap()
            .status,
        405
    );
    assert_eq!(
        send(http, "POST", "/lineup.post?scan=bogus")
            .await
            .unwrap()
            .status,
        400
    );
    assert_eq!(
        send(http, "POST", "/lineup.post?scan=start&source=Antenna")
            .await
            .unwrap()
            .status,
        200
    );
    tokio::time::sleep(Duration::from_millis(420)).await;
    let scanning = get(http, "/lineup_status.json").await.json();
    assert_eq!(scanning["ScanInProgress"], 1);
    let progress = scanning["Progress"].as_u64().unwrap();
    assert!((40..100).contains(&progress), "{scanning}");
    assert_eq!(scanning["Found"], 3 * progress / 100);
    assert_eq!(scanning.as_object().unwrap().len(), 3);
    eventually("the scan finishes", async || {
        get(http, "/lineup_status.json").await.json() == idle
    })
    .await;
    send(http, "POST", "/lineup.post?scan=start").await.unwrap();
    assert_eq!(
        get(http, "/lineup_status.json").await.json()["ScanInProgress"],
        1
    );
    send(http, "POST", "/lineup.post?scan=abort").await.unwrap();
    assert_eq!(get(http, "/lineup_status.json").await.json(), idle);

    assert_eq!(
        get(http, "/status.json").await.json(),
        json!([{"Resource": "tuner0"}, {"Resource": "tuner1"}])
    );
    assert_eq!(get(http, "/nope").await.status, 404);
    // Streams live on the stream port only, as on the device.
    assert_eq!(get(http, "/auto/v5.1").await.status, 404);
    assert_eq!(get(stream, "/discover.json").await.status, 404);
    assert_eq!(get(stream, "/auto/v4.4").await.status, 404);
    assert_eq!(get(stream, "/auto/ch5.1").await.status, 404);
    assert_eq!(get(stream, "/tuner7/v5.1").await.status, 404);

    let r = get(stream, "/auto/v9.9").await;
    assert_eq!(r.status, 403);
    assert_eq!(
        r.headers["x-hdhomerun-error"],
        "811 Content Protection Required"
    );
    assert_eq!(
        rig.handle.tuners(),
        [None, None],
        "a protected channel never takes a tuner"
    );
    rig.handle.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn every_tuner_busy_is_805_until_a_client_leaves() {
    let rig = rig(|_| {}).await;
    let (http, stream) = (rig.handle.http_port(), rig.handle.stream_port());
    let mut a = open(stream, "GET", "/auto/v5.1").await.unwrap();
    let b = open(stream, "GET", "/auto/v7.1").await.unwrap();
    assert_eq!((a.status, b.status), (200, 200));
    assert_eq!(a.headers["content-type"], "video/mpeg");

    let status = get(http, "/status.json").await.json();
    assert_eq!(
        status[0],
        json!({"Resource": "tuner0", "VctNumber": "5.1", "VctName": "TEST-HD", "Frequency": 473000000,
               "SignalStrengthPercent": 100, "SignalQualityPercent": 95, "SymbolQualityPercent": 100,
               "TargetIP": "127.0.0.1"})
    );
    assert_eq!(status[1]["VctNumber"], "7.1");
    assert_eq!(rig.handle.tuners().iter().flatten().count(), 2);

    for path in ["/auto/v5.1", "/tuner0/v5.1", "/tuner1/v7.1"] {
        let r = get(stream, path).await;
        assert_eq!(r.status, 503, "{path}");
        assert_eq!(r.headers["x-hdhomerun-error"], "805 All Tuners In Use");
    }
    // The stream that is on keeps flowing through all that.
    assert!(capture(&mut a, 0.3).await.data.len() > 20_000);

    drop(b);
    eventually("tuner1 frees when its client disconnects", async || {
        rig.handle.tuners()[1].is_none()
    })
    .await;
    assert_eq!(
        get(http, "/status.json").await.json()[1],
        json!({"Resource": "tuner1"})
    );
    // The named tuner is the one handed out.
    let c = open(stream, "GET", "/tuner1/v5.1").await.unwrap();
    assert_eq!(c.status, 200);
    assert_eq!(rig.handle.tuners()[1].as_ref().unwrap().channel, "5.1");
    drop(a);
    drop(c);
    eventually("both free", async || rig.handle.tuners() == [None, None]).await;

    let rejected = rig
        .handle
        .ground_truth()
        .events()
        .iter()
        .filter(|e| matches!(e, Event::Rejected { status: 503, reason, .. } if reason == "all_tuners_in_use"))
        .count();
    assert_eq!(rejected, 3);
    rig.handle.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_stream_arrives_in_real_time_from_where_the_broadcast_is() {
    // The broadcast began 20.5 loops ago: frame 15 of 30 is on air.
    let spec = Spec::default();
    let epoch = truth::unix_ms() - (20.5 * spec.duration_secs() * 1000.0) as u64;
    let rig = rig(|c| c.epoch_unix_ms = epoch).await;
    let began = Instant::now();
    let mut o = open(rig.handle.stream_port(), "GET", "/auto/v5.1")
        .await
        .unwrap();
    let c = capture(&mut o, 2.5).await;
    let wall = began.elapsed().as_secs_f64();
    assert!(c.ended.is_none());

    let first = synth::frame_indices(c.packets())[0];
    assert!(
        (14..=19).contains(&first),
        "joined at now, got frame {first}"
    );
    // 1 Mb/s for 2.5 s, give or take scheduling.
    let rate = c.data.len() as f64 * 8.0 / wall;
    assert!((0.9e6..1.1e6).contains(&rate), "{rate} b/s over {wall} s");
    // The stream's own clock advanced as much as the wall clock did.
    let r = ts::analyze(c.packets());
    assert!(
        (r.pcr_span - wall).abs() < 0.15,
        "PCR {} s vs wall {wall} s",
        r.pcr_span
    );
    // No bursts: it trickles, with no pause worth the name.
    assert!(c.longest_gap() < 0.25, "{}", c.longest_gap());
    assert!(c.arrivals.len() > 200, "{} reads", c.arrivals.len());
    // And across two loop seams it is one continuous stream.
    assert_eq!((r.sync_errors, r.cc_errors), (0, 0));
    assert!(r.min_pcr_step() > 0.0 && r.max_pcr_step() < 0.06);
    assert!(
        r.pts_steps[&VIDEO_PID]
            .iter()
            .all(|d| (d - 3003.0 / 90e3).abs() < 1e-9)
    );
    let frames = synth::frame_indices(c.packets());
    assert!(frames.len() >= 70 && frames.windows(2).all(|w| w[1] == (w[0] + 1) % 30));
    rig.handle.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn duration_ends_the_stream_and_frees_the_tuner() {
    let rig = rig(|_| {}).await;
    let mut o = open(rig.handle.stream_port(), "GET", "/auto/v5.1?duration=1")
        .await
        .unwrap();
    let began = Instant::now();
    let c = capture(&mut o, 4.0).await;
    assert_eq!(c.ended, Some(Ok(())));
    assert!((0.8..1.6).contains(&began.elapsed().as_secs_f64()));
    eventually("freed", async || rig.handle.tuners() == [None, None]).await;
    let events = rig.handle.ground_truth().events();
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::Disconnect { reason, .. } if reason == "duration_reached"))
    );
    rig.handle.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn slow_lock_holds_back_the_first_byte() {
    let lock = |head_first| {
        fault(Kind::SlowLock, 0.0, move |f| {
            f.clock = Clock::Stream;
            f.delay_ms = Some(600);
            f.channel = Some("5.1".into());
            f.headers_first = head_first;
        })
    };
    let rig1 = rig(|c| c.faults = plan(vec![lock(None)])).await;
    let began = Instant::now();
    let mut o = open(rig1.handle.stream_port(), "GET", "/auto/v5.1")
        .await
        .unwrap();
    let head = began.elapsed().as_secs_f64();
    assert!(
        (0.58..1.2).contains(&head),
        "not even the status line came early: {head}"
    );
    assert!(rig1.handle.tuners()[0].is_some());
    assert!(capture(&mut o, 0.3).await.data.len() > 10_000);
    // The other channel locks at once.
    let began = Instant::now();
    open(rig1.handle.stream_port(), "GET", "/auto/v7.1")
        .await
        .unwrap();
    assert!(began.elapsed().as_secs_f64() < 0.3);
    let silent = rig1.handle.ground_truth().intervals();
    let lock_ms = silent
        .iter()
        .find(|i| i.state == State::Silent && i.fault.as_deref() == Some("slow_lock"))
        .unwrap()
        .millis();
    assert!((570..800).contains(&lock_ms), "{lock_ms}");
    rig1.handle.shutdown().await;

    let rig2 = rig(|c| c.faults = plan(vec![lock(Some(true))])).await;
    let began = Instant::now();
    let mut o = open(rig2.handle.stream_port(), "GET", "/auto/v5.1")
        .await
        .unwrap();
    assert!(
        began.elapsed().as_secs_f64() < 0.3,
        "the head comes at once"
    );
    let c = capture(&mut o, 1.0).await;
    assert!(
        c.arrivals[0].0 > 0.45,
        "the stream does not: {:?}",
        c.arrivals[0]
    );
    rig2.handle.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stall_keeps_the_socket_open_and_sends_nothing() {
    let stall = fault(Kind::Stall, 0.5, |f| {
        f.clock = Clock::Stream;
        f.duration = Some(1.0);
    });
    let rig = rig(|c| c.faults = plan(vec![stall])).await;
    let mut o = open(rig.handle.stream_port(), "GET", "/auto/v5.1")
        .await
        .unwrap();
    let c = capture(&mut o, 2.2).await;
    assert!(c.ended.is_none(), "still connected");
    assert!((0.9..1.3).contains(&c.longest_gap()), "{}", c.longest_gap());
    let quiet = c
        .arrivals
        .iter()
        .filter(|(t, _)| (0.7..1.4).contains(t))
        .count();
    assert_eq!(quiet, 0);
    // What aired during the stall is gone: the stream's clock leapt over it.
    let r = ts::analyze(c.packets());
    assert!((r.max_pcr_step() - 1.0).abs() < 0.1, "{}", r.max_pcr_step());
    assert!(
        rig.handle.tuners()[0].is_some(),
        "the tuner stays taken through a stall"
    );
    // A client that leaves mid-stall is noticed though nothing is being written.
    let mut o = open(rig.handle.stream_port(), "GET", "/auto/v7.1")
        .await
        .unwrap();
    capture(&mut o, 0.7).await;
    drop(o);
    eventually("tuner1 freed mid-stall", async || {
        rig.handle.tuners()[1].is_none()
    })
    .await;
    rig.handle.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn packet_loss_and_clock_jump_show_up_on_the_wire() {
    let loss = fault(Kind::PacketLoss, 0.4, |f| {
        f.clock = Clock::Stream;
        f.duration = Some(0.8);
        f.fraction = Some(0.2);
        f.channel = Some("5.1".into());
    });
    let jump = fault(Kind::ClockJump, 0.5, |f| {
        f.clock = Clock::Stream;
        f.seconds = Some(-30.0);
        f.channel = Some("7.1".into());
    });
    let rig = rig(|c| c.faults = plan(vec![loss, jump])).await;
    let port = rig.handle.stream_port();
    let (mut lossy, mut jumpy) = (
        open(port, "GET", "/auto/v5.1").await.unwrap(),
        open(port, "GET", "/auto/v7.1").await.unwrap(),
    );
    let (lossy, jumpy) = tokio::join!(capture(&mut lossy, 1.6), capture(&mut jumpy, 1.2));

    let r = ts::analyze(lossy.packets());
    assert_eq!(
        r.sync_errors, 0,
        "whole packets are dropped; the rest stay aligned"
    );
    assert!(r.cc_errors > 10, "{}", r.cc_errors);
    let truth = rig.handle.ground_truth();
    let degraded: Vec<_> = truth
        .intervals()
        .into_iter()
        .filter(|i| i.channel == "5.1" && i.state == State::Degraded)
        .collect();
    assert_eq!(degraded.len(), 1);
    assert_eq!(degraded[0].fault.as_deref(), Some("packet_loss"));
    assert!(
        (700..950).contains(&degraded[0].millis()),
        "{}",
        degraded[0].millis()
    );
    let window = degraded[0].packets_sent + degraded[0].packets_dropped;
    let share = degraded[0].packets_dropped as f64 / window as f64;
    assert!((0.14..0.26).contains(&share), "{share} of {window}");

    let r = ts::analyze(jumpy.packets());
    assert_eq!(r.cc_errors, 0);
    let back: Vec<f64> = r.pcr_steps.iter().copied().filter(|d| *d < 0.0).collect();
    assert_eq!(back.len(), 1);
    assert!((back[0] + 30.0).abs() < 0.06, "{back:?}");
    assert!(truth.events().iter().any(|e| matches!(
        e,
        Event::Fault { fault, seconds: Some(s), channel: Some(c), .. } if fault == "clock_jump" && *s == -30.0 && c == "7.1"
    )));
    assert_eq!(truth.millis("7.1", State::Degraded), 0);
    rig.handle.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn http_error_is_a_plain_503_for_its_window() {
    let all = fault(Kind::HttpError, 0.0, |f| f.duration = Some(0.7));
    let one = fault(Kind::HttpError, 0.7, |f| {
        f.duration = Some(0.7);
        f.channel = Some("5.1".into());
        f.status = Some(502);
    });
    let rig = rig(|c| c.faults = plan(vec![all, one])).await;
    let (http, stream) = (rig.handle.http_port(), rig.handle.stream_port());
    for (port, path) in [
        (http, "/discover.json"),
        (http, "/lineup.json"),
        (stream, "/auto/v5.1"),
    ] {
        let r = get(port, path).await;
        assert_eq!(r.status, 503, "{path}");
        assert!(
            !r.headers.contains_key("x-hdhomerun-error"),
            "not a tuner error"
        );
    }
    assert_eq!(rig.handle.tuners(), [None, None]);
    tokio::time::sleep(Duration::from_millis(800)).await;
    // Second window: one channel only, with the status the plan names.
    assert_eq!(get(http, "/discover.json").await.status, 200);
    assert_eq!(get(stream, "/auto/v5.1").await.status, 502);
    assert_eq!(open(stream, "GET", "/auto/v7.1").await.unwrap().status, 200);
    tokio::time::sleep(Duration::from_millis(750)).await;
    assert_eq!(open(stream, "GET", "/auto/v5.1").await.unwrap().status, 200);
    rig.handle.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn network_pull_resets_streams_and_swallows_new_connections() {
    for mode in [PullMode::Timeout, PullMode::Reset] {
        let pull = fault(Kind::NetworkPull, 0.6, |f| {
            f.duration = Some(1.0);
            f.mode = Some(mode);
        });
        let rig = rig(|c| c.faults = plan(vec![pull])).await;
        let (http, stream) = (rig.handle.http_port(), rig.handle.stream_port());
        let began = Instant::now();
        let mut o = open(stream, "GET", "/auto/v5.1").await.unwrap();
        let c = capture(&mut o, 3.0).await;
        let cut = began.elapsed().as_secs_f64();
        assert_eq!(
            c.ended,
            Some(Err(std::io::ErrorKind::ConnectionReset)),
            "{mode:?}"
        );
        assert!((0.5..0.9).contains(&cut), "{cut}");
        assert!(c.data.len() > 30_000);
        eventually("the tuner frees", async || {
            rig.handle.tuners() == [None, None]
        })
        .await;

        // During the pull nothing answers, on either port.
        for port in [http, stream] {
            let began = Instant::now();
            let tried = tokio::time::timeout(
                Duration::from_millis(300),
                send(port, "GET", "/discover.json"),
            )
            .await;
            match mode {
                PullMode::Timeout => assert!(tried.is_err(), "it just hangs"),
                PullMode::Reset => {
                    assert!(tried.unwrap().is_err(), "reset at once");
                    assert!(began.elapsed() < Duration::from_millis(200));
                }
            }
        }
        // A connection parked by the pull is reset when it ends; then service is back.
        let parked = send(stream, "GET", "/auto/v5.1").await;
        if let (PullMode::Timeout, Ok(r)) = (mode, &parked) {
            panic!("a parked connection got an answer: {}", r.status);
        }
        eventually(
            "back after the pull",
            async || matches!(send(http, "GET", "/discover.json").await, Ok(r) if r.status == 200),
        )
        .await;
        let back = began.elapsed().as_secs_f64();
        assert!((1.5..2.3).contains(&back), "{mode:?}: back at {back}");
        assert_eq!(open(stream, "GET", "/auto/v5.1").await.unwrap().status, 200);

        // Service is back the moment the window closes; the "end" event is
        // written by its own task just after, so wait for it before reading.
        eventually("the pull's end is on record", async || {
            rig.handle.ground_truth().events().iter().any(|e| {
                matches!(e, Event::Fault { fault, phase, .. }
                    if fault == "network_pull" && phase == "end")
            })
        })
        .await;
        let events = rig.handle.ground_truth().events();
        assert!(
            events
                .iter()
                .any(|e| matches!(e, Event::Disconnect { reason, .. } if reason == "network_pull"))
        );
        let phases: Vec<&str> = events
            .iter()
            .filter_map(|e| match e {
                Event::Fault { fault, phase, .. } if fault == "network_pull" => {
                    Some(phase.as_str())
                }
                _ => None,
            })
            .collect();
        assert_eq!(phases, ["start", "end"]);
        rig.handle.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn die_stops_the_tuner_dead_and_restart_brings_it_back_on_the_same_ports() {
    let die = fault(Kind::Die, 0.6, |f| f.restart_after = Some(0.8));
    let rig = rig(|c| c.faults = plan(vec![die])).await;
    let (http, stream) = (rig.handle.http_port(), rig.handle.stream_port());
    let mut o = open(stream, "GET", "/auto/v5.1").await.unwrap();
    let c = capture(&mut o, 3.0).await;
    assert_eq!(c.ended, Some(Err(std::io::ErrorKind::ConnectionReset)));
    rig.handle.wait_down().await;
    assert!(!rig.handle.is_running());
    // Dead means the ports are closed, not just quiet.
    for port in [http, stream] {
        let e = TcpStream::connect(("127.0.0.1", port)).await.unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::ConnectionRefused);
    }
    assert_eq!(rig.handle.tuners(), [None, None]);

    rig.handle.wait_up().await;
    assert_eq!(get(http, "/discover.json").await.status, 200);
    let mut o = open(stream, "GET", "/auto/v5.1").await.unwrap();
    assert!(
        capture(&mut o, 0.3).await.data.len() > 10_000,
        "same ports, streaming again"
    );

    // The hook itself: kill and restart by hand, as often as a test likes.
    rig.handle.kill().await;
    assert_eq!(
        capture(&mut o, 1.0).await.ended,
        Some(Err(std::io::ErrorKind::ConnectionReset))
    );
    assert!(TcpStream::connect(("127.0.0.1", http)).await.is_err());
    rig.handle.restart().await.unwrap();
    assert_eq!(get(http, "/lineup.json").await.status, 200);

    let stops: Vec<String> = rig
        .handle
        .ground_truth()
        .events()
        .iter()
        .filter_map(|e| match e {
            Event::TunerStop { reason, .. } => Some(reason.clone()),
            Event::TunerRestart { .. } => Some("restart".into()),
            _ => None,
        })
        .collect();
    assert_eq!(stops, ["die", "restart", "kill", "restart"]);
    rig.handle.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn ground_truth_says_what_was_on_the_wire_and_when() {
    let stall = fault(Kind::Stall, 0.6, |f| {
        f.clock = Clock::Stream;
        f.duration = Some(0.7);
        f.channel = Some("5.1".into());
    });
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("truth.jsonl");
    let rig = rig(|c| {
        c.faults = plan(vec![stall]);
        c.log = Some(log.clone());
    })
    .await;
    let before = truth::unix_ms();
    let mut o = open(rig.handle.stream_port(), "GET", "/auto/v5.1")
        .await
        .unwrap();
    let c = capture(&mut o, 2.0).await;
    drop(o);
    eventually("disconnect logged", async || {
        rig.handle.tuners()[0].is_none()
    })
    .await;
    let after = truth::unix_ms();
    let truth = rig.handle.ground_truth();

    let mine = truth.intervals();
    let shape: Vec<(State, Option<&str>)> =
        mine.iter().map(|i| (i.state, i.fault.as_deref())).collect();
    assert_eq!(
        shape,
        [
            (State::Carried, None),
            (State::Silent, Some("stall")),
            (State::Carried, None)
        ]
    );
    assert!(
        mine.iter()
            .all(|i| i.channel == "5.1" && i.via == "hdhr" && i.tuner == Some(0))
    );
    // The intervals tile the connection: no hole, no overlap, inside the test's own clock.
    assert!(
        mine.windows(2)
            .all(|w| w[0].end_unix_ms == w[1].start_unix_ms)
    );
    assert!(mine[0].start_unix_ms >= before && mine[2].end_unix_ms <= after);
    let ms: Vec<u64> = mine.iter().map(|i| i.millis()).collect();
    assert!((550..680).contains(&ms[0]), "{ms:?}");
    assert!((650..780).contains(&ms[1]), "{ms:?}");
    assert!((600..800).contains(&ms[2]), "{ms:?}");
    // Every packet the client received is accounted for, and none during the stall.
    let sent: u64 = mine.iter().map(|i| i.packets_sent).sum();
    assert_eq!(mine[1].packets_sent, 0);
    assert!(sent as usize >= c.data.len() / ts::PACKET);
    assert!(
        sent as usize <= c.data.len() / ts::PACKET + 600,
        "only what was in flight at the hang-up"
    );
    assert_eq!(truth.millis("5.1", State::Carried), ms[0] + ms[2]);
    assert_eq!(truth.millis("7.1", State::Carried), 0);

    // Two viewers of one channel: per-connection time adds up, covered time does not double.
    let port = rig.handle.stream_port();
    let (mut a, mut b) = (
        open(port, "GET", "/auto/v7.1").await.unwrap(),
        open(port, "GET", "/auto/v7.1").await.unwrap(),
    );
    tokio::join!(capture(&mut a, 0.5), capture(&mut b, 0.5));
    drop((a, b));
    eventually("both gone", async || rig.handle.tuners() == [None, None]).await;
    let summed = truth.millis("7.1", State::Carried);
    let covered = truth::covered_millis(&truth.intervals(), "7.1", State::Carried);
    assert!((900..1300).contains(&summed), "{summed}");
    assert!((450..650).contains(&covered), "{covered}");

    // The JSONL log is the same record, line for line.
    rig.handle.shutdown().await;
    let logged = truth::read_log(&std::fs::read_to_string(&log).unwrap()).unwrap();
    assert_eq!(logged, truth.events());
    assert!(
        matches!(&logged[0], Event::TunerStart { tuner_count: 2, channels, .. } if channels.len() == 3)
    );
    let kinds: Vec<&str> = logged
        .iter()
        .take(7)
        .map(|e| match e {
            Event::TunerStart { .. } => "tuner_start",
            Event::Connect { .. } => "connect",
            Event::Interval(_) => "interval",
            Event::Disconnect { .. } => "disconnect",
            _ => "other",
        })
        .collect();
    assert_eq!(
        kinds,
        [
            "tuner_start",
            "connect",
            "interval",
            "interval",
            "interval",
            "disconnect",
            "connect"
        ]
    );
    assert!(
        std::fs::read_to_string(&log)
            .unwrap()
            .contains(r#""event":"interval","conn":1,"channel":"5.1""#)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_seeded_plan_replays_byte_for_byte_from_the_file_start() {
    let faults = || {
        plan(vec![
            fault(Kind::PacketLoss, 0.1, |f| {
                f.clock = Clock::Stream;
                f.duration = Some(0.5);
                f.fraction = Some(0.1);
            }),
            fault(Kind::ClockJump, 0.3, |f| {
                f.clock = Clock::Stream;
                f.seconds = Some(9.0);
            }),
        ])
    };
    let mut runs = Vec::new();
    for seed in [5, 5, 6] {
        let rig = rig(|c| {
            c.join = Join::FileStart;
            c.faults = FaultPlan { seed, ..faults() };
        })
        .await;
        let mut o = open(rig.handle.stream_port(), "GET", "/auto/v5.1")
            .await
            .unwrap();
        let mut data = capture(&mut o, 0.9).await.data;
        data.truncate(60_000 - 60_000 % ts::PACKET);
        assert_eq!(
            data.len(),
            60_000 - 60_000 % ts::PACKET,
            "0.9 s at 1 Mb/s is over 60 kB"
        );
        runs.push(data);
        rig.handle.shutdown().await;
    }
    assert_eq!(
        synth::frame_indices(&runs[0])[0],
        0,
        "file_start joins at the first packet"
    );
    assert_eq!(runs[0], runs[1]);
    assert_ne!(runs[0], runs[2]);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_xtream_paths_feed_the_same_streams_without_taking_a_tuner() {
    let rig = rig(|c| c.tuner_count = 1).await;
    let (http, stream) = (rig.handle.http_port(), rig.handle.stream_port());
    let api = |extra: &str| format!("/player_api.php?username=softtuner&password=softtuner{extra}");

    let info = get(http, &api("")).await.json();
    assert_eq!(info["user_info"]["auth"], 1);
    assert_eq!(info["user_info"]["status"], "Active");
    assert_eq!(info["user_info"]["max_connections"], "100");
    assert_eq!(info["user_info"]["active_cons"], "0");
    assert_eq!(info["server_info"]["port"], http.to_string());
    assert_eq!(info["server_info"]["server_protocol"], "http");
    assert_eq!(
        get(http, "/player_api.php?username=softtuner&password=wrong")
            .await
            .json(),
        json!({"user_info": {"auth": 0}})
    );
    assert_eq!(
        get(http, &api("&action=get_live_categories")).await.json(),
        json!([{"category_id": "1", "category_name": "softtuner antenna", "parent_id": 0}])
    );
    let streams = get(http, &api("&action=get_live_streams")).await.json();
    let ids: Vec<(i64, &str)> = streams
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            (
                s["stream_id"].as_i64().unwrap(),
                s["name"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        ids,
        [(1, "5.1 TEST-HD"), (2, "7.1 TEST-SD")],
        "the DRM entry is not offered"
    );
    assert_eq!(streams[0]["category_id"], "1");
    assert_eq!(streams[0]["stream_type"], "live");
    assert_eq!(streams[0]["epg_channel_id"], "softtuner.5.1");
    assert_eq!(
        get(http, &api("&action=get_vod_streams")).await.json(),
        json!([])
    );

    assert_eq!(
        rig.handle.xtream_url("7.1").unwrap(),
        format!("http://127.0.0.1:{http}/live/softtuner/softtuner/2.ts")
    );
    assert_eq!(get(http, "/live/softtuner/wrong/1.ts").await.status, 401);
    assert_eq!(
        get(http, "/live/softtuner/softtuner/3.ts").await.status,
        403
    );
    assert_eq!(
        get(http, "/live/softtuner/softtuner/4.ts").await.status,
        404
    );
    assert_eq!(
        get(http, "/live/softtuner/softtuner/0.ts").await.status,
        404
    );

    // The one tuner is taken; Xtream viewers still get in, as many as come.
    let mut tuned = open(stream, "GET", "/auto/v5.1").await.unwrap();
    let mut x1 = open(http, "GET", "/live/softtuner/softtuner/1.ts")
        .await
        .unwrap();
    let mut x2 = open(http, "GET", "/live/softtuner/softtuner/1.ts")
        .await
        .unwrap();
    assert_eq!((tuned.status, x1.status, x2.status), (200, 200, 200));
    assert_eq!(x1.headers["content-type"], "video/mpeg");
    assert_eq!(get(stream, "/auto/v7.1").await.status, 503);
    let (a, b, c) = tokio::join!(
        capture(&mut tuned, 0.8),
        capture(&mut x1, 0.8),
        capture(&mut x2, 0.8)
    );
    // Same broadcast both ways: the same frames carry the same timestamps.
    let stamps = |c: &Capture| -> HashMap<u32, u64> {
        c.packets()
            .chunks_exact(ts::PACKET)
            .filter_map(|p| Some((synth::frame_index(p)?, ts::pts(p)?)))
            .collect()
    };
    let (sa, sb, sc) = (stamps(&a), stamps(&b), stamps(&c));
    let shared: Vec<&u32> = sa
        .keys()
        .filter(|k| sb.contains_key(k) && sc.contains_key(k))
        .collect();
    assert!(shared.len() >= 15, "{}", shared.len());
    assert!(shared.iter().all(|k| sa[k] == sb[k] && sb[k] == sc[k]));
    assert_eq!(ts::analyze(b.packets()).cc_errors, 0);

    let truth = rig.handle.ground_truth();
    let mut via: Vec<(String, Option<usize>)> = truth
        .intervals()
        .iter()
        .map(|i| (i.via.clone(), i.tuner))
        .collect();
    // Three sockets close at once; the order they are logged in is not defined.
    via.sort();
    assert_eq!(
        via,
        [
            ("hdhr".to_string(), Some(0)),
            ("xtream".to_string(), None),
            ("xtream".to_string(), None)
        ]
    );
    rig.handle.shutdown().await;
    drop(rig.dir);
}

#[tokio::test(flavor = "multi_thread")]
async fn udp_discovery_answers_with_the_device_and_its_urls() {
    let first = rig(|c| c.tuner_count = 3).await;
    let port = first
        .handle
        .discovery_port()
        .expect("an ephemeral UDP port binds");
    let sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let mut buf = [0u8; 1024];
    let mut ask = async |packet: Vec<u8>| {
        sock.send_to(&packet, ("127.0.0.1", port)).await.unwrap();
        tokio::time::timeout(Duration::from_millis(400), sock.recv_from(&mut buf))
            .await
            .ok()
            .map(|r| discovery::parse_reply(&buf[..r.unwrap().0]).unwrap())
    };
    let found = ask(discovery::request(None))
        .await
        .expect("a wildcard request is answered");
    let base = first.handle.http_base();
    assert_eq!(
        found,
        discovery::Found {
            device_id: 0x50F7_C0DE,
            tuner_count: 3,
            lineup_url: format!("{base}/lineup.json"),
            base_url: base,
        }
    );
    assert!(ask(discovery::request(Some(0x50F7_C0DE))).await.is_some());
    assert!(
        ask(discovery::request(Some(0x1111_1111))).await.is_none(),
        "another device's id"
    );
    assert!(
        ask(vec![0, 2, 0, 0, 1, 2, 3, 4]).await.is_none(),
        "bad checksum"
    );

    // A taken discovery port is not fatal: the tuner runs without discovery.
    let second = rig(|c| c.discovery_port = Some(port)).await;
    assert_eq!(second.handle.discovery_port(), None);
    assert_eq!(
        get(second.handle.http_port(), "/discover.json")
            .await
            .status,
        200
    );
    second.handle.shutdown().await;
    first.handle.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bad_config_is_refused_with_a_reason() {
    let dir = tempfile::tempdir().unwrap();
    let start = async |edit: fn(&mut Config)| {
        let mut cfg = Config {
            discovery_port: None,
            channels: vec![Channel::new("5.1", "A", dir.path().join("missing.ts"))],
            ..Config::default()
        };
        edit(&mut cfg);
        Tuner::start(cfg).await.err().unwrap()
    };
    assert!(start(|_| {}).await.contains("missing.ts"));
    assert!(
        start(|c| c.device_id = "xyz".into())
            .await
            .contains("eight hex digits")
    );
    assert!(start(|c| c.tuner_count = 0).await.contains("tuner_count"));
    assert!(
        start(|c| c.channels.push(c.channels[0].clone()))
            .await
            .contains("listed twice")
    );
    assert!(
        start(|c| c.channels[0].file = None)
            .await
            .contains("needs a `file`")
    );
    assert!(
        start(|c| {
            let mut f = Fault::new(Kind::Stall, 1.0);
            f.duration = Some(1.0);
            f.channel = Some("8.8".into());
            c.faults.faults.push(f);
        })
        .await
        .contains("no channel 8.8")
    );
    // The JSON form: unknown keys are typos, relative files resolve against the config's folder.
    assert!(Config::from_json(r#"{"tuner_cuont": 2}"#, dir.path()).is_err());
    let cfg = Config::from_json(
        r#"{"tuner_count": 4, "http_port": 8080, "stream_port": 5004,
            "channels": [{"guide_number": "5.1", "guide_name": "A", "file": "a.ts", "hd": true}],
            "faults": {"seed": 7, "faults": [{"type": "die", "at": 30}]}}"#,
        dir.path(),
    )
    .unwrap();
    assert_eq!(
        cfg.channels[0].file.as_deref(),
        Some(dir.path().join("a.ts").as_path())
    );
    assert_eq!(
        (cfg.tuner_count, cfg.stream_port, cfg.faults.seed),
        (4, 5004, 7)
    );
    assert_eq!(cfg.channels[0].video_codec, "MPEG2");
}

#[test]
fn the_readme_examples_are_valid() {
    let readme = include_str!("../README.md");
    let blocks: Vec<&str> = readme
        .split("```json\n")
        .skip(1)
        .map(|b| b.split("```").next().unwrap())
        .collect();
    assert_eq!(blocks.len(), 3, "config, fault plan, log sample");
    let cfg = Config::from_json(blocks[0], std::path::Path::new("/tmp/x")).unwrap();
    cfg.validate().unwrap();
    assert_eq!(cfg.channels.len(), 3);
    assert!(cfg.channels[2].drm && cfg.channels[2].file.is_none());
    let plan = FaultPlan::from_json(blocks[1]).unwrap();
    let kinds: Vec<&str> = plan.faults.iter().map(|f| f.kind.as_str()).collect();
    assert_eq!(
        kinds,
        [
            "slow_lock",
            "packet_loss",
            "stall",
            "clock_jump",
            "http_error",
            "network_pull",
            "die"
        ],
        "the example shows every fault type"
    );
    assert_eq!(truth::read_log(blocks[2]).unwrap().len(), 5);
}
