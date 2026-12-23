//! A small MPEG-TS indexer: it turns whatever the socket delivers into whole
//! 188-byte packets and says where a decoder can start and what it will find
//! there. It never decodes and never changes a packet.
//!
//! What it tracks: the first programme's PAT and PMT (CRC checked), the video
//! PID's random access points (MPEG-2 sequence header + I picture, H.264 IDR or
//! recovery point, HEVC IRAP), picture size, rate and scan type, the AC-3
//! channel layout, continuity errors and lost sync.

pub const PACKET: usize = 188;
const SYNC: u8 = 0x47;
/// A picture's headers are decided within this many bytes or not at all.
const MAX_HEAD: usize = 16 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoCodec {
    Mpeg2,
    H264,
    Hevc,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioCodec {
    Ac3,
    Eac3,
    Aac,
    Mpeg,
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoInfo {
    pub codec: VideoCodec,
    /// 0 when the headers were not parsed (HEVC).
    pub width: u32,
    pub height: u32,
    /// Coded frames per second as a fraction; (0, 1) when unknown.
    pub fps: (u32, u32),
    /// The sequence may carry interlaced frames.
    pub interlaced: bool,
    /// Random access points are IDR pictures (always false for MPEG-2).
    pub idr: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioInfo {
    pub codec: AudioCodec,
    /// Channels including the LFE; 0 while unknown.
    pub channels: u8,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StreamInfo {
    pub video: Option<VideoInfo>,
    /// None when the programme has no audio stream.
    pub audio: Option<AudioInfo>,
}

/// A place a decoder can start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Key {
    /// Offset in the indexed (packet-aligned) stream of the first packet.
    pub offset: u64,
    pub pts: Option<u64>,
    pub info: StreamInfo,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counters {
    pub packets: u64,
    pub cc_errors: u64,
    /// Times packet sync was lost.
    pub resyncs: u64,
}

/// One PSI PID: assembles sections and keeps the packets of the last good one.
#[derive(Default)]
pub(super) struct Psi {
    buf: Vec<u8>,
    packets: Vec<u8>,
    good: Vec<u8>,
}

impl Psi {
    /// The packets of the last good section.
    pub(super) fn good(&self) -> &[u8] {
        &self.good
    }

    /// A complete, CRC-valid section, once per arrival.
    pub(super) fn push(&mut self, pkt: &[u8], pusi: bool, payload: &[u8]) -> Option<Vec<u8>> {
        if pusi {
            let start = 1 + *payload.first()? as usize;
            self.buf.clear();
            self.packets.clear();
            self.buf.extend_from_slice(payload.get(start..)?);
        } else if self.buf.is_empty() {
            return None;
        } else {
            self.buf.extend_from_slice(payload);
        }
        self.packets.extend_from_slice(pkt);
        if self.buf.len() < 3 {
            return None;
        }
        let len = 3 + ((self.buf[1] as usize & 0x0F) << 8 | self.buf[2] as usize);
        if self.buf.len() < len {
            return None;
        }
        let section = self.buf[..len].to_vec();
        self.buf.clear();
        if len < 12 || crc32(&section) != 0 {
            return None;
        }
        self.good = std::mem::take(&mut self.packets);
        Some(section)
    }
}

/// CRC-32/MPEG-2; zero over a section that includes its own CRC.
pub(super) fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for b in data {
        crc ^= (*b as u32) << 24;
        for _ in 0..8 {
            crc = if crc & 0x8000_0000 != 0 {
                (crc << 1) ^ 0x04C1_1DB7
            } else {
                crc << 1
            };
        }
    }
    crc
}

/// The video PES being looked at: undecided until its first slice is seen.
struct Head {
    offset: u64,
    pts: Option<u64>,
    bytes: Vec<u8>,
}

enum Verdict {
    More,
    No,
    Key(VideoInfo),
}

#[derive(Default)]
pub struct Indexer {
    carry: Vec<u8>,
    synced: bool,
    /// Aligned bytes handed out so far.
    offset: u64,
    pat: Psi,
    pmt: Psi,
    pmt_pid: Option<u16>,
    video: Option<(u16, VideoCodec)>,
    audio: Option<(u16, AudioCodec)>,
    channels: u8,
    /// A new channel count seen once; believed the second time in a row.
    maybe_channels: u8,
    cc: std::collections::HashMap<u16, u8>,
    head: Option<Head>,
    pub counters: Counters,
}

impl Indexer {
    /// A fresh one for a stream of which `offset` bytes were handed out already.
    pub fn starting_at(offset: u64) -> Self {
        Indexer {
            offset,
            ..Default::default()
        }
    }

    /// Index `data`. Returns the whole packets it completed and the random
    /// access points decided by them (a point's offset can lie before them).
    pub fn push(&mut self, data: &[u8]) -> (Vec<u8>, Vec<Key>) {
        #[cfg(test)]
        assert!(!data.starts_with(tests::POISON), "made to panic");
        let mut buf = std::mem::take(&mut self.carry);
        buf.extend_from_slice(data);
        let mut out = Vec::with_capacity(buf.len());
        let mut keys = Vec::new();
        let mut i = 0;
        while i + PACKET <= buf.len() {
            if buf[i] != SYNC {
                if self.synced {
                    self.synced = false;
                    self.counters.resyncs += 1;
                }
                i += 1;
                continue;
            }
            if !self.synced {
                // A 0x47 only counts when another one follows a packet later.
                match buf.get(i + PACKET) {
                    None => break,
                    Some(&SYNC) => self.synced = true,
                    Some(_) => {
                        i += 1;
                        continue;
                    }
                }
            }
            let pkt = &buf[i..i + PACKET];
            keys.extend(self.packet(pkt));
            out.extend_from_slice(pkt);
            self.offset += PACKET as u64;
            i += PACKET;
        }
        buf.drain(..i);
        self.carry = buf;
        (out, keys)
    }

    /// The connection was replaced: forget partial state, keep the programme.
    pub fn reconnect(&mut self) {
        self.carry.clear();
        self.synced = false;
        self.head = None;
        self.cc.clear();
    }

    /// The latest PAT and PMT packets, for a reader that starts mid-stream.
    /// Empty until both were seen.
    pub fn preamble(&self) -> Vec<u8> {
        if self.pat.good.is_empty() || self.pmt.good.is_empty() {
            return Vec::new();
        }
        [&self.pat.good[..], &self.pmt.good[..]].concat()
    }

    pub fn has_programme(&self) -> bool {
        self.video.is_some() || self.audio.is_some()
    }

    /// The programme's sound as last seen.
    pub fn audio_info(&self) -> Option<AudioInfo> {
        self.audio.map(|(_, codec)| AudioInfo {
            codec,
            channels: self.channels,
        })
    }

    fn packet(&mut self, p: &[u8]) -> Option<Key> {
        self.counters.packets += 1;
        // Damaged on the air (nothing in it can be believed), or scrambled. Its
        // number is missed when the next packet of its PID comes.
        if p[1] & 0x80 != 0 || p[3] & 0xC0 != 0 {
            return None;
        }
        let pid = (p[1] as u16 & 0x1F) << 8 | p[2] as u16;
        let pusi = p[1] & 0x40 != 0;
        let has_payload = p[3] & 0x10 != 0;
        let mut at = 4;
        let mut jump_ok = false;
        if p[3] & 0x20 != 0 {
            jump_ok = p[4] > 0 && p[5] & 0x80 != 0;
            at += 1 + p[4] as usize;
        }
        if pid == 0x1FFF || !has_payload || at >= PACKET {
            return None;
        }
        let cc = p[3] & 0x0F;
        let mut lost = false;
        if let Some(last) = self.cc.insert(pid, cc)
            && !jump_ok
        {
            if cc == last {
                return None; // A repeated packet, allowed once.
            }
            if cc != (last + 1) & 0x0F {
                self.counters.cc_errors += 1;
                lost = true;
            }
        }
        let body = &p[at..];
        if pid == 0 {
            if let Some(s) = self.pat.push(p, pusi, body) {
                self.read_pat(&s);
            }
            return None;
        }
        if Some(pid) == self.pmt_pid {
            if let Some(s) = self.pmt.push(p, pusi, body) {
                self.read_pmt(&s);
            }
            return None;
        }
        if let Some((apid, codec)) = self.audio
            && apid == pid
        {
            if pusi && codec == AudioCodec::Ac3 {
                self.read_ac3(pes_payload(body).1);
            }
            return None;
        }
        let (vpid, codec) = self.video?;
        if vpid != pid {
            return None;
        }
        if pusi {
            let (pts, es) = pes_payload(body);
            self.head = Some(Head {
                offset: self.offset,
                pts,
                bytes: es.to_vec(),
            });
        } else if lost {
            // The headers have a hole: not a place to send anyone.
            self.head = None;
        } else if let Some(h) = &mut self.head {
            h.bytes.extend_from_slice(body);
        }
        let h = self.head.as_ref()?;
        let verdict = match codec {
            VideoCodec::Mpeg2 => mpeg2(&h.bytes),
            VideoCodec::H264 => h264(&h.bytes),
            VideoCodec::Hevc => hevc(&h.bytes),
        };
        match verdict {
            Verdict::More if h.bytes.len() < MAX_HEAD => None,
            Verdict::More | Verdict::No => {
                self.head = None;
                None
            }
            Verdict::Key(video) => {
                let h = self.head.take()?;
                Some(Key {
                    offset: h.offset,
                    pts: h.pts,
                    info: StreamInfo {
                        video: Some(video),
                        audio: self.audio_info(),
                    },
                })
            }
        }
    }

    fn read_pat(&mut self, s: &[u8]) {
        if s[0] != 0 {
            return;
        }
        for e in s[8..s.len() - 4].chunks_exact(4) {
            if e[0] != 0 || e[1] != 0 {
                let pid = (e[2] as u16 & 0x1F) << 8 | e[3] as u16;
                if self.pmt_pid != Some(pid) {
                    self.pmt_pid = Some(pid);
                    self.pmt = Psi::default();
                }
                return;
            }
        }
    }

    fn read_pmt(&mut self, s: &[u8]) {
        if s[0] != 2 || s.len() < 16 {
            return;
        }
        let (mut video, mut audio) = (None, None);
        let end = s.len() - 4;
        let mut i = 12 + ((s[10] as usize & 0x0F) << 8 | s[11] as usize);
        while i + 5 <= end {
            let pid = (s[i + 1] as u16 & 0x1F) << 8 | s[i + 2] as u16;
            let len = (s[i + 3] as usize & 0x0F) << 8 | s[i + 4] as usize;
            let desc = s.get(i + 5..(i + 5 + len).min(end)).unwrap_or(&[]);
            let (v, a) = match s[i] {
                0x01 | 0x02 => (Some(VideoCodec::Mpeg2), None),
                0x1B => (Some(VideoCodec::H264), None),
                0x24 => (Some(VideoCodec::Hevc), None),
                0x03 | 0x04 => (None, Some(AudioCodec::Mpeg)),
                0x0F | 0x11 => (None, Some(AudioCodec::Aac)),
                0x81 => (None, Some(AudioCodec::Ac3)),
                0x87 => (None, Some(AudioCodec::Eac3)),
                0x06 => (None, private_audio(desc)),
                _ => (None, None),
            };
            video = video.or(v.map(|c| (pid, c)));
            audio = audio.or(a.map(|c| (pid, c)));
            i += 5 + len;
        }
        if self.audio != audio {
            self.channels = 0;
            self.maybe_channels = 0;
        }
        if self.video != video {
            self.head = None;
        }
        self.video = video;
        self.audio = audio;
    }

    fn read_ac3(&mut self, es: &[u8]) {
        let Some(n) = ac3_channels(es) else {
            return;
        };
        // One damaged header must not look like a new sound format.
        if self.channels == 0 || self.maybe_channels == n {
            self.channels = n;
        }
        self.maybe_channels = n;
    }
}

/// DVB carries AC-3 as private data and says so in a descriptor.
fn private_audio(mut d: &[u8]) -> Option<AudioCodec> {
    while d.len() >= 2 {
        let body = d.get(2..2 + d[1] as usize)?;
        match d[0] {
            0x6A => return Some(AudioCodec::Ac3),
            0x7A => return Some(AudioCodec::Eac3),
            0x05 if body.starts_with(b"AC-3") => return Some(AudioCodec::Ac3),
            0x05 if body.starts_with(b"AC-4") => return Some(AudioCodec::Other),
            _ => {}
        }
        d = &d[2 + d[1] as usize..];
    }
    None
}

fn clock(t: &[u8]) -> u64 {
    (t[0] as u64 >> 1 & 7) << 30
        | (t[1] as u64) << 22
        | (t[2] as u64 >> 1) << 15
        | (t[3] as u64) << 7
        | t[4] as u64 >> 1
}

/// When a PES is due at the decoder: its DTS, else its PTS.
fn pes_due(b: &[u8]) -> Option<u64> {
    if b.len() < 14 || b[..3] != [0, 0, 1] || b[7] & 0x80 == 0 {
        return None;
    }
    if b[7] & 0x40 != 0 && b.len() >= 19 {
        return Some(clock(&b[14..19]));
    }
    Some(clock(&b[9..14]))
}

/// `a` is at or after `b` on the 33-bit clock.
fn at_or_after(a: u64, b: u64) -> bool {
    a.wrapping_sub(b) & 0x1_FFFF_FFFF < 1 << 32
}

/// Put the sound of a stretch of stream next to the pictures it plays with.
///
/// A broadcast sends a picture up to half a second and more before the sound
/// that goes with it (the receiver's video buffer). An encoder given the
/// stretch as it is would first work through all those pictures before it has
/// any sound to publish them with. Order within each PID is kept.
pub fn pair_sound(data: &[u8], audio_pid: u16, video_pid: u16) -> Vec<u8> {
    const LEAD: u64 = 9_000; // 0.1 s
    let pid = |p: &[u8]| (p[1] as u16 & 0x1F) << 8 | p[2] as u16;
    let start = |p: &[u8]| {
        let at = 4 + if p[3] & 0x20 != 0 {
            1 + p[4] as usize
        } else {
            0
        };
        (p[1] & 0x40 != 0 && at < PACKET)
            .then(|| pes_due(&p[at..]))
            .flatten()
    };
    let sound: Vec<&[u8]> = data
        .chunks_exact(PACKET)
        .filter(|p| pid(p) == audio_pid)
        .collect();
    let mut next = 0;
    let mut out = Vec::with_capacity(data.len());
    for p in data.chunks_exact(PACKET) {
        let id = pid(p);
        if id == audio_pid {
            continue;
        }
        if id == video_pid
            && let Some(due) = start(p)
        {
            while let Some(a) = sound.get(next) {
                if start(a).is_some_and(|t| !at_or_after(due.wrapping_add(LEAD), t)) {
                    break;
                }
                out.extend_from_slice(a);
                next += 1;
            }
        }
        out.extend_from_slice(p);
    }
    for a in &sound[next..] {
        out.extend_from_slice(a);
    }
    out
}

/// The PTS and elementary stream bytes of a packet that starts a PES.
fn pes_payload(b: &[u8]) -> (Option<u64>, &[u8]) {
    if b.len() < 9 || b[..3] != [0, 0, 1] {
        return (None, &[]);
    }
    let es = b.get(9 + b[8] as usize..).unwrap_or(&[]);
    if b[7] & 0x80 == 0 || b.len() < 14 {
        return (None, es);
    }
    (Some(clock(&b[9..14])), es)
}

fn ac3_channels(es: &[u8]) -> Option<u8> {
    let i = es.windows(2).position(|w| w == [0x0B, 0x77])?;
    let f = es.get(i..i + 8)?;
    if f[5] >> 3 > 10 {
        return None;
    }
    let acmod = f[6] >> 5;
    let mut skip = 3;
    if acmod & 1 != 0 && acmod != 1 {
        skip += 2;
    }
    if acmod & 4 != 0 {
        skip += 2;
    }
    if acmod == 2 {
        skip += 2;
    }
    let bits = (f[6] as u16) << 8 | f[7] as u16;
    let lfe = (bits >> (15 - skip) & 1) as u8;
    Some([2, 1, 2, 3, 3, 4, 4, 5][acmod as usize] + lfe)
}

/// Offsets just past each `00 00 01`.
fn start_codes(b: &[u8]) -> impl Iterator<Item = usize> {
    memchr::memmem::find_iter(b, &[0u8, 0, 1]).map(|i| i + 3)
}

fn mpeg2(b: &[u8]) -> Verdict {
    const RATES: [(u32, u32); 9] = [
        (0, 1),
        (24000, 1001),
        (24, 1),
        (25, 1),
        (30000, 1001),
        (30, 1),
        (50, 1),
        (60000, 1001),
        (60, 1),
    ];
    let mut info: Option<VideoInfo> = None;
    for i in start_codes(b) {
        let rest = &b[i..];
        match rest.first() {
            Some(0xB3) => {
                let Some(h) = rest.get(1..5) else {
                    return Verdict::More;
                };
                info = Some(VideoInfo {
                    codec: VideoCodec::Mpeg2,
                    width: (h[0] as u32) << 4 | h[1] as u32 >> 4,
                    height: (h[1] as u32 & 0x0F) << 8 | h[2] as u32,
                    fps: RATES.get(h[3] as usize & 0x0F).copied().unwrap_or((0, 1)),
                    // Until an extension says otherwise this is MPEG-1.
                    interlaced: false,
                    idr: false,
                });
            }
            Some(0xB5) => {
                let Some(h) = rest.get(1..3) else {
                    return Verdict::More;
                };
                if h[0] >> 4 == 1
                    && let Some(v) = &mut info
                {
                    v.interlaced = h[1] & 0x08 == 0;
                }
            }
            Some(0x00) => {
                let Some(h) = rest.get(1..3) else {
                    return Verdict::More;
                };
                return match info {
                    Some(v) if h[1] >> 3 & 7 == 1 => Verdict::Key(v),
                    _ => Verdict::No,
                };
            }
            Some(_) => {}
            None => return Verdict::More,
        }
    }
    Verdict::More
}

fn h264(b: &[u8]) -> Verdict {
    let mut sps: Option<VideoInfo> = None;
    let mut recovery = false;
    let codes: Vec<usize> = start_codes(b).collect();
    for (n, &i) in codes.iter().enumerate() {
        let Some(&head) = b.get(i) else {
            return Verdict::More;
        };
        // A NAL is whole once the next one started.
        // Two start codes in a row have nothing between them.
        let whole = (codes.get(n + 1)).map(|&e| b.get(i + 1..e - 3).unwrap_or(&[]));
        match head & 0x1F {
            7 => match whole {
                Some(nal) => sps = parse_sps(nal),
                None => return Verdict::More,
            },
            6 => match whole {
                Some(nal) => recovery |= has_recovery_point(nal),
                None => return Verdict::More,
            },
            5 => {
                return sps.map_or(Verdict::No, |v| Verdict::Key(VideoInfo { idr: true, ..v }));
            }
            1 | 2 => {
                let Some(h) = b.get(i + 1..i + 9) else {
                    return Verdict::More;
                };
                let mut r = Bits::new(h);
                let _first_mb = r.ue();
                let intra = matches!(r.ue(), Some(2 | 4 | 7 | 9));
                return match sps {
                    Some(v) if recovery || intra => Verdict::Key(v),
                    _ => Verdict::No,
                };
            }
            _ => {}
        }
    }
    Verdict::More
}

fn hevc(b: &[u8]) -> Verdict {
    for i in start_codes(b) {
        match b.get(i).map(|h| h >> 1 & 0x3F) {
            Some(t @ 16..=21) => {
                return Verdict::Key(VideoInfo {
                    codec: VideoCodec::Hevc,
                    width: 0,
                    height: 0,
                    fps: (0, 1),
                    interlaced: false,
                    idr: matches!(t, 19 | 20),
                });
            }
            Some(0..=15) => return Verdict::No,
            Some(_) => {}
            None => return Verdict::More,
        }
    }
    Verdict::More
}

fn has_recovery_point(mut nal: &[u8]) -> bool {
    // Payload type and size are runs of 0xFF plus a last byte.
    let num = |d: &mut &[u8]| {
        let mut v = 0usize;
        loop {
            let (&x, rest) = d.split_first()?;
            *d = rest;
            v += x as usize;
            if x != 0xFF {
                return Some(v);
            }
        }
    };
    while nal.len() > 2 {
        let (Some(kind), Some(size)) = (num(&mut nal), num(&mut nal)) else {
            return false;
        };
        if kind == 6 {
            return true;
        }
        let Some(rest) = nal.get(size..) else {
            return false;
        };
        nal = rest;
    }
    false
}

/// RBSP bit reader (emulation prevention bytes already removed).
struct Bits<'a> {
    b: &'a [u8],
    at: usize,
}

impl<'a> Bits<'a> {
    fn new(b: &'a [u8]) -> Self {
        Bits { b, at: 0 }
    }
    fn bit(&mut self) -> Option<u32> {
        let v = self.b.get(self.at / 8)? >> (7 - self.at % 8) & 1;
        self.at += 1;
        Some(v as u32)
    }
    fn bits(&mut self, n: u32) -> Option<u32> {
        let mut v = 0;
        for _ in 0..n {
            v = v << 1 | self.bit()?;
        }
        Some(v)
    }
    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        Some(((1u64 << zeros) - 1 + self.bits(zeros)? as u64) as u32)
    }
    fn se(&mut self) -> Option<i32> {
        let v = self.ue()? as i64;
        Some(if v & 1 == 1 { (v + 1) / 2 } else { -(v / 2) } as i32)
    }
}

fn parse_sps(nal: &[u8]) -> Option<VideoInfo> {
    let mut rbsp = Vec::with_capacity(nal.len());
    for (i, &x) in nal.iter().enumerate() {
        if !(x == 3 && i >= 2 && nal[i - 1] == 0 && nal[i - 2] == 0) {
            rbsp.push(x);
        }
    }
    let mut r = Bits::new(&rbsp);
    let profile = r.bits(8)?;
    r.bits(16)?;
    r.ue()?;
    let mut chroma = 1;
    if [100, 110, 122, 244, 44, 83, 86, 118, 128, 138, 139, 134].contains(&profile) {
        chroma = r.ue()?;
        if chroma == 3 {
            r.bit()?;
        }
        r.ue()?;
        r.ue()?;
        r.bit()?;
        if r.bit()? == 1 {
            for i in 0..if chroma == 3 { 12 } else { 8 } {
                if r.bit()? == 1 {
                    let (mut last, mut next) = (8i32, 8i32);
                    for _ in 0..if i < 6 { 16 } else { 64 } {
                        if next != 0 {
                            next = last.wrapping_add(r.se()?).rem_euclid(256);
                        }
                        if next != 0 {
                            last = next;
                        }
                    }
                }
            }
        }
    }
    r.ue()?;
    match r.ue()? {
        0 => {
            r.ue()?;
        }
        1 => {
            r.bit()?;
            r.se()?;
            r.se()?;
            for _ in 0..r.ue()?.min(255) {
                r.se()?;
            }
        }
        _ => {}
    }
    r.ue()?;
    r.bit()?;
    let w = (r.ue()?.checked_add(1)?).checked_mul(16)?;
    let map_h = r.ue()?.checked_add(1)?;
    let progressive = r.bit()? == 1;
    let mut h = map_h.checked_mul(if progressive { 16 } else { 32 })?;
    let mut width = w;
    if !progressive {
        r.bit()?;
    }
    r.bit()?;
    if r.bit()? == 1 {
        let (left, right, top, bottom) = (r.ue()?, r.ue()?, r.ue()?, r.ue()?);
        let (cx, cy) = match chroma {
            1 => (2, 2),
            2 => (2, 1),
            _ => (1, 1),
        };
        let cy = cy * if progressive { 1 } else { 2 };
        width = width.saturating_sub(left.saturating_add(right).saturating_mul(cx));
        h = h.saturating_sub(top.saturating_add(bottom).saturating_mul(cy));
    }
    let fps = sps_rate(&mut r).unwrap_or((0, 1));
    Some(VideoInfo {
        codec: VideoCodec::H264,
        width,
        height: h,
        fps,
        interlaced: !progressive,
        idr: false,
    })
}

/// Frames per second from the VUI, when it has timing.
fn sps_rate(r: &mut Bits) -> Option<(u32, u32)> {
    if r.bit()? == 0 {
        return None;
    }
    if r.bit()? == 1 && r.bits(8)? == 255 {
        r.bits(32)?;
    }
    if r.bit()? == 1 {
        r.bit()?;
    }
    if r.bit()? == 1 {
        r.bits(4)?;
        if r.bit()? == 1 {
            r.bits(24)?;
        }
    }
    if r.bit()? == 1 {
        r.ue()?;
        r.ue()?;
    }
    if r.bit()? == 0 {
        return None;
    }
    let (units, scale) = (r.bits(32)?, r.bits(32)?);
    // time_scale counts fields.
    (units > 0 && scale > 0).then_some((scale, units.checked_mul(2)?))
}

/// For a reader that starts at a random access point: withholds the audio that
/// was sent before that picture but plays earlier than it, so the first thing
/// out of the encoder has both. Passes everything once the audio has caught up.
///
/// A PES of a channel with little sound data can hold a third of a second. One
/// that starts before the picture and ends after it is cut between two AC-3
/// frames: dropped whole, it would leave a first segment with no sound in it,
/// which a browser takes for a channel without sound.
pub struct AudioTrim {
    from: Option<u64>,
    pid: Option<u16>,
    /// The PES being withheld, until it is known whether some of it is wanted.
    held: Option<HeldPes>,
}

struct HeldPes {
    pts: u64,
    /// Payload bytes to come, of a PES that says how long it is.
    left: usize,
    es: Vec<u8>,
}

/// One AC-3 frame on the 90 kHz clock, at 48 kHz.
const AC3_FRAME: u64 = 2_880;

/// Bytes of the 48 kHz AC-3 frame at the start of `es`. None: something else.
fn ac3_frame_len(es: &[u8]) -> Option<usize> {
    const KBIT: [usize; 19] = [
        32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384, 448, 512, 576, 640,
    ];
    let h = es.get(..6)?;
    // Sync word, 48 kHz, and a bitstream version of AC-3 rather than E-AC-3.
    if h[..2] != [0x0B, 0x77] || h[4] >> 6 != 0 || h[5] >> 3 > 8 {
        return None;
    }
    KBIT.get((h[4] & 0x3F) as usize / 2).map(|k| k * 4)
}

impl HeldPes {
    /// The packets of a PES with only the frames that play at `from` or later,
    /// the last one numbered `last_cc`, so the stream goes on from it unbroken.
    fn cut(&self, from: u64, pid: u16, last_cc: u8) -> Option<Vec<u8>> {
        let (mut at, mut pts) = (0, self.pts);
        while !at_or_after(pts, from) {
            at += ac3_frame_len(self.es.get(at..)?)?;
            pts = pts.wrapping_add(AC3_FRAME) & 0x1_FFFF_FFFF;
        }
        let es = self.es.get(at..).filter(|es| ac3_frame_len(es).is_some())?;
        let mut pes = vec![0, 0, 1, 0xBD];
        pes.extend(((es.len() + 8) as u16).to_be_bytes());
        pes.extend([0x84, 0x80, 5]);
        pes.extend([
            0x21 | (pts >> 29) as u8 & 0x0E,
            (pts >> 22) as u8,
            (pts >> 14) as u8 | 1,
            (pts >> 7) as u8,
            (pts << 1) as u8 | 1,
        ]);
        pes.extend_from_slice(es);
        const ROOM: usize = PACKET - 4;
        let n = pes.len().div_ceil(ROOM);
        let mut out = Vec::with_capacity(n * PACKET);
        for (i, part) in pes.chunks(ROOM).enumerate() {
            let cc = last_cc.wrapping_sub((n - 1 - i) as u8) & 0x0F;
            let fill = ROOM - part.len();
            out.extend([
                0x47,
                (pid >> 8) as u8 & 0x1F | if i == 0 { 0x40 } else { 0 },
                pid as u8,
                cc | if fill > 0 { 0x30 } else { 0x10 },
            ]);
            if fill > 0 {
                out.push((fill - 1) as u8);
                if fill > 1 {
                    out.push(0);
                    out.resize(out.len() + fill - 2, 0xFF);
                }
            }
            out.extend_from_slice(part);
        }
        Some(out)
    }
}

impl AudioTrim {
    /// `pts`: of the first picture. None passes everything.
    pub fn new(pts: Option<u64>, audio_pid: Option<u16>) -> Self {
        AudioTrim {
            from: pts.filter(|_| audio_pid.is_some()),
            pid: audio_pid,
            held: None,
        }
    }

    /// `data` is whole packets.
    pub fn apply<'a>(&mut self, data: &'a [u8]) -> std::borrow::Cow<'a, [u8]> {
        if self.from.is_none() {
            return data.into();
        }
        let mut out = Vec::with_capacity(data.len());
        for p in data.chunks(PACKET) {
            if p.len() == PACKET
                && let Some(from) = self.from
                && let Some(pid) = self.pid
                && (p[1] as u16 & 0x1F) << 8 | p[2] as u16 == pid
                && !self.wanted(p, from, pid, &mut out)
            {
                continue;
            }
            out.extend_from_slice(p);
        }
        out.into()
    }

    /// Does the sound packet `p` go out as it is? One that completes a PES
    /// worth cutting puts the rest of that PES in `out` instead.
    fn wanted(&mut self, p: &[u8], from: u64, pid: u16, out: &mut Vec<u8>) -> bool {
        let at = 4 + if p[3] & 0x20 != 0 {
            1 + p[4] as usize
        } else {
            0
        };
        let body = p.get(at..).filter(|_| p[3] & 0x10 != 0).unwrap_or(&[]);
        if p[1] & 0x40 != 0 {
            let (pts, es) = pes_payload(body);
            if pts.is_some_and(|t| at_or_after(t, from)) {
                (self.from, self.held) = (None, None);
                return true;
            }
            self.held = pts.and_then(|pts| {
                let len = u16::from_be_bytes([body[4], body[5]]) as usize;
                Some(HeldPes {
                    pts,
                    left: len.checked_sub(3 + body[8] as usize)?,
                    es: Vec::new(),
                })
            });
            self.hold(es);
        } else {
            self.hold(body);
        }
        if self.held.as_ref().is_some_and(|h| h.left == 0) {
            let whole = self.held.take();
            if let Some(cut) = whole.and_then(|h| h.cut(from, pid, p[3] & 0x0F)) {
                out.extend(cut);
                self.from = None;
            }
        }
        false
    }

    fn hold(&mut self, es: &[u8]) {
        if let Some(h) = &mut self.held {
            let n = es.len().min(h.left);
            h.es.extend_from_slice(&es[..n]);
            h.left -= n;
        }
    }
}

