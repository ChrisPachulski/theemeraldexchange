//! ranker_prior: the ranker plus a public-ratings prior (crate::prior).
//!
//! The ranker knows a title only by its TMDB metadata, so two films with no
//! shared cast, crew, keywords or wording look unrelated however often the
//! same people watch both. This recipe adds what public users did together:
//!
//! * five features beside the ranker's eighteen ([`PRIOR_FEATURES`]):
//!   the candidate's affinity to the household's folded-in vector (library +
//!   likes, minus dislikes and vetoes), its nearest positive in co-engagement
//!   space, public quality, public popularity, and a missing-vector flag;
//! * co-engagement neighbours as one more candidate source beside the
//!   ranker's (films only: the dataset has no shows);
//! * day-one picks: a household with a library but no judgments is ranked
//!   with the starting weights (the folded-in prior beside the content
//!   features), and one with nothing at all by public quality and
//!   popularity, instead of the trending fallback.
//!
//! A title without a prior vector has no affinity and no neighbour value:
//! those are missing (NaN), standardize to the household's mean, and the
//! `prior_missing` weight carries whatever being unknown to the dataset means
//! for this household. They are never read as zero.
//!
//! The five new columns are standardized by the public mean and spread they
//! were calibrated with, and their weights are ridge-shrunk (`prior_ridge`,
//! stronger than the content features' `ridge`) toward the weights learned
//! from public users at build time. A household with a few dozen judgments
//! so adjusts a sensible prior instead of estimating five more scales and
//! fitting five more free parameters. (A file without a calibration falls
//! back to the household's own scale and built-in starting weights.)
//!
//! With no prior loaded for the kind this is the ranker, call for call: same
//! candidates, scores, slate and fallbacks (the diag gains one
//! `"prior": "not_loaded"` entry). It is registered but never selected by
//! itself: the default recipe stays what it was, and the nightly tuner may
//! recommend it but never switches it on; only the owner activating it in
//! model_config does.

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::time::Instant;

use serde_json::{Map, Value, json};
use sqlx::SqlitePool;

use super::ranker::{
    self, Catalog, MAX_TRAIN_PER_CLASS, MODEL_TTL, NF, Refs, Signals, SlateParams, eligible,
    pick_slate, py_round,
};
use super::{Caches, Def, P, RecipeResult, cold_start_result, diag};
use crate::config::Config;
use crate::context::{UserContext, get_active_model_config};
use crate::prior::index::{FEATURES as PRIOR_FEATURES, Household, Lanes, NP, Own, PriorIndex, dot};
use crate::prior::logit::{fit_logistic, standardize, zscore};
use crate::rng::Generator;
use crate::{Error, Result};

pub const NAME: &str = "ranker_prior";

/// The ranker's params (same names, same defaults) plus the prior's two.
pub const DEFAULTS: &[(&str, Def)] = &[
    ("pool_size", Def::Int(600)),
    ("interest_clusters", Def::Int(12)),
    ("min_vote_count", Def::Int(50)),
    ("ridge", Def::Float(10.0)),
    ("calibration", Def::Float(0.3)),
    ("redundancy", Def::Float(0.1)),
    ("fresh_share", Def::Float(0.25)),
    ("kids_genre_cap", Def::Float(0.35)),
    ("personalized_threshold", Def::Float(0.55)),
    // Pull of the five prior weights toward their public calibration
    // (units: one balanced sample, as `ridge`).
    ("prior_ridge", Def::Float(20.0)),
    // Co-engagement candidates added to the ranker's pool.
    ("prior_candidates", Def::Int(200)),
];

/// The ranker's features, then the prior's.
pub const NX: usize = NF + NP;

/// Titles kept per cached candidate list: more than any request takes, so
/// the per-request eligibility filter still leaves enough.
const AFFINITY_KEEP: usize = 1500;
const INTEREST_KEEP: usize = 400;

