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
    /// Packets past the loop duration, left out so the PCR never steps back at the seam.
    pub dropped_tail_packets: usize,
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

fn find_sync(head: &[u8]) -> Option<usize> {
    (0..PACKET.min(head.len())).find(|&o| {
        let hits = (0..5).filter(|n| head.get(o + n * PACKET) == Some(&SYNC)).count();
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
                    if let Some(s) = section(p)
                        && s.len() >= 12
                        && s[0] == 0
                    {
                        let end = (3 + (usize::from(s[1] & 0xF) << 8 | usize::from(s[2])))
                            .saturating_sub(4)
                            .min(s.len());
                        pmt_pid = s
                            .get(8..end)
                            .unwrap_or(&[])
                            .chunks_exact(4)
                            .find(|e| e[0] != 0 || e[1] != 0)
                            .map(|e| u16::from(e[2] & 0x1F) << 8 | u16::from(e[3]));
                    }
                } else if Some(id) == pmt_pid && pcr_pid.is_none() && ts::pusi(p) {
                    if let Some(s) = section(p)
                        && s.len() >= 12
                        && s[0] == 2
                    {
                        pcr_pid = Some(u16::from(s[8] & 0x1F) << 8 | u16::from(s[9]));
                        let end = (3 + (usize::from(s[1] & 0xF) << 8 | usize::from(s[2])))
                            .saturating_sub(4)
                            .min(s.len());
                        let mut o = 12 + (usize::from(s[10] & 0xF) << 8 | usize::from(s[11]));
                        while o + 5 <= end {
                            let es = u16::from(s[o + 1] & 0x1F) << 8 | u16::from(s[o + 2]);
                            if video_pid.is_none() && VIDEO_TYPES.contains(&s[o]) {
                                video_pid = Some(es);
                            }
                            o += 5 + (usize::from(s[o + 3] & 0xF) << 8 | usize::from(s[o + 4]));
                        }
                    }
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
            return Err(format!("{}: fewer than two PCRs, cannot pace it", path.display()));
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
        let pts_pid = video_pid.filter(|p| ptss.contains_key(p)).or_else(|| {
            ptss.contains_key(&pcr_pid).then_some(pcr_pid)
        });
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
            (d.abs_diff(mux_27m / 300) < 90_000 && discontinuities == 0).then_some(d)
        });
        let (d90, duration_from) = match from_frames {
            Some(d) => (d, "video_pts"),
            None => ((mux_27m / 300).max(1), "pcr"),
        };
        let d27 = d90 * 300;

        let mut times: Vec<u64> = raw[..total].iter().map(|t| (*t - t0) as u64).collect();
        for i in 1..times.len() {
            times[i] = times[i].max(times[i - 1]);
        }
        let kept = times.partition_point(|t| *t < d27);
        times.truncate(kept);
        pids.truncate(kept);
        if kept == 0 {
            return Err(format!("{}: no packets inside one loop", path.display()));
        }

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
            dropped_tail_packets: total - kept,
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
