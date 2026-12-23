//! The prior in memory: item vectors, their Gram matrix, the scalar priors,
//! and the arithmetic every consumer shares (the household fold-in, the five
//! prior features, the day-one score). The recipe, the evaluation and the
//! build's calibration all go through here, so they measure the same thing.

use std::collections::HashMap;

use super::file::{Calibration, PriorFile, Scalar};
use super::logit::{cholesky, cholesky_solve, forward};
use super::movielens::{DISLIKED, Event, POSITIVE};

/// Prior-derived features the household model adds to the content ranker's.
pub const NP: usize = 5;
pub const FEATURES: [&str; NP] = [
    // Predicted preference: the title's vector against the household's
    // folded-in vector (library + likes, minus dislikes and vetoes).
    "prior_affinity",
    // Cosine to the nearest positive in co-engagement space.
    "prior_nn",
    // Shrunk mean public rating, centred.
    "prior_quality",
    // log10(1 + public ratings).
    "prior_log_count",
    // 1 when the title has no prior vector (too new or too rare for the
    // dataset): its affinity and neighbour values are missing, not zero.
    "prior_missing",
];
const AFFINITY: usize = 0;
const NN: usize = 1;
const QUALITY: usize = 2;
const LOG_COUNT: usize = 3;
const MISSING: usize = 4;

/// The weights a household starts from when the file carries no calibration.
pub const DEFAULT_WEIGHTS: [f64; NP] = [0.5, 0.3, 0.2, 0.1, 0.0];
pub const DEFAULT_DAY_ONE: [f64; 2] = [0.5, 1.0];
/// Calibrated weights are a starting point, never a verdict.
const WEIGHT_CLAMP: f64 = 2.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Fold {
    pub alpha: f32,
    pub neg_alpha: f32,
    pub reg: f32,
}

#[derive(Debug)]
pub struct PriorIndex {
    pub dim: usize,
    /// Titles with a vector.
    pub ids: Vec<i64>,
    pub row: HashMap<i64, usize>,
    /// The learned factors, flattened.
    vecs: Vec<f32>,
    /// The same rows at unit length.
    unit: Vec<f32>,
    /// Sum of y y^T over every vector (d x d).
    gram: Vec<f64>,
    /// tmdb_id -> (quality, log count) for every rated title.
    scalars: HashMap<i64, (f32, f32)>,
    /// Mean and spread of (quality, log count) over the titles with a vector.
    scalar_stats: [(f64, f64); 2],
    pub fold: Fold,
    pub weights: [f64; NP],
    /// The public (mean, spread) of each feature the weights were fitted
    /// on; None without a calibration.
    pub stats: Option<([f64; NP], [f64; NP])>,
    pub day_one: [f64; 2],
    pub calibrated: bool,
    pub dataset: String,
    /// Changes whenever a different prior is loaded (cache invalidation).
    pub generation: String,
}

/// Whether the scored title is itself one of the household's signals: its
/// own contribution is then removed, as the ranker's leave-self-out features do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Own {
    No,
    Positive,
    Negative,
}

/// A household folded into the prior's space.
#[derive(Debug)]
pub struct Household {
    /// The folded-in vector (zeros without a positive that has a vector).
    pub x: Vec<f32>,
    /// Lower Cholesky factor of the fold-in system.
    l: Vec<f64>,
    /// Index rows of the positives / negatives that have a vector.
    pub pos: Vec<usize>,
    pub neg: Vec<usize>,
}

pub fn dot(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

/// Vectors side by side, so one dot product per lane runs at once. Each lane
/// adds in [`dot`]'s order, so each result is `dot`'s to the last bit.
pub struct Lanes {
    n: usize,
    dim: usize,
    /// Blocks of `dim` steps, eight vectors each (padded with zeros).
    data: Vec<[f32; 8]>,
}

impl Lanes {
    pub fn new<'a>(dim: usize, vectors: impl ExactSizeIterator<Item = &'a [f32]>) -> Self {
        let n = vectors.len();
        let mut data = vec![[0f32; 8]; n.div_ceil(8) * dim];
        for (j, v) in vectors.enumerate() {
            for (c, x) in v.iter().enumerate() {
                data[j / 8 * dim + c][j % 8] = *x;
            }
        }
        Self { n, dim, data }
    }

    /// `dot(q, v)` for every vector v, in order, into `out`.
    pub fn dots(&self, q: &[f32], out: &mut Vec<f32>) {
        assert_eq!(q.len(), self.dim);
        out.clear();
        for block in self.data.chunks_exact(self.dim) {
            // The empty f32 sum `dot` starts from.
            let mut acc = [-0.0f32; 8];
            for (x, lanes) in q.iter().zip(block) {
                for (a, y) in acc.iter_mut().zip(lanes) {
                    *a += x * y;
                }
            }
            out.extend_from_slice(&acc);
        }
        out.truncate(self.n);
    }
}

