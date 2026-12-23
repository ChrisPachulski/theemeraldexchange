//! A whole frequency on one connection (`/auto/ch<Hz>`): the replays of every
//! channel on it, interleaved by when they are due, with their PIDs moved apart
//! and the tables of the whole written new (PAT, one PMT per programme, and the
//! virtual channel table that says which programme is which channel).

use std::collections::HashMap;

use crate::config::Channel;
use crate::fault::Kind;
use crate::replay::{Replay, Step};
use crate::ts::{self, PACKET};

const PSIP_PID: u16 = 0x1FFB;
/// Tables go out this often, 27 MHz ticks.
const TABLES_EVERY: u64 = 2_700_000;

struct Part {
    programme: u16,
    replay: Replay,
    next: Option<Step>,
    pmt_pid: Option<u16>,
    /// PID in the file -> PID here.
    pids: HashMap<u16, u16>,
}

impl Part {
    /// Each programme has the 31 PIDs from here on.
    fn pid(&mut self, old: u16) -> u16 {
        let next = self.programme * 0x20 + 0x20 + self.pids.len() as u16;
        *self.pids.entry(old).or_insert(next)
    }

    /// Move one packet to its new PID. None: not carried over.
    fn carry(&mut self, p: &mut [u8]) -> Option<()> {
        let old = ts::pid(p);
        if old == 0 {
            // The file's only programme.
            let s = p.get(5 + usize::from(p[4])..)?;
            self.pmt_pid = Some(u16::from(s.get(10)? & 0x1F) << 8 | u16::from(*s.get(11)?));
            return None;
        }
        // Service information and the file's own PSIP are written new.
        if !(0x20..0x1D00).contains(&old) {
            return None;
        }
        if self.pmt_pid == Some(old) {
            self.pmt(p)?;
        }
        let new = self.pid(old);
        p[1] = p[1] & 0xE0 | (new >> 8) as u8;
        p[2] = new as u8;
        Some(())
    }

    /// Rewrite a PMT, which has to fit one packet.
    fn pmt(&mut self, p: &mut [u8]) -> Option<()> {
        if !ts::pusi(p) {
            return None;
        }
        let body = ts::payload_offset(p)?;
        let at = body + 1 + usize::from(p[body]);
        let len = |p: &[u8], i: usize| usize::from(p[i] & 0x0F) << 8 | usize::from(p[i + 1]);
        let end = at + 3 + len(p, at + 1);
        if end > PACKET {
            return None;
        }
        p[at + 3..at + 5].copy_from_slice(&self.programme.to_be_bytes());
        let mut move_pid = |p: &mut [u8], i: usize| {
            let new = self.pid(u16::from(p[i] & 0x1F) << 8 | u16::from(p[i + 1]));
            p[i] = 0xE0 | (new >> 8) as u8;
            p[i + 1] = new as u8;
        };
        move_pid(p, at + 8);
        let mut i = at + 12 + len(p, at + 10);
        while i + 5 <= end - 4 {
            move_pid(p, i + 1);
            i += 5 + len(p, i + 3);
        }
        let crc = ts::crc32_mpeg(&p[at..end - 4]);
        p[end - 4..end].copy_from_slice(&crc.to_be_bytes());
        Some(())
    }
}

#[derive(Clone, Copy)]
struct Listed {
    programme: u16,
    major: u16,
    minor: u16,
    protected: bool,
}

impl Listed {
    /// The PMT of a protected entry: the last PID of its programme's range.
    fn protected_pmt(&self) -> u16 {
        self.programme * 0x20 + 0x3F
    }
}

pub struct Whole {
    parts: Vec<Part>,
    listed: Vec<Listed>,
    lock: Option<(std::time::Duration, bool)>,
    tables_at: Option<u64>,
    cc: HashMap<u16, u8>,
}

impl Whole {
    /// `on_it`: the channels, with a replay each unless they are protected.
    pub fn new(on_it: Vec<(&Channel, Option<Replay>)>) -> Whole {
        let mut listed = Vec::new();
        let mut parts = Vec::new();
        let mut lock = None;
        for (c, replay) in on_it {
            let programme = c.program.unwrap_or(1);
            let (major, minor) = c.guide_number.split_once('.').unwrap_or(("0", "0"));
            let n = |s: &str| s.parse().unwrap_or(0);
            listed.push(Listed {
                programme,
                major: n(major),
                minor: n(minor),
                protected: c.drm,
            });
            // Nothing of a protected programme but its tables.
            if let Some(replay) = replay.filter(|_| !c.drm) {
                lock = lock.max(replay.lock_delay());
                parts.push(Part {
                    programme,
                    replay,
                    next: None,
                    pmt_pid: None,
                    pids: HashMap::new(),
                });
            }
        }
        Whole {
            parts,
            listed,
            lock,
            tables_at: None,
            cc: HashMap::new(),
        }
    }

    pub fn lock_delay(&self) -> Option<(std::time::Duration, bool)> {
        self.lock
    }

    pub fn skip_to(&mut self, rel: u64) {
        for p in &mut self.parts {
            p.replay.skip_to(rel);
            p.next = None;
        }
    }

