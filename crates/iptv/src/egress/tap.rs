//! One live session's own way out. It carries the provider's MPEG-TS to ffmpeg
//! unchanged and watches the sound in it.
//!
//! FFmpeg fixes its tracks and its clock when it starts, and some feeds outgrow
//! both. A fresh ffmpeg puts that right, but a fresh provider connection is
//! what gets an account blocked. So the tap ends the running ffmpeg's input at
//! a keyframe, which lets it finish what it holds, keeps the provider's socket,
//! and carries on from that keyframe to the next ffmpeg, which asks for
//! [`HANDOVER_URL`]. Nothing is dialed and no picture is lost.
//!
//! Only plain-http TS is watched. An https media connection is a tunnel nobody
//! can look into, and passes through as before.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::task::AbortHandle;
use tokio::time::{Instant, sleep_until};
use tokio_util::sync::CancellationToken;

/// Sound packets seen before a silent ffmpeg is replaced for them.
const SOUNDING: u32 = 3;
/// What the next ffmpeg opens to carry on with the connection already open.
pub const HANDOVER_URL: &str = "http://handover.invalid/live.ts";
pub(super) const HANDOVER_HOST: &str = "handover.invalid";
/// How long the provider's socket is kept for the next ffmpeg, and how much
/// arrives meanwhile.
const PARK_LIMIT: Duration = Duration::from_secs(20);
const PARK_BYTES: usize = 32 * 1024 * 1024;
/// A feed whose sound comes and goes is not cut more often than this.
const CUT_EVERY: Duration = Duration::from_secs(10);
/// FFmpeg reads a clock step longer than this (`-dts_delta_threshold 1`) as a
/// splice of the whole feed.
const STEP: i64 = 90_000;
/// Video that never marks a keyframe is cut at any picture after this.
const KEY_WAIT: i64 = 10 * 90_000;
const PACKET: usize = 188;

pub struct Tap {
    addr: SocketAddr,
    shared: Arc<Shared>,
    accept: AbortHandle,
}

pub(super) struct Shared {
    scan: Mutex<Scan>,
    /// The last ffmpeg's input was ended and the provider's socket is waiting.
    parked: AtomicBool,
    closed: CancellationToken,
    next: mpsc::Sender<TcpStream>,
    waiting: tokio::sync::Mutex<mpsc::Receiver<TcpStream>>,
}

impl Tap {
    pub(super) fn new(addr: SocketAddr, shared: Arc<Shared>, accept: AbortHandle) -> Tap {
        Tap {
            addr,
            shared,
            accept,
        }
    }

    pub fn proxy_args(&self) -> [String; 2] {
        super::proxy_args(self.addr)
    }

    /// The PID of the sound the running ffmpeg plays; None when it plays none.
    pub fn plays(&self, audio: Option<u16>) {
        let mut scan = self.shared.scan.lock().unwrap();
        scan.plays = Some(audio);
        scan.past.tried.retain(|(pid, _)| Some(*pid) != audio);
    }

    /// The provider's connection is waiting for the next ffmpeg.
    pub fn parked(&self) -> bool {
        self.shared.parked.load(Ordering::SeqCst)
    }
}

impl Drop for Tap {
    fn drop(&mut self) {
        self.accept.abort();
        self.shared.closed.cancel();
    }
}

impl Shared {
    pub(super) fn new() -> Shared {
        let (next, waiting) = mpsc::channel(1);
        Shared {
            scan: Mutex::default(),
            parked: AtomicBool::new(false),
            closed: CancellationToken::new(),
            next,
            waiting: tokio::sync::Mutex::new(waiting),
        }
    }

    /// The next ffmpeg asks for the parked connection.
    pub(super) async fn take_over(&self, mut client: TcpStream) {
        if self.parked.load(Ordering::SeqCst) {
            let _ = self.next.try_send(client);
        } else {
            let _ = client.write_all(b"HTTP/1.1 502 Bad Gateway\r\n\r\n").await;
        }
    }

