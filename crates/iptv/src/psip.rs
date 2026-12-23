//! ATSC PSIP (A/65): the guide a broadcast carries about itself. Pure: bytes
//! of a transport stream in, channels and programmes out.
//!
//! What is read:
//! - the base PID (0x1FFB): **MGT** (which PIDs carry the EITs and ETTs),
//!   **TVCT/CVCT** (the virtual channels of the transport stream: major and
//!   minor number, short name, `source_id`) and **STT** (GPS time and the
//!   GPS-to-UTC offset);
//! - the PIDs the MGT names: **EIT-0..3** (events per `source_id`: start in
//!   GPS seconds, length, title) and **ETT** (an event's long description);
//! - the **multiple string structure** titles and descriptions are in:
//!   uncompressed segments in every single-byte Unicode page mode and in
//!   UTF-16, and Huffman-compressed segments (A/65 Annex C).
//!
//! # Huffman tables
//!
//! Compressed segments are decoded by [`Huffman`], which implements the
//! Annex C decoder over a table in the standard's layout (128 two-byte tree
//! offsets, then the trees). **The standard's four tables (C.4 to C.7) are
//! not in this file.** They are published only in the A/65 document, which
//! could not be fetched from where this was written, and the copies known to
//! exist are inside GPL/LGPL projects; neither is an origin to paste from
//! without a decision. With no table installed ([`Tables::default`]) a
//! compressed segment decodes to nothing and its event is left out, counted
//! in [`Guide::undecodable`]. Broadcasters overwhelmingly send uncompressed
//! text. To add the tables: take the bytes of Tables C.4 to C.7 from the A/65
//! document itself and pass them to [`Tables::with`].
//!
//! # Unverified against a real broadcast
//!
//! Everything here is exercised on sections this file's tests build to the
//! syntax of A/65. It has not been run on a capture from a real tuner, and it
//! is not known whether an HDHomeRun passes PID 0x1FFB (and the EIT PIDs) on
//! its `/auto/v` streams at all: if it filters to the programme's own PIDs,
//! no packet reaches this parser and it reports an empty guide.

use std::collections::{BTreeMap, HashMap};

/// The PSIP base PID.
pub const BASE_PID: u16 = 0x1FFB;
const TS_PACKET: usize = 188;
/// GPS epoch (1980-01-06T00:00:00Z) in Unix seconds.
const GPS_EPOCH: i64 = 315_964_800;
/// GPS minus UTC in seconds since 2017, used until an STT says otherwise.
const DEFAULT_GPS_UTC_OFFSET: i64 = 18;
/// A PSIP section is at most 4096 bytes.
const MAX_SECTION: usize = 4096;

const TABLE_MGT: u8 = 0xC7;
const TABLE_TVCT: u8 = 0xC8;
const TABLE_CVCT: u8 = 0xC9;
const TABLE_EIT: u8 = 0xCB;
const TABLE_ETT: u8 = 0xCC;
const TABLE_STT: u8 = 0xCD;

// ---- CRC and sections -----------------------------------------------------------------

/// CRC-32/MPEG-2 (polynomial 0x04C11DB7, initial 0xFFFFFFFF, no reflection,
/// no final xor): zero over a whole valid section.
pub fn crc32_mpeg(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= u32::from(b) << 24;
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

/// Reassembles the sections carried on one PID.
#[derive(Default)]
struct Assembler {
    buf: Vec<u8>,
    /// Bytes still expected for the section in `buf`; 0 when none is open.
    need: usize,
    continuity: Option<u8>,
}

impl Assembler {
    /// One packet's payload. `start`: payload_unit_start_indicator.
    fn push(&mut self, payload: &[u8], start: bool, counter: u8, out: &mut Vec<Vec<u8>>) {
        let in_order = self.continuity.is_none_or(|c| (c + 1) & 0x0F == counter);
        self.continuity = Some(counter);
        if !in_order {
            // A lost packet: what was being assembled is unusable.
            self.buf.clear();
            self.need = 0;
        }
        let mut data = payload;
        if start {
            let Some((&pointer, rest)) = data.split_first() else {
                return;
            };
            let pointer = usize::from(pointer);
            if pointer > rest.len() {
                self.buf.clear();
                self.need = 0;
                return;
            }
            // The tail of the section already open, then new sections.
            let (tail, fresh) = rest.split_at(pointer);
            if self.need > 0 {
                self.take(tail, out);
            }
            self.buf.clear();
            self.need = 0;
            data = fresh;
        } else if self.need == 0 {
            return;
        }
        self.take(data, out);
    }

    fn take(&mut self, mut data: &[u8], out: &mut Vec<Vec<u8>>) {
        loop {
            if self.need == 0 {
                // A new section, or stuffing to the end of the packet.
                match data.first() {
                    None | Some(0xFF) => return,
                    Some(_) => {}
                }
                // The 3-byte header may itself be split across packets.
                let have = self.buf.len();
                let want = 3 - have.min(3);
                let n = want.min(data.len());
                self.buf.extend_from_slice(&data[..n]);
                data = &data[n..];
                if self.buf.len() < 3 {
                    // need stays 0 with a partial header: mark it open.
                    self.need = usize::MAX;
                    return;
                }
                let len = (usize::from(self.buf[1] & 0x0F) << 8) | usize::from(self.buf[2]);
                if len + 3 > MAX_SECTION {
                    self.buf.clear();
                    return;
                }
                self.need = len;
            } else if self.need == usize::MAX {
                // Finishing a split header.
                let want = 3 - self.buf.len();
                let n = want.min(data.len());
                self.buf.extend_from_slice(&data[..n]);
                data = &data[n..];
                if self.buf.len() < 3 {
                    return;
                }
                let len = (usize::from(self.buf[1] & 0x0F) << 8) | usize::from(self.buf[2]);
                if len + 3 > MAX_SECTION {
                    self.buf.clear();
                    self.need = 0;
                    return;
                }
                self.need = len;
            }
            let n = self.need.min(data.len());
            self.buf.extend_from_slice(&data[..n]);
            data = &data[n..];
            self.need -= n;
            if self.need > 0 {
                return;
            }
            let section = std::mem::take(&mut self.buf);
            if crc32_mpeg(&section) == 0 {
                out.push(section);
            }
        }
    }
}

// ---- multiple string structure ----------------------------------------------------------

/// An Annex C Huffman decode table: 128 big-endian offsets (one per prior
/// character) to that character's tree; a tree is two-byte nodes, each byte a
/// child node number or, with the top bit set, a character.
#[derive(Clone, Debug)]
pub struct Huffman(Vec<u8>);

impl Huffman {
    /// None unless the bytes are a table: 256 bytes of offsets that all land
    /// inside it.
    pub fn new(table: &[u8]) -> Option<Huffman> {
        if table.len() < 256 {
            return None;
        }
        let ok = (0..128).all(|c| {
            let off = (usize::from(table[c * 2]) << 8) | usize::from(table[c * 2 + 1]);
            off >= 256 && off + 2 <= table.len()
        });
        ok.then(|| Huffman(table.to_vec()))
    }

    /// Decode one compressed segment. First-order: each character's tree is
    /// chosen by the character before it (NUL to start). Character 27 escapes
    /// to raw 8-bit characters, for as long as they are above 127. A decoded
    /// NUL, or the end of the bits, ends the string.
    pub fn decode(&self, data: &[u8]) -> Option<String> {
        let t = &self.0;
        let mut bits = Bits { data, at: 0 };
        let mut out = String::new();
        let mut prior = 0usize;
        loop {
            let tree = (usize::from(t[prior * 2]) << 8) | usize::from(t[prior * 2 + 1]);
            let mut node = 0usize;
            let ch = loop {
                let Some(bit) = bits.next() else {
                    return Some(out);
                };
                let at = tree + node * 2 + usize::from(bit);
                let v = *t.get(at)?;
                if v & 0x80 != 0 {
                    break v & 0x7F;
                }
                node = usize::from(v);
                // A tree that points outside itself would loop for ever.
                if tree + node * 2 + 1 >= t.len() {
                    return None;
                }
            };
            match ch {
                0 => return Some(out),
                27 => loop {
                    let Some(raw) = bits.byte() else {
                        return Some(out);
                    };
                    if raw == 0 {
                        return Some(out);
                    }
                    out.push(char::from(raw));
                    if raw < 128 {
                        prior = usize::from(raw);
                        break;
                    }
                },
                c => {
                    out.push(char::from(c));
                    prior = usize::from(c);
                }
            }
        }
    }
}

struct Bits<'a> {
    data: &'a [u8],
    at: usize,
}

