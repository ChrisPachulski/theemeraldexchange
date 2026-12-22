//! MPEG-TS packet reading and in-place rewriting (PCR, PTS/DTS, continuity
//! counter), plus a stream checker the tests and callers grade output with.

use std::collections::HashMap;

pub const PACKET: usize = 188;
pub const SYNC: u8 = 0x47;
pub const NULL_PID: u16 = 0x1FFF;
/// PTS/DTS and the PCR base are 33-bit counts of a 90 kHz clock.
pub const WRAP_90K: u64 = 1 << 33;

pub fn pid(p: &[u8]) -> u16 {
    (u16::from(p[1] & 0x1F) << 8) | u16::from(p[2])
}

pub fn pusi(p: &[u8]) -> bool {
    p[1] & 0x40 != 0
}

pub fn has_payload(p: &[u8]) -> bool {
    p[3] & 0x10 != 0
}

pub fn cc(p: &[u8]) -> u8 {
    p[3] & 0x0F
}

pub fn set_cc(p: &mut [u8], cc: u8) {
    p[3] = (p[3] & 0xF0) | (cc & 0x0F);
}

/// Offset of the payload, or None when the packet carries none (or is malformed).
pub fn payload_offset(p: &[u8]) -> Option<usize> {
    if !has_payload(p) {
        return None;
    }
    let off = if p[3] & 0x20 != 0 {
        5 + usize::from(p[4])
    } else {
        4
    };
    (off < PACKET).then_some(off)
}

fn has_pcr(p: &[u8]) -> bool {
    p[3] & 0x20 != 0 && p[4] >= 7 && p[5] & 0x10 != 0
}

/// The PCR in 27 MHz ticks.
pub fn pcr(p: &[u8]) -> Option<u64> {
    if !has_pcr(p) {
        return None;
    }
    let base = (u64::from(p[6]) << 25)
        | (u64::from(p[7]) << 17)
        | (u64::from(p[8]) << 9)
        | (u64::from(p[9]) << 1)
        | (u64::from(p[10]) >> 7);
    let ext = (u64::from(p[10] & 1) << 8) | u64::from(p[11]);
    Some(base * 300 + ext)
}

pub fn set_pcr(p: &mut [u8], ticks: u64) {
    let base = (ticks / 300) % WRAP_90K;
    let ext = ticks % 300;
    p[6] = (base >> 25) as u8;
    p[7] = (base >> 17) as u8;
    p[8] = (base >> 9) as u8;
    p[9] = (base >> 1) as u8;
    p[10] = (((base & 1) as u8) << 7) | 0x7E | ((ext >> 8) as u8 & 1);
    p[11] = ext as u8;
}

/// Offsets of the PTS and DTS fields when this packet starts a PES packet
/// whose header (with timestamps) sits wholly inside it.
pub fn pes_timestamps(p: &[u8]) -> (Option<usize>, Option<usize>) {
    if !pusi(p) {
        return (None, None);
    }
    let Some(o) = payload_offset(p) else {
        return (None, None);
    };
    if o + 9 > PACKET || p[o..o + 3] != [0, 0, 1] {
        return (None, None);
    }
    let sid = p[o + 3];
    // Stream ids that carry no optional PES header.
    if matches!(sid, 0xBC | 0xBE | 0xBF | 0xF0 | 0xF1 | 0xF2 | 0xF8 | 0xFF)
        || p[o + 6] & 0xC0 != 0x80
    {
        return (None, None);
    }
    let flags = p[o + 7] >> 6;
    let pts = (flags & 2 != 0 && o + 14 <= PACKET).then_some(o + 9);
    let dts = (flags == 3 && o + 19 <= PACKET).then_some(o + 14);
    (pts, dts)
}

pub fn read_ts(b: &[u8]) -> u64 {
    (u64::from(b[0] >> 1 & 7) << 30)
        | (u64::from(b[1]) << 22)
        | (u64::from(b[2] >> 1) << 15)
        | (u64::from(b[3]) << 7)
        | u64::from(b[4] >> 1)
}

pub fn write_ts(b: &mut [u8], v: u64) {
    let v = v % WRAP_90K;
    b[0] = (b[0] & 0xF0) | (((v >> 30) as u8 & 7) << 1) | 1;
    b[1] = (v >> 22) as u8;
    b[2] = (((v >> 15) as u8) << 1) | 1;
    b[3] = (v >> 7) as u8;
    b[4] = ((v as u8) << 1) | 1;
}

pub fn pts(p: &[u8]) -> Option<u64> {
    pes_timestamps(p).0.map(|o| read_ts(&p[o..o + 5]))
}

