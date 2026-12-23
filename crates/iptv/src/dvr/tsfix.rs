//! What a tuner recording does to the transport stream on its way to ffmpeg,
//! so that the finished file (its parts played one after the other) has one
//! continuous clock and no picture twice:
//!
//! - [`Timeline`] takes a jump of the broadcast's clock out of every
//!   timestamp after it. A station's clock can leap (an encoder restart, a
//!   splice); copied as it is, the file's own time leaps with it, by an hour
//!   or more, and players stop there.
//! - [`tail`] reads where a part that ffmpeg died under really ends, and
//!   [`Skip`] drops from the next part's input what the part before already
//!   holds, so the capture can go back into the hub's ring and continue from
//!   the first frame that is not on disk instead of waiting for the next key
//!   picture.
//!
//! Only timestamps are rewritten (PCR, PTS, DTS), in place; no packet is
//! reordered, and nothing is touched while the clock behaves.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use axum::body::Bytes;
use tokio::time::Instant;

pub const PACKET: usize = 188;
/// Timestamps are 33 bits of 90 kHz.
const WRAP: u64 = 1 << 33;
const HZ: i64 = 90_000;
/// A stream's decode time never runs backwards by more than this.
const BACK: i64 = HZ / 2;
/// Forward by this much more than the time that passed is a jump, not a gap.
const AHEAD: i64 = 5 * HZ;
/// How far back in a dead part its real end is looked for.
const TAIL_BYTES: u64 = 8 * 1024 * 1024;

/// `a - b` on the 33-bit circle.
fn diff(a: u64, b: u64) -> i64 {
    let d = a.wrapping_sub(b) & (WRAP - 1);
    if d >= WRAP / 2 {
        d as i64 - WRAP as i64
    } else {
        d as i64
    }
}

fn add(a: u64, d: i64) -> u64 {
    (a as i64 + d).rem_euclid(WRAP as i64) as u64
}

fn read_ts(b: &[u8]) -> u64 {
    (u64::from(b[0] >> 1) & 7) << 30
        | u64::from(b[1]) << 22
        | u64::from(b[2] >> 1) << 15
        | u64::from(b[3]) << 7
        | u64::from(b[4] >> 1)
}

fn write_ts(b: &mut [u8], v: u64) {
    b[0] = (b[0] & 0xF1) | (((v >> 30) & 7) as u8) << 1;
    b[1] = (v >> 22) as u8;
    b[2] = (b[2] & 1) | ((v >> 15) as u8) << 1;
    b[3] = (v >> 7) as u8;
    b[4] = (b[4] & 1) | (v as u8) << 1;
}

fn read_pcr(b: &[u8]) -> u64 {
    u64::from(b[0]) << 25
        | u64::from(b[1]) << 17
        | u64::from(b[2]) << 9
        | u64::from(b[3]) << 1
        | u64::from(b[4] >> 7)
}

fn write_pcr(b: &mut [u8], v: u64) {
    b[0] = (v >> 25) as u8;
    b[1] = (v >> 17) as u8;
    b[2] = (v >> 9) as u8;
    b[3] = (v >> 1) as u8;
    b[4] = (b[4] & 0x7F) | ((v & 1) as u8) << 7;
}

/// The timestamps of one packet, each with where it is in the packet.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Stamps {
    pid: u16,
    /// The packet starts a section or a PES packet.
    start: bool,
    /// It starts a PES packet (with or without timestamps).
    pes: bool,
    video: bool,
    pcr: Option<(usize, u64)>,
    pts: Option<(usize, u64)>,
    dts: Option<(usize, u64)>,
}

impl Stamps {
    /// When the PES packet is decoded.
    fn decode(&self) -> Option<u64> {
        self.dts.or(self.pts).map(|(_, v)| v)
    }
}

