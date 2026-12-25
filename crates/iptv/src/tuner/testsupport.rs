//! A local stand-in for an HDHomeRun, for tests: the JSON API on one
//! 127.0.0.1 port and the stream on another (a real device uses 80 and 5004),
//! with a tuner budget that answers 805 when it runs out. No test dials a
//! real device or broadcasts on the host's network.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderName, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde_json::{Value, json};

use super::device;
use super::ts::tests::Mux;

struct Inner {
    device_id: String,
    tuners: usize,
    /// `host:port` of the JSON API and of the stream.
    host: Mutex<String>,
    stream_host: Mutex<String>,
    /// Lineup entries; an entry without `URL` gets the stream URL of its
    /// guide number.
    lineup: Mutex<Value>,
    /// What BaseURL claims (default: the truth).
    base_url: Mutex<Option<String>>,
    scanning: AtomicBool,
    /// lineup_status.json fails.
    status_broken: AtomicBool,
    /// Reading the lineup starts a scan.
    scan_on_read: AtomicBool,
    /// Nothing answers here any more.
    gone: AtomicBool,
    scans: Mutex<Vec<String>>,
    active: AtomicUsize,
    /// Tuners some other app holds.
    external: AtomicUsize,
    stream_hits: Mutex<Vec<String>>,
    /// Bumped to end every open stream.
    cuts: tokio::sync::watch::Sender<u64>,
}

pub struct MockTuner {
    /// `127.0.0.1:<port>` of the JSON API (what HDHOMERUN_HOSTS holds).
    pub host: String,
    /// `127.0.0.1:<port>` the lineup's stream URLs point at.
    pub stream_host: String,
    inner: Arc<Inner>,
}

pub fn entry(number: &str, name: &str, video: &str, audio: &str) -> Value {
    json!({"GuideNumber": number, "GuideName": name, "VideoCodec": video, "AudioCodec": audio, "HD": 1})
}

pub fn protected(number: &str, name: &str, video: &str, audio: &str) -> Value {
    let mut e = entry(number, name, video, audio);
    e["DRM"] = json!(1);
    e
}

struct Tuned(Arc<Inner>);

impl Drop for Tuned {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::SeqCst);
    }
}

fn refusal(status: StatusCode, error: &'static str) -> Response {
    (
        status,
        [(HeaderName::from_static("x-hdhomerun-error"), error)],
    )
        .into_response()
}