    pub fn next_step(&mut self) -> std::io::Result<Step> {
        if let Some((delay, _)) = self.lock.take() {
            let until = delay.as_millis() as u64 * 27_000;
            for p in &mut self.parts {
                if p.replay.lock_delay().is_some() {
                    p.replay.next_step()?;
                }
            }
            self.skip_to(until);
            return Ok(Step::Silence {
                from: 0,
                until,
                fault: Kind::SlowLock,
            });
        }
        for p in &mut self.parts {
            while p.next.is_none() {
                // A channel that stalls leaves the others alone.
                let step = p.replay.next_step()?;
                if matches!(step, Step::Send { .. }) {
                    p.next = Some(step);
                }
            }
        }
        let due = |p: &Part| match &p.next {
            Some(Step::Send { at, .. }) => *at,
            _ => u64::MAX,
        };
        let part = self.parts.iter_mut().min_by_key(|p| due(p));
        let Some((
            part,
            Step::Send {
                at,
                data,
                dropped,
                degraded,
                clock_offset,
                ..
            },
        )) = part.and_then(|p| {
            let step = p.next.take()?;
            Some((p, step))
        })
        else {
            return Err(std::io::Error::other("nothing on this frequency"));
        };
        let mut out = Vec::with_capacity(data.len());
        for p in data.chunks_exact(PACKET) {
            let mut p = p.to_vec();
            if part.carry(&mut p).is_some() {
                out.extend(p);
            }
        }
        // Never a table with only some of the programmes in it.
        let known = self.parts.iter().all(|p| p.pmt_pid.is_some());
        if known && self.tables_at.is_none_or(|t| at >= t) {
            self.tables_at = Some(at + TABLES_EVERY);
            let mut tables = self.tables();
            tables.append(&mut out);
            out = tables;
        }
        Ok(Step::Send {
            at,
            sent: (out.len() / PACKET) as u32,
            data: out,
            dropped,
            degraded,
            clock_offset,
        })
    }

    fn tables(&mut self) -> Vec<u8> {
        let mut pat = Vec::new();
        for l in &self.listed {
            let part = self.parts.iter_mut().find(|p| p.programme == l.programme);
            let pid = match part {
                Some(p) => match p.pmt_pid {
                    Some(old) => p.pid(old),
                    None => continue,
                },
                None => l.protected_pmt(),
            };
            pat.extend(l.programme.to_be_bytes());
            pat.extend((0xE000 | pid).to_be_bytes());
        }
        let listed = self.listed.clone();
        let mut vct = vec![0, listed.len() as u8];
        for l in &listed {
            let name = format!("{}.{}", l.major, l.minor);
            let units = name.encode_utf16().chain(std::iter::repeat(0)).take(7);
            vct.extend(units.flat_map(u16::to_be_bytes));
            vct.extend([
                0xF0 | (l.major >> 6) as u8,
                (l.major << 2) as u8 | (l.minor >> 8) as u8,
                l.minor as u8,
                4, // 8VSB
            ]);
            // Carrier frequency (0: see elsewhere) and transport stream id.
            vct.extend([0, 0, 0, 0, 0, 1]);
            vct.extend(l.programme.to_be_bytes());
            let flags: u16 = if l.protected { 0x2DC2 } else { 0x0DC2 };
            vct.extend(flags.to_be_bytes());
            vct.extend(l.programme.to_be_bytes()); // source_id
            vct.extend([0xFC, 0]);
        }
        vct.extend([0xFC, 0]);
        let mut out = self.section(0, [0, 0xB0], 1, &pat);
        for l in listed.iter().filter(|l| l.protected) {
            // One stream, with a conditional-access descriptor.
            let pid = l.protected_pmt() + 0x1000;
            let mut b = (0xE000 | pid).to_be_bytes().to_vec();
            b.extend([0xF0, 6, 0x09, 4, 0, 1, 0xE1, 0xFF, 0x02]);
            b.extend((0xE000 | pid).to_be_bytes());
            b.extend([0xF0, 0]);
            out.extend(self.section(l.protected_pmt(), [2, 0xB0], l.programme, &b));
        }
        out.extend(self.section(PSIP_PID, [0xC8, 0xF0], 1, &vct));
        out
    }

    /// A section with the long header, in as many packets as it needs.
    fn section(&mut self, pid: u16, [table, flags]: [u8; 2], id: u16, body: &[u8]) -> Vec<u8> {
        let len = 5 + body.len() + 4;
        let mut s = vec![table, flags | (len >> 8) as u8, len as u8];
        s.extend(id.to_be_bytes());
        s.extend([0xC1, 0, 0]);
        s.extend(body);
        s.extend(ts::crc32_mpeg(&s).to_be_bytes());
        s.insert(0, 0);
        let mut out = Vec::new();
        for (i, chunk) in s.chunks(184).enumerate() {
            let cc = self.cc.entry(pid).or_insert(0);
            let start = u8::from(i == 0) << 6;
            out.extend([ts::SYNC, start | (pid >> 8) as u8, pid as u8, 0x10 | *cc]);
            *cc = (*cc + 1) & 15;
            out.extend(chunk);
            out.resize(out.len().next_multiple_of(PACKET), 0xFF);
        }
        out
    }
}
