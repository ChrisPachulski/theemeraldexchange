//! Pooled metrics over (cutoff, kind) cells, their bootstrap intervals and
//! the power report. Everything here is plain arithmetic over scores: no
//! database, no dates.

use std::collections::BTreeMap;

use serde_json::{Value, json};

use crate::replay_eval::auc_se;
use crate::rng::Generator;

/// Two-sided 5% and 80% power.
const Z_ALPHA: f64 = 1.959_964;
const Z_BETA: f64 = 0.841_621;

/// Per recipe: AUC, recall@20, recall@50, nDCG@10.
pub(crate) const PER_RECIPE: usize = 4;
pub(crate) const AUC: usize = 0;
pub(crate) const R20: usize = 1;
pub(crate) const R50: usize = 2;
pub(crate) const NDCG: usize = 3;
/// Per scope when two recipes ran: AUC difference, recall@20 difference and
/// the error ratio (1 - AUC_new) / (1 - AUC_old).
pub(crate) const PAIRED: usize = 3;
pub(crate) const D_AUC: usize = 0;
pub(crate) const D_R20: usize = 1;
pub(crate) const RATIO: usize = 2;

/// A judged title in one cell: its bootstrap unit, label and one score per
/// recipe.
#[derive(Clone, Debug)]
pub(crate) struct Judged {
    pub unit: usize,
    pub pos: bool,
    pub scores: Vec<f64>,
}

/// A title added to the library inside the cell's window, with its 0-based
/// position in each recipe's slate (None: not in the top 50).
#[derive(Clone, Debug)]
pub(crate) struct Target {
    pub unit: usize,
    pub ranks: Vec<Option<usize>>,
}

/// One (cutoff, kind): pairs are only ever compared inside a cell.
#[derive(Clone, Debug)]
pub(crate) struct Cell {
    /// Index of the cutoff (the block of the cutoff-block bootstrap).
    pub cutoff: usize,
    pub kind: &'static str,
    pub judged: Vec<Judged>,
    pub targets: Vec<Target>,
    /// Units first seen in this cell, by stratum (0 negatives, 1 the rest).
    /// A title that shows up again at a later cutoff keeps the weight it drew
    /// here, so overlapping windows do not count it as fresh evidence.
    pub fresh: [Vec<usize>; 2],
    /// Per recipe, judged indices by ascending score.
    order: Vec<Vec<usize>>,
}

impl Cell {
    pub fn new(
        cutoff: usize,
        kind: &'static str,
        judged: Vec<Judged>,
        targets: Vec<Target>,
        fresh: [Vec<usize>; 2],
        recipes: usize,
    ) -> Self {
        let order = (0..recipes)
            .map(|r| {
                let mut o: Vec<usize> = (0..judged.len()).collect();
                o.sort_by(|a, b| judged[*a].scores[r].total_cmp(&judged[*b].scores[r]));
                o
            })
            .collect();
        Cell {
            cutoff,
            kind,
            judged,
            targets,
            fresh,
            order,
        }
    }

    pub fn sizes(&self) -> (usize, usize) {
        let p = self.judged.iter().filter(|j| j.pos).count();
        (p, self.judged.len() - p)
    }
}

/// Which numbers a measurement vector holds, and where.
#[derive(Clone, Debug)]
pub(crate) struct Layout {
    /// "movie" / "tv" as selected, then "all".
    pub scopes: Vec<&'static str>,
    pub recipes: usize,
}

impl Layout {
    fn per_scope(&self) -> usize {
        self.recipes * PER_RECIPE + if self.recipes == 2 { PAIRED } else { 0 }
    }

    pub fn width(&self) -> usize {
        self.scopes.len() * self.per_scope()
    }

    pub fn at(&self, scope: usize, recipe: usize, metric: usize) -> usize {
        scope * self.per_scope() + recipe * PER_RECIPE + metric
    }

    pub fn paired(&self, scope: usize, metric: usize) -> usize {
        scope * self.per_scope() + self.recipes * PER_RECIPE + metric
    }
}

#[derive(Clone, Copy, Default)]
struct Acc {
    u: f64,
    pairs: f64,
    hits20: f64,
    hits50: f64,
    targets: f64,
    ndcg: f64,
    ndcg_cells: f64,
}

fn discount(rank: usize) -> f64 {
    1.0 / ((rank + 2) as f64).log2()
}

