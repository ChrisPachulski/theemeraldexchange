//! Self-check: a seeded generator of broken exports with known truth, and a
//! scorer that compares the mover's plan against that truth.
//!
//! The generator first invents a customer (videos, collections, products,
//! members, subscriptions with exact instants), renders a clean export in
//! the shape described in `docs/vimeo-ott-export-shape.md`, then damages it.
//! Every damage either keeps the truth recoverable or records in the truth
//! that the affected thing must be flagged rather than guessed.

pub mod generate;
pub mod score;

pub use generate::{GenConfig, Generated, generate};
pub use score::{Cat, Score, score};

/// Small deterministic generator (SplitMix64). Not for cryptography.
#[derive(Debug, Clone)]
pub struct Rng(pub u64);

impl Rng {
    /// Next 64 random bits.
    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform in `0..n` (`n > 0`).
    pub fn below(&mut self, n: u64) -> u64 {
        if n == 0 { 0 } else { self.next_u64() % n }
    }

    /// Uniform in `lo..=hi`.
    pub fn range(&mut self, lo: i64, hi: i64) -> i64 {
        lo + self.below((hi - lo + 1) as u64) as i64
    }

    /// True with probability `pct` percent.
    pub fn chance(&mut self, pct: u64) -> bool {
        self.below(100) < pct
    }

    /// Pick one element.
    pub fn pick<'a, T>(&mut self, xs: &'a [T]) -> &'a T {
        &xs[self.below(xs.len() as u64) as usize]
    }

    /// Shuffle in place.
    pub fn shuffle<T>(&mut self, xs: &mut [T]) {
        for i in (1..xs.len()).rev() {
            let j = self.below(i as u64 + 1) as usize;
            xs.swap(i, j);
        }
    }
}

/// What the mover is expected to do with one thing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Expect {
    /// The plan must hold exactly the true value, unflagged.
    Exact,
    /// The truth is not recoverable from the export: the plan must flag it
    /// (or leave it out with a report entry). A value is a silent guess.
    MustFlag,
    /// Recovery is possible in some cases only: exact or flagged are both
    /// acceptable, a wrong unflagged value is not.
    Either,
}

/// True video.
#[derive(Debug, Clone)]
pub struct TVideo {
    /// Source id.
    pub id: u64,
    /// Title.
    pub title: Option<String>,
    /// Description.
    pub description: Option<String>,
    /// Seconds.
    pub duration: Option<u64>,
    /// Free to watch.
    pub free: bool,
    /// Best file address.
    pub source_url: Option<String>,
    /// Expectation.
    pub expect: Expect,
}

/// True collection.
#[derive(Debug, Clone)]
pub struct TCollection {
    /// Source id.
    pub id: u64,
    /// Items in order: (is_video, source id).
    pub items: Vec<(bool, u64)>,
    /// Expectation.
    pub expect: Expect,
}

/// True price of a product for an interval.
#[derive(Debug, Clone)]
pub struct TPrice {
    /// Product source id.
    pub product: u64,
    /// `month` or `year`.
    pub interval: &'static str,
    /// Minor units.
    pub cents: i64,
    /// Currency.
    pub currency: &'static str,
    /// Expectation.
    pub expect: Expect,
}

/// True member.
#[derive(Debug, Clone)]
pub struct TMember {
    /// Normalised email.
    pub email: String,
    /// First name.
    pub first: String,
    /// Last name.
    pub last: String,
    /// Marketing consent the plan should show.
    pub opt_in: bool,
    /// Expectation.
    pub expect: Expect,
}

/// True subscription, purchase or rental.
#[derive(Debug, Clone)]
pub struct TSub {
    /// Member email.
    pub email: String,
    /// Product source id.
    pub product: u64,
    /// `subscription`, `purchase` or `rental`.
    pub kind: &'static str,
    /// Plan status expected.
    pub status: &'static str,
    /// `month`, `year` or `none`.
    pub interval: &'static str,
    /// End of the paid period / rental (UTC seconds).
    pub date: Option<i64>,
    /// Billing platform expected.
    pub billing: &'static str,
    /// Provider customer id expected.
    pub provider: Option<String>,
    /// Coupon expected.
    pub coupon: Option<String>,
    /// Expectation.
    pub expect: Expect,
}

/// Everything true about a generated customer.
#[derive(Debug, Clone, Default)]
pub struct Truth {
    /// Videos.
    pub videos: Vec<TVideo>,
    /// Collections.
    pub collections: Vec<TCollection>,
    /// Prices.
    pub prices: Vec<TPrice>,
    /// Members.
    pub members: Vec<TMember>,
    /// Subscriptions and purchases.
    pub subs: Vec<TSub>,
    /// Whether the catalogue export is known to be incomplete.
    pub incomplete: bool,
}