async fn discover(State(i): State<Arc<Inner>>) -> Response {
    if i.gone.load(Ordering::SeqCst) {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    let base = i
        .base_url
        .lock()
        .unwrap()
        .clone()
        .unwrap_or_else(|| format!("http://{}", i.host.lock().unwrap()));
    axum::Json(json!({
        "FriendlyName": "HDHomeRun FLEX 4K",
        "ModelNumber": "HDFX-4K",
        "FirmwareName": "hdhomerun_dvr_atsc3",
        "FirmwareVersion": "20250815",
        "DeviceID": i.device_id,
        "DeviceAuth": "never-read",
        "BaseURL": base,
        "LineupURL": format!("{base}/lineup.json"),
        "TunerCount": i.tuners,
    }))
    .into_response()
}

async fn lineup(State(i): State<Arc<Inner>>) -> Response {
    if i.scan_on_read.load(Ordering::SeqCst) {
        i.scanning.store(true, Ordering::SeqCst);
    }
    let stream = i.stream_host.lock().unwrap().clone();
    let mut v = i.lineup.lock().unwrap().clone();
    for e in v.as_array_mut().into_iter().flatten() {
        if e.get("URL").is_none() {
            let n = e["GuideNumber"].as_str().unwrap_or("").to_string();
            e["URL"] = json!(format!("http://{stream}/auto/v{n}"));
        }
    }
    axum::Json(v).into_response()
}

async fn lineup_status(State(i): State<Arc<Inner>>) -> Response {
    if i.status_broken.load(Ordering::SeqCst) {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    let mut v = json!({"ScanInProgress": 0, "ScanPossible": 1, "Source": "Antenna",
        "SourceList": ["Antenna", "Cable"]});
    if i.scanning.load(Ordering::SeqCst) {
        v["ScanInProgress"] = json!(1);
        v["Progress"] = json!(50);
        v["Found"] = json!(12);
    }
    axum::Json(v).into_response()
}

async fn lineup_post(
    State(i): State<Arc<Inner>>,
    Query(q): Query<Vec<(String, String)>>,
) -> Response {
    let get = |k: &str| {
        q.iter()
            .find(|(n, _)| n == k)
            .map(|(_, v)| v.clone())
            .unwrap_or_default()
    };
    match get("scan").as_str() {
        "start" => {
            i.scans.lock().unwrap().push(get("source"));
            i.scanning.store(true, Ordering::SeqCst);
        }
        "abort" => i.scanning.store(false, Ordering::SeqCst),
        _ => return StatusCode::BAD_REQUEST.into_response(),
    }
    StatusCode::OK.into_response()
}

async fn status(State(i): State<Arc<Inner>>) -> Response {
    let busy = i.active.load(Ordering::SeqCst) + i.external.load(Ordering::SeqCst);
    let rows: Vec<Value> = (0..i.tuners)
        .map(|n| {
            if n < busy {
                json!({"Resource": format!("tuner{n}"), "VctNumber": "5.1", "VctName": "WEWS-HD",
                    "Frequency": 177000000, "SignalStrengthPercent": 100,
                    "SignalQualityPercent": 95, "SymbolQualityPercent": 100,
                    "TargetIP": "192.0.2.7"})
            } else {
                json!({"Resource": format!("tuner{n}")})
            }
        })
        .collect();
    axum::Json(rows).into_response()
}

async fn stream(State(i): State<Arc<Inner>>, Path(ch): Path<String>) -> Response {
    if i.gone.load(Ordering::SeqCst) {
        return StatusCode::NOT_FOUND.into_response();
    }
    i.stream_hits.lock().unwrap().push(ch.clone());
    let number = ch.strip_prefix('v').unwrap_or(&ch).to_string();
    let found = i.lineup.lock().unwrap().as_array().and_then(|a| {
        a.iter()
            .find(|e| e["GuideNumber"] == json!(number))
            .cloned()
    });
    let Some(e) = found else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if e.get("DRM").is_some_and(|d| d == &json!(1)) {
        return refusal(StatusCode::FORBIDDEN, "811 Content Protection Required");
    }
    let busy = i.active.fetch_add(1, Ordering::SeqCst) + i.external.load(Ordering::SeqCst);
    let tuned = Tuned(i.clone());
    if busy >= i.tuners {
        drop(tuned);
        return refusal(StatusCode::SERVICE_UNAVAILABLE, "805 All Tuners In Use");
    }
    // A real (undecodable) mux: a picture group of MPEG-2 and AC-3 every
    // 40 ms until the client leaves or `cut` is called.
    let cut = i.cuts.subscribe();
    let body = futures_util::stream::unfold(
        (tuned, Mux::default(), cut),
        |(tuned, mut mux, mut cut)| async move {
            tokio::select! {
                () = tokio::time::sleep(Duration::from_millis(40)) => {}
                _ = cut.changed() => return None,
            }
            mux.gop(true, true);
            let bytes = Bytes::from(std::mem::take(&mut mux.out));
            Some((Ok::<_, std::io::Error>(bytes), (tuned, mux, cut)))
        },
    );
    (
        [(axum::http::header::CONTENT_TYPE, "video/mpeg")],
        Body::from_stream(body),
    )
        .into_response()
}

async fn bind() -> (tokio::net::TcpListener, String) {
    claim(tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap())
}

/// The host of a listener a mock tuner is about to serve on. A port the
/// system has just handed out belongs to nobody else, so whatever an earlier
/// test said about it is stale: a tuner is on the home network, and its port
/// is private. Without this the ffmpeg proxy let a request through to a tuner
/// whose port another test had called public (2 of 100 suite runs).
pub(super) fn claim(l: tokio::net::TcpListener) -> (tokio::net::TcpListener, String) {
    let host = format!("127.0.0.1:{}", l.local_addr().unwrap().port());
    crate::xtream::test_private(&format!("http://{host}"));
    (l, host)
}

impl MockTuner {
    pub async fn start(device_id: &str, tuners: usize, lineup_entries: Value) -> MockTuner {
        let inner = Arc::new(Inner {
            device_id: device_id.into(),
            tuners,
            host: Mutex::default(),
            stream_host: Mutex::default(),
            lineup: Mutex::new(lineup_entries),
            base_url: Mutex::new(None),
            scanning: AtomicBool::new(false),
            status_broken: AtomicBool::new(false),
            scan_on_read: AtomicBool::new(false),
            gone: AtomicBool::new(false),
            scans: Mutex::default(),
            active: AtomicUsize::new(0),
            external: AtomicUsize::new(0),
            stream_hits: Mutex::default(),
            cuts: tokio::sync::watch::Sender::new(0),
        });
        let (api_l, host) = bind().await;
        let (stream_l, stream_host) = bind().await;
        *inner.host.lock().unwrap() = host.clone();
        *inner.stream_host.lock().unwrap() = stream_host.clone();
        let api = Router::new()
            .route("/discover.json", get(discover))
            .route("/lineup.json", get(lineup))
            .route("/lineup_status.json", get(lineup_status))
            .route("/lineup.post", post(lineup_post))
            .route("/status.json", get(status))
            .with_state(inner.clone());
        let streams = Router::new()
            .route("/auto/{ch}", get(stream))
            .with_state(inner.clone());
        tokio::spawn(async move { axum::serve(api_l, api).await.unwrap() });
        tokio::spawn(async move { axum::serve(stream_l, streams).await.unwrap() });
        MockTuner {
            host,
            stream_host,
            inner,
        }
    }

    pub fn base(&self) -> String {
        format!("http://{}", self.host)
    }

    pub fn stream_url(&self, number: &str) -> String {
        format!("http://{}/auto/v{number}", self.stream_host)
    }

    pub fn set_lineup(&self, entries: Value) {
        *self.inner.lineup.lock().unwrap() = entries;
    }

    /// Make discover.json claim another BaseURL.
    pub fn claim_base_url(&self, base: &str) {
        *self.inner.base_url.lock().unwrap() = Some(base.to_string());
    }

    pub fn break_status(&self, broken: bool) {
        self.inner.status_broken.store(broken, Ordering::SeqCst);
    }

    /// A scan starts while the lineup is being read.
    pub fn scan_on_read(&self, on: bool) {
        self.inner.scan_on_read.store(on, Ordering::SeqCst);
        self.inner.scanning.store(false, Ordering::SeqCst);
    }

    /// It got another address: nothing answers at this one any more.
    pub fn leave(&self) {
        self.inner.gone.store(true, Ordering::SeqCst);
        self.cut();
    }

    /// The scan ends with `entries` as the new lineup.
    pub fn finish_scan(&self, entries: Value) {
        self.set_lineup(entries);
        self.inner.scanning.store(false, Ordering::SeqCst);
    }

    /// The `source` of every scan started.
    pub fn scans(&self) -> Vec<String> {
        self.inner.scans.lock().unwrap().clone()
    }

    /// Stream connections open right now.
    pub fn active(&self) -> usize {
        self.inner.active.load(Ordering::SeqCst)
    }

    /// Every open stream ends.
    pub fn cut(&self) {
        self.inner.cuts.send_modify(|n| *n += 1);
    }

    /// Another app holds `n` of the tuners.
    pub fn occupy(&self, n: usize) {
        self.inner.external.store(n, Ordering::SeqCst);
    }

    /// Every `/auto/<ch>` request, in order.
    pub fn stream_hits(&self) -> Vec<String> {
        self.inner.stream_hits.lock().unwrap().clone()
    }

    /// Answer discovery broadcasts for this device on a loopback UDP port.
    pub async fn udp_responder(&self) -> SocketAddr {
        udp_responder(&self.base(), self.inner.tuners as u8).await
    }
}

/// A UDP socket that answers every discover request with `base_url`.
pub async fn udp_responder(base_url: &str, tuners: u8) -> SocketAddr {
    let sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let addr = sock.local_addr().unwrap();
    let mut payload = device::tlv(0x01, &1u32.to_be_bytes());
    payload.extend(device::tlv(0x02, &0x1234_ABCDu32.to_be_bytes()));
    payload.extend(device::tlv(0x10, &[tuners]));
    payload.extend(device::tlv(0x2A, base_url.as_bytes()));
    payload.extend(device::tlv(
        0x27,
        format!("{base_url}/lineup.json").as_bytes(),
    ));
    let reply = device::frame(0x0003, &payload);
    tokio::spawn(async move {
        let mut buf = [0u8; 512];
        while let Ok((n, from)) = sock.recv_from(&mut buf).await {
            if device::unframe(&buf[..n]).is_some_and(|(kind, _)| kind == 0x0002) {
                let _ = sock.send_to(&reply, from).await;
            }
        }
    });
    addr
}