impl Bits<'_> {
    fn next(&mut self) -> Option<bool> {
        let byte = *self.data.get(self.at / 8)?;
        let bit = byte & (0x80 >> (self.at % 8)) != 0;
        self.at += 1;
        Some(bit)
    }

    fn byte(&mut self) -> Option<u8> {
        let mut v = 0u8;
        for _ in 0..8 {
            v = (v << 1) | u8::from(self.next()?);
        }
        Some(v)
    }
}

/// The Huffman tables compressed text needs: compression type 1 (Tables
/// C.4/C.5, programme titles) and type 2 (C.6/C.7, descriptions). Empty by
/// default; see the module doc.
#[derive(Clone, Debug, Default)]
pub struct Tables {
    pub title: Option<Huffman>,
    pub description: Option<Huffman>,
}

impl Tables {
    /// Install decode tables taken from the A/65 document (C.5 and C.7).
    pub fn with(title: &[u8], description: &[u8]) -> Tables {
        Tables {
            title: Huffman::new(title),
            description: Huffman::new(description),
        }
    }
}

/// Text this decoder cannot read: compressed with no table installed, or SCSU.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Unreadable;

/// Decode a multiple string structure to its first string that decodes
/// (English first when several languages are present). `Err` when it holds
/// text this decoder cannot read (compressed with no table, SCSU).
pub fn multiple_string(data: &[u8], tables: &Tables) -> Result<Option<String>, Unreadable> {
    let mut r = Reader { data, at: 0 };
    let Some(count) = r.u8() else {
        return Ok(None);
    };
    let mut best: Option<String> = None;
    let mut unreadable = false;
    for _ in 0..count {
        let (Some(lang), Some(segments)) = (r.bytes(3), r.u8()) else {
            break;
        };
        let mut text = String::new();
        let mut ok = true;
        for _ in 0..segments {
            let (Some(compression), Some(mode), Some(len)) = (r.u8(), r.u8(), r.u8()) else {
                ok = false;
                break;
            };
            let Some(bytes) = r.bytes(usize::from(len)) else {
                ok = false;
                break;
            };
            match segment(compression, mode, bytes, tables) {
                Some(s) => text.push_str(&s),
                None => ok = false,
            }
        }
        if !ok {
            unreadable = true;
            continue;
        }
        let text = text.trim().to_string();
        if text.is_empty() {
            continue;
        }
        if lang == b"eng" || best.is_none() {
            let english = lang == b"eng";
            best = Some(text);
            if english {
                break;
            }
        }
    }
    match best {
        Some(t) => Ok(Some(t)),
        None if unreadable => Err(Unreadable),
        None => Ok(None),
    }
}