impl PriorIndex {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        dim: usize,
        ids: Vec<i64>,
        vecs: Vec<f32>,
        scalars: &[Scalar],
        global_mean: f64,
        shrink: f32,
        fold: Fold,
        calibration: Option<&Calibration>,
        dataset: String,
        generation: String,
    ) -> Self {
        assert_eq!(vecs.len(), ids.len() * dim, "prior vectors match ids x dim");
        let mut unit = vecs.clone();
        let mut gram = vec![0f64; dim * dim];
        for (y, u) in vecs.chunks_exact(dim).zip(unit.chunks_exact_mut(dim)) {
            for r in 0..dim {
                let yr = f64::from(y[r]);
                for c in 0..=r {
                    gram[r * dim + c] += yr * f64::from(y[c]);
                }
            }
            let norm = dot(y, y).sqrt().max(1e-12);
            u.iter_mut().for_each(|v| *v /= norm);
        }
        for r in 0..dim {
            for c in 0..r {
                gram[c * dim + r] = gram[r * dim + c];
            }
        }
        let scalars: HashMap<i64, (f32, f32)> = scalars
            .iter()
            .map(|s| {
                let n = f64::from(s.n_ratings);
                let m = f64::from(shrink);
                let quality =
                    (n * f64::from(s.mean_rating) + m * global_mean) / (n + m) - global_mean;
                (s.tmdb_id, (quality as f32, (1.0 + n).log10() as f32))
            })
            .collect();
        let stat = |k: usize| {
            let vals = || {
                ids.iter()
                    .filter_map(|t| scalars.get(t))
                    .map(|s| f64::from(if k == 0 { s.0 } else { s.1 }))
            };
            let n = (vals().count() as f64).max(1.0);
            let mean = vals().sum::<f64>() / n;
            let sd = (vals().map(|v| (v - mean).powi(2)).sum::<f64>() / n).sqrt();
            (mean, if sd < 1e-9 { 1.0 } else { sd })
        };
        let scalar_stats = [stat(0), stat(1)];
        let clamp = |w: f64| w.clamp(-WEIGHT_CLAMP, WEIGHT_CLAMP);
        let usable = calibration.filter(|c| {
            [&c.weights, &c.mean, &c.std].iter().all(|v| v.len() == NP)
                && c.weights
                    .iter()
                    .chain(&c.day_one)
                    .chain(&c.mean)
                    .all(|w| w.is_finite())
                && c.std.iter().all(|s| s.is_finite() && *s > 0.0)
        });
        let (weights, day_one) = match usable {
            Some(c) => (
                std::array::from_fn(|i| clamp(c.weights[i])),
                c.day_one.map(clamp),
            ),
            None => (DEFAULT_WEIGHTS, DEFAULT_DAY_ONE),
        };
        Self {
            dim,
            row: ids.iter().enumerate().map(|(i, t)| (*t, i)).collect(),
            ids,
            vecs,
            unit,
            gram,
            scalars,
            scalar_stats,
            fold,
            weights,
            stats: usable.map(|c| {
                (
                    std::array::from_fn(|i| c.mean[i]),
                    std::array::from_fn(|i| c.std[i]),
                )
            }),
            day_one,
            calibrated: usable.is_some(),
            dataset,
            generation,
        }
    }

    pub fn from_file(f: &PriorFile, generation: String) -> Self {
        let m = &f.header.method;
        Self::new(
            f.header.dim,
            f.vec_ids.clone(),
            f.vectors.clone(),
            &f.scalars,
            f.header.global_mean,
            m.shrink,
            Fold {
                alpha: m.alpha,
                neg_alpha: m.neg_alpha,
                reg: m.reg,
            },
            f.header.calibration.as_ref(),
            f.header.dataset.name.clone(),
            generation,
        )
    }

    pub fn vec(&self, r: usize) -> &[f32] {
        &self.vecs[r * self.dim..(r + 1) * self.dim]
    }

    pub fn unit(&self, r: usize) -> &[f32] {
        &self.unit[r * self.dim..(r + 1) * self.dim]
    }

    /// The index rows of the ids that have a vector, ascending and distinct.
    pub fn rows<'a>(&self, ids: impl IntoIterator<Item = &'a i64>) -> Vec<usize> {
        let mut v: Vec<usize> = ids
            .into_iter()
            .filter_map(|t| self.row.get(t).copied())
            .collect();
        v.sort_unstable();
        v.dedup();
        v
    }

    /// Fold a household in: the vector x minimizing the training loss with
    /// the item vectors fixed. Each positive should score 1 (confidence
    /// 1 + alpha), each negative 0 (confidence 1 + neg_alpha), and every other
    /// title 0 at confidence 1. A title in both lists counts as a positive.
    /// Both lists are index rows, ascending (as [`rows`](Self::rows) gives).
    ///
    /// A negative is a confident zero, not a negative target: it pulls down
    /// titles that would otherwise score up (the film next to the ones the
    /// household likes that it could not stand), and cannot push a direction
    /// the household never went in below zero.
    pub fn fold_in(&self, pos: &[usize], neg: &[usize]) -> Household {
        self.fold_in_sized(pos, neg, None)
    }

    /// [`fold_in`](Self::fold_in) with the regularization sized for
    /// `n_obs` signals instead of the lists' own count.
    pub(crate) fn fold_in_sized(
        &self,
        pos: &[usize],
        neg: &[usize],
        n_obs: Option<usize>,
    ) -> Household {
        let d = self.dim;
        let neg: Vec<usize> = neg
            .iter()
            .copied()
            .filter(|r| pos.binary_search(r).is_err())
            .collect();
        let mut a = self.gram.clone();
        let mut b = vec![0f64; d];
        let mut rank1 = |y: &[f32], w: f64| {
            for r in 0..d {
                let wy = w * f64::from(y[r]);
                for c in 0..=r {
                    a[r * d + c] += wy * f64::from(y[c]);
                }
            }
        };
        let (wp, wn) = (f64::from(self.fold.alpha), f64::from(self.fold.neg_alpha));
        for &r in pos {
            let y = self.vec(r);
            rank1(y, wp);
            b.iter_mut()
                .zip(y)
                .for_each(|(b, y)| *b += (1.0 + wp) * f64::from(*y));
        }
        for &r in &neg {
            rank1(self.vec(r), wn);
        }
        let n_obs = n_obs.unwrap_or(pos.len() + neg.len()) as f64;
        let reg = f64::from(self.fold.reg) * (wp * n_obs + self.ids.len() as f64);
        for r in 0..d {
            a[r * d + r] += reg.max(1e-9);
        }
        let x = if cholesky(&mut a, d) {
            cholesky_solve(&a, d, &mut b);
            b.iter().map(|v| *v as f32).collect()
        } else {
            // Unreachable with reg > 0; an identity factor keeps the
            // leave-one-out solves defined.
            a = (0..d * d)
                .map(|i| f64::from(u8::from(i % (d + 1) == 0)))
                .collect();
            vec![0f32; d]
        };
        Household {
            x,
            l: a,
            pos: pos.to_vec(),
            neg,
        }
    }

    /// The prior features of one title for a household. NaN is a missing
    /// value (never a silent zero): no vector for the title, no positive with
    /// a vector in the household, or no public rating at all.
    pub fn features(&self, hh: &Household, tmdb_id: i64, own: Own) -> [f64; NP] {
        self.features_cos(hh, tmdb_id, own, None)
    }

    /// As [`features`](Self::features), also writing the title's cosine to
    /// each of `hh.pos` into `cos` (emptied when the title has no vector).
    pub fn features_cos(
        &self,
        hh: &Household,
        tmdb_id: i64,
        own: Own,
        cos: Option<&mut Vec<f32>>,
    ) -> [f64; NP] {
        let mut own_cos = Vec::new();
        self.features_by(hh, tmdb_id, own, cos.unwrap_or(&mut own_cos), |u, out| {
            out.extend(hh.pos.iter().map(|p| dot(u, self.unit(*p))));
        })
    }

    /// The household's positives laid out for [`features_lanes`](Self::features_lanes).
    pub fn lanes(&self, hh: &Household) -> Lanes {
        Lanes::new(self.dim, hh.pos.iter().map(|p| self.unit(*p)))
    }

    /// [`features_cos`](Self::features_cos) with the positives' [`Lanes`]:
    /// the same values, for scoring many titles.
    pub fn features_lanes(
        &self,
        hh: &Household,
        lanes: &Lanes,
        tmdb_id: i64,
        own: Own,
        cos: &mut Vec<f32>,
    ) -> [f64; NP] {
        self.features_by(hh, tmdb_id, own, cos, |u, out| lanes.dots(u, out))
    }

    /// `cosines` writes the cosine of a unit vector to each of `hh.pos`.
    fn features_by(
        &self,
        hh: &Household,
        tmdb_id: i64,
        own: Own,
        cos: &mut Vec<f32>,
        cosines: impl FnOnce(&[f32], &mut Vec<f32>),
    ) -> [f64; NP] {
        let mut x = [f64::NAN; NP];
        cos.clear();
        let row = self.row.get(&tmdb_id).copied();
        x[MISSING] = f64::from(u8::from(row.is_none()));
        if let Some(&(q, lc)) = self.scalars.get(&tmdb_id) {
            x[QUALITY] = f64::from(q);
            x[LOG_COUNT] = f64::from(lc);
        }
        let Some(r) = row else { return x };
        let own = match own {
            Own::Positive if hh.pos.binary_search(&r).is_ok() => Own::Positive,
            Own::Negative if hh.neg.binary_search(&r).is_ok() => Own::Negative,
            _ => Own::No,
        };
        let others = hh.pos.len() - usize::from(own == Own::Positive);
        if others > 0 {
            x[AFFINITY] = self.affinity(hh, r, own);
            cosines(self.unit(r), cos);
            let mut best = f32::NEG_INFINITY;
            for (&p, &c) in hh.pos.iter().zip(cos.iter()) {
                if !(own == Own::Positive && p == r) {
                    best = best.max(c);
                }
            }
            x[NN] = f64::from(best);
        }
        x
    }

    /// y . x, with the title's own pull on x removed in closed form
    /// (Sherman-Morrison on the fold-in system) when it is one of the
    /// household's signals. Exact but for the regularizer, which stays sized
    /// for the full household (one signal in hundreds).
    fn affinity(&self, hh: &Household, r: usize, own: Own) -> f64 {
        let y = self.vec(r);
        let s = f64::from(dot(y, &hh.x));
        if own == Own::No {
            return s;
        }
        let mut z: Vec<f64> = y.iter().map(|v| f64::from(*v)).collect();
        forward(&hh.l, self.dim, &mut z);
        let g: f64 = z.iter().map(|v| v * v).sum();
        let (wp, wn) = (f64::from(self.fold.alpha), f64::from(self.fold.neg_alpha));
        match own {
            Own::Positive => (s - (1.0 + wp) * g) / (1.0 - wp * g).max(1e-6),
            _ => s / (1.0 - wn * g).max(1e-6),
        }
    }

    /// Plain affinity of index row `r`.
    pub fn score(&self, hh: &Household, r: usize) -> f32 {
        dot(self.vec(r), &hh.x)
    }

    /// The score of a title for a household with nothing: public quality and
    /// popularity, standardized over the titles with a vector. None for a
    /// title nobody rated.
    pub fn day_one(&self, tmdb_id: i64) -> Option<f64> {
        let z = self.scalar_z(tmdb_id)?;
        Some(self.day_one[0] * z[0] + self.day_one[1] * z[1])
    }

    /// (quality, log count) of a rated title, standardized over the titles
    /// with a vector: what [`day_one`](Self::day_one) weighs.
    pub fn scalar_z(&self, tmdb_id: i64) -> Option<[f64; 2]> {
        let &(q, lc) = self.scalars.get(&tmdb_id)?;
        let [(mq, sq), (mc, sc)] = self.scalar_stats;
        Some([(f64::from(q) - mq) / sq, (f64::from(lc) - mc) / sc])
    }

    /// A public user's judgments as a household: 3 stars and up are its
    /// positives, 2 and down its negatives.
    pub fn household_of(&self, events: &[Event]) -> Household {
        let ids = |keep: fn(u8) -> bool| -> Vec<i64> {
            events
                .iter()
                .filter(|e| keep(e.stars2))
                .map(|e| e.tmdb)
                .collect()
        };
        let pos = self.rows(&ids(|s| s >= POSITIVE));
        let neg = self.rows(&ids(|s| s <= DISLIKED));
        self.fold_in(&pos, &neg)
    }

    /// Public rating count of a rated title.
    pub fn count(&self, tmdb_id: i64) -> f64 {
        self.scalars
            .get(&tmdb_id)
            .map_or(0.0, |s| 10f64.powf(f64::from(s.1)) - 1.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prior::movielens::{splitmix64, unit};

    #[test]
    fn lanes_give_the_scalar_dot_bit_for_bit() {
        let mut k = 0u64;
        let mut draw = |n: usize| -> Vec<f32> {
            (0..n)
                .map(|_| {
                    k += 1;
                    // One in eight a signed zero: a sum of nothing but
                    // negative zeros keeps its sign.
                    match splitmix64(k) % 16 {
                        0 => 0.0,
                        1 => -0.0,
                        _ => (unit(splitmix64(k)) * 2.0 - 1.0) as f32,
                    }
                })
                .collect()
        };
        for dim in [1, 2, 8, 64, 65] {
            for n in [0, 1, 7, 8, 9, 33] {
                let vectors: Vec<Vec<f32>> = (0..n).map(|_| draw(dim)).collect();
                let lanes = Lanes::new(dim, vectors.iter().map(Vec::as_slice));
                let q = draw(dim);
                let mut out = vec![1.0; 3];
                lanes.dots(&q, &mut out);
                let bits = |v: Vec<f32>| v.into_iter().map(f32::to_bits).collect::<Vec<_>>();
                let want = vectors.iter().map(|v| dot(&q, v)).collect();
                assert_eq!(bits(out), bits(want), "{n} x {dim}");
            }
        }
    }
}
