//! The tuner's published interface: its JSON over plain http and the UDP
//! discovery broadcast. Every URL dialed here is either the `host[:port]` an
//! operator configured / an admin typed, or a URL built from a device row.
//! Redirects are never followed and no proxy is used (a tuner is on the LAN).

use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::TunerError;
use crate::egress::authority_of;

/// The discovery broadcast address and port.
pub const BROADCAST: SocketAddr = SocketAddr::new(std::net::IpAddr::V4(Ipv4Addr::BROADCAST), 65001);
/// How long replies to one broadcast are collected.
pub const UDP_WAIT: Duration = Duration::from_millis(700);
const HTTP_TIMEOUT: Duration = Duration::from_secs(5);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
/// A lineup of a few hundred channels is ~100 KiB.
const MAX_BODY: usize = 4 * 1024 * 1024;
const MAX_TUNERS: i64 = 16;
/// Answers to one broadcast that are looked at.
const MAX_REPLIES: usize = 32;

const TYPE_DISCOVER_REQ: u16 = 0x0002;
const TYPE_DISCOVER_RPY: u16 = 0x0003;
const TAG_DEVICE_TYPE: u8 = 0x01;
const TAG_DEVICE_ID: u8 = 0x02;
const TAG_TUNER_COUNT: u8 = 0x10;
const TAG_LINEUP_URL: u8 = 0x27;
const TAG_BASE_URL: u8 = 0x2A;
const DEVICE_TYPE_TUNER: u32 = 0x0000_0001;
const DEVICE_ID_WILDCARD: u32 = 0xFFFF_FFFF;

/// A device as its discover.json describes it, already checked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Discovered {
    pub device_id: String,
    /// `http://host[:port]`, no trailing slash.
    pub base_url: String,
    pub lineup_url: String,
    pub tuner_count: i64,
    pub name: Option<String>,
    pub model: Option<String>,
    pub firmware: Option<String>,
}

// DeviceAuth is deliberately not read: nothing here needs it.
#[derive(Deserialize)]
struct DiscoverJson {
    #[serde(rename = "DeviceID")]
    device_id: Option<String>,
    #[serde(rename = "BaseURL")]
    base_url: Option<String>,
    #[serde(rename = "LineupURL")]
    lineup_url: Option<String>,
    #[serde(rename = "TunerCount")]
    tuner_count: Option<i64>,
    #[serde(rename = "FriendlyName")]
    name: Option<String>,
    #[serde(rename = "ModelNumber")]
    model: Option<String>,
    #[serde(rename = "FirmwareVersion")]
    firmware: Option<String>,
}

/// One lineup.json entry.
#[derive(Clone, Debug, Deserialize)]
pub struct LineupEntry {
    #[serde(rename = "GuideNumber")]
    pub guide_number: String,
    #[serde(rename = "GuideName", default)]
    pub guide_name: Option<String>,
    #[serde(rename = "VideoCodec", default)]
    pub video_codec: Option<String>,
    #[serde(rename = "AudioCodec", default)]
    pub audio_codec: Option<String>,
    #[serde(rename = "HD", default)]
    hd: Value,
    #[serde(rename = "DRM", default)]
    drm: Value,
    #[serde(rename = "URL", default)]
    pub url: Option<String>,
}

/// 1, true, "1" and friends; absent, 0, false, "" and "0" are off.
fn flag(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !matches!(s.trim(), "" | "0" | "false"),
        Value::Array(_) | Value::Object(_) => true,
    }
}

impl LineupEntry {
    /// Content-protected (ATSC 1.0 or 3.0): never imported, never tuned.
    pub fn protected(&self) -> bool {
        flag(&self.drm)
    }

    pub fn hd(&self) -> bool {
        flag(&self.hd)
    }

    /// An ATSC 3.0 service: HEVC video with AC-4 audio.
    pub fn atsc3(&self) -> bool {
        let is = |c: &Option<String>, want: &str| {
            c.as_deref()
                .is_some_and(|c| c.replace('-', "").eq_ignore_ascii_case(want))
        };
        is(&self.video_codec, "HEVC") && is(&self.audio_codec, "AC4")
    }
}

