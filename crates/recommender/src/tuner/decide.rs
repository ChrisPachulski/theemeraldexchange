//! The tuner's arithmetic: which candidate to nominate, whether it held up,
//! and what an interleaving trial has shown. No database, no dates.
//! The design is explained in the module doc of [`crate::tuner`].

use crate::rolling_eval::Measured;
use crate::rolling_eval::stats::{self, Cell, Judged, Layout, Target};

/// The chance the tuner ever recommends a candidate that is no better, over
/// all confirmations against one active config.
pub const FALSE_WIN_RATE: f64 = 0.05;
/// A smaller gain (AUC, or recall@20 for slate candidates) is not worth a
/// change, however certain.
pub const MIN_GAIN: f64 = 0.01;
/// Judged titles the first confirmation wants, at least and at most: the
/// exact number is fixed when a candidate is nominated.
pub const CONFIRM_MIN: usize = 80;
pub const CONFIRM_MAX: usize = 200;
/// Of each class (or future adds), before an interval may call a result.
pub const CONFIRM_CLASS: usize = 20;
pub const SEARCH_CLASS: usize = 10;
/// Bootstrap resamples. The confirmation reads far tails.
const SEARCH_RESAMPLES: usize = 1000;
const CONFIRM_RESAMPLES: usize = 10_000;
const Z_POWER: f64 = 0.841_621;

/// What a candidate is judged by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Metric {
    /// P(a liked title scores above a disliked one).
    Auc,
    /// Share of the titles later added that the top 20 held. The slate-only
    /// params do not touch a title's score, so AUC cannot see them.
    Recall20,
}

impl Metric {
    pub fn name(self) -> &'static str {
        match self {
            Metric::Auc => "AUC",
            Metric::Recall20 => "recall@20",
        }
    }

    pub fn parse(s: &str) -> Metric {
        if s == Metric::Recall20.name() {
            Metric::Recall20
        } else {
            Metric::Auc
        }
    }

    fn paired(self) -> usize {
        match self {
            Metric::Auc => stats::D_AUC,
            Metric::Recall20 => stats::D_R20,
        }
    }
}

/// The error budget of the `look`-th confirmation (from 1) against one
/// active config: 2.5%, 0.83%, 0.42%, ... They sum to FALSE_WIN_RATE, so the
/// bound holds however many years of nights there are.
pub fn alpha(look: usize) -> f64 {
    let j = look.max(1) as f64;
    FALSE_WIN_RATE / (j * (j + 1.0))
}

/// The standard normal quantile (Acklam's approximation, error < 1e-8).
pub fn z_quantile(p: f64) -> f64 {
    const A: [f64; 6] = [
        -3.969683028665376e1,
        2.209460984245205e2,
        -2.759285104469687e2,
        1.38357751867269e2,
        -3.066479806614716e1,
        2.506628277459239,
    ];
    const B: [f64; 5] = [
        -5.447609879822406e1,
        1.615858368580409e2,
        -1.556989798598866e2,
        6.680131188771972e1,
        -1.328068155288572e1,
    ];
    const C: [f64; 6] = [
        -7.784894002430293e-3,
        -3.223964580411365e-1,
        -2.400758277161838,
        -2.549732539343734,
        4.374664141464968,
        2.938163982698783,
    ];
    const D: [f64; 4] = [
        7.784695709041462e-3,
        3.224671290700398e-1,
        2.445134137142996,
        3.754408661907416,
    ];
    let poly = |c: &[f64], x: f64| c.iter().fold(0.0, |acc, k| acc * x + k);
    if p > 0.5 {
        return -z_quantile(1.0 - p);
    }
    if p < 0.02425 {
        let q = (-2.0 * p.ln()).sqrt();
        return poly(&C, q) / (poly(&D, q) * q + 1.0);
    }
    let q = p - 0.5;
    let r = q * q;
    poly(&A, r) * q / (poly(&B, r) * r + 1.0)
}

/// Two configs over the same cells: the candidate is recipe 0, the active
/// config recipe 1.
pub struct Pair {
    pub cells: Vec<Cell>,
    pub units: usize,
    pub cutoffs: usize,
}

impl Pair {
    /// Recipe `new` against recipe `old` of a run that measured several, so
    /// the search scores the active config once, not once per candidate.
    pub fn of(m: &Measured, new: usize, old: usize) -> Pair {
        Self::of_cells(&m.cells, new, old)
    }