/// Every metric of `layout` over `cells`, each cell counted `cw[cutoff]`
/// times and each title `uw[unit]` times (None: once).
///
/// * AUC: concordant (positive, negative) pairs inside a cell, ties half,
///   summed over cells and divided by the pooled pair count.
/// * recall@k: future adds found in the top k, over all future adds (micro).
/// * nDCG@10: binary gain on future adds, averaged over cells that have any.
pub(crate) fn measure(
    cells: &[Cell],
    layout: &Layout,
    cw: Option<&[u32]>,
    uw: Option<&[u32]>,
) -> Vec<f64> {
    let w = |unit: usize| uw.map_or(1.0, |u| f64::from(u[unit]));
    let mut acc = vec![Acc::default(); layout.scopes.len() * layout.recipes];
    for cell in cells {
        let m = cw.map_or(1.0, |c| f64::from(c[cell.cutoff]));
        if m == 0.0 {
            continue;
        }
        for r in 0..layout.recipes {
            let mut a = Acc::default();
            // Weighted Mann-Whitney U over score-tied groups.
            let order = &cell.order[r];
            let (mut neg_below, mut wp_all, mut wn_all) = (0.0, 0.0, 0.0);
            let mut i = 0;
            while i < order.len() {
                let s = cell.judged[order[i]].scores[r];
                let (mut wp, mut wn) = (0.0, 0.0);
                while i < order.len() && cell.judged[order[i]].scores[r] == s {
                    let j = &cell.judged[order[i]];
                    if j.pos {
                        wp += w(j.unit);
                    } else {
                        wn += w(j.unit);
                    }
                    i += 1;
                }
                a.u += wp * (neg_below + 0.5 * wn);
                neg_below += wn;
                wp_all += wp;
                wn_all += wn;
            }
            a.pairs = wp_all * wn_all;

            let mut dcg = 0.0;
            for t in &cell.targets {
                let tw = w(t.unit);
                a.targets += tw;
                if let Some(rank) = t.ranks[r] {
                    if rank < 20 {
                        a.hits20 += tw;
                    }
                    if rank < 50 {
                        a.hits50 += tw;
                    }
                    if rank < 10 {
                        dcg += tw * discount(rank);
                    }
                }
            }
            if a.targets > 0.0 {
                let ideal: f64 = (0..(a.targets as usize).min(10)).map(discount).sum();
                a.ndcg = (dcg / ideal).min(1.0);
                a.ndcg_cells = 1.0;
            }

            for (s, scope) in layout.scopes.iter().enumerate() {
                if *scope != "all" && *scope != cell.kind {
                    continue;
                }
                let t = &mut acc[s * layout.recipes + r];
                t.u += m * a.u;
                t.pairs += m * a.pairs;
                t.hits20 += m * a.hits20;
                t.hits50 += m * a.hits50;
                t.targets += m * a.targets;
                t.ndcg += m * a.ndcg;
                t.ndcg_cells += m * a.ndcg_cells;
            }
        }
    }

    let ratio = |n: f64, d: f64| if d > 0.0 { n / d } else { f64::NAN };
    let mut out = vec![f64::NAN; layout.width()];
    for s in 0..layout.scopes.len() {
        for r in 0..layout.recipes {
            let a = &acc[s * layout.recipes + r];
            out[layout.at(s, r, AUC)] = ratio(a.u, a.pairs);
            out[layout.at(s, r, R20)] = ratio(a.hits20, a.targets);
            out[layout.at(s, r, R50)] = ratio(a.hits50, a.targets);
            out[layout.at(s, r, NDCG)] = ratio(a.ndcg, a.ndcg_cells);
        }
        if layout.recipes == 2 {
            let (new, old) = (out[layout.at(s, 0, AUC)], out[layout.at(s, 1, AUC)]);
            out[layout.paired(s, D_AUC)] = new - old;
            out[layout.paired(s, D_R20)] = out[layout.at(s, 0, R20)] - out[layout.at(s, 1, R20)];
            out[layout.paired(s, RATIO)] = ratio(1.0 - new, 1.0 - old);
        }
    }
    out
}

/// The two resampling schemes. Both recipes of a paired run are measured on
/// every replicate, so their difference is a paired one.
pub(crate) struct Boot {
    /// Titles resampled inside the cell that first saw them (positives and
    /// negatives separately, so the class sizes stay those measured).
    pub title: Vec<Vec<f64>>,
    /// Whole cutoffs resampled (circular blocks of `block_len` cutoffs when
    /// windows overlap); None with fewer than two cutoffs.
    pub block: Option<Vec<Vec<f64>>>,
}