/// lineup_status.json.
#[derive(Clone, Debug, Default, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ScanStatus {
    pub in_progress: bool,
    pub possible: bool,
    /// Percent, while scanning.
    pub progress: Option<i64>,
    /// Channels found so far, while scanning.
    pub found: Option<i64>,
    pub source: Option<String>,
    pub source_list: Vec<String>,
}

/// One tuner's row of status.json. An idle tuner has only `resource`.
#[derive(Clone, Debug, Default, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TunerStatus {
    pub resource: String,
    /// The guide number it is tuned to.
    pub channel: Option<String>,
    pub name: Option<String>,
    pub frequency: Option<i64>,
    pub signal_strength: Option<i64>,
    pub signal_quality: Option<i64>,
    pub symbol_quality: Option<i64>,
    pub in_use: bool,
}

/// What a stream dial got back from the device instead of video.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamRefusal {
    /// 805: every tuner is in use.
    AllTunersInUse,
    /// 811 (or any other content-protection answer).
    Protected,
    /// 404: the device does not know the channel.
    UnknownChannel,
    Other,
}

/// Read the device's verdict from a non-2xx stream response.
pub fn stream_refusal(status: u16, hdhomerun_error: Option<&str>) -> StreamRefusal {
    let code = hdhomerun_error
        .and_then(|e| e.split_whitespace().next())
        .and_then(|c| c.parse::<u32>().ok());
    match (status, code) {
        (_, Some(805)) => StreamRefusal::AllTunersInUse,
        (_, Some(811)) => StreamRefusal::Protected,
        (403, _) => StreamRefusal::Protected,
        (404, _) => StreamRefusal::UnknownChannel,
        _ => StreamRefusal::Other,
    }
}

/// `host[:port]` -> `http://host[:port]`, or None when it is anything more
/// than that (a scheme, a path, a query, credentials, whitespace).
pub fn base_of_host(host: &str) -> Option<String> {
    let host = host.trim();
    if host.is_empty()
        || host.len() > 255
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-:[]".contains(&b))
    {
        return None;
    }
    let url = Url::parse(&format!("http://{host}")).ok()?;
    let clean = url.username().is_empty()
        && url.password().is_none()
        && url.path() == "/"
        && url.query().is_none()
        && url.fragment().is_none();
    (clean && url.host_str().is_some()).then(|| format!("http://{}", authority_of(&url)))
}

/// The `host[:port]` of a base URL.
pub fn host_of(base_url: &str) -> Option<String> {
    let url = Url::parse(base_url).ok()?;
    (url.scheme() == "http" && url.host_str().is_some()).then(|| authority_of(&url))
}

/// `http://host[:port]` when `raw` is a plain-http URL with nothing but an
/// authority (the shape of a BaseURL).
fn bare_base(raw: &str) -> Option<String> {
    let url = Url::parse(raw.trim()).ok()?;
    let clean = url.scheme() == "http"
        && url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.path() == "/"
        && url.query().is_none();
    clean.then(|| format!("http://{}", authority_of(&url)))
}