pub fn feature_names() -> Vec<&'static str> {
    ranker::FEATURES
        .iter()
        .chain(PRIOR_FEATURES.iter())
        .copied()
        .collect()
}

// --- the household in prior space ------------------------------------------

/// The household folded into the prior, with its co-engagement candidate
/// lists: built once per change of its signals, reused by every request.
#[derive(Debug)]
pub struct State {
    key: u64,
    pub hh: Household,
    /// For each of `hh.pos`: that positive's column in `Refs::pos`.
    pos_col: Vec<usize>,
    /// Titles by descending affinity to the folded-in vector.
    by_affinity: Vec<i64>,
    /// Per interest (a cluster of the positives' vectors): its size and the
    /// titles nearest its centre.
    interests: Vec<(usize, Vec<i64>)>,
}

/// Index rows (ascending) of the catalog rows that have a prior vector.
fn prior_rows(index: &PriorIndex, cat: &Catalog, rows: &[usize]) -> Vec<usize> {
    index.rows(rows.iter().map(|r| &cat.ids[*r]))
}

fn state_key(index: &PriorIndex, pos: &[usize], neg: &[usize], k_max: usize) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (&index.generation, pos, neg, k_max).hash(&mut h);
    h.finish()
}

/// The `k` best index rows by their score `s`, best first (ties to the lower
/// row).
fn top_rows(s: &[f32], k: usize) -> Vec<usize> {
    let n = s.len();
    let mut idx: Vec<usize> = (0..n).collect();
    let by = |a: &usize, b: &usize| s[*b].total_cmp(&s[*a]).then(a.cmp(b));
    let k = k.min(n);
    if k > 0 && k < n {
        idx.select_nth_unstable_by(k - 1, by);
    }
    idx.truncate(k);
    idx.sort_by(by);
    idx
}

/// Spherical k-means over the positives' unit vectors, seeded evenly through
/// them (deterministic): (centre, size) per non-empty cluster.
fn interests(index: &PriorIndex, pos: &[usize], k: usize) -> Vec<(Vec<f32>, usize)> {
    let k = k.min(pos.len()).max(1);
    let mut cent: Vec<Vec<f32>> = (0..k)
        .map(|c| index.unit(pos[c * pos.len() / k]).to_vec())
        .collect();
    let mut assign = vec![usize::MAX; pos.len()];
    let mut sims = Vec::new();
    for _ in 0..15 {
        let lanes = Lanes::new(index.dim, cent.iter().map(Vec::as_slice));
        let mut moved = false;
        for (a, &r) in assign.iter_mut().zip(pos) {
            lanes.dots(index.unit(r), &mut sims);
            let mut best = (0, f32::NEG_INFINITY);
            for (c, &s) in sims.iter().enumerate() {
                if s > best.1 {
                    best = (c, s);
                }
            }
            moved |= *a != best.0;
            *a = best.0;
        }
        if !moved {
            // The same clusters give the same centres from here on.
            break;
        }
        for (c, centre) in cent.iter_mut().enumerate() {
            let mut sum = vec![0f32; index.dim];
            let mut n = 0;
            for (_, &r) in assign.iter().zip(pos).filter(|(a, _)| **a == c) {
                sum.iter_mut().zip(index.unit(r)).for_each(|(s, v)| *s += v);
                n += 1;
            }
            let norm = dot(&sum, &sum).sqrt();
            if n > 0 && norm > 1e-9 {
                *centre = sum.into_iter().map(|v| v / norm).collect();
            }
        }
    }
    let mut sizes = vec![0usize; k];
    assign.iter().for_each(|a| sizes[*a] += 1);
    cent.into_iter()
        .zip(sizes)
        .filter(|(_, n)| *n > 0)
        .collect()
}

/// Fold the household in and rank its co-engagement candidates.
pub fn state(index: &PriorIndex, cat: &Catalog, refs: &Refs, k_max: usize) -> State {
    let pos = prior_rows(index, cat, &refs.pos);
    let neg = prior_rows(index, cat, &refs.neg);
    build_state(index, cat, refs, k_max, pos, neg)
}

