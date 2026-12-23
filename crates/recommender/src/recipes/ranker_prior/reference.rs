//! ranker_prior's request path before it was made faster (see
//! ranker/reference.rs). Its prior features go through
//! `PriorIndex::features_cos`, which is unchanged.

use super::*;
use crate::recipes::ranker::reference as old;

/// The ranker's feature rows extended with the prior's, and the ranker's
/// affinity to each positive raised to the co-engagement cosine where that
/// is higher (so a co-engaged neighbour can be the "because you have").
pub(in crate::recipes) fn features(
    cat: &Catalog,
    refs: &Refs,
    index: &PriorIndex,
    st: &State,
    rows: &[usize],
) -> (Vec<[f64; NX]>, Vec<Vec<f32>>) {
    let (base, mut affinity) = old::features(cat, refs, rows);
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
            let pf = index.features_cos(&st.hh, cat.ids[r], own, Some(&mut cos));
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

/// Fit the household model from scratch (no cache): the ranker's fit over
/// the same sampled judgments and leave-self-out features, with the five
/// prior columns shrunk by `prior_ridge` toward their calibration.
pub(in crate::recipes) fn fit_model(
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

/// The ranker's candidates fused with the prior's: the eligible titles
/// nearest the folded-in vector (half of `extra`) and nearest each interest
/// of the positives in co-engagement space (the rest, by sqrt of interest
/// size). Rows ascending, with the per-source counts.
#[allow(clippy::too_many_arguments)]
pub(in crate::recipes) fn candidates(
    cat: &Catalog,
    refs: &Refs,
    model: &Model,
    ok: &[bool],
    pool: usize,
    k_max: usize,
    st: &State,
    extra: usize,
) -> (Vec<usize>, Map<String, Value>) {
    let (rows, mut src) = old::candidates(cat, refs, &model.base(), ok, pool, k_max);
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