/// The other half of [`AudioTrim`]: of the stream from a picture on, only the
/// sound that plays before it. A broadcast sends it after the picture, and an
/// encoder that ends there would end with less sound than picture.
pub struct SoundTail {
    until: u64,
    pid: u16,
}

impl SoundTail {
    /// `until`: PTS of that picture.
    pub fn new(until: u64, audio_pid: u16) -> Self {
        SoundTail {
            until,
            pid: audio_pid,
        }
    }

    /// What to keep of `data` (whole packets), and whether that was the last.
    pub fn take(&self, data: &[u8]) -> (Vec<u8>, bool) {
        let mut out = Vec::new();
        for p in data.chunks_exact(PACKET) {
            if (p[1] as u16 & 0x1F) << 8 | p[2] as u16 != self.pid {
                continue;
            }
            let at = 4 + if p[3] & 0x20 != 0 {
                1 + p[4] as usize
            } else {
                0
            };
            let pts = (p[1] & 0x40 != 0 && at < PACKET)
                .then(|| pes_payload(&p[at..]).0)
                .flatten();
            if pts.is_some_and(|t| at_or_after(t, self.until)) {
                return (out, true);
            }
            out.extend_from_slice(p);
        }
        (out, false)
    }
}

impl Indexer {
    pub fn audio_pid(&self) -> Option<u16> {
        self.audio.map(|(p, _)| p)
    }
    pub fn video_pid(&self) -> Option<u16> {
        self.video.map(|(p, _)| p)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Makes [`Indexer::push`] panic.
    pub const POISON: &[u8] = b"POISON";

    /// A hand-built transport stream: PAT, PMT, MPEG-2 pictures and AC-3.
    #[derive(Default)]
    pub struct Mux {
        cc: std::collections::HashMap<u16, u8>,
        pub out: Vec<u8>,
        pub frame: u64,
        /// Stream type of the picture; 0: MPEG-2.
        pub video_type: u8,
    }

    pub const V: u16 = 0x100;
    pub const A: u16 = 0x101;

    impl Mux {
        pub fn packet(&mut self, pid: u16, pusi: bool, payload: &[u8]) {
            assert!(payload.len() <= 184);
            let cc = self.cc.entry(pid).or_insert(15);
            *cc = (*cc + 1) & 15;
            let stuff = 184 - payload.len();
            let mut p = vec![
                SYNC,
                (pid >> 8) as u8 | if pusi { 0x40 } else { 0 },
                pid as u8,
                *cc | if stuff > 0 { 0x30 } else { 0x10 },
            ];
            if stuff > 0 {
                p.push(stuff as u8 - 1);
                if stuff > 1 {
                    p.push(0);
                    p.resize(4 + stuff, 0xFF);
                }
            }
            p.extend_from_slice(payload);
            assert_eq!(p.len(), PACKET);
            self.out.extend(p);
        }

        fn section(&mut self, pid: u16, mut s: Vec<u8>) {
            let len = s.len() - 3 + 4;
            s[1] = 0xB0 | (len >> 8) as u8;
            s[2] = len as u8;
            let crc = crc32(&s);
            s.extend(crc.to_be_bytes());
            s.insert(0, 0);
            self.packet(pid, true, &s);
        }

        pub fn tables(&mut self, audio_type: u8) {
            self.section(0, vec![0, 0, 0, 0, 1, 0xC1, 0, 0, 0, 1, 0xE0, 0x20]);
            let mut pmt = vec![2, 0, 0, 0, 1, 0xC1, 0, 0, 0xE1, 0, 0xF0, 0];
            let video = if self.video_type == 0 {
                2
            } else {
                self.video_type
            };
            pmt.extend([video, 0xE1, 0x00, 0xF0, 0]);
            pmt.extend([audio_type, 0xE1, 0x01, 0xF0, 0]);
            self.section(0x20, pmt);
        }

        pub fn pes(&mut self, pid: u16, pts: u64, es: &[u8]) {
            let mut b = vec![0, 0, 1, 0xE0, 0, 0, 0x80, 0x80, 5];
            b.extend([
                0x21 | (pts >> 29) as u8 & 0x0E,
                (pts >> 22) as u8,
                1 | (pts >> 14) as u8 & 0xFE,
                (pts >> 7) as u8,
                1 | (pts << 1) as u8,
            ]);
            b.extend_from_slice(es);
            for (i, c) in b.chunks(184).enumerate() {
                self.packet(pid, i == 0, c);
            }
        }

        /// One MPEG-2 picture; an I picture carries the sequence headers.
        pub fn picture(&mut self, intra: bool, interlaced: bool, size: usize) {
            let mut es = Vec::new();
            if intra {
                // 1920x1080, 29.97.
                es.extend([
                    0, 0, 1, 0xB3, 0x78, 0x04, 0x38, 0x34, 0xFF, 0xFF, 0xE0, 0x18,
                ]);
                let ext = if interlaced { 0x82 } else { 0x8A };
                es.extend([0, 0, 1, 0xB5, 0x14, ext, 0, 1, 0, 0]);
            }
            es.extend([0, 0, 1, 0x00, 0, if intra { 0x08 } else { 0x10 }, 0, 0]);
            es.resize(es.len() + size, 0xAA);
            let pts = 900_000 + self.frame * 3003;
            self.frame += 1;
            self.pes(V, pts, &es);
        }

        /// Tables, an I picture and two more, each behind its sound.
        pub fn gop(&mut self, interlaced: bool, five_one: bool) {
            self.tables(0x81);
            for f in 0..3 {
                let pts = 900_000 + self.frame * 3003;
                self.ac3(pts, five_one);
                self.picture(f == 0, interlaced, 400);
            }
        }

        pub fn ac3(&mut self, pts: u64, five_one: bool) {
            let mut es = vec![0x0B, 0x77, 0, 0, 0x1C, 0x40];
            // acmod 7 + lfe, or acmod 2 without it.
            es.extend(if five_one { [0xE1, 0] } else { [0x40, 0] });
            es.resize(300, 0x55);
            self.pes(A, pts, &es);
        }
    }

    fn sample() -> Mux {
        let mut m = Mux::default();
        m.tables(0x81);
        for gop in 0..3 {
            for f in 0..15 {
                m.picture(f == 0, true, 700);
                m.ac3(900_000 + (gop * 15 + f) * 3003, true);
            }
            m.tables(0x81);
        }
        m
    }

    #[test]
    fn finds_every_sequence_start_and_describes_the_stream() {
        let m = sample();
        let mut ix = Indexer::default();
        let (out, keys) = ix.push(&m.out);
        assert_eq!(out, m.out);
        assert_eq!(keys.len(), 3);
        let v = keys[1].info.video.unwrap();
        assert_eq!((v.width, v.height, v.fps), (1920, 1080, (30000, 1001)));
        assert!(v.interlaced && v.codec == VideoCodec::Mpeg2);
        assert_eq!(keys[1].pts, Some(900_000 + 15 * 3003));
        assert_eq!(
            keys[1].info.audio,
            Some(AudioInfo {
                codec: AudioCodec::Ac3,
                channels: 6
            })
        );
        for k in &keys {
            let p = &m.out[k.offset as usize..];
            assert_eq!((p[0], p[1] & 0x40), (SYNC, 0x40));
        }
        assert_eq!((ix.counters.cc_errors, ix.counters.resyncs), (0, 0));
        assert_eq!(ix.preamble().len(), 2 * PACKET);
    }

    #[test]
    fn the_split_of_the_writes_changes_nothing() {
        let m = sample();
        let whole = Indexer::default().push(&m.out);
        for step in [1, 7, 100, 187, 188, 189, 1316, 5000] {
            let mut ix = Indexer::default();
            let (mut out, mut keys) = (Vec::new(), Vec::new());
            for c in m.out.chunks(step) {
                let (o, k) = ix.push(c);
                out.extend(o);
                keys.extend(k);
            }
            // The last packet waits for a byte that proves the sync only
            // before the first lock, so nothing is withheld here.
            assert_eq!(out, whole.0, "step {step}");
            assert_eq!(keys, whole.1, "step {step}");
        }
    }

    #[test]
    fn garbage_is_skipped_and_counted_and_the_offsets_stay_aligned() {
        let m = sample();
        let mut bytes = b"\x47garbage\x47".to_vec();
        bytes.extend(&m.out[..PACKET * 20]);
        bytes.extend([1, 2, 3]);
        bytes.extend(&m.out[PACKET * 20..]);
        let mut ix = Indexer::default();
        let (out, keys) = ix.push(&bytes);
        assert_eq!(out, m.out);
        assert_eq!(keys.len(), 3);
        assert_eq!(ix.counters.resyncs, 1);
    }

    #[test]
    fn a_lost_packet_is_a_continuity_error_and_spoils_only_its_own_picture() {
        let m = sample();
        let (_, keys) = Indexer::default().push(&m.out);
        // Drop the second packet of the second I picture's PES: its headers
        // were whole in the first, so it still counts as a start.
        let at = keys[1].offset as usize + PACKET;
        let mut bytes = m.out.clone();
        bytes.drain(at..at + PACKET);
        let mut ix = Indexer::default();
        assert_eq!(ix.push(&bytes).1.len(), 3);
        assert_eq!(ix.counters.cc_errors, 1);
        // Drop the packet that starts it: that start is gone.
        let at = keys[1].offset as usize;
        let mut bytes = m.out.clone();
        bytes.drain(at..at + PACKET);
        let mut ix = Indexer::default();
        assert_eq!(ix.push(&bytes).1.len(), 2);
        assert_eq!(ix.counters.cc_errors, 1);
    }

    #[test]
    fn without_a_pat_there_is_no_start_and_a_damaged_one_is_ignored() {
        let m = sample();
        let mut no_pat = Vec::new();
        for p in m.out.chunks(PACKET) {
            if p[1] & 0x1F != 0 || p[2] != 0 {
                no_pat.extend_from_slice(p);
            }
        }
        let mut ix = Indexer::default();
        let (out, keys) = ix.push(&no_pat);
        assert_eq!((out.len(), keys.len()), (no_pat.len(), 0));
        assert!(ix.preamble().is_empty() && !ix.has_programme());

        let mut damaged = m.out.clone();
        damaged[PACKET - 1] ^= 0xFF; // The first PAT's CRC.
        let mut ix = Indexer::default();
        // The tables repeat after the first GOP; starts are known from there.
        assert_eq!(ix.push(&damaged).1.len(), 2);
    }

    #[test]
    fn a_new_channel_layout_is_believed_the_second_time() {
        let mut ix = Indexer::default();
        let mut m = Mux::default();
        m.tables(0x81);
        m.ac3(0, true);
        m.ac3(1, false);
        m.ac3(2, true);
        m.picture(true, false, 10);
        m.ac3(3, false);
        m.ac3(4, false);
        m.picture(true, false, 10);
        let (_, keys) = ix.push(&m.out);
        let ch: Vec<u8> = keys
            .iter()
            .map(|k| k.info.audio.unwrap().channels)
            .collect();
        assert_eq!(ch, [6, 2]);
        assert!(!keys[0].info.video.unwrap().interlaced);
    }

    #[test]
    fn h264_starts_are_idr_or_recovery_points_with_an_sps() {
        // x264's SPS for 1920x1080 at 29.97, interlaced, High.
        let sps = [
            0u8, 0, 1, 0x67, 0x64, 0x00, 0x28, 0xAC, 0xD9, 0x40, 0x78, 0x04, 0x4F, 0xDE,
        ];
        let sei = [0u8, 0, 1, 0x06, 0x06, 0x01, 0xC4, 0x80];
        let idr = [0u8, 0, 1, 0x65, 0x88, 0x84, 0, 0, 0, 0, 0, 0];
        let p = [0u8, 0, 1, 0x41, 0x9A, 0x24, 0x6C, 0x41, 0x7F, 0, 0, 0];
        let is_key = |v: Verdict| match v {
            Verdict::Key(i) => Some(i.idr),
            _ => None,
        };
        assert_eq!(is_key(h264(&[&sps[..], &idr].concat())), Some(true));
        assert_eq!(is_key(h264(&[&sps[..], &sei, &p].concat())), Some(false));
        assert_eq!(is_key(h264(&[&sps[..], &p].concat())), None);
        assert_eq!(is_key(h264(&idr)), None, "no SPS, nothing to start with");
        assert!(matches!(h264(&sps), Verdict::More));
    }

    #[test]
    fn audio_that_plays_before_the_first_picture_is_withheld() {
        let mut m = Mux::default();
        for i in 0..6u64 {
            m.ac3(1000 + i * 100, true);
        }
        let mut t = AudioTrim::new(Some(1250), Some(A));
        let kept = t.apply(&m.out).into_owned();
        assert_eq!(kept.len(), m.out.len() / 2);
        // Across the 33-bit wrap, "after" is still after.
        let mut m = Mux::default();
        m.ac3(5, true);
        let mut t = AudioTrim::new(Some(0x1_FFFF_FFF0), Some(A));
        assert_eq!(t.apply(&m.out).len(), m.out.len());
    }

    #[test]
    fn a_long_pes_is_cut_where_the_first_picture_plays() {
        // 96 kbit/s: 384 bytes a frame, seven frames (224 ms) to a PES.
        let frame = |n: u8| {
            let mut f = vec![0x0B, 0x77, 0, 0, 12, 0x40, 0x40, 0];
            f.resize(384, n);
            f
        };
        let start = 0x1_FFFF_F000u64; // the clock wraps inside the PES
        let es: Vec<u8> = (0..7).flat_map(frame).collect();
        let mut pes = vec![0, 0, 1, 0xBD];
        pes.extend(((es.len() + 8) as u16).to_be_bytes());
        pes.extend([0x84, 0x80, 5]);
        pes.extend([
            0x21 | (start >> 29) as u8 & 0x0E,
            (start >> 22) as u8,
            1 | (start >> 14) as u8 & 0xFE,
            (start >> 7) as u8,
            1 | (start << 1) as u8,
        ]);
        pes.extend(&es);
        let mut m = Mux::default();
        for (i, c) in pes.chunks(184).enumerate() {
            m.packet(A, i == 0, c);
            if i == 3 {
                m.picture(true, true, 100); // in between, and untouched
            }
        }
        let next = (start + 7 * AC3_FRAME) & 0x1_FFFF_FFFF;
        m.ac3(next, false);

        // The picture plays in the middle of the third frame.
        let from = (start + 2 * AC3_FRAME + 900) & 0x1_FFFF_FFFF;
        let mut trim = AudioTrim::new(Some(from), Some(A));
        // Packets come in pieces of any size.
        let out: Vec<u8> = m
            .out
            .chunks(3 * PACKET)
            .flat_map(|d| trim.apply(d).into_owned())
            .collect();
        assert_eq!(out.len() % PACKET, 0);
        let sound: Vec<&[u8]> = out
            .chunks(PACKET)
            .filter(|p| (p[1] as u16 & 0x1F) << 8 | p[2] as u16 == A)
            .collect();
        for w in sound.windows(2) {
            assert_eq!(w[1][3] & 15, (w[0][3] + 1) & 15, "no packet seems lost");
        }
        let body = |p: &[u8]| {
            let at = 4 + if p[3] & 0x20 != 0 {
                1 + p[4] as usize
            } else {
                0
            };
            p[at..].to_vec()
        };
        let head = body(sound[0]);
        let (pts, first) = pes_payload(&head);
        assert_eq!(pts, Some((start + 3 * AC3_FRAME) & 0x1_FFFF_FFFF));
        let last = sound.iter().rposition(|p| p[1] & 0x40 != 0).unwrap();
        let got: Vec<u8> = (first.iter().copied())
            .chain(sound[1..last].iter().flat_map(|p| body(p)))
            .collect();
        assert!(got == (3..7).flat_map(frame).collect::<Vec<u8>>());
        assert_eq!(pes_payload(&body(sound[last])).0, Some(next));
        let pictures = |d: &[u8]| d.chunks(PACKET).filter(|p| p[2] == V as u8).count();
        assert_eq!(pictures(&out), pictures(&m.out));

        // Garbage in place of the frames: withheld whole, as before.
        let mut bad = m.out.clone();
        bad[4 + 14] ^= 0xFF;
        let mut trim = AudioTrim::new(Some(from), Some(A));
        let out = trim.apply(&bad).into_owned();
        let left = out.chunks(PACKET).filter(|p| p[2] == A as u8).count();
        assert_eq!(left, sound.len() - last, "only the next PES");
    }

    #[test]
    fn at_a_seam_every_sound_goes_to_exactly_one_side() {
        // Sound for 900 to 1500, sent behind a picture that plays at 1250.
        let mut m = Mux::default();
        m.picture(true, true, 400);
        for i in 0..7u64 {
            m.ac3(900 + i * 100, true);
        }
        let (before, done) = SoundTail::new(1250, A).take(&m.out);
        assert!(done);
        let mut trim = AudioTrim::new(Some(1250), Some(A));
        let after = trim.apply(&m.out).into_owned();
        let sound = |d: &[u8]| {
            d.chunks(PACKET)
                .filter(|p| p[2] == A as u8 && p[1] & 0x1F == (A >> 8) as u8)
                .count()
        };
        assert_eq!((sound(&before), sound(&after)), (8, 6));
        assert_eq!(before.len(), 8 * PACKET, "no picture");
        // Not there yet: more is wanted.
        assert!(!SoundTail::new(9_000, A).take(&m.out).1);
    }

    #[test]
    fn sound_is_moved_next_to_its_picture_and_nothing_is_lost() {
        let mut m = Mux::default();
        m.tables(0x81);
        // Six pictures, then the sound that belongs to them.
        for f in 0..6 {
            m.picture(f == 0, true, 400);
        }
        for f in 0..6 {
            m.ac3(900_000 + f * 3003, true);
        }
        let out = pair_sound(&m.out, A, V);
        assert_eq!(out.len(), m.out.len());
        let of = |d: &[u8], want: u16| -> Vec<Vec<u8>> {
            d.chunks(PACKET)
                .filter(|p| (p[1] as u16 & 0x1F) << 8 | p[2] as u16 == want)
                .map(|p| p.to_vec())
                .collect()
        };
        assert_eq!(of(&out, V), of(&m.out, V));
        assert_eq!(of(&out, A), of(&m.out, A));
        // The tables stay in front, and the first picture has sound before it.
        assert_eq!(out[..2 * PACKET], m.out[..2 * PACKET]);
        assert_eq!(out[2 * PACKET + 2], A as u8);
        let mut ix = Indexer::default();
        ix.push(&out);
        assert_eq!(ix.counters.cc_errors, 0);
    }

    #[test]
    fn start_codes_with_nothing_between_them_are_survived() {
        for b in [
            &[0u8, 0, 1, 0, 0, 1, 0x65, 0, 0, 0][..],
            &[0, 0, 1, 7, 0, 0, 1, 0, 0, 1, 8, 0, 0, 1],
            &[0, 0, 1, 0, 0, 1, 0, 0, 1],
            &[0, 0, 0, 1, 6, 0, 0, 1],
        ] {
            h264(b);
            mpeg2(b);
            hevc(b);
        }
    }

    #[test]
    fn a_packet_that_came_damaged_or_scrambled_is_not_believed() {
        for (byte, flag) in [(1, 0x80), (3, 0x80)] {
            let mut m = sample();
            // Every packet of the first I picture.
            let n = m.out.len() / PACKET / 3;
            for p in m.out.chunks_mut(PACKET).take(n) {
                p[byte] |= flag;
            }
            let mut ix = Indexer::default();
            let (out, keys) = ix.push(&m.out);
            assert_eq!(out.len(), m.out.len(), "it is passed on as it came");
            assert!(keys.len() <= 2 && !keys.is_empty());
            assert!(keys.iter().all(|k| k.offset >= (n * PACKET) as u64));
        }
    }

    /// Bytes that look like what a parser hopes for: start codes, headers,
    /// lengths, and noise.
    fn plausible() -> impl proptest::strategy::Strategy<Value = Vec<u8>> {
        use proptest::prelude::*;
        let piece = prop_oneof![
            4 => Just(vec![0u8, 0, 1]),
            2 => proptest::sample::select(vec![
                0x00u8, 0xB3, 0xB5, 0x67, 0x68, 0x65, 0x41, 0x06, 0x09, 0x26, 0x02,
            ])
            .prop_map(|b| vec![b]),
            1 => Just(vec![0x0B, 0x77]),
            1 => Just(vec![0x67, 0x64, 0x00, 0x28, 0xAC]),
            1 => Just(vec![0x06, 0x06, 0xFF, 0xFF]),
            3 => proptest::collection::vec(any::<u8>(), 0..12),
        ];
        proptest::collection::vec(piece, 0..60).prop_map(|v| v.concat())
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(1500))]