fn build_state(
    index: &PriorIndex,
    cat: &Catalog,
    refs: &Refs,
    k_max: usize,
    pos: Vec<usize>,
    neg: Vec<usize>,
) -> State {
    let key = state_key(index, &pos, &neg, k_max);
    let hh = index.fold_in(&pos, &neg);
    let pos_col = hh
        .pos
        .iter()
        .map(|r| refs.pos_col[&cat.row[&index.ids[*r]]])
        .collect();
    let n = index.ids.len();
    let ids = |rows: Vec<usize>| rows.into_iter().map(|r| index.ids[r]).collect::<Vec<_>>();
    let (by_affinity, clusters) = if hh.pos.is_empty() {
        (Vec::new(), Vec::new())
    } else {
        let k = k_max.min((hh.pos.len() / 25).max(1));
        let affinity: Vec<f32> = (0..n).map(|r| index.score(&hh, r)).collect();
        let clusters = interests(index, &hh.pos, k);
        let lanes = Lanes::new(index.dim, clusters.iter().map(|c| c.0.as_slice()));
        let mut near = vec![Vec::with_capacity(n); clusters.len()];
        let mut sims = Vec::new();
        for r in 0..n {
            lanes.dots(index.unit(r), &mut sims);
            near.iter_mut().zip(&sims).for_each(|(v, s)| v.push(*s));
        }
        (
            ids(top_rows(&affinity, AFFINITY_KEEP)),
            clusters
                .iter()
                .zip(&near)
                .map(|((_, size), s)| (*size, ids(top_rows(s, INTEREST_KEEP))))
                .collect(),
        )
    };
    State {
        key,
        hh,
        pos_col,
        by_affinity,
        interests: clusters,
    }
}

// --- features ----------------------------------------------------------------

/// The ranker's feature rows extended with the prior's, and the ranker's
/// affinity to each positive raised to the co-engagement cosine where that
/// is higher (so a co-engaged neighbour can be the "because you have").
pub fn features(
    cat: &Catalog,
    refs: &Refs,
    index: &PriorIndex,
    st: &State,
    rows: &[usize],
) -> (Vec<[f64; NX]>, Vec<Vec<f32>>) {
    let (base, mut affinity) = ranker::features(cat, refs, rows);
    let lanes = index.lanes(&st.hh);
    let mut cos = Vec::new();
    let xs = rows
        .iter()
        .zip(&base)
        .zip(&mut affinity)
        .map(|((&r, b), aff)| {
            let own = if refs.pos_col.contains_key(&r) {
                Own::Positive
            } else if refs.neg_col.contains_key(&r) {
                Own::Negative
            } else {
                Own::No
            };
            let pf = index.features_lanes(&st.hh, &lanes, cat.ids[r], own, &mut cos);
            for (c, &col) in cos.iter().zip(&st.pos_col) {
                if aff[col].is_finite() {
                    aff[col] = aff[col].max(*c);
                }
            }
            let mut x = [0f64; NX];
            x[..NF].copy_from_slice(b);
            x[NF..].copy_from_slice(&pf);
            x
        })
        .collect();
    (xs, affinity)
}

// --- per-household model -----------------------------------------------------

#[derive(Debug)]
pub struct Model {
    /// Standardized weights, bias last.
    pub w: [f64; NX + 1],
    pub mean: [f64; NX],
    pub std: [f64; NX],
    pub n_pos: usize,
    pub n_neg: usize,
    pub train_auc: f64,
    pub fitted_at: Instant,
    pub ridge: f64,
    pub prior_ridge: f64,
    /// The prior it was fitted against.
    pub generation: String,
}

