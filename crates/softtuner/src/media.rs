//! A recorded transport stream indexed for looped real-time replay: when each
//! packet is due (from the PCR), how long one loop lasts, and what each PID's
//! continuity counter does across the loop point. Packet bytes stay on disk.

use std::collections::HashMap;
use std::io::Read;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use crate::ts::{self, PACKET, SYNC, WRAP_90K};

#[derive(Debug, Clone, Copy)]
struct PidInfo {
    /// Counter of the PID's first payload packet in the file.
    first_cc: u8,
    /// Payload packets per loop.
    payloads: u32,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct MediaInfo {
    pub packets: usize,
    /// How much the mux clock was squeezed to fit the loop, milliseconds: a file
    /// whose last packets are muxed after its last frame's worth of time has
    /// its packet schedule (and PCR) compressed by this much, so that every
    /// packet is kept and the PCR still never steps back at the seam.
    pub retimed_ms: f64,
    pub duration_secs: f64,
    /// Mux time from the first packet to the end of the last, seconds.
    pub mux_secs: f64,
    pub bitrate: u64,
    pub pcr_pid: u16,
    pub video_pid: Option<u16>,
    /// "video_pts" (a whole number of frames) or "pcr".
    pub duration_from: &'static str,
    pub pcr_discontinuities: usize,
}

pub struct Media {
    pub path: PathBuf,
    file: std::fs::File,
    /// File offset of the first packet.
    base: u64,
    /// Due time of each packet, 27 MHz ticks from the loop start; ascending, all below the loop duration.
    times: Vec<u64>,
    /// The PCR the first packet would carry, 27 MHz ticks.
    pcr_base: u64,
    pcr_pid: u16,
    pids: Vec<u16>,
    /// Payload packets of the same PID before this one.
    ords: Vec<u32>,
    pid_info: HashMap<u16, PidInfo>,
    /// One loop, 90 kHz ticks.
    pub d90: u64,
    pub info: MediaInfo,
}

const VIDEO_TYPES: [u8; 5] = [0x01, 0x02, 0x1B, 0x24, 0x80];

fn section(p: &[u8]) -> Option<&[u8]> {
    let o = ts::payload_offset(p)?;
    let start = o + 1 + usize::from(*p.get(o)?);
    p.get(start..)
}

fn pid13(hi: u8, lo: u8) -> u16 {
    u16::from(hi & 0x1F) << 8 | u16::from(lo)
}

/// The section's entries: from `from` to just before its CRC.
fn entries(s: &[u8], from: usize) -> &[u8] {
    let end = (3 + (usize::from(s[1] & 0xF) << 8 | usize::from(s[2])))
        .saturating_sub(4)
        .min(s.len());
    s.get(from..end).unwrap_or(&[])
}

/// The PMT PID of the first program a PAT section lists.
fn pat_program(s: &[u8]) -> Option<u16> {
    if s.len() < 12 || s[0] != 0 {
        return None;
    }
    entries(s, 8)
        .chunks_exact(4)
        .find(|e| e[0] != 0 || e[1] != 0)
        .map(|e| pid13(e[2], e[3]))
}

/// The PCR PID and the first video PID a PMT section names.
fn pmt_streams(s: &[u8]) -> Option<(u16, Option<u16>)> {
    if s.len() < 12 || s[0] != 2 {
        return None;
    }
    let mut rest = entries(s, 12 + (usize::from(s[10] & 0xF) << 8 | usize::from(s[11])));
    let mut video = None;
    while rest.len() >= 5 {
        if video.is_none() && VIDEO_TYPES.contains(&rest[0]) {
            video = Some(pid13(rest[1], rest[2]));
        }
        let skip = 5 + (usize::from(rest[3] & 0xF) << 8 | usize::from(rest[4]));
        rest = rest.get(skip..).unwrap_or(&[]);
    }
    Some((pid13(s[8], s[9]), video))
}

fn find_sync(head: &[u8]) -> Option<usize> {
    (0..PACKET.min(head.len())).find(|&o| {
        let hits = (0..5)
            .filter(|n| head.get(o + n * PACKET) == Some(&SYNC))
            .count();
        hits == 5 || (hits > 0 && hits == (head.len() - o).div_ceil(PACKET))
    })
}

impl Media {
    pub fn open(path: &Path) -> Result<Media, String> {
        let err = |e: std::io::Error| format!("{}: {e}", path.display());
        let mut file = std::fs::File::open(path).map_err(err)?;
        let mut head = vec![0u8; PACKET * 6];
        let got = file.read(&mut head).map_err(err)?;
        let base = find_sync(&head[..got])
            .ok_or_else(|| format!("{}: not an MPEG transport stream", path.display()))?
            as u64;

        let mut pids: Vec<u16> = Vec::new();
        let mut payload: Vec<bool> = Vec::new();
        let mut first_cc: HashMap<u16, u8> = HashMap::new();
        let mut pcrs: HashMap<u16, Vec<(usize, u64)>> = HashMap::new();
        let mut ptss: HashMap<u16, Vec<u64>> = HashMap::new();
        let (mut pmt_pid, mut pcr_pid, mut video_pid) = (None::<u16>, None::<u16>, None::<u16>);
        let mut buf = vec![0u8; PACKET * 1024];
        let mut offset = base;
        loop {
            let n = read_full_at(&file, &mut buf, offset).map_err(err)?;
            for p in buf[..n].chunks_exact(PACKET) {
                if p[0] != SYNC {
                    return Err(format!(
                        "{}: lost packet sync at byte {}",
                        path.display(),
                        offset
                    ));
                }
                let id = ts::pid(p);
                let idx = pids.len();
                pids.push(id);
                payload.push(ts::has_payload(p));
                if ts::has_payload(p) {
                    first_cc.entry(id).or_insert(ts::cc(p));
                }
                if let Some(v) = ts::pcr(p) {
                    pcrs.entry(id).or_default().push((idx, v));
                }
                if let Some(v) = ts::pts(p) {
                    ptss.entry(id).or_default().push(v);
                }
                if id == 0 && pmt_pid.is_none() && ts::pusi(p) {
                    pmt_pid = section(p).and_then(pat_program);
                } else if Some(id) == pmt_pid
                    && pcr_pid.is_none()
                    && ts::pusi(p)
                    && let Some((clock, video)) = section(p).and_then(pmt_streams)
                {
                    pcr_pid = Some(clock);
                    video_pid = video;
                }
            }
            offset += (n - n % PACKET) as u64;
            if n < buf.len() {
                break;
            }
        }
        let total = pids.len();

        // The clock: the PMT's PCR PID, else whichever PID carries the most PCRs.
        let pcr_pid = pcr_pid
            .filter(|p| pcrs.get(p).is_some_and(|v| v.len() >= 2))
            .or_else(|| {
                pcrs.iter()
                    .filter(|(_, v)| v.len() >= 2)
                    .max_by_key(|(_, v)| v.len())
                    .map(|(p, _)| *p)
            })
            .ok_or_else(|| format!("{}: fewer than two PCRs, cannot pace it", path.display()))?;
        let points = &pcrs[&pcr_pid];

        // Unwrapped mux time at each PCR. A step that goes backwards or leaps is
        // bridged at the byte rate seen so far.
        let mut acc: Vec<(usize, i128)> = vec![(points[0].0, 0)];
        let mut discontinuities = 0;
        for w in points.windows(2) {
            let (pi, pt) = *acc.last().unwrap();
            let mut step = i128::from(ts::wrap_diff(w[0].1, w[1].1, WRAP_90K * 300));
            if step <= 0 || step > 10 * 27_000_000 {
                discontinuities += 1;
                let (i0, t0) = acc[0];
                step = if pi > i0 {
                    (pt - t0) * (w[1].0 - pi) as i128 / (pi - i0) as i128
                } else {
                    27_000
                };
            }
            if w[1].0 > pi {
                acc.push((w[1].0, pt + step.max(1)));
            }
        }
        if acc.len() < 2 {
            return Err(format!(
                "{}: fewer than two PCRs, cannot pace it",
                path.display()
            ));
        }
        let at = |i: usize, seg: usize| -> i128 {
            let (ia, ta) = acc[seg];
            let (ib, tb) = acc[seg + 1];
            ta + (tb - ta) * (i as i128 - ia as i128) / (ib - ia) as i128
        };
        let mut raw: Vec<i128> = Vec::with_capacity(total + 1);
        let mut seg = 0;
        for i in 0..=total {
            while seg + 2 < acc.len() && i >= acc[seg + 1].0 {
                seg += 1;
            }
            raw.push(at(i, seg));
        }
        let t0 = raw[0];
        let mux_27m = (raw[total] - t0) as u64;

        // One loop is a whole number of video frames when the file shows them,
        // so pictures stay evenly spaced across the seam.
        let pts_pid = video_pid
            .filter(|p| ptss.contains_key(p))
            .or_else(|| ptss.contains_key(&pcr_pid).then_some(pcr_pid));
        let from_frames = pts_pid.and_then(|p| {
            let first = ptss[&p][0];
            let mut rel: Vec<i64> = ptss[&p]
                .iter()
                .map(|v| ts::wrap_diff(first, *v, WRAP_90K))
                .collect();
            rel.sort_unstable();
            rel.dedup();
            let mut steps: HashMap<i64, usize> = HashMap::new();
            for w in rel.windows(2) {
                *steps.entry(w[1] - w[0]).or_default() += 1;
            }
            let frame = steps.into_iter().max_by_key(|(d, n)| (*n, -*d))?.0;
            let d = (rel.last()? - rel.first()? + frame) as u64;
            (d.abs_diff(mux_27m / 300) < 9_000 && discontinuities == 0).then_some(d)
        });
        let (d90, duration_from) = match from_frames {
            Some(d) => (d, "video_pts"),
            None => ((mux_27m / 300).max(1), "pcr"),
        };
        let d27 = d90 * 300;

        // A mux that runs past the loop is squeezed into it, never cut.
        let squeeze = mux_27m > d27;
        let mut times: Vec<u64> = raw[..total]
            .iter()
            .map(|t| {
                let t = (*t - t0) as u128;
                (if squeeze {
                    t * u128::from(d27) / u128::from(mux_27m)
                } else {
                    t
                }) as u64
            })
            .collect();
        for i in 1..times.len() {
            times[i] = times[i].max(times[i - 1]);
        }
        let kept = total;
        if kept == 0 {
            return Err(format!("{}: no packets", path.display()));
        }
        let wrap = i128::from(WRAP_90K * 300);
        let pcr_base = (i128::from(points[0].1) + t0).rem_euclid(wrap) as u64;

        let mut pid_info: HashMap<u16, PidInfo> = HashMap::new();
        let mut ords = Vec::with_capacity(kept);
        for i in 0..kept {
            let e = pid_info.entry(pids[i]).or_insert(PidInfo {
                first_cc: first_cc.get(&pids[i]).copied().unwrap_or(0),
                payloads: 0,
            });
            ords.push(e.payloads);
            if payload[i] {
                e.payloads += 1;
            }
        }
        let info = MediaInfo {
            packets: kept,
            retimed_ms: if squeeze {
                (mux_27m - d27) as f64 / 27e3
            } else {
                0.0
            },
            duration_secs: d90 as f64 / 90e3,
            mux_secs: mux_27m as f64 / 27e6,
            bitrate: (kept as u128 * PACKET as u128 * 8 * 90_000 / u128::from(d90)) as u64,
            pcr_pid,
            video_pid,
            duration_from,
            pcr_discontinuities: discontinuities,
        };
        Ok(Media {
            path: path.to_path_buf(),
            file,
            base,
            times,
            pcr_base,
            pcr_pid,
            pids,
            ords,
            pid_info,
            d90,
            info,
        })
    }