pub(crate) fn bootstrap(
    cells: &[Cell],
    layout: &Layout,
    units: usize,
    cutoffs: usize,
    block_len: usize,
    resamples: usize,
    seed: u64,
) -> Boot {
    let mut rng = Generator::new(u128::from(seed));
    let mut title = Vec::with_capacity(resamples);
    let mut uw = vec![0u32; units];
    for _ in 0..resamples {
        uw.fill(0);
        for cell in cells {
            for fresh in &cell.fresh {
                if fresh.is_empty() {
                    continue;
                }
                for i in rng.choice_replace(fresh.len(), fresh.len()) {
                    uw[fresh[i]] += 1;
                }
            }
        }
        title.push(measure(cells, layout, None, Some(&uw)));
    }

    let block = (cutoffs >= 2).then(|| {
        let mut rng = Generator::new(u128::from(seed) + 1);
        let len = block_len.clamp(1, cutoffs);
        let draws = cutoffs.div_ceil(len);
        let mut cw = vec![0u32; cutoffs];
        (0..resamples)
            .map(|_| {
                cw.fill(0);
                for start in rng.choice_replace(cutoffs, draws) {
                    for k in 0..len {
                        cw[(start + k) % cutoffs] += 1;
                    }
                }
                measure(cells, layout, Some(&cw), None)
            })
            .collect()
    });
    Boot { title, block }
}

/// Linear-interpolated quantile of an ascending slice.
pub(crate) fn quantile(sorted: &[f64], q: f64) -> f64 {
    if sorted.is_empty() {
        return f64::NAN;
    }
    let pos = q * (sorted.len() - 1) as f64;
    let (lo, hi) = (pos.floor() as usize, pos.ceil() as usize);
    sorted[lo] + (sorted[hi] - sorted[lo]) * (pos - lo as f64)
}

/// (lo, hi, sd) of the 95% percentile interval; None when fewer than half
/// the replicates are defined (a class or the future adds resampled away).
pub(crate) fn percentile_ci(values: impl Iterator<Item = f64>) -> Option<(f64, f64, f64)> {
    let all: Vec<f64> = values.collect();
    let mut v: Vec<f64> = all.iter().copied().filter(|x| x.is_finite()).collect();
    if v.len() < 2 || v.len() * 2 < all.len() {
        return None;
    }
    v.sort_by(f64::total_cmp);
    let mean = v.iter().sum::<f64>() / v.len() as f64;
    let sd = (v.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / (v.len() - 1) as f64).sqrt();
    Some((quantile(&v, 0.025), quantile(&v, 0.975), sd))
}

/// A point estimate with the wider of the two bootstrap intervals.
#[derive(Clone, Debug)]
pub(crate) struct Estimate {
    pub value: f64,
    pub lo: f64,
    pub hi: f64,
    /// Bootstrap standard deviation under `method`.
    pub se: f64,
    /// "title", "cutoff-block" or "none".
    pub method: &'static str,
    pub by_title: Option<(f64, f64)>,
    pub by_cutoff: Option<(f64, f64)>,
}

impl Estimate {
    pub fn new(point: &[f64], boot: &Boot, j: usize) -> Self {
        let title = percentile_ci(boot.title.iter().map(|r| r[j]));
        let block = boot
            .block
            .as_ref()
            .and_then(|b| percentile_ci(b.iter().map(|r| r[j])));
        let (method, pick) = match (title, block) {
            (Some(t), Some(b)) if b.1 - b.0 > t.1 - t.0 => ("cutoff-block", Some(b)),
            (Some(t), _) => ("title", Some(t)),
            (None, Some(b)) => ("cutoff-block", Some(b)),
            (None, None) => ("none", None),
        };
        let (lo, hi, se) = pick.unwrap_or((f64::NAN, f64::NAN, f64::NAN));
        Estimate {
            value: point[j],
            lo,
            hi,
            se,
            method,
            by_title: title.map(|t| (t.0, t.1)),
            by_cutoff: block.map(|b| (b.0, b.1)),
        }
    }

    pub fn json(&self) -> Value {
        let pair = |p: Option<(f64, f64)>| p.map(|(a, b)| json!([num(a), num(b)]));
        json!({
            "value": num(self.value),
            "lo": num(self.lo),
            "hi": num(self.hi),
            "se": num(self.se),
            "method": self.method,
            "by_title": pair(self.by_title),
            "by_cutoff": pair(self.by_cutoff),
        })
    }

    /// "win" when the whole interval is above `null`, "loss" when below.
    pub fn verdict(&self, null: f64) -> &'static str {
        if self.lo.is_finite() && self.lo > null {
            "win"
        } else if self.hi.is_finite() && self.hi < null {
            "loss"
        } else {
            "cannot tell"
        }
    }
}