fn valid_device_id(id: &str) -> bool {
    (1..=32).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

#[derive(Clone)]
pub struct DeviceClient {
    http: reqwest::Client,
    /// For the endless MPEG-TS stream: no overall timeout.
    stream: reqwest::Client,
}

impl Default for DeviceClient {
    fn default() -> Self {
        Self::new()
    }
}

impl DeviceClient {
    pub fn new() -> Self {
        DeviceClient {
            http: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .no_proxy()
                .timeout(HTTP_TIMEOUT)
                .connect_timeout(CONNECT_TIMEOUT)
                .build()
                .expect("reqwest client builds"),
            stream: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .no_proxy()
                .connect_timeout(CONNECT_TIMEOUT)
                .build()
                .expect("reqwest client builds"),
        }
    }

    /// Open a channel's stream. `url` must come from the resolver
    /// (`Streams::upstream_for`), which is what checks it is the device's.
    pub async fn open_stream(&self, url: &str) -> reqwest::Result<reqwest::Response> {
        self.stream.get(url).send().await
    }

    async fn get<T: serde::de::DeserializeOwned>(&self, url: &str) -> Result<T, TunerError> {
        let unreachable = |e: String| TunerError::Unreachable(e);
        let mut res = self
            .http
            .get(url)
            .send()
            .await
            .map_err(|e| unreachable(e.without_url().to_string()))?;
        if !res.status().is_success() {
            return Err(unreachable(format!("HTTP {}", res.status().as_u16())));
        }
        let mut body = Vec::new();
        while let Some(chunk) = res
            .chunk()
            .await
            .map_err(|e| unreachable(e.without_url().to_string()))?
        {
            if body.len() + chunk.len() > MAX_BODY {
                return Err(TunerError::NotATuner("response too large".into()));
            }
            body.extend_from_slice(&chunk);
        }
        // The parser's message can quote the body: it stays in the log.
        serde_json::from_slice(&body).map_err(|e| {
            tracing::debug!("tuner answered something that is not its JSON: {e}");
            TunerError::NotATuner("the answer is not tuner JSON".into())
        })
    }

    async fn discover_at(&self, base: &str) -> Result<DiscoverJson, TunerError> {
        self.get(&format!("{base}/discover.json")).await
    }

    /// The DeviceID that answers at `host[:port]` now, if any does.
    pub async fn id_at(&self, host: &str) -> Option<String> {
        self.discover_at(&base_of_host(host)?).await.ok()?.device_id
    }

    /// discover.json of `host[:port]`. The device is recorded at the BaseURL
    /// it reports; when that is not the address dialed, the BaseURL has to
    /// answer as the same DeviceID before it is believed. `asked`: a person
    /// named this host. For one that merely answered a broadcast the BaseURL
    /// has to be on the very host dialed: nothing on the network gets this
    /// service to use, and trust, another address on its say-so.
    pub async fn discover(&self, host: &str, asked: bool) -> Result<Discovered, TunerError> {
        let dialed = base_of_host(host).ok_or(TunerError::BadHost)?;
        let d = self.discover_at(&dialed).await?;
        let device_id = d
            .device_id
            .clone()
            .filter(|id| valid_device_id(id))
            .ok_or_else(|| TunerError::NotATuner("no DeviceID".into()))?;
        let base_url = match d
            .base_url
            .as_deref()
            .map(str::trim)
            .filter(|b| !b.is_empty())
        {
            None => dialed.clone(),
            Some(raw) => bare_base(raw).ok_or_else(|| {
                TunerError::NotATuner("BaseURL is not a plain http origin".into())
            })?,
        };
        let on = |base: &str| Url::parse(base).ok()?.host_str().map(String::from);
        if !asked && on(&base_url) != on(&dialed) {
            return Err(TunerError::NotATuner(
                "BaseURL is not on the host that answered".into(),
            ));
        }
        if base_url != dialed {
            let again = self.discover_at(&base_url).await?;
            if again.device_id.as_deref() != Some(device_id.as_str()) {
                return Err(TunerError::NotATuner(
                    "BaseURL does not answer as this device".into(),
                ));
            }
        }
        // The lineup lives on the device itself, or it is not used.
        let lineup_url = d
            .lineup_url
            .as_deref()
            .and_then(|l| Url::parse(l.trim()).ok())
            .filter(|u| u.scheme() == "http" && host_of(&base_url) == Some(authority_of(u)))
            .map(|u| u.to_string())
            .unwrap_or_else(|| format!("{base_url}/lineup.json"));
        let text = |s: Option<String>| {
            s.map(|s| s.trim().chars().take(120).collect::<String>())
                .filter(|s| !s.is_empty())
        };
        Ok(Discovered {
            device_id,
            base_url,
            lineup_url,
            tuner_count: d.tuner_count.unwrap_or(1).clamp(1, MAX_TUNERS),
            name: text(d.name),
            model: text(d.model),
            firmware: text(d.firmware),
        })
    }

    pub async fn lineup(&self, lineup_url: &str) -> Result<Vec<LineupEntry>, TunerError> {
        // One odd entry does not cost the rest of the lineup.
        let raw: Vec<Value> = self.get(lineup_url).await?;
        Ok(raw
            .into_iter()
            .filter_map(|v| serde_json::from_value(v).ok())
            .collect())
    }

    pub async fn lineup_status(&self, base_url: &str) -> Result<ScanStatus, TunerError> {
        let v: Value = self.get(&format!("{base_url}/lineup_status.json")).await?;
        let int = |k: &str| v.get(k).and_then(Value::as_i64);
        let on = |k: &str| v.get(k).is_some_and(flag);
        Ok(ScanStatus {
            in_progress: on("ScanInProgress"),
            possible: on("ScanPossible"),
            progress: int("Progress"),
            found: int("Found"),
            source: v.get("Source").and_then(Value::as_str).map(String::from),
            source_list: v
                .get("SourceList")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|s| s.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default(),
        })
    }

    /// `POST /lineup.post?scan=start&source=<source>`.
    pub async fn start_scan(&self, base_url: &str, source: &str) -> Result<(), TunerError> {
        let mut url = Url::parse(&format!("{base_url}/lineup.post"))
            .map_err(|_| TunerError::UnknownDevice)?;
        url.query_pairs_mut()
            .append_pair("scan", "start")
            .append_pair("source", source);
        let res = self
            .http
            .post(url)
            .send()
            .await
            .map_err(|e| TunerError::Unreachable(e.without_url().to_string()))?;
        if res.status().is_success() {
            Ok(())
        } else {
            Err(TunerError::Unreachable(format!(
                "HTTP {}",
                res.status().as_u16()
            )))
        }
    }

    /// status.json: one row per tuner. The viewer address the device reports
    /// (TargetIP) is not carried.
    pub async fn status(&self, base_url: &str) -> Result<Vec<TunerStatus>, TunerError> {
        let rows: Vec<Value> = self.get(&format!("{base_url}/status.json")).await?;
        Ok(rows
            .iter()
            .map(|v| {
                let text = |k: &str| v.get(k).and_then(Value::as_str).map(String::from);
                let int = |k: &str| v.get(k).and_then(Value::as_i64);
                let channel = text("VctNumber");
                TunerStatus {
                    resource: text("Resource").unwrap_or_default(),
                    in_use: channel.is_some() || int("Frequency").is_some(),
                    channel,
                    name: text("VctName"),
                    frequency: int("Frequency"),
                    signal_strength: int("SignalStrengthPercent"),
                    signal_quality: int("SignalQualityPercent"),
                    symbol_quality: int("SymbolQualityPercent"),
                }
            })
            .collect())
    }
}

// ---- UDP discovery ---------------------------------------------------------------

/// CRC-32 (Ethernet / zlib polynomial, reflected).
fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for b in data {
        crc ^= u32::from(*b);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// Frame a payload: big-endian type and length, then the CRC little-endian.
pub(crate) fn frame(kind: u16, payload: &[u8]) -> Vec<u8> {
    let mut p = Vec::with_capacity(payload.len() + 8);
    p.extend_from_slice(&kind.to_be_bytes());
    p.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    p.extend_from_slice(payload);
    let crc = crc32(&p);
    p.extend_from_slice(&crc.to_le_bytes());
    p
}

pub(crate) fn tlv(tag: u8, value: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    if value.len() < 0x80 {
        out.push(value.len() as u8);
    } else {
        out.push((value.len() & 0x7F) as u8 | 0x80);
        out.push((value.len() >> 7) as u8);
    }
    out.extend_from_slice(value);
    out
}

/// "Any tuner, any id".
pub fn discover_request() -> Vec<u8> {
    let mut payload = tlv(TAG_DEVICE_TYPE, &DEVICE_TYPE_TUNER.to_be_bytes());
    payload.extend(tlv(TAG_DEVICE_ID, &DEVICE_ID_WILDCARD.to_be_bytes()));
    frame(TYPE_DISCOVER_REQ, &payload)
}

/// (type, payload) of a well-formed packet: lengths agree and the CRC matches.
pub(crate) fn unframe(packet: &[u8]) -> Option<(u16, &[u8])> {
    if packet.len() < 8 {
        return None;
    }
    let kind = u16::from_be_bytes([packet[0], packet[1]]);
    let len = u16::from_be_bytes([packet[2], packet[3]]) as usize;
    if packet.len() != len + 8 {
        return None;
    }
    let (body, crc) = packet.split_at(len + 4);
    (crc32(body).to_le_bytes() == crc).then_some((kind, &body[4..]))
}

/// A discover reply, as far as this service reads it.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct UdpReply {
    pub is_tuner: bool,
    pub tuner_count: Option<u8>,
    pub base_url: Option<String>,
    pub lineup_url: Option<String>,
}

/// Parse a discover reply; None for anything else.
pub fn parse_reply(packet: &[u8]) -> Option<UdpReply> {
    let (kind, mut p) = unframe(packet)?;
    if kind != TYPE_DISCOVER_RPY {
        return None;
    }
    let mut out = UdpReply::default();
    while p.len() >= 2 {
        let tag = p[0];
        let (len, head) = if p[1] & 0x80 == 0 {
            (p[1] as usize, 2)
        } else {
            (((p[1] & 0x7F) as usize) | ((*p.get(2)? as usize) << 7), 3)
        };
        let value = p.get(head..head + len)?;
        p = &p[head + len..];
        let text = || String::from_utf8(value.to_vec()).ok();
        match tag {
            TAG_DEVICE_TYPE => {
                out.is_tuner = value == DEVICE_TYPE_TUNER.to_be_bytes();
            }
            TAG_TUNER_COUNT => out.tuner_count = value.first().copied(),
            TAG_BASE_URL => out.base_url = text(),
            TAG_LINEUP_URL => out.lineup_url = text(),
            _ => {}
        }
    }
    Some(out)
}

/// Send one discover request to `to` and collect the base URLs of the tuners
/// that answer within `wait`. Any socket error (no broadcast route, a bridged
/// container, a sandbox) is the same as nobody answering.
pub async fn udp_discover(to: SocketAddr, wait: Duration) -> Vec<String> {
    let sock = match tokio::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await {
        Ok(s) => s,
        Err(e) => {
            tracing::debug!("tuner discovery: cannot bind a UDP socket: {e}");
            return Vec::new();
        }
    };
    if let Err(e) = sock.set_broadcast(true) {
        tracing::debug!("tuner discovery: broadcast not permitted: {e}");
    }
    if let Err(e) = sock.send_to(&discover_request(), to).await {
        tracing::debug!("tuner discovery: send failed: {e}");
        return Vec::new();
    }
    let mut found = Vec::new();
    let mut buf = [0u8; 3074];
    let deadline = tokio::time::Instant::now() + wait;
    while let Ok(Ok((n, from))) = tokio::time::timeout_at(deadline, sock.recv_from(&mut buf)).await
    {
        // A reply may only name the host it came from: nothing on the network
        // gets another address dialed (and later trusted) on its say-so.
        if let Some(reply) = parse_reply(&buf[..n])
            && reply.is_tuner
            && let Some(base) = reply.base_url.as_deref().and_then(bare_base)
            && Url::parse(&base)
                .ok()
                .and_then(|u| u.host_str().map(|h| h.trim_matches(['[', ']']).to_string()))
                == Some(from.ip().to_string())
            && !found.contains(&base)
            && found.len() < MAX_REPLIES
        {
            found.push(base);
        }
    }
    found
}