    pub fn len(&self) -> usize {
        self.times.len()
    }

    pub fn is_empty(&self) -> bool {
        self.times.is_empty()
    }

    /// One loop, 27 MHz ticks.
    pub fn d27(&self) -> u64 {
        self.d90 * 300
    }

    pub fn time(&self, i: usize) -> u64 {
        self.times[i]
    }

    /// First packet due at or after `ticks` into the loop (may be `len()`).
    pub fn index_at(&self, ticks: u64) -> usize {
        self.times.partition_point(|t| *t < ticks)
    }

    /// Read `count` packets starting at `i` into `out` (appended).
    pub fn read(&self, i: usize, count: usize, out: &mut Vec<u8>) -> std::io::Result<()> {
        let start = out.len();
        out.resize(start + count * PACKET, 0);
        self.file
            .read_exact_at(&mut out[start..], self.base + (i * PACKET) as u64)
    }

    /// The continuity counter packet `i` carries in loop `k`, continuing each
    /// PID's count from the loop before.
    pub fn cc(&self, k: u64, i: usize, has_payload: bool) -> u8 {
        let info = self.pid_info[&self.pids[i]];
        let n = u64::from(info.first_cc)
            + (k % 16) * u64::from(info.payloads % 16)
            + u64::from(self.ords[i])
            + if has_payload { 0 } else { 15 };
        (n % 16) as u8
    }

    /// The PCR packet `i` carries in the first loop, if it is a packet of the clock PID.
    pub fn pcr(&self, i: usize) -> Option<u64> {
        (self.pids[i] == self.pcr_pid).then(|| self.pcr_base + self.times[i])
    }

    pub fn pid(&self, i: usize) -> u16 {
        self.pids[i]
    }
}

fn read_full_at(file: &std::fs::File, buf: &mut [u8], mut offset: u64) -> std::io::Result<usize> {
    let mut got = 0;
    while got < buf.len() {
        match file.read_at(&mut buf[got..], offset)? {
            0 => break,
            n => {
                got += n;
                offset += n as u64;
            }
        }
    }
    Ok(got)
}
