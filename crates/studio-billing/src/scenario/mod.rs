//! Seeded, deterministic scenarios for checking the engine: a generator, a
//! driver that plays a scenario through the engine and the simulated
//! provider, and a JSON dump that the independent oracle
//! (`oracle/oracle.py`) recomputes from scratch.
//!
//! Everything here is made-up data whose only purpose is to find bugs.

mod check;
mod generate;
mod run;

pub use check::{CheckReport, check, dump, oracle_script, run_oracle};
pub use generate::{GenParams, generate};
pub use run::{RunOptions, RunOutput, RunStats, account_results, run, tenant_results};

use crate::model::{DunningPolicy, PlatformFee};
use crate::money::Currency;
use crate::sim::{SimCard, SimConfig};
use crate::time::Timestamp;
use serde::{Deserialize, Serialize};

/// A tiny deterministic PRNG (SplitMix64), so scenarios do not depend on any
/// external crate's stream.
#[derive(Clone, Debug)]
pub struct Rng(pub u64);

impl Rng {
    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    /// Uniform in `lo..hi` (`hi` exclusive). `lo` if the range is empty.
    pub fn range(&mut self, lo: i64, hi: i64) -> i64 {
        if hi <= lo {
            return lo;
        }
        lo + (self.next_u64() % (hi - lo) as u64) as i64
    }
    /// True with probability `percent`/100.
    pub fn chance(&mut self, percent: u64) -> bool {
        self.next_u64() % 100 < percent
    }
    pub fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[self.range(0, items.len() as i64) as usize]
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScPrice {
    pub effective_at: Timestamp,
    pub amount: i64,
    pub applies_to_existing: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScPlan {
    /// "month" or "year".
    pub interval: String,
    pub trial_days: u32,
    /// `None` = every video; otherwise the video numbers included.
    pub access: Option<Vec<u64>>,
    pub prices: Vec<ScPrice>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScProduct {
    /// Rental length in seconds; `None` = one-off purchase.
    pub rental_secs: Option<i64>,
    pub video: u64,
    pub prices: Vec<ScPrice>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScCoupon {
    /// Percent off in basis points, or
    pub percent_bps: Option<i64>,
    /// a fixed amount off.
    pub amount_off: Option<i64>,
    /// "once", "repeating" or "forever".
    pub duration: String,
    pub months: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScTenant {
    pub currency: Currency,
    pub created_at: Timestamp,
    pub platform_fee: PlatformFee,
    pub dunning: DunningPolicy,
    pub videos: u64,
    pub plans: Vec<ScPlan>,
    pub products: Vec<ScProduct>,
    pub coupons: Vec<ScCoupon>,
}

/// One thing an account does. Indices are local to the account's tenant.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Action {
    SetCard {
        card: SimCard,
    },
    Subscribe {
        plan: usize,
        trial_days: Option<u32>,
        coupon: Option<usize>,
    },
    Import {
        plan: usize,
        next_renewal_at: Timestamp,
        anchor_day: Option<u32>,
    },
    /// Import the same subscription again with other terms. Only has an
    /// effect before its first charge here.
    Reimport {
        plan: usize,
        next_renewal_at: Timestamp,
        anchor_day: Option<u32>,
    },
    ChangePlan {
        plan: usize,
    },
    Cancel {
        immediate: bool,
    },
    Pause,
    Resume,
    ApplyCoupon {
        coupon: usize,
    },
    /// Try to pay the open invoice of the latest subscription, if any.
    PayInvoice,
    Buy {
        product: usize,
    },
    /// Refund `bps`/10000 of the member's latest charge (at least one minor
    /// unit, at most what is left on it).
    Refund {
        bps: i64,
    },
    /// The cardholder disputes the member's latest charge; it closes after
    /// `close_after_secs` (never, if `None`).
    Dispute {
        close_after_secs: Option<i64>,
        won: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScOp {
    pub at: Timestamp,
    pub action: Action,
    /// Replay the same command with the same idempotency key this many
    /// seconds later (0 = straight away). Must change nothing.
    pub replay_after: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScProbe {
    pub video: u64,
    pub at: Timestamp,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScAccount {
    pub tenant: usize,
    /// Strictly increasing in time.
    pub ops: Vec<ScOp>,
    /// `can_watch` questions, answered once the run is over.
    pub probes: Vec<ScProbe>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Scenario {
    pub seed: u64,
    pub start: Timestamp,
    pub end: Timestamp,
    pub sim: SimConfig,
    pub tenants: Vec<ScTenant>,
    pub accounts: Vec<ScAccount>,
}

// ---------------------------------------------------------------------------
// What the engine produced, in the shape the oracle compares.
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutInvoice {
    /// Ordinal of the subscription within the account.
    pub sub: usize,
    pub reason: String,
    pub created_at: Timestamp,
    pub period: Option<(Timestamp, Timestamp)>,
    pub total: i64,
    pub credit_applied: i64,
    pub amount_due: i64,
    pub status: String,
    pub paid_at: Option<Timestamp>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutCharge {
    pub at: Timestamp,
    pub amount: i64,
    pub processor_fee: i64,
    pub platform_fee: i64,
    pub platform_fee_refunded: i64,
    pub refunded: i64,
    /// "none", "open", "won" or "lost".
    pub dispute: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutSub {
    pub status: String,
    pub plan: usize,
    pub ended_at: Option<Timestamp>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutAccount {
    pub invoices: Vec<OutInvoice>,
    pub charges: Vec<OutCharge>,
    pub subs: Vec<OutSub>,
    pub credit_balance: i64,
    pub probes: Vec<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutTenant {
    /// Signed (debit-positive) balance of every ledger account.
    pub balances: std::collections::BTreeMap<String, i64>,
    pub payouts: Vec<(Timestamp, i64)>,
    pub transactions: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Results {
    pub accounts: Vec<OutAccount>,
    pub tenants: Vec<OutTenant>,
}
