//! The replay engine for one connection: which packets go out when, rewritten
//! so the loop is seamless, with the plan's stream faults applied. It never
//! sleeps or reads a clock; the server paces what it hands back, and tests
//! drive it directly.

use std::sync::Arc;

use crate::fault::{Clock, FaultPlan, Kind, Resume};
use crate::media::Media;
use crate::ts::{self, PACKET, WRAP_90K};

/// Packets per write: 1316 bytes, what fits one UDP datagram on the tuner side.
pub const CHUNK_PACKETS: usize = 7;
const TICKS: f64 = 27e6;

#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    /// Send `data` when the connection is `at` 27 MHz ticks old.
    Send {
        at: u64,
        data: Vec<u8>,
        sent: u32,
        dropped: u32,
        /// A packet_loss window is open.
        degraded: bool,
        /// Sum of the clock jumps in force, seconds.
        clock_offset: f64,
    },
    /// Send nothing between `from` and `until` (ticks since connect).
    Silence { from: u64, until: u64, fault: Kind },
}

/// A plan entry on this connection's own clock.
struct Timed {
    index: usize,
    kind: Kind,
    start: f64,
    end: f64,
    resume: Resume,
    seconds: f64,
}

pub struct Replay {
    media: Arc<Media>,
    plan: Arc<FaultPlan>,
    channel: usize,
    faults: Vec<Timed>,
    /// Broadcast time at connect, ticks.
    b0: u64,
    /// Added to every timestamp, 90 kHz ticks.
    base_90k: u64,
    k: u64,
    i: usize,
    /// How far the stream runs behind the broadcast after `continue` stalls, ticks.
    shift: u64,
    lock: Option<(u64, bool)>,
}

pub struct ReplayArgs<'a> {
    pub media: Arc<Media>,
    pub plan: Arc<FaultPlan>,
    /// Index of the channel in the channel list (keys the loss pattern).
    pub channel: usize,
    pub guide_number: &'a str,
    /// Seconds from tuner start to this connect.
    pub tuner_secs: f64,
    /// Broadcast time at connect, 27 MHz ticks: where in the loop the viewer joins.
    pub broadcast_ticks: u64,
    /// Added to every timestamp, seconds.
    pub timestamp_offset: f64,
}

impl Replay {
    pub fn new(a: ReplayArgs) -> Replay {
        let mut faults = Vec::new();
        let mut lock: Option<(u64, bool)> = None;
        for (index, f) in a.plan.faults.iter().enumerate() {
            if !f.applies_to(a.guide_number) {
                continue;
            }
            let origin = match f.clock {
                Clock::Tuner => a.tuner_secs,
                Clock::Stream => 0.0,
            };
            match f.kind {
                Kind::SlowLock => {
                    if f.clock == Clock::Stream || (a.tuner_secs >= f.at && a.tuner_secs < f.end())
                    {
                        let ms = f.delay_ms.unwrap_or(0);
                        if lock.is_none_or(|(d, _)| ms > d) {
                            lock = Some((ms, f.headers_first.unwrap_or(false)));
                        }
                    }
                }
                Kind::PacketLoss | Kind::Stall | Kind::ClockJump => faults.push(Timed {
                    index,
                    kind: f.kind,
                    start: f.at - origin,
                    end: f.end() - origin,
                    resume: f.resume.unwrap_or_default(),
                    seconds: f.seconds.unwrap_or(0.0),
                }),
                Kind::NetworkPull | Kind::HttpError | Kind::Die => {}
            }
        }
        let mut r = Replay {
            base_90k: (a.timestamp_offset.max(0.0) * 90e3) as u64 % WRAP_90K,
            media: a.media,
            plan: a.plan,
            channel: a.channel,
            faults,
            b0: a.broadcast_ticks,
            k: 0,
            i: 0,
            shift: 0,
            lock: lock.filter(|(ms, _)| *ms > 0),
        };
        r.seek(0);
        r
    }

    /// The slow-lock delay this connection starts with, and whether the
    /// response head goes out before it.
    pub fn lock_delay(&self) -> Option<(std::time::Duration, bool)> {
        self.lock
            .map(|(ms, head)| (std::time::Duration::from_millis(ms), head))
    }

    /// Move to what the broadcast shows when the connection is `rel` ticks old.
    fn seek(&mut self, rel: u64) {
        let b = self.b0 + rel.saturating_sub(self.shift);
        self.k = b / self.media.d27();
        self.i = self.media.index_at(b % self.media.d27());
    }

    /// Give up on everything due before the connection is `rel` ticks old
    /// (the client could not keep up; a tuner does not buffer for it).
    pub fn skip_to(&mut self, rel: u64) {
        self.seek(rel);
    }

    pub fn next_step(&mut self) -> std::io::Result<Step> {
        if let Some((ms, _)) = self.lock.take() {
            let until = ms * 27_000;
            self.seek(until);
            return Ok(Step::Silence {
                from: 0,
                until,
                fault: Kind::SlowLock,
            });
        }
        if self.i >= self.media.len() {
            self.i = 0;
            self.k += 1;
        }
        let at = (self.k * self.media.d27() + self.media.time(self.i)).saturating_sub(self.b0)
            + self.shift;
        let secs = at as f64 / TICKS;

        if let Some(f) = self
            .faults
            .iter()
            .find(|f| f.kind == Kind::Stall && secs >= f.start && secs < f.end)
        {
            // Strictly past the window, so the next step cannot land back inside it.
            let until = (f.end * TICKS).ceil() as u64 + 1;
            match f.resume {
                Resume::Skip => self.seek(until),
                Resume::Continue => self.shift += until - at,
            }
            return Ok(Step::Silence {
                from: at,
                until,
                fault: Kind::Stall,
            });
        }

        let clock_offset: f64 = self
            .faults
            .iter()
            .filter(|f| f.kind == Kind::ClockJump && secs >= f.start)
            .map(|f| f.seconds)
            .sum();
        let jump_90k = ((clock_offset * 90e3).round() as i64).rem_euclid(WRAP_90K as i64) as u64;
        let loop_90k =
            ((u128::from(self.k) * u128::from(self.media.d90)) % u128::from(WRAP_90K)) as u64;
        let offset = (self.base_90k + loop_90k + jump_90k) % WRAP_90K;
        let losses: Vec<usize> = self
            .faults
            .iter()
            .filter(|f| f.kind == Kind::PacketLoss && secs >= f.start && secs < f.end)
            .map(|f| f.index)
            .collect();

        let count = CHUNK_PACKETS.min(self.media.len() - self.i);
        let mut data = Vec::with_capacity(count * PACKET);
        self.media.read(self.i, count, &mut data)?;
        let mut kept = 0;
        for n in 0..count {
            let i = self.i + n;
            let seq = self.k * self.media.len() as u64 + i as u64;
            if losses
                .iter()
                .any(|f| self.plan.loses(*f, self.channel, seq))
            {
                continue;
            }
            data.copy_within(n * PACKET..(n + 1) * PACKET, kept * PACKET);
            let p = &mut data[kept * PACKET..(kept + 1) * PACKET];
            if self.media.pid(i) != ts::NULL_PID {
                let cc = self.media.cc(self.k, i, ts::has_payload(p));
                ts::set_cc(p, cc);
            }
            ts::shift_timestamps(p, offset, self.media.pcr(i));
            kept += 1;
        }
        data.truncate(kept * PACKET);
        self.i += count;
        Ok(Step::Send {
            at,
            data,
            sent: kept as u32,
            dropped: (count - kept) as u32,
            degraded: !losses.is_empty(),
            clock_offset,
        })
    }
}