fn segment(compression: u8, mode: u8, bytes: &[u8], tables: &Tables) -> Option<String> {
    match (compression, mode) {
        // Uncompressed, one byte per character in Unicode page `mode`.
        (0, 0x00..=0x06 | 0x09..=0x0E | 0x10 | 0x20..=0x27 | 0x30..=0x33) => Some(
            bytes
                .iter()
                .filter_map(|&b| char::from_u32((u32::from(mode) << 8) | u32::from(b)))
                .filter(|c| !c.is_control())
                .collect(),
        ),
        // Uncompressed UTF-16.
        (0, 0x3F) => {
            let units: Vec<u16> = bytes
                .chunks_exact(2)
                .map(|c| u16::from_be_bytes([c[0], c[1]]))
                .collect();
            Some(
                char::decode_utf16(units)
                    .filter_map(Result::ok)
                    .filter(|c| !c.is_control())
                    .collect(),
            )
        }
        // Huffman: only defined for mode 0xFF.
        (1, 0xFF) => tables.title.as_ref()?.decode(bytes),
        (2, 0xFF) => tables.description.as_ref()?.decode(bytes),
        _ => None,
    }
}

struct Reader<'a> {
    data: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn bytes(&mut self, n: usize) -> Option<&'a [u8]> {
        let s = self.data.get(self.at..self.at.checked_add(n)?)?;
        self.at += n;
        Some(s)
    }
    fn u8(&mut self) -> Option<u8> {
        self.bytes(1).map(|b| b[0])
    }
    fn u16(&mut self) -> Option<u16> {
        self.bytes(2).map(|b| u16::from_be_bytes([b[0], b[1]]))
    }
    fn u32(&mut self) -> Option<u32> {
        self.bytes(4)
            .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }
}

// ---- tables -----------------------------------------------------------------------------

/// One virtual channel of the transport stream (a TVCT/CVCT entry).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Channel {
    pub major: u16,
    pub minor: u16,
    /// Up to seven characters ("WEWS-HD").
    pub short_name: String,
    pub source_id: u16,
    pub program_number: u16,
    /// A/65 Table 6.7: 2 is ATSC digital television, 3 audio only.
    pub service_type: u8,
    /// `access_controlled`: the service may be scrambled.
    pub access_controlled: bool,
    pub hidden: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Event {
    event_id: u16,
    /// GPS seconds.
    start: u32,
    length: u32,
    title: Option<String>,
}

/// One programme of the broadcast's own guide.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Programme {
    pub major: u16,
    pub minor: u16,
    pub short_name: String,
    /// Unix seconds, UTC.
    pub start: i64,
    pub stop: i64,
    pub title: String,
    pub description: Option<String>,
}

/// What a capture yielded.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Guide {
    pub channels: Vec<Channel>,
    /// By channel, then start.
    pub programmes: Vec<Programme>,
    /// UTC (Unix seconds) by the stream's own clock, when an STT was seen.
    pub stream_time: Option<i64>,
    /// GPS minus UTC, from the STT (the default when none was seen).
    pub gps_utc_offset: i64,
    /// Events left out because their title could not be decoded.
    pub undecodable: usize,
}

/// What one stream can make this keep. A real one has some dozens of channels,
/// 128 event tables of three hours each and as many text tables.
const MAX_CHANNELS: usize = 512;
const MAX_TABLE_PIDS: usize = 300;
const MAX_EVENTS: usize = 8_000;

/// Store under `key` unless that is one too many. What is known is updated.
fn keep<K: Ord, V>(map: &mut BTreeMap<K, V>, key: K, value: V, most: usize) {
    if map.len() < most || map.contains_key(&key) {
        map.insert(key, value);
    }
}

/// A PSIP reader: feed it transport stream bytes in any chunks.
pub struct Psip {
    tables: Tables,
    /// A partial packet carried between `push` calls.
    carry: Vec<u8>,
    assemblers: HashMap<u16, Assembler>,
    /// PIDs the MGT said carry EITs and ETTs.
    table_pids: HashMap<u16, u16>,
    channels: BTreeMap<(u16, u16), Channel>,
    /// (source_id, event_id) -> event.
    events: BTreeMap<(u16, u16), Event>,
    /// (source_id, event_id) -> description.
    texts: BTreeMap<(u16, u16), String>,
    stt: Option<(u32, u8)>,
    undecodable: usize,
    /// Packets seen on a PSIP PID.
    pub packets: u64,
}

impl Psip {
    pub fn new(tables: Tables) -> Psip {
        Psip {
            tables,
            carry: Vec::new(),
            assemblers: HashMap::new(),
            table_pids: HashMap::new(),
            channels: BTreeMap::new(),
            events: BTreeMap::new(),
            texts: BTreeMap::new(),
            stt: None,
            undecodable: 0,
            packets: 0,
        }
    }

    /// True once channels, a clock and at least one EIT's events are in.
    pub fn has_guide(&self) -> bool {
        !self.channels.is_empty() && self.stt.is_some() && !self.events.is_empty()
    }

    /// Feed transport stream bytes. Sync is re-found after garbage.
    pub fn push(&mut self, chunk: &[u8]) {
        self.carry.extend_from_slice(chunk);
        let mut at = 0;
        let mut sections = Vec::new();
        while self.carry.len() - at >= TS_PACKET {
            if self.carry[at] != 0x47 {
                at += 1;
                continue;
            }
            let p = &self.carry[at..at + TS_PACKET];
            at += TS_PACKET;
            let pid = (u16::from(p[1] & 0x1F) << 8) | u16::from(p[2]);
            if pid != BASE_PID && !self.table_pids.contains_key(&pid) {
                continue;
            }
            // transport_error, or scrambled: unusable.
            if p[1] & 0x80 != 0 || p[3] & 0xC0 != 0 {
                continue;
            }
            let payload = match (p[3] >> 4) & 0x3 {
                0b01 => &p[4..],
                0b11 => {
                    let skip = 5 + usize::from(p[4]);
                    if skip > TS_PACKET {
                        continue;
                    }
                    &p[skip..]
                }
                _ => continue,
            };
            self.packets += 1;
            let start = p[1] & 0x40 != 0;
            self.assemblers.entry(pid).or_default().push(
                payload,
                start,
                p[3] & 0x0F,
                &mut sections,
            );
            for s in sections.drain(..) {
                self.section(&s);
            }
        }
        self.carry.drain(..at);
    }