/// Shift every timestamp in the packet by `offset_90k` (already reduced mod
/// 2^33). With `clock`, the packet's PCR is set to that value plus the offset
/// instead of being shifted.
pub fn shift_timestamps(p: &mut [u8], offset_90k: u64, clock: Option<u64>) {
    if let Some(v) = pcr(p) {
        set_pcr(
            p,
            (clock.unwrap_or(v) + offset_90k * 300) % (WRAP_90K * 300),
        );
    }
    let (pts, dts) = pes_timestamps(p);
    for o in [pts, dts].into_iter().flatten() {
        let v = read_ts(&p[o..o + 5]);
        write_ts(&mut p[o..o + 5], v + offset_90k);
    }
}

/// `b - a` on a clock that wraps at `wrap`, as a signed distance.
pub fn wrap_diff(a: u64, b: u64, wrap: u64) -> i64 {
    let d = (b + wrap - a % wrap) % wrap;
    if d > wrap / 2 {
        d as i64 - wrap as i64
    } else {
        d as i64
    }
}

/// What a received stream looked like; the tests' measuring stick.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Report {
    pub packets: usize,
    /// Bytes that were not at a 0x47 packet boundary.
    pub sync_errors: usize,
    /// Continuity-counter breaks over all PIDs (null packets excluded).
    pub cc_errors: usize,
    /// PCR steps, in seconds, in arrival order (wrap-aware).
    pub pcr_steps: Vec<f64>,
    /// First and last PCR, seconds.
    pub pcr_span: f64,
    /// PTS steps per PID, seconds, in arrival order (wrap-aware).
    pub pts_steps: HashMap<u16, Vec<f64>>,
    pub pids: Vec<u16>,
}

impl Report {
    pub fn max_pcr_step(&self) -> f64 {
        self.pcr_steps.iter().copied().fold(0.0, f64::max)
    }
    pub fn min_pcr_step(&self) -> f64 {
        self.pcr_steps.iter().copied().fold(f64::MAX, f64::min)
    }
}

pub fn analyze(data: &[u8]) -> Report {
    let mut r = Report::default();
    let mut last_cc: HashMap<u16, u8> = HashMap::new();
    let mut last_pcr: Option<u64> = None;
    let mut last_pts: HashMap<u16, u64> = HashMap::new();
    for p in data.chunks_exact(PACKET) {
        if p[0] != SYNC {
            r.sync_errors += 1;
            continue;
        }
        r.packets += 1;
        let id = pid(p);
        if id == NULL_PID {
            continue;
        }
        if has_payload(p) {
            if let Some(prev) = last_cc.insert(id, cc(p))
                && (prev + 1) & 0xF != cc(p)
            {
                r.cc_errors += 1;
            }
        } else if let Some(prev) = last_cc.get(&id)
            && *prev != cc(p)
        {
            r.cc_errors += 1;
        }
        if let Some(v) = pcr(p) {
            if let Some(prev) = last_pcr {
                let d = wrap_diff(prev, v, WRAP_90K * 300) as f64 / 27e6;
                r.pcr_steps.push(d);
                r.pcr_span += d;
            }
            last_pcr = Some(v);
        }
        if let Some(v) = pts(p)
            && let Some(prev) = last_pts.insert(id, v)
        {
            r.pts_steps
                .entry(id)
                .or_default()
                .push(wrap_diff(prev, v, WRAP_90K) as f64 / 90e3);
        }
    }
    r.pids = last_cc.keys().copied().collect();
    r.pids.sort_unstable();
    r
}

/// CRC-32/MPEG-2, the PSI section checksum.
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pcr_and_pts_round_trip_and_wrap() {
        let mut p = [0xFFu8; PACKET];
        p[0] = SYNC;
        p[1] = 0x41;
        p[2] = 0x00;
        p[3] = 0x30;
        p[4] = 7;
        p[5] = 0x10;
        set_pcr(&mut p, 123_456_789_012);
        assert_eq!(pcr(&p), Some(123_456_789_012));
        p[12..21].copy_from_slice(&[0, 0, 1, 0xE0, 0, 0, 0x80, 0xC0, 10]);
        p[21] = 0x31;
        p[26] = 0x11;
        write_ts(&mut p[21..26], WRAP_90K - 10);
        write_ts(&mut p[26..31], 77);
        assert_eq!(p[21] >> 4, 3, "the marker nibble survives");
        shift_timestamps(&mut p, 25, None);
        assert_eq!(pts(&p), Some(15), "PTS wraps at 2^33");
        assert_eq!(read_ts(&p[26..31]), 102);
        assert_eq!(pcr(&p), Some(123_456_789_012 + 25 * 300));
        assert_eq!(wrap_diff(WRAP_90K - 10, 15, WRAP_90K), 25);
        assert_eq!(wrap_diff(15, WRAP_90K - 10, WRAP_90K), -25);
    }
}