impl Model {
    /// A missing value standardizes to 0: the household's mean.
    pub fn z(&self, x: &[f64; NX]) -> f64 {
        (0..NX)
            .map(|c| zscore(x[c], self.mean[c], self.std[c]) * self.w[c])
            .sum::<f64>()
            + self.w[NX]
    }

    /// The content half as a ranker model (the cheap candidate stage reads
    /// only the ranker's columns).
    fn base(&self) -> ranker::Model {
        let mut w = [0f64; NF + 1];
        w[..NF].copy_from_slice(&self.w[..NF]);
        w[NF] = self.w[NX];
        ranker::Model {
            w,
            mean: std::array::from_fn(|c| self.mean[c]),
            std: std::array::from_fn(|c| self.std[c]),
            n_pos: self.n_pos,
            n_neg: self.n_neg,
            train_auc: self.train_auc,
            fitted_at: self.fitted_at,
            ridge: self.ridge,
        }
    }
}

/// The weights a household starts from: the ranker's, then the prior's
/// public calibration.
fn start_weights(index: &PriorIndex) -> [f64; NX + 1] {
    let mut w = [0f64; NX + 1];
    w[..NF].copy_from_slice(&ranker::PRIOR);
    w[NF..NX].copy_from_slice(&index.weights);
    w
}

/// Fit the household model from scratch (no cache): the ranker's fit over
/// the same sampled judgments and leave-self-out features, with the five
/// prior columns shrunk by `prior_ridge` toward their calibration.
pub fn fit_model(
    sub: &str,
    cat: &Catalog,
    refs: &Refs,
    index: &PriorIndex,
    st: &State,
    ridge: f64,
    prior_ridge: f64,
) -> Model {
    let (n_pos, n_neg) = (refs.pos.len(), refs.neg.len());
    let seed = sub.chars().count() * 7919 + n_pos * 31 + n_neg;
    let mut rng = Generator::new(seed as u128);
    let mut sample = |v: &[usize]| -> Vec<usize> {
        if v.len() <= MAX_TRAIN_PER_CLASS {
            v.to_vec()
        } else {
            rng.choice(v.len(), MAX_TRAIN_PER_CLASS)
                .into_iter()
                .map(|i| v[i])
                .collect()
        }
    };
    let pos = sample(&refs.pos);
    let neg = sample(&refs.neg);
    let rows: Vec<usize> = pos.iter().chain(&neg).copied().collect();
    let y: Vec<f64> = (0..rows.len())
        .map(|i| f64::from(u8::from(i < pos.len())))
        .collect();
    let (x, _) = features(cat, refs, index, st, &rows);
    let (mut mean, mut std) = standardize(&x);
    // The prior columns keep the public scale their starting weights were
    // calibrated on, where the file carries one.
    if let Some((m, s)) = &index.stats {
        mean[NF..].copy_from_slice(m);
        std[NF..].copy_from_slice(s);
    }
    let xs: Vec<Vec<f64>> = x
        .iter()
        .map(|r| (0..NX).map(|c| zscore(r[c], mean[c], std[c])).collect())
        .collect();
    let target = start_weights(index);
    let both = !pos.is_empty() && !neg.is_empty();
    let w = if both {
        let mut reg = [ridge; NX + 1];
        reg[NF..NX].fill(prior_ridge);
        reg[NX] = 1e-6;
        let fit = fit_logistic(&xs, &y, &reg, &target);
        std::array::from_fn(|c| fit[c])
    } else {
        target
    };
    let train_auc = if both {
        let s: Vec<f64> = xs
            .iter()
            .map(|r| (0..NX).map(|c| r[c] * w[c]).sum())
            .collect();
        ranker::auc(&s, &y)
    } else {
        f64::NAN
    };
    Model {
        w,
        mean,
        std,
        n_pos,
        n_neg,
        train_auc,
        fitted_at: Instant::now(),
        ridge,
        prior_ridge,
        generation: index.generation.clone(),
    }
}