    /// Carry the answer to a request already sent, until either side ends.
    pub(super) async fn carry(&self, mut client: TcpStream, mut upstream: TcpStream) {
        let mut chunk = vec![0u8; 64 * 1024];
        let mut raw = Vec::new();
        let head = loop {
            let Some(n) = read(&mut upstream, &mut client, &mut chunk).await else {
                return;
            };
            raw.extend_from_slice(&chunk[..n]);
            if let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                break raw[..end + 4].to_vec();
            }
            if n == 0 || raw.len() > super::MAX_HEAD {
                let _ = client.write_all(&raw).await;
                return;
            }
        };
        let Some(mut frame) = Unframe::of(&head) else {
            if client.write_all(&raw).await.is_ok() {
                super::pipe(client, upstream).await;
            }
            return;
        };
        let mut body = Vec::new();
        frame.push(&raw[head.len()..], &mut body);
        drop(raw);
        loop {
            // Each ffmpeg gets the provider's own answer, framed the same way.
            self.scan.lock().unwrap().restart();
            if client.write_all(&head).await.is_err() {
                return;
            }
            let mut rest = loop {
                let mut out = Vec::with_capacity(body.len() + PACKET);
                let cut = self.scan.lock().unwrap().push(&body, &mut out);
                if frame.send(&mut client, &out).await.is_err() {
                    return;
                }
                if let Some(rest) = cut {
                    break rest;
                }
                body.clear();
                let n = if frame.ended {
                    0
                } else {
                    match read(&mut upstream, &mut client, &mut chunk).await {
                        Some(n) => n,
                        None => return,
                    }
                };
                if n == 0 {
                    let last = std::mem::take(&mut self.scan.lock().unwrap().carry);
                    if frame.send(&mut client, &last).await.is_ok() && frame.ended {
                        let _ = frame.finish(&mut client).await;
                    }
                    return;
                }
                frame.push(&chunk[..n], &mut body);
            };
            // Set before ffmpeg can see its input end.
            self.parked.store(true, Ordering::SeqCst);
            let _ = frame.finish(&mut client).await;
            drop(client);
            let next = self
                .park(&mut upstream, &mut frame, &mut chunk, &mut rest)
                .await;
            self.parked.store(false, Ordering::SeqCst);
            let Some(next) = next else { return };
            client = next;
            body = rest;
        }
    }

    /// Hold the provider's socket until the next ffmpeg comes for it.
    async fn park(
        &self,
        upstream: &mut TcpStream,
        frame: &mut Unframe,
        chunk: &mut [u8],
        rest: &mut Vec<u8>,
    ) -> Option<TcpStream> {
        let mut waiting = self.waiting.lock().await;
        let deadline = Instant::now() + PARK_LIMIT;
        loop {
            tokio::select! {
                next = waiting.recv() => return next,
                _ = self.closed.cancelled() => return None,
                _ = sleep_until(deadline) => return None,
                n = upstream.read(chunk), if !frame.ended => {
                    let n = n.ok().filter(|n| *n > 0)?;
                    frame.push(&chunk[..n], rest);
                    if rest.len() > PARK_BYTES {
                        return None;
                    }
                }
            }
        }
    }
}

/// Read from the provider; None when the client hangs up first.
async fn read(upstream: &mut TcpStream, client: &mut TcpStream, buf: &mut [u8]) -> Option<usize> {
    let mut sink = [0u8; 256];
    loop {
        tokio::select! {
            n = upstream.read(buf) => return Some(n.unwrap_or(0)),
            n = client.read(&mut sink) => if !matches!(n, Ok(1..)) { return None },
        }
    }
}

/// The body's transfer framing, taken off for the scan and put back on.
#[derive(Default)]
struct Unframe {
    chunked: bool,
    size: Vec<u8>,
    left: usize,
    /// The provider said the body is complete.
    ended: bool,
}

impl Unframe {
    /// None when the answer is not an open-ended body.
    fn of(head: &[u8]) -> Option<Unframe> {
        let head = String::from_utf8_lossy(head).to_ascii_lowercase();
        let mut lines = head.split("\r\n");
        let status = lines.next()?.split(' ').nth(1)?;
        let mut chunked = false;
        for (name, value) in lines.filter_map(|l| l.split_once(':')) {
            match name.trim() {
                "content-length" => return None,
                "transfer-encoding" if value.trim() == "chunked" => chunked = true,
                "transfer-encoding" => return None,
                _ => {}
            }
        }
        matches!(status, "200" | "206").then(|| Unframe {
            chunked,
            ..Default::default()
        })
    }