fn stamps(p: &[u8]) -> Option<Stamps> {
    if p.len() < PACKET || p[0] != 0x47 {
        return None;
    }
    let mut s = Stamps {
        pid: u16::from(p[1] & 0x1F) << 8 | u16::from(p[2]),
        start: p[1] & 0x40 != 0,
        ..Stamps::default()
    };
    let afc = (p[3] >> 4) & 3;
    let mut at = 4;
    if afc & 2 != 0 {
        let len = p[4] as usize;
        if len >= 7 && p[5] & 0x10 != 0 {
            s.pcr = Some((6, read_pcr(&p[6..11])));
        }
        at = 5 + len;
    }
    if afc & 1 == 0 || !s.start || at + 9 > PACKET {
        return Some(s);
    }
    let b = &p[at..];
    if b[0] != 0 || b[1] != 0 || b[2] != 1 {
        return Some(s);
    }
    s.pes = true;
    let id = b[3];
    s.video = id & 0xF0 == 0xE0;
    // Stream ids that carry no optional header.
    if matches!(id, 0xBC | 0xBE | 0xBF | 0xF0 | 0xF1 | 0xF2 | 0xF8 | 0xFF) || b[6] & 0xC0 != 0x80 {
        return Some(s);
    }
    let flags = b[7];
    if flags & 0x80 != 0 && b.len() >= 14 {
        s.pts = Some((at + 9, read_ts(&b[9..14])));
        if flags & 0x40 != 0 && b.len() >= 19 {
            s.dts = Some((at + 14, read_ts(&b[14..19])));
        }
    }
    Some(s)
}

struct Last {
    value: u64,
    step: i64,
    at: Instant,
}

/// One continuous clock over a stream whose own clock may jump.
#[derive(Default)]
pub struct Timeline {
    /// Subtracted from every timestamp now.
    offset: u64,
    /// (stream offset, the `offset` from there on), oldest first.
    marks: Vec<(u64, u64)>,
    /// The `offset` before the first mark.
    before: u64,
    /// Per (pid, is the PCR): the last value given out.
    last: HashMap<(u16, bool), Last>,
    /// Everything before this stream offset has been through already.
    seen_to: u64,
    jumps: u64,
}

impl Timeline {
    /// Clock jumps taken out so far.
    pub fn jumps(&self) -> u64 {
        self.jumps
    }

    fn offset_at(&self, off: u64) -> u64 {
        self.marks
            .iter()
            .rev()
            .find(|(from, _)| *from <= off)
            .map_or(self.before, |(_, o)| *o)
    }

    /// One timestamp of new stream: its continuous value, noting a jump.
    fn place(&mut self, key: (u16, bool), v: u64, off: u64, at: Instant) -> u64 {
        let mut c = add(v, -(self.offset as i64));
        let Some(l) = self.last.get(&key) else {
            self.last.insert(
                key,
                Last {
                    value: c,
                    step: 3_000,
                    at,
                },
            );
            return c;
        };
        let mut d = diff(c, l.value);
        let wall = (at.duration_since(l.at).as_secs_f64() * HZ as f64) as i64;
        if d < -BACK || d > wall + AHEAD {
            // Carry on from the last one, by the time that really passed.
            let target = add(l.value, wall.max(l.step).max(1));
            self.offset = add(self.offset, diff(c, target));
            self.marks.push((off, self.offset));
            if self.marks.len() > 64 {
                self.before = self.marks.remove(0).1;
            }
            self.jumps += 1;
            d = diff(target, l.value);
            c = target;
        }
        let step = if d > 0 { d.min(HZ) } else { l.step };
        self.last.insert(key, Last { value: c, step, at });
        c
    }

    /// Whole packets, as they arrived at `at`, starting at stream offset
    /// `off` (None: tables put in front, which carry no time). The same
    /// packets with the jumps taken out of their timestamps. Going back over
    /// stream that was through before gives the same bytes as the first time.
    pub fn apply(&mut self, off: Option<u64>, at: Instant, bytes: Bytes) -> Bytes {
        let Some(off) = off else {
            return bytes;
        };
        let mut out: Option<Vec<u8>> = None;
        for (i, p) in bytes.chunks_exact(PACKET).enumerate() {
            let here = off + (i * PACKET) as u64;
            let Some(s) = stamps(p) else {
                continue;
            };
            if s.pcr.is_none() && s.pts.is_none() {
                continue;
            }
            let again = here < self.seen_to;
            let mut fixed: [Option<(usize, u64, bool)>; 3] = [None; 3];
            if again {
                let o = self.offset_at(here) as i64;
                fixed[0] = s.pcr.map(|(at, v)| (at, add(v, -o), true));
                fixed[1] = s.pts.map(|(at, v)| (at, add(v, -o), false));
                fixed[2] = s.dts.map(|(at, v)| (at, add(v, -o), false));
            } else {
                if let Some((pos, v)) = s.pcr {
                    fixed[0] = Some((pos, self.place((s.pid, true), v, here, at), true));
                }
                if let Some(v) = s.decode() {
                    self.place((s.pid, false), v, here, at);
                }
                let o = self.offset as i64;
                fixed[1] = s.pts.map(|(at, v)| (at, add(v, -o), false));
                fixed[2] = s.dts.map(|(at, v)| (at, add(v, -o), false));
            }
            for (pos, v, pcr) in fixed.into_iter().flatten() {
                let base = i * PACKET + pos;
                let old = if pcr {
                    read_pcr(&p[pos..pos + 5])
                } else {
                    read_ts(&p[pos..pos + 5])
                };
                if old == v {
                    continue;
                }
                let buf = out.get_or_insert_with(|| bytes.to_vec());
                if pcr {
                    write_pcr(&mut buf[base..base + 5], v);
                } else {
                    write_ts(&mut buf[base..base + 5], v);
                }
            }
        }
        self.seen_to = self.seen_to.max(off + bytes.len() as u64);
        out.map_or(bytes, Bytes::from)
    }
}