        #[test]
        fn no_elementary_stream_breaks_a_parser(b in plausible()) {
            h264(&b);
            mpeg2(&b);
            hevc(&b);
            parse_sps(&b);
            has_recovery_point(&b);
            ac3_channels(&b);
            private_audio(&b);
            pes_payload(&b);
            pes_due(&b);
        }

        /// A real multiplex with bytes changed, packets dropped and any payload
        /// in the picture's PID, in pieces of any size.
        #[test]
        fn no_damaged_broadcast_breaks_the_index_or_what_follows_it(
            es in proptest::collection::vec(plausible(), 1..6),
            video_type in proptest::sample::select(vec![0x02u8, 0x1B, 0x24]),
            hits in proptest::collection::vec((0usize..1_000_000, proptest::num::u8::ANY), 0..60),
            cut in 0usize..400, step in 1usize..900,
        ) {
            let mut m = sample();
            m.video_type = video_type;
            m.tables(0x81);
            for es in &es {
                m.pes(V, 900_000, es);
                m.pes(A, 900_000, es);
            }
            m.gop(true, true);
            let mut d = m.out;
            for (at, b) in hits {
                let n = d.len();
                d[at % n] = b;
            }
            d.drain(..cut);
            let mut ix = Indexer::default();
            let mut whole = Vec::new();
            for c in d.chunks(step) {
                whole.extend(ix.push(c).0);
            }
            proptest::prop_assert_eq!(whole.len() % PACKET, 0);
            ix.preamble();
            proptest::prop_assert_eq!(pair_sound(&whole, A, V).len(), whole.len());
            AudioTrim::new(Some(903_003), Some(A)).apply(&whole);
            SoundTail::new(903_003, A).take(&whole);
        }

        #[test]
        fn arbitrary_bytes_never_panic_and_come_out_in_whole_packets(
            data in proptest::collection::vec(proptest::num::u8::ANY, 0..4000), step in 1usize..400,
        ) {
            let mut ix = Indexer::default();
            // Half noise, half a real stream cut anywhere.
            let bytes = [&data[..], &sample().out[data.len()..], &data[..]].concat();
            let mut n = 0;
            for c in bytes.chunks(step) {
                n += ix.push(c).0.len();
            }
            assert_eq!(n % PACKET, 0);
        }
    }
}
