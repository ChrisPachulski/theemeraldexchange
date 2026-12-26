//! The tuner itself: listeners, the HDHomeRun and Xtream routes, tuner
//! allocation, the per-connection send loop and the whole-tuner faults.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::config::{Config, Join, WholeFrequency};
use crate::discovery;
use crate::fault::{FaultPlan, Kind, PullMode};
use crate::media::{Media, MediaInfo};
use crate::replay::{Replay, ReplayArgs, Step};
use crate::truth::{Event, GroundTruth, Interval, State, unix_ms};
use crate::whole::Whole;

/// A client this far behind what is due has what it missed thrown away.
const OVERRUN: Duration = Duration::from_secs(1);
const HEAD_LIMIT: usize = 16 * 1024;
const STREAM_HEAD: &[u8] =
    b"HTTP/1.1 200 OK\r\nContent-Type: video/mpeg\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cut {
    None,
    NetworkPull,
    Killed,
    Shutdown,
}

/// A tuner in use, as status.json shows it.
#[derive(Debug, Clone, PartialEq)]
pub struct TunerUse {
    pub channel: String,
    pub peer: std::net::IpAddr,
    pub conn: u64,
}

struct Ports {
    http: u16,
    stream: u16,
    discovery: Option<u16>,
}

struct Shared {
    cfg: Config,
    plan: Arc<FaultPlan>,
    device_id: u32,
    media: Vec<Option<Arc<Media>>>,
    truth: Arc<GroundTruth>,
    started: Instant,
    ports: Ports,
    tuners: Mutex<Vec<Option<TunerUse>>>,
    scan: Mutex<Option<Instant>>,
    next_conn: AtomicU64,
    /// Bumped to cut every live stream; the value says why.
    cut: watch::Sender<(u64, Cut)>,
    pull: Mutex<Option<(Instant, PullMode)>>,
    running: watch::Sender<bool>,
    die_fired: AtomicBool,
    listeners: Mutex<Vec<JoinHandle<()>>>,
    schedule: Mutex<Vec<JoinHandle<()>>>,
}

pub struct Tuner;

/// A running tuner. Dropping the handle does not stop it; call [`Handle::shutdown`].
#[derive(Clone)]
pub struct Handle {
    shared: Arc<Shared>,
}

struct TunerSlot {
    shared: Arc<Shared>,
    index: usize,
}

impl Drop for TunerSlot {
    fn drop(&mut self) {
        self.shared.tuners.lock().unwrap()[self.index] = None;
    }
}

impl Tuner {
    /// Index the channel files, bind the ports and start serving.
    pub async fn start(cfg: Config) -> Result<Handle, String> {
        cfg.validate()?;
        let device_id = cfg.device_id_u32()?;
        let mut media = Vec::new();
        for c in &cfg.channels {
            media.push(match &c.file {
                Some(path) => {
                    let path = path.clone();
                    let m = tokio::task::spawn_blocking(move || Media::open(&path))
                        .await
                        .map_err(|e| e.to_string())??;
                    Some(Arc::new(m))
                }
                None => None,
            });
        }
        let log = match &cfg.log {
            Some(path) => Some(
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path)
                    .map_err(|e| format!("{}: {e}", path.display()))?,
            ),
            None => None,
        };
        let bind = |port: u16| {
            let addr = format!("{}:{port}", cfg.bind);
            async move {
                TcpListener::bind(&addr)
                    .await
                    .map_err(|e| format!("bind {addr}: {e}"))
            }
        };
        let http = bind(cfg.http_port).await?;
        let stream = bind(cfg.stream_port).await?;
        let udp = match cfg.discovery_port {
            Some(port) => match UdpSocket::bind((cfg.bind.as_str(), port)).await {
                Ok(s) => Some(s),
                Err(e) => {
                    tracing::warn!("UDP discovery off: bind {}:{port}: {e}", cfg.bind);
                    None
                }
            },
            None => None,
        };
        let port_of = |l: &TcpListener| l.local_addr().map(|a| a.port()).map_err(|e| e.to_string());
        let ports = Ports {
            http: port_of(&http)?,
            stream: port_of(&stream)?,
            discovery: udp
                .as_ref()
                .and_then(|s| s.local_addr().ok())
                .map(|a| a.port()),
        };
        let shared = Arc::new(Shared {
            plan: Arc::new(cfg.faults.clone()),
            device_id,
            media,
            truth: Arc::new(GroundTruth::with_log(log)),
            started: Instant::now(),
            tuners: Mutex::new(vec![None; cfg.tuner_count]),
            scan: Mutex::new(None),
            next_conn: AtomicU64::new(1),
            cut: watch::channel((0, Cut::None)).0,
            pull: Mutex::new(None),
            running: watch::channel(true).0,
            die_fired: AtomicBool::new(false),
            listeners: Mutex::new(Vec::new()),
            schedule: Mutex::new(Vec::new()),
            ports,
            cfg,
        });
        shared.truth.record(Event::TunerStart {
            unix_ms: unix_ms(),
            http_port: shared.ports.http,
            stream_port: shared.ports.stream,
            tuner_count: shared.cfg.tuner_count,
            channels: shared
                .cfg
                .channels
                .iter()
                .map(|c| c.guide_number.clone())
                .collect(),
        });
        shared.listen(http, stream, udp);
        shared.run_schedule();
        Ok(Handle { shared })
    }
}

