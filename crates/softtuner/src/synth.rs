//! A tiny synthetic transport stream built in memory, so tests (here and in
//! other crates) need no ffmpeg and no media file. It is a valid mux (PAT, PMT,
//! PCR, PES timestamps, continuity counters, constant bitrate) around payload
//! that is not decodable video: each video frame carries a marker and its
//! frame number instead of a picture.

use crate::ts::{self, PACKET, SYNC};

pub const PMT_PID: u16 = 0x1000;
pub const VIDEO_PID: u16 = 0x100;
pub const AUDIO_PID: u16 = 0x101;
const MARKER: &[u8] = b"SOFTTUNER-FRAME";
/// One AC-3 frame at 48 kHz.
const AUDIO_FRAME_90K: u64 = 2880;
/// How far presentation trails the mux clock.
const DELAY_90K: u64 = 27_000;

#[derive(Debug, Clone)]
pub struct Spec {
    pub frames: u32,
    /// Frame duration in 90 kHz ticks (3003 = 29.97 fps).
    pub frame_90k: u64,
    /// Mux rate, bits per second.
    pub bitrate: u64,
    /// PCR of the first packet, 27 MHz ticks.
    pub first_pcr: u64,
}

impl Default for Spec {
    fn default() -> Self {
        Spec {
            frames: 30,
            frame_90k: 3003,
            bitrate: 1_000_000,
            first_pcr: 10 * 27_000_000,
        }
    }
}

impl Spec {
    pub fn duration_90k(&self) -> u64 {
        u64::from(self.frames) * self.frame_90k
    }
    pub fn duration_secs(&self) -> f64 {
        self.duration_90k() as f64 / 90e3
    }
}

fn header(pid: u16, pusi: bool, cc: &mut u8, adaptation: bool) -> [u8; 4] {
    let h = [
        SYNC,
        (u8::from(pusi) << 6) | (pid >> 8) as u8,
        pid as u8,
        (if adaptation { 0x30 } else { 0x10 }) | *cc,
    ];
    *cc = (*cc + 1) & 0xF;
    h
}

fn psi(pid: u16, cc: &mut u8, mut section: Vec<u8>) -> [u8; PACKET] {
    let crc = ts::crc32_mpeg(&section);
    section.extend_from_slice(&crc.to_be_bytes());
    let mut p = [0xFFu8; PACKET];
    p[..4].copy_from_slice(&header(pid, true, cc, false));
    p[4] = 0;
    p[5..5 + section.len()].copy_from_slice(&section);
    p
}

fn pat(cc: &mut u8) -> [u8; PACKET] {
    let mut s = vec![0x00, 0xB0, 13, 0x00, 0x01, 0xC1, 0x00, 0x00, 0x00, 0x01];
    s.extend_from_slice(&(0xE000 | PMT_PID).to_be_bytes());
    psi(0, cc, s)
}

fn pmt(cc: &mut u8) -> [u8; PACKET] {
    let mut s = vec![0x02, 0xB0, 23, 0x00, 0x01, 0xC1, 0x00, 0x00];
    s.extend_from_slice(&(0xE000 | VIDEO_PID).to_be_bytes());
    s.extend_from_slice(&[0xF0, 0x00]);
    for (kind, pid) in [(0x02u8, VIDEO_PID), (0x81, AUDIO_PID)] {
        s.push(kind);
        s.extend_from_slice(&(0xE000 | pid).to_be_bytes());
        s.extend_from_slice(&[0xF0, 0x00]);
    }
    psi(PMT_PID, cc, s)
}

fn stamp(prefix: u8, v: u64) -> [u8; 5] {
    let mut b = [prefix << 4, 0, 0, 0, 0];
    ts::write_ts(&mut b, v);
    b
}

/// The frame number a video packet from [`build`] starts, if it starts one.
pub fn frame_index(packet: &[u8]) -> Option<u32> {
    if ts::pid(packet) != VIDEO_PID || !ts::pusi(packet) {
        return None;
    }
    let o = ts::payload_offset(packet)? + 19;
    let rest = packet.get(o..o + MARKER.len() + 4)?;
    (rest[..MARKER.len()] == *MARKER)
        .then(|| u32::from_be_bytes(rest[MARKER.len()..].try_into().unwrap()))
}

/// Frame numbers of every frame start in `data`, in arrival order.
pub fn frame_indices(data: &[u8]) -> Vec<u32> {
    data.chunks_exact(PACKET).filter_map(frame_index).collect()
}