/// Where a part really ends: the decode time of the last whole picture and
/// the presentation time of the last whole frame of anything else.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Cut {
    pub video: Option<u64>,
    pub other: Option<u64>,
}

/// The real end of a part ffmpeg died under. Its last PES packet may be half
/// written, so the file is cut where that one starts (never below `floor`,
/// bytes another recording counts on); everything before it is whole. None
/// when the end of the file holds no picture to go on from.
pub fn tail(path: &Path, floor: u64) -> Option<Cut> {
    let mut f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .ok()?;
    let len = f.metadata().ok()?.len();
    let len = len - len % PACKET as u64;
    let from = len.saturating_sub(TAIL_BYTES);
    let from = from - from % PACKET as u64;
    f.seek(SeekFrom::Start(from)).ok()?;
    let mut buf = vec![0u8; (len - from) as usize];
    f.read_exact(&mut buf).ok()?;
    // (offset in buf, pid, video, time) of each PES packet that says when.
    let mut starts: Vec<(usize, u16, bool, u64)> = Vec::new();
    let mut last_start = None;
    for (i, p) in buf.chunks_exact(PACKET).enumerate() {
        let Some(s) = stamps(p) else {
            continue;
        };
        if !s.pes {
            continue;
        }
        last_start = Some(i * PACKET);
        let time = if s.video {
            s.decode()
        } else {
            s.pts.map(|(_, v)| v)
        };
        if let Some(t) = time {
            starts.push((i * PACKET, s.pid, s.video, t));
        }
    }
    let end = last_start?;
    // The newest per pid, then the furthest of each kind.
    let mut newest: HashMap<u16, (bool, u64)> = HashMap::new();
    for (at, pid, video, t) in starts {
        if at < end {
            newest.insert(pid, (video, t));
        }
    }
    let furthest = |video: bool| {
        newest
            .values()
            .filter(|(v, _)| *v == video)
            .map(|(_, t)| *t)
            .reduce(|a, b| if diff(b, a) > 0 { b } else { a })
    };
    let cut = Cut {
        video: furthest(true),
        other: furthest(false),
    };
    cut.video?;
    let end = from + end as u64;
    if end >= floor {
        f.set_len(end).ok()?;
        let _ = f.sync_data();
    } else if len != f.metadata().ok()?.len() {
        // Not ours to cut: at least end on a whole packet.
        let _ = f.set_len(len.max(floor));
    }
    Some(cut)
}

/// Drops from a part's input what the part before it already holds.
pub struct Skip {
    cut: Cut,
    /// Per pid: its packets go through from here on.
    keep: HashMap<u16, bool>,
}

impl Skip {
    pub fn new(cut: Cut) -> Skip {
        Skip {
            cut,
            keep: HashMap::new(),
        }
    }

    /// The packets of `bytes` that are not on disk yet.
    pub fn filter(&mut self, bytes: Bytes) -> Bytes {
        let mut out: Option<Vec<u8>> = None;
        for (i, p) in bytes.chunks_exact(PACKET).enumerate() {
            let keep = self.wants(p);
            match (&mut out, keep) {
                (None, true) => {}
                (None, false) => out = Some(bytes[..i * PACKET].to_vec()),
                (Some(o), true) => o.extend_from_slice(p),
                (Some(_), false) => {}
            }
        }
        out.map_or(bytes, Bytes::from)
    }