    fn push(&mut self, mut bytes: &[u8], out: &mut Vec<u8>) {
        if !self.chunked {
            out.extend_from_slice(bytes);
            return;
        }
        while !bytes.is_empty() && !self.ended {
            if self.left > 0 {
                let n = self.left.min(bytes.len());
                out.extend_from_slice(&bytes[..n]);
                self.left -= n;
                bytes = &bytes[n..];
                continue;
            }
            let (b, more) = (bytes[0], &bytes[1..]);
            bytes = more;
            if b != b'\n' {
                self.size.push(b);
                continue;
            }
            let line = String::from_utf8_lossy(&std::mem::take(&mut self.size)).into_owned();
            let size = line.split(';').next().unwrap_or("").trim();
            // The empty line is the end of the chunk before.
            if !size.is_empty() {
                self.left = usize::from_str_radix(size, 16).unwrap_or(0);
                self.ended = self.left == 0;
            }
        }
    }

    async fn send(&self, client: &mut TcpStream, body: &[u8]) -> std::io::Result<()> {
        if body.is_empty() {
            return Ok(());
        }
        if !self.chunked {
            return client.write_all(body).await;
        }
        let mut framed = format!("{:x}\r\n", body.len()).into_bytes();
        framed.extend_from_slice(body);
        framed.extend_from_slice(b"\r\n");
        client.write_all(&framed).await
    }

    async fn finish(&self, client: &mut TcpStream) -> std::io::Result<()> {
        if self.chunked {
            client.write_all(b"0\r\n\r\n").await?;
        }
        client.shutdown().await
    }
}

/// What one ffmpeg has been sent, read from the packet headers.
#[derive(Default)]
struct Scan {
    /// The body turned out not to be a transport stream.
    plain: bool,
    begun: bool,
    /// The start of a packet still arriving.
    carry: Vec<u8>,
    /// The latest programme tables, by PID, for the next ffmpeg to start from.
    tables: Vec<(u16, Vec<u8>)>,
    programmes: Vec<u16>,
    video: Option<u16>,
    h264: bool,
    audio: Vec<Track>,
    /// The picture's last decode time, and how long it has run without a step.
    video_at: Option<i64>,
    ran: i64,
    /// Each sound track's last time, and `ran` then.
    heard: HashMap<u16, (i64, i64)>,
    /// Tracks that fell silent for longer than [`STEP`] while the picture ran on.
    broken: HashSet<u16>,
    /// See [`Tap::plays`]; None until ffmpeg has said.
    plays: Option<Option<u16>>,
    /// Waiting for a keyframe to cut at, since `ran` was this.
    due: Option<i64>,
    past: Past,
}

/// Codecs one decoder does not switch between.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Sound {
    Mpeg,
    Aac,
    Latm,
    Ac3,
}

struct Track {
    pid: u16,
    /// The programme table that announced it.
    table: u16,
    /// Its codec when first announced to this ffmpeg, and now, if it still is.
    first: Sound,
    now: Option<Sound>,
    /// Packets that began since `now` last changed.
    sent: u32,
}

/// What outlives a cut.
#[derive(Default)]
struct Past {
    cut_at: Option<Instant>,
    /// Tracks an ffmpeg was started for. One that could not play them would
    /// not the next time either.
    tried: HashSet<(u16, Sound)>,
}

impl Scan {
    fn restart(&mut self) {
        let past = std::mem::take(&mut self.past);
        *self = Scan {
            past,
            ..Default::default()
        };
    }

    /// Pass `body` on to `out`. Some(rest) when the running ffmpeg must stop
    /// here, and the next one start with `rest`.
    fn push(&mut self, body: &[u8], out: &mut Vec<u8>) -> Option<Vec<u8>> {
        if !self.begun && !body.is_empty() {
            self.begun = true;
            self.plain = body[0] != 0x47;
        }
        if self.plain {
            out.extend_from_slice(body);
            return None;
        }
        let mut buf = std::mem::take(&mut self.carry);
        buf.extend_from_slice(body);
        let mut i = 0;
        while i < buf.len() {
            if buf[i] != 0x47 {
                out.push(buf[i]);
                i += 1;
                continue;
            }
            let Some(p) = buf.get(i..i + PACKET) else {
                break;
            };
            let pid = u16::from_be_bytes([p[1] & 31, p[2]]);
            self.note(pid, p);
            if self.due.is_none() && self.outgrown() {
                self.due = Some(self.ran);
            }
            if let Some(since) = self.due {
                if self.video == Some(pid)
                    && p[1] & 0x40 != 0
                    && (is_key(p, self.h264) || self.ran - since > KEY_WAIT)
                {
                    self.past.cut_at = Some(Instant::now());
                    let sounding = self.audio.iter().filter(|t| t.sent > 0);
                    self.past
                        .tried
                        .extend(sounding.filter_map(|t| Some((t.pid, t.now?))));
                    let mut rest: Vec<u8> = Vec::with_capacity(buf.len() - i + 4 * PACKET);
                    rest.extend(self.tables.iter().flat_map(|(_, t)| t));
                    rest.extend_from_slice(&buf[i..]);
                    return Some(rest);
                }
                // This ffmpeg would play it at the wrong time.
                if self.audio.iter().any(|t| t.pid == pid) {
                    i += PACKET;
                    continue;
                }
            }
            out.extend_from_slice(p);
            i += PACKET;
        }
        self.carry = buf.split_off(i);
        None
    }