impl Caches {
    /// The kind's loaded prior, None when there is none. Requests never
    /// revalidate it; `refresh` (the hourly warm) reloads when a different
    /// prior was imported.
    pub async fn prior(
        &self,
        pool: &SqlitePool,
        kind: &'static str,
        refresh: bool,
    ) -> Result<Option<Arc<PriorIndex>>> {
        let hit = self.priors.lock().unwrap().get(kind).cloned();
        if let Some((_, p)) = &hit
            && !refresh
        {
            return Ok(p.clone());
        }
        let generation = crate::prior::store::generation(pool, kind).await?;
        if let Some((g, p)) = &hit
            && *g == generation
        {
            return Ok(p.clone());
        }
        let index = crate::prior::store::load_index(pool, kind)
            .await?
            .map(Arc::new);
        if let Some(i) = &index {
            tracing::info!(
                "ranker_prior: prior loaded: kind={kind} dataset={} vectors={}",
                i.dataset,
                i.ids.len()
            );
        }
        let generation = index.as_ref().map(|i| i.generation.clone());
        self.priors
            .lock()
            .unwrap()
            .insert(kind, (generation, index.clone()));
        Ok(index)
    }

    /// The household's fold-in and candidate lists, rebuilt only when its
    /// signals (or the prior) changed.
    fn prior_state(
        &self,
        sub: &str,
        kind: &'static str,
        index: &PriorIndex,
        cat: &Catalog,
        refs: &Refs,
        k_max: usize,
    ) -> Arc<State> {
        let pos = prior_rows(index, cat, &refs.pos);
        let neg = prior_rows(index, cat, &refs.neg);
        let cache_key = (sub.to_string(), kind);
        let key = state_key(index, &pos, &neg, k_max);
        if let Some(s) = self.prior_states.lock().unwrap().get(&cache_key)
            && s.key == key
        {
            return s.clone();
        }
        let s = Arc::new(build_state(index, cat, refs, k_max, pos, neg));
        self.prior_states
            .lock()
            .unwrap()
            .insert(cache_key, s.clone());
        s
    }

    /// The household's fitted weights, with the ranker's refit rules (TTL,
    /// a ridge change, judgment-count drift) plus a change of prior.
    #[allow(clippy::too_many_arguments)]
    fn prior_model(
        &self,
        sub: &str,
        kind: &'static str,
        cat: &Catalog,
        refs: &Refs,
        index: &PriorIndex,
        st: &State,
        ridge: f64,
        prior_ridge: f64,
    ) -> Arc<Model> {
        let key = (sub.to_string(), kind);
        let (n_pos, n_neg) = (refs.pos.len(), refs.neg.len());
        if let Some(m) = self.prior_models.lock().unwrap().get(&key)
            && m.ridge == ridge
            && m.prior_ridge == prior_ridge
            && m.generation == index.generation
            && m.fitted_at.elapsed() < MODEL_TTL
            && ((m.n_pos.abs_diff(n_pos) + m.n_neg.abs_diff(n_neg)) as f64)
                < 10f64.max(0.02 * (n_pos + n_neg) as f64)
        {
            return m.clone();
        }
        let _fit = self.model_fit.lock().unwrap();
        let m = Arc::new(fit_model(sub, cat, refs, index, st, ridge, prior_ridge));
        tracing::info!(
            "ranker_prior model fit: kind={kind} pos={n_pos} neg={n_neg} train_auc={:.3}",
            m.train_auc
        );
        self.prior_models.lock().unwrap().insert(key, m.clone());
        m
    }
}

/// The hourly warm: only while the active model_config is this recipe.
pub async fn warm_if_active(pool: &SqlitePool, config: &Config, caches: &Caches) -> Result<()> {
    if get_active_model_config(pool, config).await?.1 == NAME {
        ranker::warm(pool, caches).await?;
        for kind in ["movie", "tv"] {
            caches.prior(pool, kind, true).await?;
        }
    }
    Ok(())
}