    fn section(&mut self, s: &[u8]) {
        // table_id, length (3), table_id_extension (2), version/current (1),
        // section_number, last_section_number, protocol_version, body, CRC.
        if s.len() < 13 || s[5] & 0x01 == 0 {
            return;
        }
        let extension = u16::from_be_bytes([s[3], s[4]]);
        let body = &s[9..s.len() - 4];
        let done = match s[0] {
            TABLE_MGT => self.mgt(body),
            TABLE_TVCT | TABLE_CVCT => self.vct(body),
            TABLE_STT => self.stt(body),
            TABLE_EIT => self.eit(extension, body),
            TABLE_ETT => self.ett(body),
            _ => Some(()),
        };
        // A truncated body is dropped whole: nothing half-read is kept.
        let _ = done;
    }

    fn mgt(&mut self, body: &[u8]) -> Option<()> {
        let mut r = Reader { data: body, at: 0 };
        let count = r.u16()?;
        let mut pids = HashMap::new();
        for _ in 0..count {
            let table_type = r.u16()?;
            let pid = r.u16()? & 0x1FFF;
            let _version = r.u8()?;
            let _bytes = r.u32()?;
            let descriptors = usize::from(r.u16()? & 0x0FFF);
            r.bytes(descriptors)?;
            // EIT-0..127, event ETT-0..127, channel ETT.
            if matches!(table_type, 0x0100..=0x017F | 0x0200..=0x027F | 0x0004)
                && pids.len() < MAX_TABLE_PIDS
            {
                pids.insert(pid, table_type);
            }
        }
        self.assemblers
            .retain(|pid, _| *pid == BASE_PID || pids.contains_key(pid));
        self.table_pids = pids;
        Some(())
    }

    fn vct(&mut self, body: &[u8]) -> Option<()> {
        let mut r = Reader { data: body, at: 0 };
        let count = r.u8()?;
        for _ in 0..count {
            let name = r.bytes(14)?;
            let units: Vec<u16> = name
                .chunks_exact(2)
                .map(|c| u16::from_be_bytes([c[0], c[1]]))
                .take_while(|u| *u != 0)
                .collect();
            let short_name: String = char::decode_utf16(units)
                .filter_map(Result::ok)
                .collect::<String>()
                .trim()
                .to_string();
            // 4 reserved, 10 major, 10 minor.
            let n = r.bytes(3)?;
            let major = (u16::from(n[0] & 0x0F) << 6) | u16::from(n[1] >> 2);
            let minor = (u16::from(n[1] & 0x03) << 8) | u16::from(n[2]);
            let _modulation = r.u8()?;
            let _carrier = r.u32()?;
            let _tsid = r.u16()?;
            let program_number = r.u16()?;
            let flags = r.u16()?;
            let source_id = r.u16()?;
            let descriptors = usize::from(r.u16()? & 0x03FF);
            r.bytes(descriptors)?;
            let channel = Channel {
                major,
                minor,
                short_name,
                source_id,
                program_number,
                service_type: (flags & 0x3F) as u8,
                access_controlled: flags & 0x2000 != 0,
                hidden: flags & 0x1000 != 0,
            };
            keep(&mut self.channels, (major, minor), channel, MAX_CHANNELS);
        }
        Some(())
    }

    fn stt(&mut self, body: &[u8]) -> Option<()> {
        let mut r = Reader { data: body, at: 0 };
        let time = r.u32()?;
        let offset = r.u8()?;
        self.stt = Some((time, offset));
        Some(())
    }

    fn eit(&mut self, source_id: u16, body: &[u8]) -> Option<()> {
        let mut r = Reader { data: body, at: 0 };
        let count = r.u8()?;
        let mut events = Vec::new();
        for _ in 0..count {
            let event_id = r.u16()? & 0x3FFF;
            let start = r.u32()?;
            // 2 reserved, 2 ETM_location, 20 length_in_seconds.
            let l = r.bytes(3)?;
            let length = (u32::from(l[0] & 0x0F) << 16) | (u32::from(l[1]) << 8) | u32::from(l[2]);
            let title_len = usize::from(r.u8()?);
            let title = r.bytes(title_len)?;
            let descriptors = usize::from(r.u16()? & 0x0FFF);
            r.bytes(descriptors)?;
            let title = match multiple_string(title, &self.tables) {
                Ok(t) => t,
                Err(Unreadable) => {
                    self.undecodable += 1;
                    None
                }
            };
            events.push(Event {
                event_id,
                start,
                length,
                title,
            });
        }
        for e in events {
            keep(&mut self.events, (source_id, e.event_id), e, MAX_EVENTS);
        }
        Some(())
    }

    fn ett(&mut self, body: &[u8]) -> Option<()> {
        let mut r = Reader { data: body, at: 0 };
        let etm_id = r.u32()?;
        // An event's text: source_id, event_id, then binary 10.
        if etm_id & 0x3 != 0x2 {
            return Some(());
        }
        let source_id = (etm_id >> 16) as u16;
        let event_id = ((etm_id >> 2) & 0x3FFF) as u16;
        if let Ok(Some(text)) = multiple_string(&body[4..], &self.tables) {
            keep(&mut self.texts, (source_id, event_id), text, MAX_EVENTS);
        }
        Some(())
    }

    /// The channel table, as far as it was read.
    pub fn channels(&self) -> impl Iterator<Item = &Channel> {
        self.channels.values()
    }