impl Handle {
    pub fn http_port(&self) -> u16 {
        self.shared.ports.http
    }
    pub fn stream_port(&self) -> u16 {
        self.shared.ports.stream
    }
    /// The UDP discovery port, when it could be bound.
    pub fn discovery_port(&self) -> Option<u16> {
        self.shared.ports.discovery
    }
    fn host(&self) -> String {
        self.shared.cfg.advertise_host.clone().unwrap_or_else(|| {
            match self.shared.cfg.bind.as_str() {
                "0.0.0.0" | "::" => "127.0.0.1".to_string(),
                other => other.to_string(),
            }
        })
    }
    /// `http://host:port` of discover.json, lineup.json and the Xtream paths.
    pub fn http_base(&self) -> String {
        format!("http://{}:{}", self.host(), self.http_port())
    }
    /// `http://host:port` of `/auto/v…`.
    pub fn stream_base(&self) -> String {
        format!("http://{}:{}", self.host(), self.stream_port())
    }
    pub fn stream_url(&self, guide_number: &str) -> String {
        format!("{}/auto/v{guide_number}", self.stream_base())
    }
    /// The Xtream live URL of the same channel (1-based position in the channel list).
    pub fn xtream_url(&self, guide_number: &str) -> Option<String> {
        let x = &self.shared.cfg.xtream;
        let id = self
            .shared
            .cfg
            .channels
            .iter()
            .position(|c| c.guide_number == guide_number)?
            + 1;
        Some(format!(
            "{}/live/{}/{}/{id}.ts",
            self.http_base(),
            x.username,
            x.password
        ))
    }
    pub fn config(&self) -> &Config {
        &self.shared.cfg
    }
    /// What indexing found in each channel's file (None for a DRM entry without one).
    pub fn media_info(&self) -> Vec<Option<MediaInfo>> {
        self.shared
            .media
            .iter()
            .map(|m| m.as_ref().map(|m| m.info.clone()))
            .collect()
    }
    pub fn ground_truth(&self) -> Arc<GroundTruth> {
        self.shared.truth.clone()
    }
    /// Which channel each tuner is serving.
    pub fn tuners(&self) -> Vec<Option<TunerUse>> {
        self.shared.tuners.lock().unwrap().clone()
    }
    pub fn is_running(&self) -> bool {
        *self.shared.running.borrow()
    }
    /// Resolves once the tuner is down (killed, died or shut down).
    pub async fn wait_down(&self) {
        let mut rx = self.shared.running.subscribe();
        let _ = rx.wait_for(|up| !*up).await;
    }
    /// Resolves once the tuner is serving (again).
    pub async fn wait_up(&self) {
        let mut rx = self.shared.running.subscribe();
        let _ = rx.wait_for(|up| *up).await;
    }
    /// What a `die` fault does in the library: reset every connection and
    /// close the ports, as if the process had been killed.
    pub async fn kill(&self) {
        self.shared.stop(Cut::Killed, "kill").await;
    }
    /// Come back on the same ports after [`Handle::kill`] or a `die` fault.
    /// The plan's clock keeps running from the original start; `die` does not fire twice.
    pub async fn restart(&self) -> Result<(), String> {
        self.shared.restart().await
    }
    /// Stop for good: close connections and ports and end the fault schedule.
    pub async fn shutdown(&self) {
        for task in self.shared.schedule.lock().unwrap().drain(..) {
            task.abort();
        }
        self.shared.stop(Cut::Shutdown, "shutdown").await;
    }
}

struct Request {
    method: String,
    path: String,
    query: HashMap<String, String>,
    host: Option<String>,
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = (b[i] == b'%')
            .then(|| s.get(i + 1..i + 3))
            .flatten()
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        match hex {
            Some(v) => {
                out.push(v);
                i += 3;
            }
            None => {
                out.push(if b[i] == b'+' { b' ' } else { b[i] });
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

async fn read_request(sock: &mut TcpStream) -> Option<Request> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 2048];
    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
        if buf.len() > HEAD_LIMIT {
            return None;
        }
        match sock.read(&mut chunk).await {
            Ok(n) if n > 0 => buf.extend_from_slice(&chunk[..n]),
            _ => return None,
        }
    }
    let head = String::from_utf8_lossy(&buf);
    let mut lines = head.split("\r\n");
    let mut first = lines.next()?.split(' ');
    let (method, target) = (first.next()?.to_string(), first.next()?);
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let host = lines
        .filter_map(|l| l.split_once(':'))
        .find(|(k, _)| k.eq_ignore_ascii_case("host"))
        .map(|(_, v)| v.trim().to_string());
    Some(Request {
        method,
        path: percent_decode(path),
        query: query
            .split('&')
            .filter(|p| !p.is_empty())
            .map(|p| {
                let (k, v) = p.split_once('=').unwrap_or((p, ""));
                (percent_decode(k), percent_decode(v))
            })
            .collect(),
        host,
    })
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "Status",
    }
}

async fn respond(
    sock: &mut TcpStream,
    status: u16,
    headers: &[(&str, &str)],
    kind: &str,
    body: &[u8],
) {
    let mut head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n",
        reason(status),
        body.len()
    );
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    let mut out = head.into_bytes();
    out.extend_from_slice(body);
    let _ = sock.write_all(&out).await;
    let _ = sock.shutdown().await;
}