    fn wants(&mut self, p: &[u8]) -> bool {
        let Some(s) = stamps(p) else {
            return false;
        };
        if self.keep.get(&s.pid) == Some(&true) {
            return true;
        }
        if !s.start {
            // The rest of something whose start was not let through.
            return false;
        }
        let keep = if !s.pes {
            // Tables.
            true
        } else {
            let (time, cut) = if s.video {
                (s.decode(), self.cut.video)
            } else {
                (s.pts.map(|(_, v)| v), self.cut.other)
            };
            match (time, cut) {
                (Some(t), Some(c)) => diff(t, c) > 0,
                // Nothing of its kind on disk: all of it is new.
                (_, None) => true,
                // No time on it: it belongs with what came before it.
                (None, Some(_)) => false,
            }
        };
        self.keep.insert(s.pid, keep);
        keep
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// A packet of `pid`: a PES start with `pts`/`dts`, a PCR, both or neither.
    fn packet(pid: u16, pcr: Option<u64>, pes: Option<(u8, u64, Option<u64>)>) -> Vec<u8> {
        let mut p = vec![0xFFu8; PACKET];
        p[0] = 0x47;
        p[1] = (pid >> 8) as u8 & 0x1F | if pes.is_some() { 0x40 } else { 0 };
        p[2] = pid as u8;
        let mut at = 4;
        p[3] = 0x10;
        if let Some(v) = pcr {
            p[3] = if pes.is_some() { 0x30 } else { 0x20 };
            p[4] = if pes.is_some() { 7 } else { 183 };
            p[5] = 0x10;
            p[6..12].fill(0);
            write_pcr(&mut p[6..11], v);
            at = 12;
        }
        if let Some((id, pts, dts)) = pes {
            p[at..at + 9].copy_from_slice(&[
                0,
                0,
                1,
                id,
                0,
                0,
                0x80,
                if dts.is_some() { 0xC0 } else { 0x80 },
                if dts.is_some() { 10 } else { 5 },
            ]);
            p[at + 9] = if dts.is_some() { 0x31 } else { 0x21 };
            p[at + 11] = 1;
            p[at + 13] = 1;
            write_ts(&mut p[at + 9..at + 14], pts);
            if let Some(d) = dts {
                p[at + 14] = 0x11;
                p[at + 16] = 1;
                p[at + 18] = 1;
                write_ts(&mut p[at + 14..at + 19], d);
            }
        }
        p
    }

    fn times(bytes: &[u8]) -> Vec<(Option<u64>, Option<u64>, Option<u64>)> {
        bytes
            .chunks_exact(PACKET)
            .map(|p| {
                let s = stamps(p).unwrap();
                (s.pcr.map(|x| x.1), s.pts.map(|x| x.1), s.dts.map(|x| x.1))
            })
            .collect()
    }

    #[test]
    fn timestamps_round_trip_and_keep_their_marker_bits() {
        for v in [0, 1, 90_000, WRAP - 1, 0x1_5555_5555, 0xAAAA_AAAA] {
            let p = packet(0x100, Some(v), Some((0xE0, v, Some(v))));
            assert_eq!(times(&p), [(Some(v), Some(v), Some(v))]);
            let s = stamps(&p).unwrap();
            // PTS prefix 0011, DTS prefix 0001, marker bits set.
            let (pts, dts) = (s.pts.unwrap().0, s.dts.unwrap().0);
            assert_eq!((p[pts] >> 4, p[dts] >> 4), (3, 1));
            assert_eq!((p[pts] & 1, p[pts + 2] & 1, p[pts + 4] & 1), (1, 1, 1));
        }
        assert!(
            stamps(&packet(0x100, None, Some((0xE0, 5, None))))
                .unwrap()
                .video
        );
        assert!(
            !stamps(&packet(0x101, None, Some((0xBD, 5, None))))
                .unwrap()
                .video
        );
    }

    /// A stream of frames 3003 ticks apart from `first`, one PCR and one
    /// picture per packet, with sound on another pid.
    fn stream(first: u64, frames: u64) -> Vec<u8> {
        (0..frames)
            .flat_map(|n| {
                let t = add(first, (n * 3003) as i64);
                let mut v = packet(0x100, Some(t), Some((0xE0, add(t, 6006), Some(t))));
                v.extend(packet(0x101, None, Some((0xBD, t, None))));
                v
            })
            .collect()
    }

    #[test]
    fn a_stream_whose_clock_behaves_is_not_touched() {
        let mut tl = Timeline::default();
        let now = Instant::now();
        let bytes = Bytes::from(stream(WRAP - 30_000, 40));
        let out = tl.apply(Some(0), now, bytes.clone());
        // Across the 33-bit wrap too.
        assert_eq!(out, bytes);
        assert_eq!(tl.jumps(), 0);
        // A gap as long as the time that passed is a gap, not a jump.
        let later = Bytes::from(stream(add(WRAP - 30_000, 40 * 3003 + 10 * 90_000), 5));
        let out = tl.apply(
            Some(bytes.len() as u64),
            now + Duration::from_secs(10),
            later.clone(),
        );
        assert_eq!(out, later);
        assert_eq!(tl.jumps(), 0);
    }

    #[test]
    fn a_clock_jump_either_way_is_taken_out_of_every_timestamp_after_it() {
        for jump in [3_600 * HZ + 77, -(3_600 * HZ), 20 * HZ, -HZ] {
            let mut tl = Timeline::default();
            let now = Instant::now();
            let before = stream(1_000_000_000, 30);
            let after = stream(add(1_000_000_000, 30 * 3003 + jump), 30);
            let mut all = before.clone();
            all.extend(&after);
            let a = tl.apply(Some(0), now, Bytes::from(before.clone()));
            let b = tl.apply(Some(before.len() as u64), now, Bytes::from(after));
            assert_eq!(tl.jumps(), 1, "{jump}");
            let mut got = a.to_vec();
            got.extend(&b);
            // As if the clock had never jumped.
            assert_eq!(got, stream(1_000_000_000, 60), "{jump}");
            // Going back over it gives the same bytes, jump included.
            let from = 20 * 2 * PACKET;
            let again = tl.apply(Some(from as u64), now, Bytes::from(all[from..].to_vec()));
            assert_eq!(&again[..], &got[from..], "{jump}");
            assert_eq!(tl.jumps(), 1);
        }
    }

    #[test]
    fn the_tail_of_a_dead_part_is_cut_at_its_last_whole_packet_and_read() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("part-0001.ts");
        let mut bytes = stream(900_000, 10);
        // Killed in the middle of writing the next picture.
        let half = packet(0x100, None, Some((0xE0, 900_000 + 10 * 3003, None)));
        bytes.extend(&half);
        bytes.extend(&half[..100]);
        std::fs::write(&file, &bytes).unwrap();
        let cut = tail(&file, 0).unwrap();
        assert_eq!(
            cut,
            Cut {
                video: Some(900_000 + 9 * 3003),
                other: Some(900_000 + 9 * 3003),
            }
        );
        assert_eq!(std::fs::read(&file).unwrap(), stream(900_000, 10));
        // Bytes another recording holds are left alone.
        std::fs::write(&file, &bytes).unwrap();
        assert!(tail(&file, bytes.len() as u64).is_some());
        assert_eq!(std::fs::read(&file).unwrap().len(), bytes.len());
        // Nothing to go on from.
        std::fs::write(&file, packet(0, None, None)).unwrap();
        assert_eq!(tail(&file, 0), None);
    }