// --- candidates --------------------------------------------------------------

/// The ranker's candidates fused with the prior's: the eligible titles
/// nearest the folded-in vector (half of `extra`) and nearest each interest
/// of the positives in co-engagement space (the rest, by sqrt of interest
/// size). Rows ascending, with the per-source counts.
#[allow(clippy::too_many_arguments)]
pub fn candidates(
    cat: &Catalog,
    refs: &Refs,
    model: &Model,
    ok: &[bool],
    pool: usize,
    k_max: usize,
    st: &State,
    extra: usize,
) -> (Vec<usize>, Map<String, Value>) {
    let base = ranker::candidates(cat, refs, &model.base(), ok, pool, k_max);
    fuse(cat, ok, st, extra, base)
}

/// The ranker's candidates (`rows` and their source counts) plus the prior's.
fn fuse(
    cat: &Catalog,
    ok: &[bool],
    st: &State,
    extra: usize,
    (rows, mut src): (Vec<usize>, Map<String, Value>),
) -> (Vec<usize>, Map<String, Value>) {
    if rows.is_empty() {
        return (rows, src);
    }
    let mut picked: HashSet<usize> = rows.into_iter().collect();
    let before = picked.len();
    let mut take = |ids: &[i64], quota: usize| {
        ids.iter()
            .filter_map(|t| cat.row.get(t).copied())
            .filter(|r| ok[*r])
            .take(quota)
            .for_each(|r| {
                picked.insert(r);
            });
    };
    take(&st.by_affinity, extra / 2);
    let roots: Vec<f64> = st.interests.iter().map(|i| (i.0 as f64).sqrt()).collect();
    let total: f64 = roots.iter().sum::<f64>().max(1e-9);
    for ((_, near), root) in st.interests.iter().zip(&roots) {
        let quota = (root / total * (extra - extra / 2) as f64).round() as usize;
        take(near, quota.max(1).min(extra));
    }
    let mut rows: Vec<usize> = picked.into_iter().collect();
    rows.sort_unstable();
    src.insert("prior".into(), json!(rows.len() - before));
    src.insert("pool".into(), json!(rows.len()));
    (rows, src)
}

/// Day one with nothing to fold in: every eligible title by the ranker's
/// starting weights on the household-free content features (rating, votes,
/// vote rate, popularity; each standardized over the eligible titles) plus
/// the public quality / popularity prior. A title the public never rated
/// gets that prior's mean (0), so new releases still compete on content.
/// Returns the best `pool` rows (ascending) and their scores.
pub fn day_one(
    cat: &Catalog,
    index: &PriorIndex,
    ok: &[bool],
    pool: usize,
) -> (Vec<usize>, Vec<f64>) {
    let elig: Vec<usize> = (0..ok.len()).filter(|r| ok[*r]).collect();
    let cols: [(&[f64], f64); 4] = [
        (&cat.rating, ranker::PRIOR[13]),
        (&cat.log_votes, ranker::PRIOR[14]),
        (&cat.log_vote_rate, ranker::PRIOR[15]),
        (&cat.log_pop, ranker::PRIOR[16]),
    ];
    let mut z = vec![0f64; elig.len()];
    for (col, w) in cols {
        let vals: Vec<[f64; 1]> = elig.iter().map(|r| [col[*r]]).collect();
        let (mean, std) = standardize(&vals);
        for (zi, v) in z.iter_mut().zip(&vals) {
            *zi += w * zscore(v[0], mean[0], std[0]);
        }
    }
    for (zi, &r) in z.iter_mut().zip(&elig) {
        *zi += index.day_one(cat.ids[r]).unwrap_or(0.0);
    }
    let mut order: Vec<usize> = (0..elig.len()).collect();
    order.sort_by(|a, b| z[*b].total_cmp(&z[*a]).then(a.cmp(b)));
    order.truncate(pool);
    order.sort_unstable();
    (
        order.iter().map(|i| elig[*i]).collect(),
        order.iter().map(|i| z[*i]).collect(),
    )
}

