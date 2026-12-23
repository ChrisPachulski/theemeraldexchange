//! The bench's synthetic upstream: an endless H.264 + AAC MPEG-TS at
//! `/live/<user>/<pass>/<id>.ts` on 127.0.0.1, encoded once with ffmpeg and
//! then paced by its own PCR, so the engine's ffmpeg reads a live-like socket.
//!
//! Every channel id has a live clock (`arm`). A connection joins that clock
//! wherever it is, mid-GOP included, exactly like a real provider: `realtime`
//! sends from "now" at 1x, `burst3` first sends the last 3 s at once. The file
//! loops with PCR/PTS/DTS shifted by the loop length and continuity counters
//! renumbered, so a loop seam is not a discontinuity.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{Path as UrlPath, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::json;
use tokio::time::Instant;

const TS: usize = 188;
const FPS: i64 = 25;
/// 128 s: a whole number of video frames, AAC frames and 1 s / 2 s GOPs, and
/// longer than a default run, so a default run never crosses the loop seam.
const LOOP_FRAMES: i64 = 3200;
const TICKS: i64 = 90_000;

/// How the source paces its bytes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Pacing {
    /// 1x from the moment of connect.
    Realtime,
    /// The most recent `n` seconds at once, then 1x.
    Burst(u32),
}

impl Pacing {
    pub fn parse(s: &str) -> Option<Pacing> {
        match s {
            "realtime" => Some(Pacing::Realtime),
            _ => s.strip_prefix("burst")?.parse().ok().map(Pacing::Burst),
        }
    }
    fn burst_ticks(self) -> i64 {
        match self {
            Pacing::Realtime => 0,
            Pacing::Burst(s) => s as i64 * TICKS,
        }
    }
}

/// Bytes between two PCRs, released at the first one's time.
struct Chunk {
    start: usize,
    end: usize,
    /// 90 kHz ticks since the file's first PCR.
    t: i64,
    /// Starts with a video random-access point.
    key: bool,
}

pub struct Source {
    data: Bytes,
    chunks: Vec<Chunk>,
    loop_ticks: i64,
}

/// Keyframe times for the `irregular` GOP: gaps of 0.6 to 4 s, fixed seed.
fn irregular_keyframes() -> String {
    let (mut at, mut seed, mut out) = (0i64, 12345u64, vec!["0".to_string()]);
    loop {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        at += 15 + ((seed >> 33) % 86) as i64;
        if at >= LOOP_FRAMES {
            return out.join(",");
        }
        out.push(format!("{:.2}", at as f64 / FPS as f64));
    }
}