async fn respond_json(sock: &mut TcpStream, value: &Value) {
    respond(
        sock,
        200,
        &[],
        "application/json",
        value.to_string().as_bytes(),
    )
    .await;
}

async fn respond_text(sock: &mut TcpStream, status: u16, headers: &[(&str, &str)], text: &str) {
    respond(sock, status, headers, "text/plain", text.as_bytes()).await;
}

fn reset(sock: TcpStream) {
    let _ = sock.set_zero_linger();
    drop(sock);
}

async fn reset_stream(sock: TcpStream) {
    // On macOS an abortive close immediately after a write can leave the
    // loopback reader waiting past the simulated outage. Separate the final
    // packet and the reset. Refused connections still reset immediately.
    #[cfg(target_os = "macos")]
    tokio::time::sleep(Duration::from_millis(10)).await;
    reset(sock);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stream_reset_after_the_last_packet_reaches_the_viewer() {
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let mut viewer = TcpStream::connect(addr).await.unwrap();
    let (mut stream, _) = listener.accept().await.unwrap();
    stream.set_nodelay(true).unwrap();
    // Establish the stream first. A single write on a fresh socket does
    // not exercise the same close as interrupting an active broadcast.
    let sender = tokio::spawn(async move {
        for _ in 0..22 {
            stream.write_all(&[0x47; 1316]).await.unwrap();
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        stream.write_all(&[0x47; 1316]).await.unwrap();
        reset_stream(stream).await;
    });
    let mut data = Vec::new();
    let end = tokio::time::timeout(Duration::from_secs(1), viewer.read_to_end(&mut data))
        .await
        .expect("a reset should reach the viewer even when the last packet is in flight");
    sender.await.unwrap();
    assert!(!data.is_empty());
    assert_eq!(end.unwrap_err().kind(), std::io::ErrorKind::ConnectionReset);
}

#[derive(Clone, Copy, PartialEq)]
enum Role {
    Http,
    Stream,
}

impl Shared {
    fn listen(self: &Arc<Self>, http: TcpListener, stream: TcpListener, udp: Option<UdpSocket>) {
        let mut tasks = self.listeners.lock().unwrap();
        tasks.push(tokio::spawn(self.clone().accept(http, Role::Http)));
        tasks.push(tokio::spawn(self.clone().accept(stream, Role::Stream)));
        if let Some(udp) = udp {
            tasks.push(tokio::spawn(self.clone().discover(udp)));
        }
        self.running.send_replace(true);
    }

    async fn stop(self: &Arc<Self>, cut: Cut, why: &str) {
        if !self.running.send_replace(false) {
            return;
        }
        let tasks: Vec<_> = self.listeners.lock().unwrap().drain(..).collect();
        for t in &tasks {
            t.abort();
        }
        // The ports are closed once the accept tasks are gone.
        for t in tasks {
            let _ = t.await;
        }
        self.cut.send_modify(|c| *c = (c.0 + 1, cut));
        self.truth.record(Event::TunerStop {
            unix_ms: unix_ms(),
            reason: why.to_string(),
        });
        // Let the streams notice, log their last interval and go.
        for _ in 0..200 {
            if self.cut.receiver_count() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        self.truth.close_all();
    }

    async fn restart(self: &Arc<Self>) -> Result<(), String> {
        if *self.running.borrow() {
            return Ok(());
        }
        let bind = |port: u16| {
            let addr = format!("{}:{port}", self.cfg.bind);
            async move {
                TcpListener::bind(&addr)
                    .await
                    .map_err(|e| format!("bind {addr}: {e}"))
            }
        };
        let http = bind(self.ports.http).await?;
        let stream = bind(self.ports.stream).await?;
        let udp = match self.ports.discovery {
            Some(port) => UdpSocket::bind((self.cfg.bind.as_str(), port)).await.ok(),
            None => None,
        };
        self.truth
            .record(Event::TunerRestart { unix_ms: unix_ms() });
        self.listen(http, stream, udp);
        Ok(())
    }

    fn fault_event(&self, kind: Kind, phase: &str, channel: Option<String>) {
        self.truth.record(Event::Fault {
            unix_ms: unix_ms(),
            fault: kind.as_str().to_string(),
            phase: phase.to_string(),
            channel,
            conn: None,
            seconds: None,
        });
    }

    /// The whole-tuner faults, each on its own timer from tuner start.
    fn run_schedule(self: &Arc<Self>) {
        let mut tasks = self.schedule.lock().unwrap();
        for f in self.plan.faults.iter().cloned() {
            if !matches!(f.kind, Kind::NetworkPull | Kind::Die | Kind::HttpError) {
                continue;
            }
            let me = self.clone();
            tasks.push(tokio::spawn(async move {
                let at = me.started + Duration::from_secs_f64(f.at);
                let end = at + Duration::from_secs_f64(f.duration.unwrap_or(0.0));
                tokio::time::sleep_until(at).await;
                match f.kind {
                    Kind::NetworkPull => {
                        *me.pull.lock().unwrap() = Some((end, f.mode.unwrap_or_default()));
                        me.cut.send_modify(|c| *c = (c.0 + 1, Cut::NetworkPull));
                        me.fault_event(f.kind, "start", None);
                        tokio::time::sleep_until(end).await;
                        *me.pull.lock().unwrap() = None;
                        me.fault_event(f.kind, "end", None);
                    }
                    Kind::HttpError => {
                        me.fault_event(f.kind, "start", f.channel.clone());
                        tokio::time::sleep_until(end).await;
                        me.fault_event(f.kind, "end", f.channel.clone());
                    }
                    Kind::Die => {
                        if me.die_fired.swap(true, Ordering::SeqCst) {
                            return;
                        }
                        me.fault_event(f.kind, "at", None);
                        if me.cfg.exit_on_die {
                            me.truth.record(Event::TunerStop {
                                unix_ms: unix_ms(),
                                reason: "die".into(),
                            });
                            me.truth.close_all();
                            std::process::exit(crate::DIE_EXIT_CODE);
                        }
                        me.stop(Cut::Killed, "die").await;
                        if let Some(after) = f.restart_after {
                            tokio::time::sleep(Duration::from_secs_f64(after.max(0.0))).await;
                            if let Err(e) = me.restart().await {
                                tracing::error!("restart after die: {e}");
                            }
                        }
                    }
                    _ => {}
                }
            }));
        }
    }

    fn pulled(&self) -> Option<(Instant, PullMode)> {
        self.pull
            .lock()
            .unwrap()
            .filter(|(until, _)| Instant::now() < *until)
    }

    async fn accept(self: Arc<Self>, listener: TcpListener, role: Role) {
        loop {
            let Ok((sock, peer)) = listener.accept().await else {
                tokio::time::sleep(Duration::from_millis(20)).await;
                continue;
            };
            match self.pulled() {
                Some((_, PullMode::Reset)) => reset(sock),
                Some((until, PullMode::Timeout)) => {
                    // Held open and never answered, like a host that fell off the network.
                    tokio::spawn(async move {
                        tokio::time::sleep_until(until).await;
                        reset(sock);
                    });
                }
                None => {
                    let _ = sock.set_nodelay(true);
                    tokio::spawn(self.clone().connection(sock, peer, role));
                }
            }
        }
    }

    async fn discover(self: Arc<Self>, udp: UdpSocket) {
        let mut buf = [0u8; 2048];
        loop {
            let Ok((n, peer)) = udp.recv_from(&mut buf).await else {
                tokio::time::sleep(Duration::from_millis(20)).await;
                continue;
            };
            if self.pulled().is_some() {
                continue;
            }
            // The address this host would use to reach the asker.
            let host = self.cfg.advertise_host.clone().or_else(|| {
                let probe = std::net::UdpSocket::bind((self.cfg.bind.as_str(), 0)).ok()?;
                probe.connect(peer).ok()?;
                Some(probe.local_addr().ok()?.ip().to_string())
            });
            let base = self.base_url(host.as_deref().unwrap_or("127.0.0.1"));
            if let Some(reply) = discovery::reply(
                &buf[..n],
                self.device_id,
                self.cfg.tuner_count as u8,
                &base,
                &format!("{base}/lineup.json"),
            ) {
                let _ = udp.send_to(&reply, peer).await;
            }
        }
    }

    fn base_url(&self, host: &str) -> String {
        match self.ports.http {
            80 => format!("http://{host}"),
            port => format!("http://{host}:{port}"),
        }
    }

    /// The host to put in handed-out URLs for this request.
    fn host_for(&self, req: &Request, sock: &TcpStream) -> String {
        if let Some(h) = &self.cfg.advertise_host {
            return h.clone();
        }
        let named = req.host.as_deref().map(|h| match h.rsplit_once(':') {
            Some((name, port)) if port.parse::<u16>().is_ok() => name,
            _ => h,
        });
        match named {
            Some(h) if !h.is_empty() => h.to_string(),
            _ => sock
                .local_addr()
                .map_or_else(|_| "127.0.0.1".into(), |a| a.ip().to_string()),
        }
    }

    /// An http_error fault in force now, for this channel or for everything.
    fn http_error(&self, guide_number: Option<&str>) -> Option<u16> {
        let now = self.started.elapsed().as_secs_f64();
        self.plan
            .faults
            .iter()
            .find(|f| {
                f.kind == Kind::HttpError
                    && now >= f.at
                    && now < f.end()
                    && match (&f.channel, guide_number) {
                        (None, _) => true,
                        (Some(c), Some(g)) => c == g,
                        (Some(_), None) => false,
                    }
            })
            .map(|f| f.status.unwrap_or(503))
    }

    fn scan_progress(&self) -> Option<u64> {
        let mut scan = self.scan.lock().unwrap();
        let started = (*scan)?;
        let share = if self.cfg.scan_seconds > 0.0 {
            started.elapsed().as_secs_f64() / self.cfg.scan_seconds
        } else {
            1.0
        };
        if share >= 1.0 {
            *scan = None;
            return None;
        }
        Some((share * 100.0) as u64)
    }

    async fn connection(self: Arc<Self>, mut sock: TcpStream, peer: SocketAddr, role: Role) {
        let Ok(Some(req)) =
            tokio::time::timeout(Duration::from_secs(10), read_request(&mut sock)).await
        else {
            return;
        };
        if let Some(status) = self.http_error(None) {
            return respond_text(&mut sock, status, &[], "softtuner: scripted http_error\n").await;
        }
        let path = req.path.clone();
        if role == Role::Stream {
            let mut parts = path.trim_start_matches('/').splitn(2, '/');
            let (first, rest) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
            let tuner = match first {
                "auto" => Some(None),
                t => t
                    .strip_prefix("tuner")
                    .and_then(|n| n.parse::<usize>().ok())
                    .map(Some),
            };
            if let (Some(tuner), Some(hz)) = (tuner, rest.strip_prefix("ch")) {
                return self.tune_whole(sock, peer, &req, hz, tuner).await;
            }
            let (Some(tuner), Some(number)) = (tuner, rest.strip_prefix('v')) else {
                return respond_text(&mut sock, 404, &[], "Not Found\n").await;
            };
            if req.method != "GET" {
                return respond_text(&mut sock, 405, &[], "Method Not Allowed\n").await;
            }
            return self.tune(sock, peer, &req, number, tuner).await;
        }
        match (req.method.as_str(), path.as_str()) {
            ("GET", "/discover.json") => {
                let base = self.base_url(&self.host_for(&req, &sock));
                let body = json!({
                    "FriendlyName": self.cfg.friendly_name,
                    "ModelNumber": self.cfg.model_number,
                    "FirmwareName": "softtuner",
                    "FirmwareVersion": env!("CARGO_PKG_VERSION"),
                    "DeviceID": self.cfg.device_id,
                    "DeviceAuth": "softtuner",
                    "BaseURL": base,
                    "LineupURL": format!("{base}/lineup.json"),
                    "TunerCount": self.cfg.tuner_count,
                });
                respond_json(&mut sock, &body).await;
            }
            ("GET", "/lineup.json") => {
                let host = self.host_for(&req, &sock);
                let list: Vec<Value> = self
                    .cfg
                    .channels
                    .iter()
                    .map(|c| {
                        let mut e = json!({
                            "GuideNumber": c.guide_number,
                            "GuideName": c.guide_name,
                            "VideoCodec": c.video_codec,
                            "AudioCodec": c.audio_codec,
                            "URL": format!("http://{host}:{}/auto/v{}", self.ports.stream, c.guide_number),
                        });
                        if c.hd {
                            e["HD"] = json!(1);
                        }
                        if c.drm {
                            e["DRM"] = json!(1);
                        }
                        e
                    })
                    .collect();
                respond_json(&mut sock, &Value::Array(list)).await;
            }
            ("GET", "/lineup_status.json") => {
                let body = match self.scan_progress() {
                    Some(progress) => json!({
                        "ScanInProgress": 1,
                        "Progress": progress,
                        "Found": self.cfg.channels.len() as u64 * progress / 100,
                    }),
                    None => json!({
                        "ScanInProgress": 0,
                        "ScanPossible": 1,
                        "Source": "Antenna",
                        "SourceList": ["Antenna", "Cable"],
                    }),
                };
                respond_json(&mut sock, &body).await;
            }
            ("POST", "/lineup.post") => match req.query.get("scan").map(String::as_str) {
                Some("start") => {
                    *self.scan.lock().unwrap() = Some(Instant::now());
                    respond_text(&mut sock, 200, &[], "").await;
                }
                Some("abort") => {
                    *self.scan.lock().unwrap() = None;
                    respond_text(&mut sock, 200, &[], "").await;
                }
                _ => respond_text(&mut sock, 400, &[], "Bad Request\n").await,
            },
            (_, "/lineup.post") => respond_text(&mut sock, 405, &[], "Method Not Allowed\n").await,
            ("GET", "/status.json") => {
                let tuners = self.tuners.lock().unwrap().clone();
                let list: Vec<Value> = tuners
                    .iter()
                    .enumerate()
                    .map(|(i, t)| {
                        let resource = format!("tuner{i}");
                        let Some(t) = t else {
                            return json!({ "Resource": resource });
                        };
                        if let Some(hz) = t.channel.strip_prefix("ch") {
                            return json!({
                                "Resource": resource,
                                "Frequency": hz.parse::<u64>().unwrap_or(0),
                                "SignalStrengthPercent": 100,
                                "SignalQualityPercent": 95,
                                "SymbolQualityPercent": 100,
                                "TargetIP": t.peer.to_string(),
                            });
                        }
                        let at = self
                            .cfg
                            .channels
                            .iter()
                            .position(|c| c.guide_number == t.channel)
                            .unwrap_or(0);
                        let c = &self.cfg.channels[at];
                        json!({
                            "Resource": resource,
                            "VctNumber": c.guide_number,
                            "VctName": c.guide_name,
                            "Frequency": c.frequency.unwrap_or(473_000_000 + 6_000_000 * at as u64),
                            "SignalStrengthPercent": 100,
                            "SignalQualityPercent": 95,
                            "SymbolQualityPercent": 100,
                            "TargetIP": t.peer.to_string(),
                        })
                    })
                    .collect();
                respond_json(&mut sock, &Value::Array(list)).await;
            }
            ("GET", "/player_api.php") => {
                let body = self.player_api(&req, &sock);
                respond_json(&mut sock, &body).await;
            }
            ("GET", p) if p.starts_with("/live/") => self.xtream_live(sock, peer, &req).await,
            _ => respond_text(&mut sock, 404, &[], "Not Found\n").await,
        }
    }

    fn xtream_auth(&self, user: Option<&str>, pass: Option<&str>) -> bool {
        user == Some(self.cfg.xtream.username.as_str())
            && pass == Some(self.cfg.xtream.password.as_str())
    }

    fn player_api(&self, req: &Request, sock: &TcpStream) -> Value {
        let q = |k: &str| req.query.get(k).map(String::as_str);
        if !self.xtream_auth(q("username"), q("password")) {
            return json!({ "user_info": { "auth": 0 } });
        }
        match q("action") {
            None | Some("") => {
                let now = unix_ms() / 1000;
                json!({
                    "user_info": {
                        "username": self.cfg.xtream.username,
                        "password": self.cfg.xtream.password,
                        "message": "softtuner test panel",
                        "auth": 1,
                        "status": "Active",
                        "exp_date": null,
                        "is_trial": "0",
                        "active_cons": "0",
                        "created_at": "0",
                        "max_connections": "100",
                        "allowed_output_formats": ["ts"],
                    },
                    "server_info": {
                        "url": self.host_for(req, sock),
                        "port": self.ports.http.to_string(),
                        "https_port": "",
                        "server_protocol": "http",
                        "rtmp_port": "",
                        "timezone": "UTC",
                        "timestamp_now": now,
                        "time_now": "",
                    },
                })
            }
            Some("get_live_categories") => json!([
                { "category_id": "1", "category_name": "softtuner antenna", "parent_id": 0 }
            ]),
            Some("get_live_streams") => Value::Array(
                self.cfg
                    .channels
                    .iter()
                    .enumerate()
                    .filter(|(_, c)| !c.drm)
                    .map(|(i, c)| {
                        json!({
                            "num": i + 1,
                            "name": format!("{} {}", c.guide_number, c.guide_name),
                            "stream_type": "live",
                            "stream_id": i + 1,
                            "stream_icon": "",
                            "epg_channel_id": format!("softtuner.{}", c.guide_number),
                            "added": "0",
                            "category_id": "1",
                            "custom_sid": "",
                            "tv_archive": 0,
                            "direct_source": "",
                            "tv_archive_duration": 0,
                            "is_adult": "0",
                        })
                    })
                    .collect(),
            ),
            Some(_) => json!([]),
        }
    }

    fn reject(&self, channel: &str, status: u16, why: &str) {
        self.truth.record(Event::Rejected {
            unix_ms: unix_ms(),
            channel: channel.to_string(),
            status,
            reason: why.to_string(),
        });
    }

    async fn xtream_live(self: Arc<Self>, mut sock: TcpStream, peer: SocketAddr, req: &Request) {
        let parts: Vec<&str> = req.path.trim_start_matches('/').split('/').collect();
        let [_, user, pass, file] = parts[..] else {
            return respond_text(&mut sock, 404, &[], "Not Found\n").await;
        };
        if !self.xtream_auth(Some(user), Some(pass)) {
            return respond_text(&mut sock, 401, &[], "Unauthorized\n").await;
        }
        let id = file
            .strip_suffix(".ts")
            .unwrap_or(file)
            .parse::<usize>()
            .ok();
        let Some(index) = id
            .filter(|n| (1..=self.cfg.channels.len()).contains(n))
            .map(|n| n - 1)
        else {
            return respond_text(&mut sock, 404, &[], "Not Found\n").await;
        };
        let channel = &self.cfg.channels[index];
        if channel.drm {
            self.reject(&channel.guide_number, 403, "drm");
            return respond_text(&mut sock, 403, &[], "Forbidden\n").await;
        }
        if let Some(status) = self.http_error(Some(&channel.guide_number)) {
            self.reject(&channel.guide_number, status, "http_error");
            return respond_text(&mut sock, status, &[], "softtuner: scripted http_error\n").await;
        }
        self.stream(sock, peer, vec![index], None, "xtream", None)
            .await;
    }

    async fn tune(
        self: Arc<Self>,
        mut sock: TcpStream,
        peer: SocketAddr,
        req: &Request,
        number: &str,
        wanted: Option<usize>,
    ) {
        let Some(index) = self
            .cfg
            .channels
            .iter()
            .position(|c| c.guide_number == number)
        else {
            return respond_text(&mut sock, 404, &[], "Not Found\n").await;
        };
        if wanted.is_some_and(|t| t >= self.cfg.tuner_count) {
            return respond_text(&mut sock, 404, &[], "Not Found\n").await;
        }
        let channel = &self.cfg.channels[index];
        if channel.drm {
            self.reject(number, 403, "drm");
            let h = [("X-HDHomeRun-Error", "811 Content Protection Required")];
            return respond_text(&mut sock, 403, &h, "811 Content Protection Required\n").await;
        }
        if let Some(status) = self.http_error(Some(number)) {
            self.reject(number, status, "http_error");
            return respond_text(&mut sock, status, &[], "softtuner: scripted http_error\n").await;
        }
        let Some(slot) = self.take_tuner(number, peer, wanted) else {
            return self.all_in_use(sock, number).await;
        };
        let duration = duration_of(req);
        self.stream(sock, peer, vec![index], Some(slot), "hdhr", duration)
            .await;
    }

    /// `/auto/ch<Hz>`: everything on one frequency.
    async fn tune_whole(
        self: Arc<Self>,
        mut sock: TcpStream,
        peer: SocketAddr,
        req: &Request,
        hz: &str,
        wanted: Option<usize>,
    ) {
        let on_it: Vec<usize> = (0..self.cfg.channels.len())
            .filter(|i| {
                let c = &self.cfg.channels[*i];
                c.program.is_some() && c.frequency.is_some_and(|f| f.to_string() == hz)
            })
            .collect();
        let clear: Vec<usize> = (on_it.iter().copied())
            .filter(|i| !self.cfg.channels[*i].drm)
            .collect();
        let ours = wanted.is_none_or(|t| t < self.cfg.tuner_count);
        let refused = self.cfg.whole_frequency == WholeFrequency::Refuse;
        if refused || clear.is_empty() || !ours || req.method != "GET" {
            return respond_text(&mut sock, 404, &[], "Not Found\n").await;
        }
        let name = format!("ch{hz}");
        let Some(slot) = self.take_tuner(&name, peer, wanted) else {
            return self.all_in_use(sock, &name).await;
        };
        let sent = match self.cfg.whole_frequency {
            WholeFrequency::FirstOnly => clear[..1].to_vec(),
            _ => on_it,
        };
        let duration = duration_of(req);
        self.stream(sock, peer, sent, Some(slot), "whole", duration)
            .await;
    }

    async fn all_in_use(&self, mut sock: TcpStream, number: &str) {
        self.reject(number, 503, "all_tuners_in_use");
        let h = [("X-HDHomeRun-Error", "805 All Tuners In Use")];
        respond_text(&mut sock, 503, &h, "805 All Tuners In Use\n").await;
    }

    fn take_tuner(
        self: &Arc<Self>,
        number: &str,
        peer: SocketAddr,
        wanted: Option<usize>,
    ) -> Option<(TunerSlot, u64)> {
        let conn = self.next_conn.fetch_add(1, Ordering::SeqCst);
        let slot = {
            let mut tuners = self.tuners.lock().unwrap();
            let free = match wanted {
                Some(t) => tuners[t].is_none().then_some(t),
                None => tuners.iter().position(Option::is_none),
            };
            free.map(|t| {
                tuners[t] = Some(TunerUse {
                    channel: number.to_string(),
                    peer: peer.ip(),
                    conn,
                });
                TunerSlot {
                    shared: self.clone(),
                    index: t,
                }
            })
        };
        slot.map(|s| (s, conn))
    }

    /// Send a channel, or the channels of a frequency, to one client until it
    /// leaves or the tuner cuts it.
    async fn stream(
        self: Arc<Self>,
        mut sock: TcpStream,
        peer: SocketAddr,
        sent: Vec<usize>,
        slot: Option<(TunerSlot, u64)>,
        via: &'static str,
        duration: Option<f64>,
    ) {
        // A frequency's connection is logged as "ch<Hz>".
        let name = slot
            .as_ref()
            .and_then(|(s, _)| self.tuners.lock().unwrap()[s.index].clone())
            .map_or_else(
                || self.cfg.channels[sent[0]].guide_number.clone(),
                |t| t.channel,
            );
        if sent.len() == 1 && self.media[sent[0]].is_none() {
            return respond_text(&mut sock, 500, &[], "no media\n").await;
        }
        let mut cut_rx = self.cut.subscribe();
        cut_rx.mark_unchanged();
        if !*self.running.borrow() {
            return reset(sock);
        }
        let (slot, conn) = match slot {
            Some((slot, conn)) => (Some(slot), conn),
            None => (None, self.next_conn.fetch_add(1, Ordering::SeqCst)),
        };
        let start = Instant::now();
        let start_ms = unix_ms();
        let replay = |index: usize| {
            Some(Replay::new(ReplayArgs {
                media: self.media[index].clone()?,
                plan: self.plan.clone(),
                channel: index,
                guide_number: &self.cfg.channels[index].guide_number,
                tuner_secs: (start - self.started).as_secs_f64(),
                broadcast_ticks: match self.cfg.join {
                    Join::Live => start_ms.saturating_sub(self.cfg.epoch_unix_ms) * 27_000,
                    Join::FileStart => 0,
                },
                timestamp_offset: self.cfg.timestamp_offset_seconds,
            }))
        };
        // A frequency with one channel on it is still a frequency.
        let single = (via != "whole" || self.cfg.whole_frequency == WholeFrequency::FirstOnly)
            .then(|| replay(sent[0]))
            .flatten();
        let mut replay = match single {
            Some(one) => Source::One(one),
            None => Source::Whole(Whole::new(
                sent.iter()
                    .map(|i| (&self.cfg.channels[*i], replay(*i)))
                    .collect(),
            )),
        };
        let template = Interval {
            conn,
            channel: name.clone(),
            via: via.to_string(),
            tuner: slot.as_ref().map(|s| s.index),
            state: State::Carried,
            fault: None,
            start_unix_ms: start_ms,
            end_unix_ms: start_ms,
            packets_sent: 0,
            packets_dropped: 0,
        };
        self.truth.record(Event::Connect {
            unix_ms: start_ms,
            conn,
            channel: name.clone(),
            via: via.to_string(),
            tuner: template.tuner,
            peer: peer.to_string(),
        });
        let deadline = duration.map(|d| start + Duration::from_secs_f64(d));
        let after =
            |ticks: u64| start + Duration::from_nanos((u128::from(ticks) * 1000 / 27) as u64);
        let mut clock_offset = 0.0;
        let (mut rd, mut wr) = sock.split();
        let mut head_sent = false;
        let why = 'send: {
            if replay.lock_delay().is_none_or(|(_, head_first)| head_first) {
                if wr.write_all(STREAM_HEAD).await.is_err() {
                    break 'send "client_closed";
                }
                head_sent = true;
            }
            loop {
                if deadline.is_some_and(|d| Instant::now() >= d) {
                    break "duration_reached";
                }
                let step = match replay.next_step() {
                    Ok(step) => step,
                    Err(e) => {
                        tracing::error!("{name}: {e}");
                        break "read_error";
                    }
                };
                match step {
                    Step::Silence { until, fault, .. } => {
                        self.truth.transition(
                            &template,
                            State::Silent,
                            Some(fault.as_str()),
                            unix_ms(),
                        );
                        let until = deadline.map_or(after(until), |d| d.min(after(until)));
                        if let Some(why) = wait(&mut rd, &mut cut_rx, until).await {
                            break why;
                        }
                    }
                    Step::Send {
                        at,
                        data,
                        sent,
                        dropped,
                        degraded,
                        clock_offset: offset,
                    } => {
                        let due = after(at);
                        let now = Instant::now();
                        if due > now + Duration::from_micros(500) {
                            if let Some(why) = wait(&mut rd, &mut cut_rx, due).await {
                                break why;
                            }
                        } else if now.duration_since(due) > OVERRUN {
                            let late = now.duration_since(due);
                            self.truth.transition(
                                &template,
                                State::Overrun,
                                Some("slow_client"),
                                unix_ms().saturating_sub(late.as_millis() as u64),
                            );
                            replay.skip_to(((now - start).as_nanos() * 27 / 1000) as u64);
                            continue;
                        }
                        if !head_sent {
                            if wr.write_all(STREAM_HEAD).await.is_err() {
                                break "client_closed";
                            }
                            head_sent = true;
                        }
                        if offset != clock_offset {
                            self.truth.record(Event::Fault {
                                unix_ms: unix_ms(),
                                fault: Kind::ClockJump.as_str().into(),
                                phase: "at".into(),
                                channel: Some(name.clone()),
                                conn: Some(conn),
                                seconds: Some(offset - clock_offset),
                            });
                            clock_offset = offset;
                        }
                        self.truth.transition(
                            &template,
                            if degraded {
                                State::Degraded
                            } else {
                                State::Carried
                            },
                            degraded.then_some(Kind::PacketLoss.as_str()),
                            unix_ms(),
                        );
                        if !data.is_empty() {
                            tokio::select! {
                                r = wr.write_all(&data) => if r.is_err() { break "client_closed" },
                                _ = cut_rx.changed() => break cut_reason(&cut_rx),
                            }
                        }
                        self.truth.count(conn, sent, dropped);
                    }
                }
            }
        };
        let now = unix_ms();
        self.truth.close(conn, now);
        self.truth.record(Event::Disconnect {
            unix_ms: now,
            conn,
            reason: why.to_string(),
        });
        drop(slot);
        if matches!(why, "network_pull" | "tuner_killed") {
            reset_stream(sock).await;
        }
        // stop() waits for every stream to complete the reset.
        drop(cut_rx);
    }
}

/// What goes out on one connection.
enum Source {
    One(Replay),
    Whole(Whole),
}

impl Source {
    fn lock_delay(&self) -> Option<(Duration, bool)> {
        match self {
            Source::One(r) => r.lock_delay(),
            Source::Whole(w) => w.lock_delay(),
        }
    }
    fn next_step(&mut self) -> std::io::Result<Step> {
        match self {
            Source::One(r) => r.next_step(),
            Source::Whole(w) => w.next_step(),
        }
    }
    fn skip_to(&mut self, rel: u64) {
        match self {
            Source::One(r) => r.skip_to(rel),
            Source::Whole(w) => w.skip_to(rel),
        }
    }
}

fn duration_of(req: &Request) -> Option<f64> {
    let d = req.query.get("duration")?.parse::<f64>().ok()?;
    (d > 0.0).then_some(d)
}

fn cut_reason(rx: &watch::Receiver<(u64, Cut)>) -> &'static str {
    match rx.borrow().1 {
        Cut::NetworkPull => "network_pull",
        Cut::Killed => "tuner_killed",
        Cut::Shutdown | Cut::None => "tuner_stopped",
    }
}

/// Sleep until `until`, or say why the stream is over.
async fn wait(
    rd: &mut tokio::net::tcp::ReadHalf<'_>,
    cut: &mut watch::Receiver<(u64, Cut)>,
    until: Instant,
) -> Option<&'static str> {
    let mut scratch = [0u8; 64];
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(until) => return None,
            r = rd.read(&mut scratch) => match r {
                Ok(n) if n > 0 => continue,
                _ => return Some("client_closed"),
            },
            _ = cut.changed() => return Some(cut_reason(cut)),
        }
    }
}