    /// What has been read so far.
    pub fn guide(&self) -> Guide {
        let offset = self
            .stt
            .map_or(DEFAULT_GPS_UTC_OFFSET, |(_, o)| i64::from(o));
        let utc = |gps: u32| GPS_EPOCH + i64::from(gps) - offset;
        let by_source: HashMap<u16, &Channel> =
            self.channels.values().map(|c| (c.source_id, c)).collect();
        let mut programmes: Vec<Programme> = self
            .events
            .iter()
            .filter_map(|((source_id, event_id), e)| {
                let c = by_source.get(source_id)?;
                let title = e.title.clone()?;
                (e.length > 0).then(|| Programme {
                    major: c.major,
                    minor: c.minor,
                    short_name: c.short_name.clone(),
                    start: utc(e.start),
                    stop: utc(e.start) + i64::from(e.length),
                    title,
                    description: self.texts.get(&(*source_id, *event_id)).cloned(),
                })
            })
            .collect();
        programmes.sort_by_key(|p| (p.major, p.minor, p.start));
        Guide {
            channels: self.channels.values().cloned().collect(),
            programmes,
            stream_time: self.stt.map(|(t, _)| utc(t)),
            gps_utc_offset: offset,
            undecodable: self.undecodable,
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    // ---- builders: sections and packets to the syntax of A/65 ----------------------------

    /// A private section with the long header PSIP uses, CRC appended.
    pub(crate) fn section(table_id: u8, extension: u16, body: &[u8]) -> Vec<u8> {
        let len = 5 + 1 + body.len() + 4;
        let mut s = vec![
            table_id,
            0xF0 | (len >> 8) as u8,
            len as u8,
            (extension >> 8) as u8,
            extension as u8,
            0xC1, // version 0, current
            0,
            0,
            0, // protocol_version
        ];
        s.extend_from_slice(body);
        let crc = crc32_mpeg(&s);
        s.extend_from_slice(&crc.to_be_bytes());
        s
    }

    /// Sections packed into packets on `pid`, one section starting per packet.
    pub(crate) fn packets(pid: u16, sections: &[Vec<u8>], counter: &mut u8) -> Vec<u8> {
        let mut out = Vec::new();
        for s in sections {
            let mut data = vec![0u8]; // pointer_field
            data.extend_from_slice(s);
            let mut first = true;
            for chunk in data.chunks(184) {
                let mut p = vec![
                    0x47,
                    (if first { 0x40 } else { 0 }) | (pid >> 8) as u8,
                    pid as u8,
                    0x10 | (*counter & 0x0F),
                ];
                *counter = counter.wrapping_add(1);
                p.extend_from_slice(chunk);
                p.resize(TS_PACKET, 0xFF);
                out.extend(p);
                first = false;
            }
        }
        out
    }

    /// One uncompressed English string.
    pub(crate) fn mss(text: &str) -> Vec<u8> {
        let mut v = vec![1];
        v.extend_from_slice(b"eng");
        v.extend_from_slice(&[1, 0, 0, text.len() as u8]);
        v.extend_from_slice(text.as_bytes());
        v
    }

    pub(crate) fn mgt(tables: &[(u16, u16)]) -> Vec<u8> {
        let mut b = (tables.len() as u16).to_be_bytes().to_vec();
        for (table_type, pid) in tables {
            b.extend_from_slice(&table_type.to_be_bytes());
            b.extend_from_slice(&(0xE000 | pid).to_be_bytes());
            b.push(0xE0);
            b.extend_from_slice(&0u32.to_be_bytes());
            b.extend_from_slice(&0xF000u16.to_be_bytes());
        }
        b.extend_from_slice(&0xF000u16.to_be_bytes());
        section(TABLE_MGT, 0, &b)
    }

    pub(crate) fn vct(channels: &[(&str, u16, u16, u16)]) -> Vec<u8> {
        let mut b = vec![channels.len() as u8];
        for (name, major, minor, source_id) in channels {
            let mut units: Vec<u16> = name.encode_utf16().collect();
            units.resize(7, 0);
            for u in units {
                b.extend_from_slice(&u.to_be_bytes());
            }
            b.push(0xF0 | (major >> 6) as u8);
            b.push(((major & 0x3F) << 2) as u8 | (minor >> 8) as u8);
            b.push(*minor as u8);
            b.push(4); // 8VSB
            b.extend_from_slice(&0u32.to_be_bytes());
            b.extend_from_slice(&1u16.to_be_bytes());
            b.extend_from_slice(&3u16.to_be_bytes()); // program_number
            b.extend_from_slice(&0x0DC2u16.to_be_bytes()); // service_type 2
            b.extend_from_slice(&source_id.to_be_bytes());
            b.extend_from_slice(&0xFC00u16.to_be_bytes());
        }
        b.extend_from_slice(&0xFC00u16.to_be_bytes());
        section(TABLE_TVCT, 1, &b)
    }

    pub(crate) fn stt(gps: u32, offset: u8) -> Vec<u8> {
        let mut b = gps.to_be_bytes().to_vec();
        b.push(offset);
        b.extend_from_slice(&[0x60, 0x00]);
        section(TABLE_STT, 0, &b)
    }

    pub(crate) fn eit(source_id: u16, events: &[(u16, u32, u32, Vec<u8>)]) -> Vec<u8> {
        let mut b = vec![events.len() as u8];
        for (event_id, start, length, title) in events {
            b.extend_from_slice(&(0xC000 | event_id).to_be_bytes());
            b.extend_from_slice(&start.to_be_bytes());
            b.push(0xC0 | 0x10 | (length >> 16) as u8);
            b.push((length >> 8) as u8);
            b.push(*length as u8);
            b.push(title.len() as u8);
            b.extend_from_slice(title);
            b.extend_from_slice(&0xF000u16.to_be_bytes());
        }
        section(TABLE_EIT, source_id, &b)
    }

    pub(crate) fn ett(source_id: u16, event_id: u16, text: &str) -> Vec<u8> {
        let etm = (u32::from(source_id) << 16) | (u32::from(event_id) << 2) | 2;
        let mut b = etm.to_be_bytes().to_vec();
        b.extend_from_slice(&mss(text));
        section(TABLE_ETT, 0, &b)
    }

    /// GPS seconds of a UTC time, with the given GPS-UTC offset.
    pub(crate) fn gps(utc: &str, offset: i64) -> u32 {
        let t: chrono::DateTime<chrono::Utc> = utc.parse().unwrap();
        (t.timestamp() - GPS_EPOCH + offset) as u32
    }

    /// A transport stream carrying a small guide for 5.1 and 5.2.
    pub(crate) fn sample_stream() -> Vec<u8> {
        let (mut base, mut e0, mut e1, mut t0) = (0u8, 0u8, 0u8, 0u8);
        let start = |hm: &str| gps(&format!("2026-10-15T{hm}:00Z"), 18);
        let mut ts = packets(
            BASE_PID,
            &[
                mgt(&[(0x0100, 0x1D00), (0x0101, 0x1D01), (0x0200, 0x1E00)]),
                vct(&[("WEWS-HD", 5, 1, 1), ("Grit", 5, 2, 2)]),
                stt(gps("2026-10-15T03:20:00Z", 18), 18),
            ],
            &mut base,
        );
        ts.extend(packets(
            0x1D00,
            &[
                eit(
                    1,
                    &[
                        (10, start("03:00"), 3600, mss("News at Eleven")),
                        (11, start("04:00"), 1800, mss("Late Show")),
                    ],
                ),
                eit(2, &[(10, start("03:00"), 7200, mss("Western Movie"))]),
            ],
            &mut e0,
        ));
        ts.extend(packets(
            0x1D01,
            &[eit(1, &[(12, start("04:30"), 5400, mss("Overnight"))])],
            &mut e1,
        ));
        ts.extend(packets(
            0x1E00,
            &[ett(1, 10, "The day's news, weather and sport.")],
            &mut t0,
        ));
        ts
    }

    fn read(ts: &[u8], chunk: usize) -> Guide {
        let mut p = Psip::new(Tables::default());
        for c in ts.chunks(chunk) {
            p.push(c);
        }
        p.guide()
    }

    #[test]
    fn crc_is_the_mpeg_one() {
        // The check value of CRC-32/MPEG-2.
        assert_eq!(crc32_mpeg(b"123456789"), 0x0376_E6E7);
        let s = section(TABLE_STT, 0, &[1, 2, 3]);
        assert_eq!(crc32_mpeg(&s), 0);
    }

    #[test]
    fn reads_channels_time_events_and_descriptions() {
        let g = read(&sample_stream(), 188 * 3);
        assert_eq!(
            g.channels
                .iter()
                .map(|c| (c.major, c.minor, c.short_name.as_str(), c.source_id))
                .collect::<Vec<_>>(),
            [(5, 1, "WEWS-HD", 1), (5, 2, "Grit", 2)]
        );
        assert_eq!(g.channels[0].service_type, 2);
        assert!(!g.channels[0].access_controlled && !g.channels[0].hidden);
        let t = |s: &str| {
            s.parse::<chrono::DateTime<chrono::Utc>>()
                .unwrap()
                .timestamp()
        };
        assert_eq!(g.stream_time, Some(t("2026-10-15T03:20:00Z")));
        assert_eq!(g.gps_utc_offset, 18);
        let rows: Vec<(u16, i64, i64, &str)> = g
            .programmes
            .iter()
            .map(|p| (p.minor, p.start, p.stop, p.title.as_str()))
            .collect();
        assert_eq!(
            rows,
            [
                (
                    1,
                    t("2026-10-15T03:00:00Z"),
                    t("2026-10-15T04:00:00Z"),
                    "News at Eleven"
                ),
                (
                    1,
                    t("2026-10-15T04:00:00Z"),
                    t("2026-10-15T04:30:00Z"),
                    "Late Show"
                ),
                // From EIT-1, on the PID the MGT named for it.
                (
                    1,
                    t("2026-10-15T04:30:00Z"),
                    t("2026-10-15T06:00:00Z"),
                    "Overnight"
                ),
                (
                    2,
                    t("2026-10-15T03:00:00Z"),
                    t("2026-10-15T05:00:00Z"),
                    "Western Movie"
                ),
            ]
        );
        assert_eq!(
            g.programmes[0].description.as_deref(),
            Some("The day's news, weather and sport.")
        );
        assert_eq!(g.programmes[1].description, None);
        assert_eq!(g.undecodable, 0);
    }

    #[test]
    fn chunking_garbage_and_other_pids_do_not_change_the_result() {
        let ts = sample_stream();
        let want = read(&ts, ts.len());
        for chunk in [1, 7, 187, 188, 189, 1000] {
            assert_eq!(read(&ts, chunk), want, "chunk {chunk}");
        }
        // Video packets between, and junk before the first sync byte.
        let mut noisy = vec![0x00, 0x12, 0x99];
        for p in ts.chunks(188) {
            let mut video = vec![0x47, 0x00, 0x31, 0x10];
            video.resize(188, 0xAB);
            noisy.extend(video);
            noisy.extend_from_slice(p);
        }
        assert_eq!(read(&noisy, 500), want);
        // Nothing on the PSIP PIDs: an empty guide, not an error.
        let mut video = vec![0x47, 0x00, 0x31, 0x10];
        video.resize(188, 0xAB);
        let g = read(&video.repeat(50), 188);
        assert!(g.channels.is_empty() && g.programmes.is_empty());
        assert_eq!(g.stream_time, None);
    }

    #[test]
    fn a_damaged_section_is_dropped_not_half_read() {
        let mut ts = sample_stream();
        // Flip a byte inside the first EIT (its packets follow the base PID's).
        let eit_at = ts
            .chunks(188)
            .position(|p| (u16::from(p[1] & 0x1F) << 8) | u16::from(p[2]) == 0x1D00)
            .unwrap();
        ts[eit_at * 188 + 40] ^= 0xFF;
        let g = read(&ts, 188);
        // Its two events are gone (CRC), everything else is intact.
        let titles: Vec<&str> = g.programmes.iter().map(|p| p.title.as_str()).collect();
        assert_eq!(titles, ["Overnight", "Western Movie"]);
        // A lost packet (continuity jump) discards the section in progress.
        let mut ts = sample_stream();
        let long = eit(
            1,
            &[
                (20, 1000, 60, mss(&"x".repeat(200))),
                (21, 2000, 60, mss("kept?")),
            ],
        );
        let mut c = 5u8;
        let mut pk = packets(0x1D00, &[long], &mut c);
        assert!(pk.len() > 188, "spans two packets");
        pk.drain(188..376.min(pk.len()));
        ts.extend(pk);
        let g = read(&ts, 188);
        assert!(!g.programmes.iter().any(|p| p.title == "kept?"));
    }

    #[test]
    fn sections_may_share_a_packet_and_span_packets() {
        // Two short sections in one packet payload, the second running on
        // into the next packet.
        let a = stt(gps("2026-10-15T03:20:00Z", 18), 18);
        let b = vct(&[("WEWS-HD", 5, 1, 1), ("Grit", 5, 2, 2), ("Laff", 5, 3, 3)]);
        let mut data = vec![0u8];
        data.extend_from_slice(&a);
        data.extend_from_slice(&b);
        let mut ts = Vec::new();
        for (i, chunk) in data.chunks(184).enumerate() {
            let mut p = vec![
                0x47,
                (if i == 0 { 0x40 } else { 0 }) | (BASE_PID >> 8) as u8,
                BASE_PID as u8,
                0x10 | i as u8,
            ];
            p.extend_from_slice(chunk);
            p.resize(188, 0xFF);
            ts.extend(p);
        }
        let g = read(&ts, 188);
        assert_eq!(g.channels.len(), 3);
        assert!(g.stream_time.is_some());
    }

    #[test]
    fn the_stt_offset_is_applied_and_a_default_stands_in_without_one() {
        let ts = |offset: Option<u8>| {
            let mut c = [0u8; 2];
            let mut base = vec![mgt(&[(0x0100, 0x1D00)]), vct(&[("A", 2, 1, 1)])];
            if let Some(o) = offset {
                base.push(stt(1_000_000, o));
            }
            let mut ts = packets(BASE_PID, &base, &mut c[0]);
            ts.extend(packets(
                0x1D00,
                &[eit(1, &[(1, 1_000_000, 60, mss("x"))])],
                &mut c[1],
            ));
            ts
        };
        let start = |g: &Guide| g.programmes[0].start;
        assert_eq!(start(&read(&ts(Some(18)), 188)), GPS_EPOCH + 1_000_000 - 18);
        assert_eq!(start(&read(&ts(Some(13)), 188)), GPS_EPOCH + 1_000_000 - 13);
        assert_eq!(start(&read(&ts(None), 188)), GPS_EPOCH + 1_000_000 - 18);
        let mut p = Psip::new(Tables::default());
        p.push(&ts(None));
        assert!(!p.has_guide(), "no clock yet");
        p.push(&ts(Some(18)));
        assert!(p.has_guide());
    }

    #[test]
    fn multiple_string_modes() {
        let none = Tables::default();
        // Several segments are joined; Latin-1 and another Unicode page.
        let mut m = vec![1];
        m.extend_from_slice(b"eng");
        m.push(3);
        m.extend_from_slice(&[0, 0x00, 3, b'C', b'a', b'f']);
        m.extend_from_slice(&[0, 0x00, 1, 0xE9]);
        m.extend_from_slice(&[0, 0x04, 2, 0x10, 0x11]); // U+0410, U+0411
        assert_eq!(
            multiple_string(&m, &none),
            Ok(Some("Caf\u{e9}\u{410}\u{411}".into()))
        );
        // UTF-16.
        let mut m = vec![1];
        m.extend_from_slice(b"eng");
        m.extend_from_slice(&[1, 0, 0x3F, 4, 0x00, b'O', 0x4E, 0x2D]);
        assert_eq!(multiple_string(&m, &none), Ok(Some("O\u{4e2d}".into())));
        // English is preferred over an earlier language.
        let mut m = vec![2];
        m.extend_from_slice(b"spa");
        m.extend_from_slice(&[1, 0, 0, 4, b'H', b'o', b'l', b'a']);
        m.extend_from_slice(b"eng");
        m.extend_from_slice(&[1, 0, 0, 2, b'H', b'i']);
        assert_eq!(multiple_string(&m, &none), Ok(Some("Hi".into())));
        // Empty, truncated, and text this decoder cannot read.
        assert_eq!(multiple_string(&[], &none), Ok(None));
        assert_eq!(multiple_string(&[0], &none), Ok(None));
        assert_eq!(multiple_string(&[1, b'e', b'n'], &none), Ok(None));
        let mut compressed = vec![1];
        compressed.extend_from_slice(b"eng");
        compressed.extend_from_slice(&[1, 1, 0xFF, 2, 0xAA, 0xAA]);
        assert_eq!(multiple_string(&compressed, &none), Err(Unreadable));
        let mut scsu = vec![1];
        scsu.extend_from_slice(b"eng");
        scsu.extend_from_slice(&[1, 0, 0x3E, 1, b'x']);
        assert_eq!(multiple_string(&scsu, &none), Err(Unreadable));
    }

    /// A decode table in the Annex C layout for a toy code, to exercise the
    /// decoder: after any character, '0' -> 'a', '10' -> 'b', '110' -> end,
    /// '111' -> escape. (The standard's own tables are not in this crate; see
    /// the module doc.)
    fn toy_table() -> Vec<u8> {
        // One shared tree at offset 256: node 0 = ['a', node 1],
        // node 1 = ['b', node 2], node 2 = [NUL, ESC].
        let mut t = Vec::new();
        for _ in 0..128 {
            t.extend_from_slice(&256u16.to_be_bytes());
        }
        t.extend_from_slice(&[0x80 | b'a', 1, 0x80 | b'b', 2, 0x80, 0x80 | 27]);
        t
    }

    #[test]
    fn huffman_segments_decode_with_a_table_and_are_reported_without_one() {
        let h = Huffman::new(&toy_table()).unwrap();
        // a b a, end: 0 10 0 110 -> 0100 110x
        assert_eq!(h.decode(&[0b0100_1100]).as_deref(), Some("aba"));
        // b, escape 'Z' (raw 0x5A), a, end: 10 111 01011010 0 110
        assert_eq!(
            h.decode(&[0b1011_1010, 0b1101_0011, 0b0000_0000])
                .as_deref(),
            Some("bZa")
        );
        // An escape above 127 keeps reading raw bytes until one below 128.
        // escape 0xE9, 'q' (0x71), then a, end: 111 11101001 01110001 0 110
        assert_eq!(
            h.decode(&[0b1111_1101, 0b0010_1110, 0b0010_1100])
                .as_deref(),
            Some("\u{e9}qa")
        );
        // Running out of bits ends the string where it is.
        assert_eq!(h.decode(&[0b0000_0000]).as_deref(), Some("aaaaaaaa"));
        assert_eq!(h.decode(&[]).as_deref(), Some(""));
        // Not a table.
        assert!(Huffman::new(&[0u8; 100]).is_none());
        assert!(
            Huffman::new(&[0u8; 300]).is_none(),
            "offsets must land in the trees"
        );

        // In a guide: decoded with the table, left out and counted without.
        let mut title = vec![1];
        title.extend_from_slice(b"eng");
        title.extend_from_slice(&[1, 1, 0xFF, 1, 0b0100_1100]);
        let mut c = [0u8; 2];
        let mut ts = packets(
            BASE_PID,
            &[mgt(&[(0x0100, 0x1D00)]), vct(&[("A", 2, 1, 1)]), stt(5, 18)],
            &mut c[0],
        );
        ts.extend(packets(
            0x1D00,
            &[eit(1, &[(1, 1000, 60, title), (2, 2000, 60, mss("plain"))])],
            &mut c[1],
        ));
        let mut with = Psip::new(Tables::with(&toy_table(), &toy_table()));
        with.push(&ts);
        let titles: Vec<String> = with
            .guide()
            .programmes
            .into_iter()
            .map(|p| p.title)
            .collect();
        assert_eq!(titles, ["aba", "plain"]);
        let g = read(&ts, 188);
        assert_eq!(g.undecodable, 1);
        assert_eq!(g.programmes.len(), 1);
        assert_eq!(g.programmes[0].title, "plain");
    }

    #[test]
    fn a_stream_cannot_make_it_remember_without_end() {
        let mut p = Psip::new(Tables::default());
        let mut c = 0u8;
        let pids: Vec<(u16, u16)> = (0..350).map(|i| (0x0100, 0x0400 + i)).collect();
        p.push(&packets(BASE_PID, &[mgt(&pids)], &mut c));
        assert_eq!(p.table_pids.len(), MAX_TABLE_PIDS);
        let mut ch = 0u8;
        for source in 0..1200u16 {
            let events: Vec<_> = (0..10)
                .map(|i| (i, 1000 * u32::from(i), 60, mss("x")))
                .collect();
            p.push(&packets(0x0400, &[eit(source, &events)], &mut ch));
            let texts: Vec<_> = (0..10).map(|i| ett(source, i, "y")).collect();
            p.push(&packets(0x0400, &texts, &mut ch));
            let name = [("Z", source % 1000, source / 1000, source)];
            p.push(&packets(BASE_PID, &[vct(&name)], &mut c));
        }
        assert_eq!(
            (p.channels.len(), p.events.len(), p.texts.len()),
            (MAX_CHANNELS, MAX_EVENTS, MAX_EVENTS)
        );
        // What it has is still kept up to date.
        p.push(&packets(
            0x0400,
            &[eit(0, &[(0, 7, 60, mss("new"))])],
            &mut ch,
        ));
        assert_eq!(p.events[&(0, 0)].title.as_deref(), Some("new"));
    }

    proptest::proptest! {
        #[test]
        fn no_damaged_table_breaks_it(
            hits in proptest::collection::vec((0usize..1_000_000, proptest::num::u8::ANY), 0..80),
            noise in proptest::collection::vec(proptest::num::u8::ANY, 0..300),
            step in 1usize..500,
        ) {
            let mut d = sample_stream();
            let n = d.len();
            for (at, b) in hits {
                d[at % n] = b;
            }
            d.extend(packets(BASE_PID, std::slice::from_ref(&noise), &mut 3));
            let mut p = Psip::new(Tables::with(&toy_table(), &toy_table()));
            for c in d.chunks(step) {
                p.push(c);
            }
            // A checksum keeps most damage out: straight to the tables, too.
            for table in [TABLE_MGT, TABLE_TVCT, TABLE_STT, TABLE_EIT, TABLE_ETT] {
                p.section(&section(table, 1, &noise));
            }
            let _ = multiple_string(&noise, &p.tables);
            p.guide();
        }
    }

    #[test]
    fn events_without_a_channel_or_a_length_are_left_out() {
        let mut c = [0u8; 2];
        let mut ts = packets(
            BASE_PID,
            &[mgt(&[(0x0100, 0x1D00)]), vct(&[("A", 2, 1, 1)]), stt(5, 18)],
            &mut c[0],
        );
        ts.extend(packets(
            0x1D00,
            &[
                eit(9, &[(1, 1000, 60, mss("unknown source"))]),
                eit(
                    1,
                    &[(1, 1000, 0, mss("no length")), (2, 1000, 60, mss("ok"))],
                ),
            ],
            &mut c[1],
        ));
        let g = read(&ts, 188);
        assert_eq!(g.programmes.len(), 1);
        assert_eq!(g.programmes[0].title, "ok");
    }
}
