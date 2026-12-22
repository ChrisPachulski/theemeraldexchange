//! The fault plan: a seeded, scripted list of things that go wrong. The same
//! plan and seed always produce the same faults; nothing here reads a clock or
//! an OS random source.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    PacketLoss,
    SlowLock,
    ClockJump,
    Stall,
    NetworkPull,
    HttpError,
    Die,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::PacketLoss => "packet_loss",
            Kind::SlowLock => "slow_lock",
            Kind::ClockJump => "clock_jump",
            Kind::Stall => "stall",
            Kind::NetworkPull => "network_pull",
            Kind::HttpError => "http_error",
            Kind::Die => "die",
        }
    }
}

/// What `at` counts from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Clock {
    /// Seconds since the tuner started: the fault hits every viewer at the same moment.
    #[default]
    Tuner,
    /// Seconds since each stream connected: every viewer gets it at the same point of their session.
    Stream,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Resume {
    /// The broadcast went on without the viewer: what aired during the stall is gone.
    #[default]
    Skip,
    /// The sender paused: the stream resumes where it stopped, now late.
    Continue,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PullMode {
    /// New connections are accepted and then never answered.
    #[default]
    Timeout,
    /// New connections are reset at once.
    Reset,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Fault {
    #[serde(rename = "type")]
    pub kind: Kind,
    /// When it starts, seconds on `clock`.
    #[serde(default)]
    pub at: f64,
    #[serde(default)]
    pub clock: Clock,
    /// Guide number it applies to; absent means every channel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    /// How long it lasts, seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration: Option<f64>,
    /// packet_loss: share of packets lost, 0..=1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fraction: Option<f64>,
    /// packet_loss: packets lost in a row each time (default 1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub burst: Option<u32>,
    /// slow_lock: silence before the first byte.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delay_ms: Option<u64>,
    /// slow_lock: send the HTTP response head at once and delay only the stream.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers_first: Option<bool>,
    /// clock_jump: seconds added to every timestamp from `at` on; negative jumps back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seconds: Option<f64>,
    /// stall
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume: Option<Resume>,
    /// network_pull
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<PullMode>,
    /// http_error: the status returned (default 503).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    /// die (library only): come back on the same ports after this many seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restart_after: Option<f64>,
}

impl Fault {
    pub fn new(kind: Kind, at: f64) -> Fault {
        Fault {
            kind,
            at,
            clock: Clock::Tuner,
            channel: None,
            duration: None,
            fraction: None,
            burst: None,
            delay_ms: None,
            headers_first: None,
            seconds: None,
            resume: None,
            mode: None,
            status: None,
            restart_after: None,
        }
    }

    pub fn applies_to(&self, guide_number: &str) -> bool {
        self.channel.as_deref().is_none_or(|c| c == guide_number)
    }

    /// End of the window on the fault's own clock.
    pub fn end(&self) -> f64 {
        self.at + self.duration.unwrap_or(f64::INFINITY)
    }

    fn validate(&self, i: usize) -> Result<(), String> {
        let bad = |why: &str| Err(format!("fault {i} ({}): {why}", self.kind.as_str()));
        if !self.at.is_finite() || self.at < 0.0 {
            return bad("`at` must be zero or more seconds");
        }
        if self.duration.is_some_and(|d| !d.is_finite() || d <= 0.0) {
            return bad("`duration` must be more than zero seconds");
        }
        let whole_tuner = matches!(self.kind, Kind::NetworkPull | Kind::Die);
        if (whole_tuner || self.kind == Kind::HttpError) && self.clock != Clock::Tuner {
            return bad("runs on the tuner clock only");
        }
        if whole_tuner && self.channel.is_some() {
            return bad("hits the whole tuner; it takes no `channel`");
        }
        match self.kind {
            Kind::PacketLoss => {
                if !self.fraction.is_some_and(|f| f > 0.0 && f <= 1.0) {
                    return bad("needs `fraction` above 0 and at most 1");
                }
                if self.burst.is_some_and(|b| b == 0 || b > 10_000) {
                    return bad("`burst` must be 1..=10000 packets");
                }
            }
            Kind::SlowLock => {
                if self.delay_ms.is_none() {
                    return bad("needs `delay_ms`");
                }
                if self.clock == Clock::Stream && (self.at != 0.0 || self.duration.is_some()) {
                    return bad(
                        "on the stream clock it applies to every connect; drop `at` and `duration`",
                    );
                }
            }
            Kind::ClockJump => {
                if !self.seconds.is_some_and(|s| s.is_finite() && s != 0.0) {
                    return bad("needs non-zero `seconds`");
                }
            }
            Kind::Stall | Kind::NetworkPull | Kind::HttpError => {
                if self.duration.is_none() {
                    return bad("needs `duration`");
                }
            }
            Kind::Die => {
                if self.at <= 0.0 {
                    return bad("needs `at` above zero");
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FaultPlan {
    #[serde(default)]
    pub seed: u64,
    #[serde(default)]
    pub faults: Vec<Fault>,
}

impl FaultPlan {
    pub fn validate(&self) -> Result<(), String> {
        self.faults
            .iter()
            .enumerate()
            .try_for_each(|(i, f)| f.validate(i))
    }

    pub fn from_json(text: &str) -> Result<FaultPlan, String> {
        let plan: FaultPlan = serde_json::from_str(text).map_err(|e| format!("fault plan: {e}"))?;
        plan.validate()?;
        Ok(plan)
    }

    /// Whether loss fault `fault` takes broadcast packet `seq` of channel
    /// `channel` (its index in the channel list). A pure function of the seed.
    pub fn loses(&self, fault: usize, channel: usize, seq: u64) -> bool {
        let f = &self.faults[fault];
        let burst = u64::from(f.burst.unwrap_or(1));
        let start_chance = f.fraction.unwrap_or(0.0) / burst as f64;
        let key = self
            .seed
            .wrapping_mul(0x9E37_79B9_7F4A_7C15)
            .wrapping_add((fault as u64) << 32 | channel as u64);
        (seq.saturating_sub(burst - 1)..=seq).any(|s| unit(mix(key ^ mix(s))) < start_chance)
    }
}

/// splitmix64's output step.
fn mix(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn unit(v: u64) -> f64 {
    (v >> 11) as f64 / (1u64 << 53) as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn loss(fraction: f64, burst: u32) -> FaultPlan {
        let mut f = Fault::new(Kind::PacketLoss, 0.0);
        f.fraction = Some(fraction);
        f.burst = Some(burst);
        FaultPlan {
            seed: 7,
            faults: vec![f],
        }
    }

    #[test]
    fn loss_follows_the_seed_and_the_asked_share() {
        let plan = loss(0.05, 1);
        let picks = |p: &FaultPlan| {
            (0..20_000)
                .filter(|s| p.loses(0, 0, *s))
                .collect::<Vec<_>>()
        };
        let a = picks(&plan);
        assert_eq!(a, picks(&plan));
        assert!((800..1200).contains(&a.len()), "about 5%: {}", a.len());
        let other = FaultPlan { seed: 8, ..plan };
        assert_ne!(a, picks(&other));
    }

    #[test]
    fn bursts_lose_runs_of_packets() {
        let plan = loss(0.1, 20);
        let lost: Vec<bool> = (0..50_000).map(|s| plan.loses(0, 0, s)).collect();
        let share = lost.iter().filter(|l| **l).count() as f64 / lost.len() as f64;
        assert!((0.07..0.13).contains(&share), "{share}");
        let runs: Vec<usize> = lost
            .split(|l| !*l)
            .map(<[bool]>::len)
            .filter(|n| *n > 0)
            .collect();
        assert!(runs.iter().all(|n| *n >= 20), "every run is a whole burst");
    }

    #[test]
    fn plans_reject_typos_and_missing_fields() {
        assert!(FaultPlan::from_json(r#"{"faults":[{"type":"stall","at":1}]}"#).is_err());
        assert!(
            FaultPlan::from_json(r#"{"faults":[{"type":"stall","at":1,"duraton":2}]}"#).is_err()
        );
        assert!(
            FaultPlan::from_json(r#"{"faults":[{"type":"die","at":3,"channel":"5.1"}]}"#).is_err()
        );
        assert!(
            FaultPlan::from_json(
                r#"{"faults":[{"type":"network_pull","at":3,"duration":1,"clock":"stream"}]}"#
            )
            .is_err()
        );
        let ok = FaultPlan::from_json(
            r#"{"seed":3,"faults":[{"type":"packet_loss","at":2,"duration":4,"fraction":0.01,"channel":"5.1"}]}"#,
        )
        .unwrap();
        assert_eq!((ok.seed, ok.faults[0].kind), (3, Kind::PacketLoss));
    }
}