    fn of_cells(cells: &[Cell], new: usize, old: usize) -> Pair {
        let cells: Vec<Cell> = cells
            .iter()
            .map(|c| {
                let judged = c.judged.iter().map(|j| Judged {
                    unit: j.unit,
                    pos: j.pos,
                    scores: vec![j.scores[new], j.scores[old]],
                });
                let targets = c.targets.iter().map(|t| Target {
                    unit: t.unit,
                    ranks: vec![t.ranks[new], t.ranks[old]],
                });
                Cell::new(
                    c.cutoff,
                    c.kind,
                    judged.collect(),
                    targets.collect(),
                    c.fresh.clone(),
                    2,
                )
            })
            .collect();
        let units = cells.iter().flat_map(|c| c.fresh.iter().flatten().copied());
        Pair {
            units: 1 + units.max().unwrap_or(0),
            cutoffs: cells.iter().map(|c| c.cutoff + 1).max().unwrap_or(0),
            cells,
        }
    }

    /// Judged positives, judged negatives, future adds.
    pub fn sizes(&self) -> (usize, usize, usize) {
        self.cells.iter().fold((0, 0, 0), |(p, n, a), c| {
            let (cp, cn) = c.sizes();
            (p + cp, n + cn, a + c.targets.len())
        })
    }

    /// The evidence `metric` rests on: judged titles, or future adds.
    pub fn count(&self, metric: Metric) -> usize {
        let (p, n, a) = self.sizes();
        match metric {
            Metric::Auc => p + n,
            Metric::Recall20 => a,
        }
    }

    pub fn enough(&self, metric: Metric, class: usize) -> bool {
        let (p, n, a) = self.sizes();
        match metric {
            Metric::Auc => p.min(n) >= class,
            Metric::Recall20 => a >= class,
        }
    }
}

/// A gain over the active config with a two-sided interval that leaves
/// `alpha` outside on each side.
#[derive(Clone, Copy, Debug)]
pub struct Gain {
    pub value: f64,
    pub lo: f64,
    pub hi: f64,
    pub se: f64,
}

/// The widest of four intervals: rolling-eval's two resampling schemes
/// (titles inside their cutoff, whole cutoffs), each read by percentile and
/// as value -/+ z * sd. A percentile alone runs short in a far tail or over a
/// few dozen titles; the normal form alone ignores skew.
fn gain_of(pair: &Pair, metric: Metric, alpha: f64, resamples: usize, seed: u64) -> Gain {
    let layout = Layout {
        scopes: vec!["all"],
        recipes: 2,
    };
    let j = layout.paired(0, metric.paired());
    let value = stats::measure(&pair.cells, &layout, None, None)[j];
    let boot = stats::bootstrap(
        &pair.cells,
        &layout,
        pair.units,
        pair.cutoffs,
        1,
        resamples,
        seed,
    );
    let z = z_quantile(1.0 - alpha);
    let mut out = Gain {
        value,
        lo: f64::INFINITY,
        hi: f64::NEG_INFINITY,
        se: 0.0,
    };
    for rows in std::iter::once(&boot.title).chain(&boot.block) {
        let mut v: Vec<f64> = rows
            .iter()
            .map(|r| r[j])
            .filter(|x| x.is_finite())
            .collect();
        if v.len() < 2 || v.len() * 2 < rows.len() {
            // Mostly undefined: this scheme supports no interval.
            (out.lo, out.hi) = (f64::NEG_INFINITY, f64::INFINITY);
            continue;
        }
        v.sort_by(f64::total_cmp);
        let mean = v.iter().sum::<f64>() / v.len() as f64;
        let sd = (v.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / (v.len() - 1) as f64).sqrt();
        out.lo = out.lo.min(stats::quantile(&v, alpha)).min(value - z * sd);
        out.hi = out
            .hi
            .max(stats::quantile(&v, 1.0 - alpha))
            .max(value + z * sd);
        out.se = out.se.max(sd);
    }
    out
}

/// The search's pick: which candidate, how it did, and how many judged
/// titles its confirmation needs.
#[derive(Clone, Copy, Debug)]
pub struct Nomination {
    pub index: usize,
    pub gain: Gain,
    pub needed: usize,
}