impl Source {
    /// Encode (or reuse from `cache`) the loop for a GOP of `gop` seconds, or
    /// `irregular`.
    pub async fn encode(gop: &str, cache: &Path) -> Arc<Source> {
        std::fs::create_dir_all(cache).unwrap();
        let file: PathBuf = cache.join(format!("livestart-720p25-gop{gop}-v2.ts"));
        if !file.exists() {
            let tmp = file.with_extension(format!("{}.tmp", std::process::id()));
            let mut cmd = tokio::process::Command::new("ffmpeg");
            cmd.args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
            ])
            .arg(format!("testsrc2=size=1280x720:rate={FPS}"))
            .args(["-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000"])
            .args(["-frames:v", &LOOP_FRAMES.to_string()])
            .args([
                "-frames:a",
                &(LOOP_FRAMES * 48_000 / FPS / 1024).to_string(),
            ])
            .args(["-c:v", "libx264", "-preset", "superfast", "-bf", "2"])
            .args(["-pix_fmt", "yuv420p", "-b:v", "1500k", "-maxrate", "1500k"])
            .args(["-bufsize", "3000k", "-sc_threshold", "0"]);
            if gop == "irregular" {
                cmd.args(["-g", "250", "-keyint_min", "1", "-force_key_frames"])
                    .arg(irregular_keyframes());
            } else {
                let secs: f64 = gop.parse().expect("gop: seconds or `irregular`");
                let frames = ((secs * FPS as f64).round() as i64).max(1).to_string();
                cmd.args(["-g", &frames, "-keyint_min", &frames]);
            }
            cmd.args(["-c:a", "aac", "-b:a", "128k", "-ac", "2", "-f", "mpegts"])
                .arg(&tmp);
            assert!(cmd.status().await.expect("ffmpeg on PATH").success());
            std::fs::rename(&tmp, &file).unwrap();
        }
        Arc::new(Source::parse(
            std::fs::read(&file).unwrap(),
            LOOP_FRAMES * TICKS / FPS,
        ))
    }

    fn parse(data: Vec<u8>, loop_ticks: i64) -> Source {
        let mut chunks: Vec<Chunk> = Vec::new();
        let (mut pcr_pid, mut first) = (None, 0i64);
        for (n, p) in data.chunks_exact(TS).enumerate() {
            let pid = (u16::from(p[1] & 0x1f) << 8) | u16::from(p[2]);
            let has_af = p[3] & 0x20 != 0 && p[4] > 0;
            if !(has_af && p[5] & 0x10 != 0) || pcr_pid.is_some_and(|x| x != pid) {
                continue;
            }
            let pcr = read_pcr(p);
            if pcr_pid.is_none() {
                (pcr_pid, first) = (Some(pid), pcr);
            }
            if let Some(last) = chunks.last_mut() {
                last.end = n * TS;
            }
            chunks.push(Chunk {
                // The tables before the first PCR ride with the first chunk.
                start: if chunks.is_empty() { 0 } else { n * TS },
                end: data.len() / TS * TS,
                t: pcr - first,
                key: p[5] & 0x40 != 0,
            });
        }
        assert!(!chunks.is_empty(), "no PCRs in the source");
        Source {
            data: Bytes::from(data),
            chunks,
            loop_ticks,
        }
    }

    /// (loop, chunk) of the first chunk at or after absolute time `abs`.
    fn seek(&self, abs: i64) -> (i64, usize) {
        let (k, rem) = (
            abs.div_euclid(self.loop_ticks),
            abs.rem_euclid(self.loop_ticks),
        );
        match self.chunks.partition_point(|c| c.t < rem) {
            i if i == self.chunks.len() => (k + 1, 0),
            i => (k, i),
        }
    }

    fn abs(&self, k: i64, i: usize) -> i64 {
        k * self.loop_ticks + self.chunks[i].t
    }

    /// Chunk `i` of loop `k`: clocks shifted by `k` loops, counters from `cc`.
    fn bytes(&self, k: i64, i: usize, cc: &mut [u8]) -> Bytes {
        let c = &self.chunks[i];
        let mut out = self.data[c.start..c.end].to_vec();
        let shift = k * self.loop_ticks;
        for p in out.chunks_exact_mut(TS) {
            let pid = ((usize::from(p[1]) & 0x1f) << 8) | usize::from(p[2]);
            let afc = p[3] >> 4 & 3;
            let mut payload = 4;
            if afc & 2 != 0 {
                if p[4] > 0 && p[5] & 0x10 != 0 {
                    write_pcr(p, read_pcr(p) + shift);
                }
                payload = 5 + usize::from(p[4]);
            }
            if afc & 1 == 0 {
                continue;
            }
            cc[pid] = if cc[pid] == 0xff {
                p[3] & 15
            } else {
                (cc[pid] + 1) & 15
            };
            p[3] = (p[3] & 0xf0) | cc[pid];
            let pes = p[1] & 0x40 != 0
                && payload + 19 <= TS
                && p[payload..payload + 3] == [0, 0, 1]
                && (0xc0..=0xef).contains(&p[payload + 3]);
            if pes {
                let flags = p[payload + 7];
                if flags & 0x80 != 0 {
                    shift_stamp(&mut p[payload + 9..payload + 14], shift);
                }
                if flags & 0x40 != 0 {
                    shift_stamp(&mut p[payload + 14..payload + 19], shift);
                }
            }
        }
        Bytes::from(out)
    }
}

fn read_pcr(p: &[u8]) -> i64 {
    (i64::from(p[6]) << 25)
        | (i64::from(p[7]) << 17)
        | (i64::from(p[8]) << 9)
        | (i64::from(p[9]) << 1)
        | (i64::from(p[10]) >> 7)
}

fn write_pcr(p: &mut [u8], base: i64) {
    let b = base & ((1 << 33) - 1);
    p[6] = (b >> 25) as u8;
    p[7] = (b >> 17) as u8;
    p[8] = (b >> 9) as u8;
    p[9] = (b >> 1) as u8;
    p[10] = (p[10] & 0x7f) | (((b & 1) as u8) << 7);
}

/// Add `shift` to a 5-byte PES PTS/DTS field.
fn shift_stamp(f: &mut [u8], shift: i64) {
    let v = (i64::from(f[0] >> 1 & 7) << 30)
        | (i64::from(f[1]) << 22)
        | (i64::from(f[2] >> 1) << 15)
        | (i64::from(f[3]) << 7)
        | i64::from(f[4] >> 1);
    let v = (v + shift) & ((1 << 33) - 1);
    f[0] = (f[0] & 0xf1) | (((v >> 30) as u8 & 7) << 1);
    f[1] = (v >> 22) as u8;
    f[2] = (((v >> 15) as u8 & 0x7f) << 1) | 1;
    f[3] = (v >> 7) as u8;
    f[4] = ((v as u8 & 0x7f) << 1) | 1;
}

/// One upstream connection the engine opened.
#[derive(Clone, Debug)]
pub struct Dial {
    pub id: String,
    pub at: Instant,
    /// Stream time from the live point at connect to the next keyframe the
    /// connection carries; negative when the burst already holds one.
    pub keyframe_wait_ms: i64,
}

struct Live {
    epoch: Instant,
    /// Stream position at `epoch`.
    base: i64,
}

struct Inner {
    source: Arc<Source>,
    pacing: Pacing,
    live: Mutex<HashMap<String, Live>>,
    dials: Mutex<Vec<Dial>>,
}