    /// The running ffmpeg can no longer play this feed's sound in time.
    fn outgrown(&self) -> bool {
        if self.past.cut_at.is_some_and(|t| t.elapsed() < CUT_EVERY) {
            return false;
        }
        match self.plays {
            None => false,
            // It found no sound when it started and never looks again.
            Some(None) => self.audio.iter().any(|t| {
                t.sent >= SOUNDING
                    && t.now
                        .is_some_and(|s| !self.past.tried.contains(&(t.pid, s)))
            }),
            // FFmpeg moves the clock of the whole feed by the length of the
            // silence, back for the next picture, and so on for every packet:
            // the sound never finds its place again.
            // Nor does it follow the sound to another codec or PID.
            Some(Some(pid)) => {
                self.broken.contains(&pid)
                    || self
                        .audio
                        .iter()
                        .any(|t| t.pid == pid && t.now != Some(t.first))
                        && self.audio.iter().any(|t| t.now.is_some() && t.sent > 0)
            }
        }
    }

    fn note(&mut self, pid: u16, p: &[u8]) {
        // Scrambled, or the middle of something.
        if p[3] & 0xC0 != 0 || p[1] & 0x40 == 0 {
            return;
        }
        let Some(data) = payload(p) else { return };
        if pid == 0 || self.programmes.contains(&pid) {
            self.table(pid, p, data);
        } else if self.video == Some(pid) {
            let Some(at) = decode_time(data) else { return };
            if let Some(was) = self.video_at.replace(at) {
                let step = since(at, was);
                if (1..=STEP).contains(&step) {
                    self.ran += step;
                }
            }
        } else if let Some(track) = self.audio.iter_mut().find(|t| t.pid == pid) {
            let Some(at) = decode_time(data) else { return };
            track.sent += 1;
            if let Some((was, ran)) = self.heard.insert(pid, (at, self.ran)) {
                // Both tracks stepping together is a splice, which ffmpeg
                // gets right.
                let (silent, ran) = (since(at, was), self.ran - ran);
                if silent > STEP && ran > STEP / 2 && (silent - ran).abs() < STEP {
                    self.broken.insert(pid);
                }
            }
        }
    }

    fn table(&mut self, pid: u16, p: &[u8], data: &[u8]) {
        let Some(s) = data.get(1 + data[0] as usize..) else {
            return;
        };
        if s.len() < 12 || s[5] & 1 == 0 {
            return;
        }
        let end = (3 + u16::from_be_bytes([s[1] & 15, s[2]]) as usize).saturating_sub(4);
        let body = &s[..end.min(s.len())];
        match (pid, s[0]) {
            (0, 0) => {
                self.programmes = body
                    .get(8..)
                    .unwrap_or_default()
                    .chunks_exact(4)
                    .filter(|e| e[..2] != [0, 0])
                    .map(|e| u16::from_be_bytes([e[2] & 31, e[3]]))
                    .collect();
            }
            (1.., 2) => self.programme(pid, body),
            _ => return,
        }
        match self.tables.iter_mut().find(|(t, _)| *t == pid) {
            Some((_, old)) => *old = p.to_vec(),
            None => self.tables.push((pid, p.to_vec())),
        }
    }

    fn programme(&mut self, table: u16, s: &[u8]) {
        let was: Vec<(u16, Option<Sound>)> = self.audio.iter().map(|t| (t.pid, t.now)).collect();
        for t in self.audio.iter_mut().filter(|t| t.table == table) {
            t.now = None;
        }
        // Its own length can say it ends before this.
        let Some(about) = s.get(10..12) else { return };
        let mut at = 12 + (u16::from_be_bytes([about[0] & 15, about[1]]) as usize);
        while let Some(e) = s.get(at..at + 5) {
            let pid = u16::from_be_bytes([e[1] & 31, e[2]]);
            let len = u16::from_be_bytes([e[3] & 15, e[4]]) as usize;
            let about = s.get(at + 5..at + 5 + len).unwrap_or_default();
            if is_video(e[0]) {
                if *self.video.get_or_insert(pid) == pid {
                    self.h264 = e[0] == 0x1B;
                }
            } else if let Some(sound) = sound(e[0], about) {
                match self.audio.iter_mut().find(|t| t.pid == pid) {
                    Some(t) => t.now = Some(sound),
                    None => self.audio.push(Track {
                        pid,
                        table,
                        first: sound,
                        now: Some(sound),
                        sent: 0,
                    }),
                }
            }
            at += 5 + len;
        }
        for t in &mut self.audio {
            if was.iter().any(|(pid, now)| *pid == t.pid && *now != t.now) {
                t.sent = 0;
            }
        }
    }
}