// --- recipe entry points -----------------------------------------------------

enum Stage {
    EmptyPool,
    DayOne {
        picked: Vec<ranker::Picked>,
        pool: usize,
    },
    Picked {
        picked: Vec<ranker::Picked>,
        src: Map<String, Value>,
        n_pos: usize,
        n_neg: usize,
        with_vector: usize,
        folded: usize,
        model: Arc<Model>,
    },
}

pub(super) async fn score(
    pool: &SqlitePool,
    caches: &Arc<Caches>,
    ctx: &UserContext,
    n: usize,
    p: &P<'_>,
) -> Result<RecipeResult> {
    let Some(index) = caches.prior(pool, ctx.kind, false).await? else {
        // No prior for this kind: the ranker, unchanged.
        let mut r = ranker::score(pool, caches, ctx, n, p).await?;
        r.diag.insert("prior".into(), json!("not_loaded"));
        return Ok(r);
    };
    let min_votes = p.int("min_vote_count");
    let cat = caches.catalog(pool, ctx.kind, false).await?;
    let sig = Signals::from(ctx);
    let ridge = p.num("ridge");
    let prior_ridge = p.num("prior_ridge");
    let pool_size = p.int("pool_size").max(0) as usize;
    let k_max = p.int("interest_clusters").max(0) as usize;
    let extra = p.int("prior_candidates").max(0) as usize;
    let sp = SlateParams {
        calibration: p.num("calibration"),
        redundancy: p.num("redundancy"),
        kids_genre_cap: p.num("kids_genre_cap"),
        fresh_share: p.num("fresh_share"),
    };
    let caches2 = caches.clone();
    let index2 = index.clone();
    let staged = tokio::task::spawn_blocking(move || {
        let index = index2;
        let refs = sig.refs(&cat);
        let ok = eligible(&sig, &cat, min_votes);
        if refs.pos.is_empty() {
            let (rows, z) = day_one(&cat, &index, &ok, pool_size);
            if rows.is_empty() {
                return Stage::EmptyPool;
            }
            let none = vec![Vec::new(); rows.len()];
            return Stage::DayOne {
                picked: pick_slate(&cat, &refs, &rows, &z, &none, n, &sp),
                pool: rows.len(),
            };
        }
        let st = caches2.prior_state(&sig.sub, sig.kind, &index, &cat, &refs, k_max);
        let model = caches2.prior_model(
            &sig.sub,
            sig.kind,
            &cat,
            &refs,
            &index,
            &st,
            ridge,
            prior_ridge,
        );
        let near = caches2.near(&sig.sub, sig.kind, &cat, &refs, k_max, pool_size);
        let base = ranker::candidates_near(&cat, &refs, &model.base(), &ok, pool_size, &near);
        let (rows, src) = fuse(&cat, &ok, &st, extra, base);
        if rows.is_empty() {
            return Stage::EmptyPool;
        }
        let (x, affinity) = features(&cat, &refs, &index, &st, &rows);
        let z: Vec<f64> = x.iter().map(|x| model.z(x)).collect();
        Stage::Picked {
            picked: pick_slate(&cat, &refs, &rows, &z, &affinity, n, &sp),
            src,
            n_pos: refs.pos.len(),
            n_neg: refs.neg.len(),
            with_vector: x.iter().filter(|x| x[NX - 1] == 0.0).count(),
            folded: st.hh.pos.len(),
            model,
        }
    })
    .await
    .map_err(|e| Error::Invalid(format!("ranker_prior panicked: {e}")))?;

    let tau = p.num("personalized_threshold") as f32;
    let about = json!({
        "dataset": index.dataset, "vectors": index.ids.len(), "calibrated": index.calibrated,
    });
    match staged {
        Stage::EmptyPool if ctx.positive_centroid().is_none() => {
            cold_start_result(pool, ctx, n, min_votes, "cold_start").await
        }
        Stage::EmptyPool => Ok(RecipeResult {
            items: Vec::new(),
            diag: diag(json!({ "path": "empty_pool", "prior": about })),
        }),
        Stage::DayOne { picked, pool: size } => {
            let (picked, items) = ranker::items(pool, ctx, tau, picked).await?;
            Ok(RecipeResult {
                diag: diag(json!({
                    "path": "prior_day_one",
                    "pool": size,
                    "prior": about,
                    "kids_returned": picked.iter().filter(|c| c.kids).count(),
                    "fresh_returned": picked.iter().filter(|c| c.fresh).count(),
                    "returned": items.len(),
                })),
                items,
            })
        }
        Stage::Picked {
            picked,
            src,
            n_pos,
            n_neg,
            with_vector,
            folded,
            model,
        } => {
            let (picked, items) = ranker::items(pool, ctx, tau, picked).await?;
            let weights: Map<String, Value> = feature_names()
                .iter()
                .zip(model.w)
                .map(|(f, w)| (f.to_string(), json!(py_round(w, 3))))
                .collect();
            let mut about = about;
            about["household_vectors"] = json!(folded);
            about["pool_with_vector"] = json!(with_vector);
            let mut d = diag(json!({ "path": NAME }));
            d.extend(src);
            d.extend(diag(json!({
                "pos": n_pos,
                "neg": n_neg,
                "train_auc": py_round(model.train_auc, 4),
                "model_age_s": model.fitted_at.elapsed().as_secs_f64().round_ties_even() as i64,
                "weights": weights,
                "prior": about,
                "kids_returned": picked.iter().filter(|c| c.kids).count(),
                "fresh_returned": picked.iter().filter(|c| c.fresh).count(),
                "returned": items.len(),
            })));
            Ok(RecipeResult { items, diag: d })
        }
    }
}