pub fn build(spec: &Spec) -> Vec<u8> {
    let slot_27m = |i: u64| i * (PACKET as u64) * 8 * 27_000_000 / spec.bitrate;
    let total_27m = spec.duration_90k() * 300;
    let slots = (0..).take_while(|i| slot_27m(*i) < total_27m).count() as u64;
    let frame_27m = spec.frame_90k * 300;
    // Video takes about 60% of the mux.
    let per_frame = (slots * 6 / 10 / u64::from(spec.frames)).max(1);
    let audio_frames = spec.duration_90k() / AUDIO_FRAME_90K;
    let first_pts = spec.first_pcr / 300 + DELAY_90K;

    let (mut cc_pat, mut cc_pmt, mut cc_v, mut cc_a, mut cc_null) = (0u8, 0u8, 0u8, 0u8, 0u8);
    let (mut next_psi, mut vframe, mut vleft, mut aframe, mut aleft) =
        (0u64, 0u64, 0u64, 0u64, 0u64);
    let mut pending_pmt = false;
    let mut out = Vec::with_capacity(slots as usize * PACKET);
    for i in 0..slots {
        let t = slot_27m(i);
        let mut p = [0xFFu8; PACKET];
        if pending_pmt {
            pending_pmt = false;
            p = pmt(&mut cc_pmt);
        } else if t >= next_psi {
            next_psi += 2_700_000;
            pending_pmt = true;
            p = pat(&mut cc_pat);
        } else if vleft > 0 || (vframe < u64::from(spec.frames) && t >= vframe * frame_27m) {
            if vleft == 0 {
                vleft = per_frame;
                p[..4].copy_from_slice(&header(VIDEO_PID, true, &mut cc_v, true));
                p[4] = 7;
                p[5] = 0x10;
                ts::set_pcr(&mut p, spec.first_pcr + t);
                let at = first_pts + vframe * spec.frame_90k;
                p[12..21].copy_from_slice(&[0, 0, 1, 0xE0, 0, 0, 0x80, 0xC0, 10]);
                p[21..26].copy_from_slice(&stamp(3, at));
                p[26..31].copy_from_slice(&stamp(1, at));
                p[31..31 + MARKER.len()].copy_from_slice(MARKER);
                p[46..50].copy_from_slice(&(vframe as u32).to_be_bytes());
                p[50..].fill(vframe as u8);
                vframe += 1;
            } else {
                p[..4].copy_from_slice(&header(VIDEO_PID, false, &mut cc_v, false));
                p[4..].fill((vframe - 1) as u8);
            }
            vleft -= 1;
        } else if aleft > 0 || (aframe < audio_frames && t >= aframe * AUDIO_FRAME_90K * 300) {
            if aleft == 0 {
                aleft = 2;
                p[..4].copy_from_slice(&header(AUDIO_PID, true, &mut cc_a, false));
                p[4..13].copy_from_slice(&[0, 0, 1, 0xBD, 0, 0, 0x80, 0x80, 5]);
                p[13..18].copy_from_slice(&stamp(2, first_pts + aframe * AUDIO_FRAME_90K));
                p[18..].fill(0xA5);
                aframe += 1;
            } else {
                p[..4].copy_from_slice(&header(AUDIO_PID, false, &mut cc_a, false));
                p[4..].fill(0xA5);
            }
            aleft -= 1;
        } else {
            p[..4].copy_from_slice(&header(ts::NULL_PID, false, &mut cc_null, false));
        }
        out.extend_from_slice(&p);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_synthetic_stream_is_a_clean_mux() {
        let spec = Spec::default();
        let data = build(&spec);
        let r = ts::analyze(&data);
        assert_eq!((r.sync_errors, r.cc_errors), (0, 0));
        assert_eq!(r.pids, [0, VIDEO_PID, AUDIO_PID, PMT_PID]);
        assert_eq!(frame_indices(&data), (0..30).collect::<Vec<_>>());
        assert!(
            r.pts_steps[&VIDEO_PID]
                .iter()
                .all(|d| (d - 3003.0 / 90e3).abs() < 1e-9)
        );
        assert!((r.pcr_span - spec.duration_secs()).abs() < 0.05);
        let bits = data.len() as f64 * 8.0;
        assert!((bits / spec.duration_secs() - 1e6).abs() < 2e4);
    }
}