    #[test]
    fn the_next_part_gets_only_what_the_part_before_does_not_hold() {
        // On disk: pictures and sound up to frame 9. The capture goes back
        // to frame 5 (a key picture) and is fed from there.
        let cut = Cut {
            video: Some(900_000 + 9 * 3003),
            other: Some(900_000 + 9 * 3003),
        };
        let mut skip = Skip::new(cut);
        let mut input = packet(0, None, None);
        input[1] |= 0x40;
        // The rest of a picture that started before the capture went back.
        input.extend(packet(0x100, None, None));
        input.extend(stream(900_000 + 5 * 3003, 10));
        let mut out = Vec::new();
        // In pieces, as the hub hands it over.
        for piece in input.chunks(3 * PACKET) {
            out.extend(skip.filter(Bytes::from(piece.to_vec())));
        }
        let mut want = input[..PACKET].to_vec();
        want.extend(stream(900_000 + 10 * 3003, 5));
        assert_eq!(out, want);
        // With nothing of a kind on disk, all of that kind is new.
        let mut skip = Skip::new(Cut {
            video: Some(900_000 + 9 * 3003),
            other: None,
        });
        let out = skip.filter(Bytes::from(stream(900_000 + 9 * 3003, 2)));
        assert_eq!(out.len(), 3 * PACKET);
    }
}