/// Model scores for explicit tmdb ids (the offline eval's hook). Without a
/// loaded prior these are the ranker's; without positives, none (as the
/// ranker).
pub async fn score_ids(
    pool: &SqlitePool,
    caches: &Arc<Caches>,
    ctx: &UserContext,
    ids: &[i64],
    params: &super::Params,
) -> Result<HashMap<i64, f64>> {
    let Some(index) = caches.prior(pool, ctx.kind, false).await? else {
        return ranker::score_ids(pool, caches, ctx, ids, params).await;
    };
    let p = P {
        defaults: DEFAULTS,
        params,
    };
    let (ridge, prior_ridge) = (p.num("ridge"), p.num("prior_ridge"));
    let k_max = p.int("interest_clusters").max(0) as usize;
    let cat = caches.catalog(pool, ctx.kind, false).await?;
    let sig = Signals::from(ctx);
    let ids = ids.to_vec();
    let caches2 = caches.clone();
    tokio::task::spawn_blocking(move || {
        let refs = sig.refs(&cat);
        let rows: Vec<usize> = ids.iter().filter_map(|t| cat.row.get(t).copied()).collect();
        if rows.is_empty() || refs.pos.is_empty() {
            return HashMap::new();
        }
        let st = caches2.prior_state(&sig.sub, sig.kind, &index, &cat, &refs, k_max);
        let model = caches2.prior_model(
            &sig.sub,
            sig.kind,
            &cat,
            &refs,
            &index,
            &st,
            ridge,
            prior_ridge,
        );
        let (x, _) = features(&cat, &refs, &index, &st, &rows);
        rows.iter()
            .zip(&x)
            .map(|(r, x)| (cat.ids[*r], model.z(x)))
            .collect()
    })
    .await
    .map_err(|e| Error::Invalid(format!("ranker_prior panicked: {e}")))
}

#[cfg(test)]
mod reference;
#[cfg(test)]
mod speed_tests;
#[cfg(test)]
mod tests;