fn is_video(kind: u8) -> bool {
    matches!(kind, 0x01 | 0x02 | 0x10 | 0x1B | 0x24)
}

/// The codec of a sound track; DVB names AC-3 and AAC by descriptor.
fn sound(kind: u8, mut about: &[u8]) -> Option<Sound> {
    match kind {
        0x03 | 0x04 => return Some(Sound::Mpeg),
        0x0F => return Some(Sound::Aac),
        0x11 => return Some(Sound::Latm),
        // One decoder plays both AC-3 and E-AC-3.
        0x81 | 0x87 => return Some(Sound::Ac3),
        0x06 => {}
        _ => return None,
    }
    while let [tag, len, more @ ..] = about {
        match tag {
            0x6A | 0x7A => return Some(Sound::Ac3),
            0x7C => return Some(Sound::Aac),
            _ => about = more.get(*len as usize..).unwrap_or_default(),
        }
    }
    None
}

fn payload(p: &[u8]) -> Option<&[u8]> {
    if p[3] & 0x10 == 0 {
        return None;
    }
    let skip = if p[3] & 0x20 != 0 {
        5 + p[4] as usize
    } else {
        4
    };
    p.get(skip..).filter(|d| !d.is_empty())
}

/// A PES packet's decode time, or its presentation time when that is the same.
fn decode_time(d: &[u8]) -> Option<i64> {
    if d.len() < 14 || d[..3] != [0, 0, 1] || d[7] & 0x80 == 0 {
        return None;
    }
    let t = if d[7] & 0x40 != 0 {
        d.get(14..19)?
    } else {
        &d[9..14]
    };
    let t: Vec<i64> = t.iter().map(|b| i64::from(*b)).collect();
    Some((t[0] >> 1 & 7) << 30 | t[1] << 22 | (t[2] >> 1) << 15 | t[3] << 7 | t[4] >> 1)
}

/// `now - was` on the 33-bit clock.
fn since(now: i64, was: i64) -> i64 {
    const HALF: i64 = 1 << 32;
    (now - was + HALF).rem_euclid(2 * HALF) - HALF
}

/// The first packet of a picture decoding can start from: marked so, or H.264
/// that opens with its parameters or an IDR slice.
fn is_key(p: &[u8], h264: bool) -> bool {
    if p[3] & 0x20 != 0 && p[4] > 0 && p[5] & 0x40 != 0 {
        return true;
    }
    h264 && payload(p).is_some_and(|d| {
        d.windows(4)
            .skip(6)
            .any(|w| w[..3] == [0, 0, 1] && matches!(w[3] & 0x1F, 5 | 7))
    })
}

/// Fuzz entry: a provider's answer and body, in pieces, against each thing
/// ffmpeg can be playing.
#[doc(hidden)]
pub fn fuzz(data: &[u8]) {
    let (lead, body) = data.split_at(data.len().min(1));
    let piece = lead.first().map_or(1, |b| *b as usize * 7 + 1);
    if let Some(mut frame) = Unframe::of(body) {
        let mut out = Vec::new();
        for c in body.chunks(piece) {
            frame.push(c, &mut out);
        }
        assert!(out.len() <= body.len());
    }
    for plays in [None, Some(None), Some(Some(0x101))] {
        let mut scan = Scan {
            plays,
            ..Default::default()
        };
        let mut out = Vec::new();
        let mut cut = false;
        for c in body.chunks(piece) {
            if let Some(rest) = scan.push(c, &mut out) {
                cut = true;
                assert!(rest.len() <= body.len() * 2 + PACKET);
                break;
            }
        }
        out.extend_from_slice(&scan.carry);
        assert!(plays.is_some() || (!cut && out == body), "changed the feed");
        assert!(out.len() <= body.len());
    }
}

#[cfg(test)]
mod tests;