/// 4 decimals; NaN and infinities become null.
pub(crate) fn num(x: f64) -> Value {
    if x.is_finite() {
        json!((x * 1e4).round() / 1e4)
    } else {
        Value::Null
    }
}

/// Hanley-McNeil standard error of the pooled AUC at a true AUC of `a`:
/// cells independent, weighted by their pair counts.
pub(crate) fn pooled_se(a: f64, sizes: &[(usize, usize)]) -> f64 {
    let (mut var, mut pairs) = (0.0, 0.0);
    for &(p, n) in sizes {
        if p == 0 || n == 0 {
            continue;
        }
        let w = (p * n) as f64;
        var += (w * auc_se(a, p, n)).powi(2);
        pairs += w;
    }
    if pairs > 0.0 {
        var.sqrt() / pairs
    } else {
        f64::NAN
    }
}

/// The smallest AUC gain over `a0` that a second, independent sample of the
/// same class sizes would detect at 80% power (two-sided 5%): the delta with
/// delta = z_a * sqrt(2) * se(a0) + z_b * sqrt(se(a0)^2 + se(a0 + delta)^2).
/// None when even a perfect ranker would not be told apart.
pub(crate) fn mde_independent(a0: f64, sizes: &[(usize, usize)]) -> Option<f64> {
    let se0 = pooled_se(a0, sizes);
    if !se0.is_finite() || !(0.0..1.0).contains(&a0) {
        return None;
    }
    let short = |d: f64| {
        let se1 = pooled_se(a0 + d, sizes);
        d - (Z_ALPHA * 2f64.sqrt() * se0 + Z_BETA * (se0 * se0 + se1 * se1).sqrt())
    };
    let top = 1.0 - a0;
    if short(top) < 0.0 {
        return None;
    }
    let (mut lo, mut hi) = (0.0, top);
    for _ in 0..60 {
        let mid = (lo + hi) / 2.0;
        if short(mid) >= 0.0 {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    Some(hi)
}

/// The smallest difference a paired comparison with this bootstrap standard
/// error detects at 80% power.
pub(crate) fn mde_from_se(se: f64) -> f64 {
    (Z_ALPHA + Z_BETA) * se
}

/// How many times the measured history is needed before `gain` is
/// detectable, given the smallest detectable gain today (errors shrink with
/// the square root of the data).
pub(crate) fn history_multiple(mde: f64, gain: f64) -> f64 {
    if gain > 0.0 {
        (mde / gain).powi(2)
    } else {
        f64::NAN
    }
}

/// Mean and 95% percentile interval of per-event values, resampling events.
pub(crate) fn mean_ci(values: &[f64], resamples: usize, seed: u64) -> (f64, f64, f64) {
    if values.is_empty() {
        return (f64::NAN, f64::NAN, f64::NAN);
    }
    let n = values.len();
    let mean = values.iter().sum::<f64>() / n as f64;
    let mut rng = Generator::new(u128::from(seed));
    let mut means: Vec<f64> = (0..resamples)
        .map(|_| {
            rng.choice_replace(n, n)
                .into_iter()
                .map(|i| values[i])
                .sum::<f64>()
                / n as f64
        })
        .collect();
    means.sort_by(f64::total_cmp);
    (mean, quantile(&means, 0.025), quantile(&means, 0.975))
}

/// The 95% percentile interval of the mean of `values`, resampling whole
/// blocks (`blocks[i]` names value i's); None with fewer than two blocks.
pub(crate) fn block_ci(
    values: &[f64],
    blocks: &[i64],
    resamples: usize,
    seed: u64,
) -> Option<(f64, f64)> {
    let mut sums: BTreeMap<i64, (f64, f64)> = BTreeMap::new();
    for (v, b) in values.iter().zip(blocks) {
        let e = sums.entry(*b).or_default();
        e.0 += v;
        e.1 += 1.0;
    }
    let sums: Vec<(f64, f64)> = sums.into_values().collect();
    if sums.len() < 2 {
        return None;
    }
    let mut rng = Generator::new(u128::from(seed));
    percentile_ci((0..resamples).map(|_| {
        let (total, n) = rng
            .choice_replace(sums.len(), sums.len())
            .into_iter()
            .fold((0.0, 0.0), |a, i| (a.0 + sums[i].0, a.1 + sums[i].1));
        total / n
    }))
    .map(|(lo, hi, _)| (lo, hi))
}