/// The candidate with the largest gain in standard errors, among those that
/// gain at least MIN_GAIN. No claim is made here, so nothing is corrected
/// here: the winner still has to repeat itself on titles the search never saw.
/// `look` is the confirmation it would face; its size is fixed now, from the
/// search's own spread: 80% power for the gain seen, within
/// CONFIRM_MIN..=CONFIRM_MAX.
pub fn nominate(pairs: &[(Pair, Metric)], look: usize, seed: u64) -> Option<Nomination> {
    nominate_with(pairs, look, SEARCH_RESAMPLES, seed)
}

fn nominate_with(
    pairs: &[(Pair, Metric)],
    look: usize,
    resamples: usize,
    seed: u64,
) -> Option<Nomination> {
    let mut best: Option<(f64, Nomination)> = None;
    for (index, (pair, metric)) in pairs.iter().enumerate() {
        if !pair.enough(*metric, SEARCH_CLASS) {
            continue;
        }
        let gain = gain_of(pair, *metric, alpha(look), resamples, seed);
        let z = gain.value / gain.se;
        if gain.value < MIN_GAIN || !z.is_finite() || best.is_some_and(|(b, _)| z <= b) {
            continue;
        }
        let ratio = (z_quantile(1.0 - alpha(look)) + Z_POWER) * gain.se / gain.value;
        let needed = (pair.count(*metric) as f64 * ratio * ratio).ceil();
        let needed = (needed as usize).clamp(CONFIRM_MIN, CONFIRM_MAX);
        let n = Nomination {
            index,
            gain,
            needed,
        };
        best = Some((z, n));
    }
    best.map(|(_, n)| n)
}

#[derive(Clone, Copy, Debug)]
pub struct Verdict {
    pub gain: Gain,
    /// The one thing that can become a recommendation.
    pub holds: bool,
    /// The other metric got significantly worse (95%), which vetoes a win.
    pub hurts_other: bool,
}

/// The one look at a nominated candidate's confirmation window.
pub fn confirm(pair: &Pair, metric: Metric, look: usize, seed: u64) -> Verdict {
    confirm_with(pair, metric, look, CONFIRM_RESAMPLES, seed)
}

fn confirm_with(pair: &Pair, metric: Metric, look: usize, resamples: usize, seed: u64) -> Verdict {
    let other = match metric {
        Metric::Auc => Metric::Recall20,
        Metric::Recall20 => Metric::Auc,
    };
    let gain = gain_of(pair, metric, alpha(look), resamples, seed);
    let side = gain_of(pair, other, 0.025, resamples.min(SEARCH_RESAMPLES), seed);
    let hurts_other = pair.enough(other, SEARCH_CLASS) && side.hi < 0.0;
    Verdict {
        gain,
        holds: pair.enough(metric, CONFIRM_CLASS)
            && gain.lo > 0.0
            && gain.value >= MIN_GAIN
            && !hurts_other,
        hurts_other,
    }
}

/// A 95% confidence sequence for the challenger's share of the decided
/// strips: the shares p at which the uniform-mixture likelihood ratio
/// B(b+1, a+1) / (p^b (1-p)^a) stays below 1/alpha. Under the true p that
/// ratio is a nonnegative martingale with mean 1, so by Ville's inequality it
/// ever reaches 1/alpha with probability at most alpha: the interval is valid
/// at every look at once, and the trial may be read daily and stopped the day
/// it leaves one half.
pub fn win_share(a_wins: u64, b_wins: u64) -> (f64, f64) {
    let (a, b) = (a_wins as f64, b_wins as f64);
    if a + b == 0.0 {
        return (0.0, 1.0);
    }
    let ln_fact = |n: u64| (1..=n).map(|k| (k as f64).ln()).sum::<f64>();
    // ln B(b+1, a+1) = ln(a! b! / (a+b+1)!)
    let ln_beta = ln_fact(a_wins) + ln_fact(b_wins) - ln_fact(a_wins + b_wins + 1);
    let term = |n: f64, p: f64| if n == 0.0 { 0.0 } else { n * p.ln() };
    let outside = |p: f64| ln_beta - term(b, p) - term(a, 1.0 - p) >= -FALSE_WIN_RATE.ln();
    // The ratio is lowest at the observed share and rises to either side.
    let mode = b / (a + b);
    let edge = |end: f64| {
        if !outside(end) {
            return end;
        }
        let (mut out, mut inside) = (end, mode);
        for _ in 0..60 {
            let mid = (out + inside) / 2.0;
            if outside(mid) {
                out = mid;
            } else {
                inside = mid;
            }
        }
        out
    };
    (edge(0.0), edge(1.0))
}

#[cfg(test)]
mod tests;