/// The origin server; clones share it.
#[derive(Clone)]
pub struct Origin {
    pub base: String,
    inner: Arc<Inner>,
}

impl Origin {
    pub async fn start(source: Arc<Source>, pacing: Pacing) -> Origin {
        let inner = Arc::new(Inner {
            source,
            pacing,
            live: Mutex::default(),
            dials: Mutex::default(),
        });
        let app = axum::Router::new()
            .route("/player_api.php", axum::routing::get(account))
            .route("/live/{user}/{pass}/{file}", axum::routing::get(live))
            .with_state(inner.clone());
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        Origin { base, inner }
    }

    /// Start channel `id`'s live clock now, `phase_ms` into the loop.
    pub fn arm(&self, id: &str, phase_ms: i64) {
        let live = Live {
            epoch: Instant::now(),
            base: self.inner.source.loop_ticks + phase_ms * TICKS / 1000,
        };
        self.inner.live.lock().unwrap().insert(id.to_string(), live);
    }

    /// Connections to channel `id`, in order.
    pub fn dials(&self, id: &str) -> Vec<Dial> {
        let all = self.inner.dials.lock().unwrap();
        all.iter().filter(|d| d.id == id).cloned().collect()
    }
}

async fn account() -> Response {
    let user = json!({"status": "Active", "max_connections": "4", "active_cons": "0"});
    axum::Json(json!({ "user_info": user })).into_response()
}

async fn live(
    State(o): State<Arc<Inner>>,
    UrlPath((_, _, file)): UrlPath<(String, String, String)>,
) -> Response {
    let Some(id) = file.strip_suffix(".ts") else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let now = Instant::now();
    let (epoch, base) = {
        let mut live = o.live.lock().unwrap();
        let l = live.entry(id.to_string()).or_insert(Live {
            epoch: now,
            base: o.source.loop_ticks,
        });
        (l.epoch, l.base)
    };
    let src = o.source.clone();
    let to_ticks = |d: Duration| (d.as_micros() as i64) * TICKS / 1_000_000;
    let pos = base + to_ticks(now - epoch);
    let (k, i) = src.seek(pos - o.pacing.burst_ticks());
    let (mut kk, mut ki) = (k, i);
    while !src.chunks[ki].key {
        (kk, ki) = if ki + 1 == src.chunks.len() {
            (kk + 1, 0)
        } else {
            (kk, ki + 1)
        };
    }
    o.dials.lock().unwrap().push(Dial {
        id: id.to_string(),
        at: now,
        keyframe_wait_ms: (src.abs(kk, ki) - pos) * 1000 / TICKS,
    });
    let feed = futures_util::stream::unfold((k, i, vec![0xffu8; 8192]), move |(k, i, mut cc)| {
        let src = src.clone();
        async move {
            let due = src.abs(k, i) - base;
            if due > 0 {
                let at = epoch + Duration::from_micros((due * 1_000_000 / TICKS) as u64);
                tokio::time::sleep_until(at).await;
            }
            let bytes = src.bytes(k, i, &mut cc);
            let next = if i + 1 == src.chunks.len() {
                (k + 1, 0, cc)
            } else {
                (k, i + 1, cc)
            };
            Some((Ok::<_, std::io::Error>(bytes), next))
        }
    });
    (
        [(header::CONTENT_TYPE, "video/mp2t")],
        Body::from_stream(feed),
    )
        .into_response()
}

#[test]
fn the_loop_shifts_clocks_and_renumbers_counters() {
    // Two PCR packets, the second also a PES start with a PTS.
    let mut data = vec![0u8; 2 * TS];
    for (n, p) in data.chunks_exact_mut(TS).enumerate() {
        p[..6].copy_from_slice(&[0x47, 0x41, 0x00, 0x30 | 7, 7, 0x50]);
        write_pcr(p, 1000 + n as i64 * 900);
        p[12..16].copy_from_slice(&[0, 0, 1, 0xe0]);
        p[19] = 0x80;
        p[21] = 0x21;
        p[23] = 0x01;
        p[25] = 0x01;
        shift_stamp(&mut p[21..26], 5000);
    }
    let mut src = Source::parse(data, 1800);
    src.chunks.truncate(2);
    assert_eq!((src.chunks[0].t, src.chunks[1].t), (0, 900));
    assert_eq!(src.seek(1800 + 1), (1, 1));
    assert_eq!(src.seek(1800 + 901), (2, 0));
    let mut cc = vec![0xffu8; 8192];
    let a = src.bytes(0, 1, &mut cc);
    let b = src.bytes(1, 0, &mut cc);
    assert_eq!((a[3] & 15, b[3] & 15), (7, 8));
    assert_eq!(read_pcr(&b), 1000 + 1800);
    let mut stamp = b[21..26].to_vec();
    shift_stamp(&mut stamp, 0);
    assert_eq!(stamp, &b[21..26]);
    shift_stamp(&mut stamp, -(5000 + 1800));
    assert_eq!(stamp, [0x21, 0x00, 0x01, 0x00, 0x01]);
}
