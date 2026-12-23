//! The ranker's request path as it was before it was made faster, kept word
//! for word as the reference the equivalence tests and the timed comparison
//! run against. Test-only; never edit it to make a test pass.

use std::collections::{HashMap, HashSet};
use std::time::Instant;

use serde_json::{Map, Value, json};

use super::*;

/// Column sums of `rows`.
fn col_sums(m: &Sparse, rows: impl Iterator<Item = usize>) -> Vec<f32> {
    let mut out = vec![0f32; m.ncols];
    for r in rows {
        for &(c, v) in &m.rows[r] {
            out[c] += v;
        }
    }
    out
}

fn z_cheap(m: &Model, x: &[f64; 8]) -> f64 {
    CHEAP
        .enumerate()
        .map(|(i, c)| (x[i] - m.mean[c]) / m.std[c] * m.w[c])
        .sum()
}

pub(in crate::recipes) fn dot(a: &[f32], b: &[f32]) -> f32 {
    let mut acc = [0f64; 8];
    let (ca, cb) = (a.chunks_exact(8), b.chunks_exact(8));
    let tail: f64 = ca
        .remainder()
        .iter()
        .zip(cb.remainder())
        .map(|(x, y)| f64::from(*x) * f64::from(*y))
        .sum();
    for (x, y) in ca.zip(cb) {
        for i in 0..8 {
            acc[i] += f64::from(x[i]) * f64::from(y[i]);
        }
    }
    (acc.iter().sum::<f64>() + tail) as f32
}

/// log P(cat | P) - log P(cat | N) per category, plus the leave-self-out
/// variants for a member of P or of N. Each class's rate is smoothed toward
/// the category's catalog share with a prior sized to that class (an empty
/// class's rate is the share itself), and the result is shrunk by the
/// category's evidence. float32, as numpy computed it.
pub(in crate::recipes) fn logodds(m: &Sparse, pos: &[usize], neg: &[usize]) -> [Vec<f32>; 3] {
    let nrows = m.rows.len().max(1) as f32;
    let share: Vec<f32> = m
        .col_sums(0..m.rows.len())
        .iter()
        .map(|s| s / nrows)
        .collect();
    let cp = col_sums(m, pos.iter().copied());
    let cn = col_sums(m, neg.iter().copied());
    let (n_p, n_n) = (pos.len() as f64, neg.len() as f64);
    let rate = |c: f32, n: f64, s: f32| -> f32 {
        if n > 0.0 {
            (c + (LOGODDS_PRIOR * n) as f32 * s) / ((1.0 + LOGODDS_PRIOR) * n) as f32
        } else {
            s
        }
    };
    let lo = |cp: &[f32], n_p: f64, cn: &[f32], n_n: f64| -> Vec<f32> {
        (0..share.len())
            .map(|c| {
                let raw = (rate(cp[c], n_p, share[c]) / rate(cn[c], n_n, share[c])).ln();
                let evidence = cp[c] + cn[c];
                let v = if evidence > 0.0 { nan_to_num(raw) } else { 0.0 };
                v * evidence / (evidence + LOGODDS_EVIDENCE)
            })
            .collect()
    };
    let minus = |c: &[f32]| c.iter().map(|x| (x - 1.0).max(0.0)).collect::<Vec<_>>();
    [
        lo(&cp, n_p, &cn, n_n),
        lo(&minus(&cp), (n_p - 1.0).max(0.0), &cn, n_n),
        lo(&cp, n_p, &minus(&cn), (n_n - 1.0).max(0.0)),
    ]
}

pub(in crate::recipes) fn refs(
    cat: &Catalog,
    pos_ids: &HashSet<i64>,
    neg_ids: &HashSet<i64>,
) -> Refs {
    let rows = |ids: &mut dyn Iterator<Item = &i64>| -> Vec<usize> {
        let mut v: Vec<usize> = ids.filter_map(|t| cat.row.get(t).copied()).collect();
        v.sort_unstable();
        v
    };
    let pos = rows(&mut pos_ids.iter());
    let neg = rows(&mut neg_ids.iter().filter(|t| !pos_ids.contains(t)));
    Refs {
        pos_col: pos.iter().enumerate().map(|(j, r)| (*r, j)).collect(),
        neg_col: neg.iter().enumerate().map(|(j, r)| (*r, j)).collect(),
        lo_genre: logodds(&cat.genre, &pos, &neg),
        lo_lang: logodds(&cat.lang, &pos, &neg),
        lo_decade: logodds(&cat.decade, &pos, &neg),
        pos,
        neg,
    }
}

/// The row's mean category log-odds (the leave-self-out variant for a
/// member of P or N).
pub(in crate::recipes) fn mean_logodds(
    m: &Sparse,
    r: usize,
    lo: &[Vec<f32>; 3],
    variant: usize,
) -> f32 {
    let row = &m.rows[r];
    let per: f32 = row.iter().map(|&(c, v)| v * lo[variant][c]).sum();
    let count: f32 = row.iter().map(|e| e.1).sum();
    per / count.max(1.0)
}

/// The eight cheap features (genre_lo .. age) of catalog row `r`.
pub(in crate::recipes) fn cheap(cat: &Catalog, refs: &Refs, r: usize, variant: usize) -> [f64; 8] {
    [
        f64::from(mean_logodds(&cat.genre, r, &refs.lo_genre, variant)),
        f64::from(mean_logodds(&cat.lang, r, &refs.lo_lang, variant)),
        f64::from(mean_logodds(&cat.decade, r, &refs.lo_decade, variant)),
        cat.rating[r],
        cat.log_votes[r],
        cat.log_vote_rate[r],
        cat.log_pop[r],
        cat.age[r],
    ]
}

/// Row max and top-k mean with the row's own column set to `fill`.
pub(in crate::recipes) fn sim_stats(sim: &[f32], own: Option<usize>, fill: f32) -> (f32, f32) {
    if sim.is_empty() {
        return (0.0, 0.0);
    }
    let mut s = sim.to_vec();
    if let Some(c) = own {
        s[c] = fill;
    }
    let k = TOPK.min(s.len());
    let mut top: Vec<f32> = Vec::with_capacity(k + 1);
    for &v in &s {
        if top.len() < k || v > top[k - 1] {
            let at = top.partition_point(|t| *t >= v);
            top.insert(at, v);
            top.truncate(k);
        }
    }
    let mean = (top.iter().map(|v| f64::from(*v)).sum::<f64>() / k as f64) as f32;
    (top[0], mean)
}

/// column -> [(reference index, value)] over the reference rows.
pub(in crate::recipes) fn inverted(
    m: &Sparse,
    refs: &[usize],
) -> HashMap<usize, Vec<(usize, f32)>> {
    let mut inv: HashMap<usize, Vec<(usize, f32)>> = HashMap::new();
    for (j, &r) in refs.iter().enumerate() {
        for &(c, v) in &m.rows[r] {
            inv.entry(c).or_default().push((j, v));
        }
    }
    inv
}

/// The overlap (sparse dot, float32) of catalog row `r` with every reference.
pub(in crate::recipes) fn overlap(
    m: &Sparse,
    r: usize,
    inv: &HashMap<usize, Vec<(usize, f32)>>,
    n_refs: usize,
) -> Vec<f32> {
    let mut out = vec![0f32; n_refs];
    for &(c, v) in &m.rows[r] {
        for &(j, w) in inv.get(&c).map(Vec::as_slice).unwrap_or(&[]) {
            out[j] += v * w;
        }
    }
    out
}

/// The feature rows of `rows`, plus each row's affinity to every positive
/// (content + half of each creator overlap, its own column -inf), which
/// names the "because you have" neighbours.
pub(in crate::recipes) fn features(
    cat: &Catalog,
    refs: &Refs,
    rows: &[usize],
) -> (Vec<[f64; NF]>, Vec<Vec<f32>>) {
    let mats = [&cat.cast, &cat.crew, &cat.kw];
    let inv_pos: Vec<_> = mats.iter().map(|m| inverted(m, &refs.pos)).collect();
    let inv_neg: Vec<_> = mats.iter().map(|m| inverted(m, &refs.neg)).collect();
    let (np_, nn) = (refs.pos.len(), refs.neg.len());
    let mut xs = Vec::with_capacity(rows.len());
    let mut affinity = Vec::with_capacity(rows.len());
    for &r in rows {
        let own_p = refs.pos_col.get(&r).copied();
        let own_n = refs.neg_col.get(&r).copied();
        let e = cat.emb(r);
        let s_pos: Vec<f32> = refs.pos.iter().map(|&p| dot(e, cat.emb(p))).collect();
        let s_neg: Vec<f32> = refs.neg.iter().map(|&q| dot(e, cat.emb(q))).collect();
        let (pos_max, pos_topk) = sim_stats(&s_pos, own_p, -1.0);
        let (neg_max, neg_topk) = sim_stats(&s_neg, own_n, -1.0);
        let mut x = [0f64; NF];
        x[0] = f64::from(pos_max);
        x[1] = f64::from(pos_topk);
        if nn > 0 {
            x[2] = f64::from((neg_max - pos_max).max(0.0));
            x[3] = f64::from((neg_topk - pos_topk).max(0.0));
        }
        let mut aff = s_pos;
        for (k, m) in mats.iter().enumerate() {
            let ov_pos = overlap(m, r, &inv_pos[k], np_);
            let ov_neg = overlap(m, r, &inv_neg[k], nn);
            x[4 + 2 * k] = f64::from(sim_stats(&ov_pos, own_p, 0.0).0);
            x[5 + 2 * k] = f64::from(sim_stats(&ov_neg, own_n, 0.0).0);
            aff.iter_mut().zip(&ov_pos).for_each(|(a, o)| *a += 0.5 * o);
        }
        let variant = if own_p.is_some() {
            1
        } else if own_n.is_some() {
            2
        } else {
            0
        };
        x[CHEAP].copy_from_slice(&cheap(cat, refs, r, variant));
        if let Some(c) = own_p {
            aff[c] = f32::NEG_INFINITY;
        }
        xs.push(x);
        affinity.push(aff);
    }
    (xs, affinity)
}

/// Fit the household model from scratch (no cache).
pub(in crate::recipes) fn fit_model(sub: &str, cat: &Catalog, refs: &Refs, ridge: f64) -> Model {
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
    let (x, _) = features(cat, refs, &rows);
    let n = x.len() as f64;
    let mut mean = [0f64; NF];
    let mut std = [0f64; NF];
    for c in 0..NF {
        mean[c] = x.iter().map(|r| r[c]).sum::<f64>() / n;
        let var = x.iter().map(|r| (r[c] - mean[c]).powi(2)).sum::<f64>() / n;
        std[c] = var.sqrt();
        if std[c] < 1e-9 {
            std[c] = 1.0;
        }
    }
    let xs: Vec<[f64; NF]> = x
        .iter()
        .map(|r| std::array::from_fn(|c| (r[c] - mean[c]) / std[c]))
        .collect();
    let both = !pos.is_empty() && !neg.is_empty();
    let w = if both {
        fit_logistic(&xs, &y, ridge)
    } else {
        let mut w = [0f64; NF + 1];
        w[..NF].copy_from_slice(&PRIOR);
        w
    };
    let train_auc = if both {
        let s: Vec<f64> = xs
            .iter()
            .map(|r| (0..NF).map(|c| r[c] * w[c]).sum())
            .collect();
        auc(&s, &y)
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
    }
}

/// Indices of the `k` largest of `v` (argpartition's set; ties to the
/// earlier index).
pub(in crate::recipes) fn top_k(v: &[f64], k: usize) -> Vec<usize> {
    let mut idx: Vec<usize> = (0..v.len()).collect();
    idx.sort_by(|a, b| v[*b].total_cmp(&v[*a]));
    idx.truncate(k);
    idx
}

/// Spherical k-means: (k unit centroids, cluster sizes).
pub(in crate::recipes) fn interests(
    cat: &Catalog,
    rows: &[usize],
    k: usize,
) -> (Vec<Vec<f32>>, Vec<usize>) {
    let k = k.min(rows.len()).max(1);
    let mut rng = Generator::new(0);
    let mut cent: Vec<Vec<f32>> = rng
        .choice(rows.len(), k)
        .into_iter()
        .map(|i| cat.emb(rows[i]).to_vec())
        .collect();
    let mut assign = vec![0usize; rows.len()];
    for _ in 0..15 {
        for (a, &r) in assign.iter_mut().zip(rows) {
            let e = cat.emb(r);
            *a = argmax(cent.iter().map(|c| f64::from(dot(e, c))));
        }
        for (c, centroid) in cent.iter_mut().enumerate() {
            let mut v: Option<Vec<f32>> = None;
            for (_, &r) in assign.iter().zip(rows).filter(|(a, _)| **a == c) {
                match &mut v {
                    None => v = Some(cat.emb(r).to_vec()),
                    Some(s) => s.iter_mut().zip(cat.emb(r)).for_each(|(a, b)| *a += b),
                }
            }
            if let Some(v) = v {
                let norm = (dot(&v, &v) as f64).sqrt() as f32;
                let norm = norm.max(EMBED_EPS);
                *centroid = v.into_iter().map(|x| x / norm).collect();
            }
        }
    }
    let mut sizes = vec![0usize; k];
    assign.iter().for_each(|a| sizes[*a] += 1);
    (cent, sizes)
}

/// Available, enough votes, not owned / vetoed / disliked / just shown /
/// liked, and not an exact owned title under another tmdb id.
pub(in crate::recipes) fn eligible(sig: &Signals, cat: &Catalog, min_votes: i64) -> Vec<bool> {
    let mut ok: Vec<bool> = (0..cat.ids.len())
        .map(|r| cat.available[r] && cat.vote_count[r] >= min_votes as f64)
        .collect();
    for set in [
        &sig.library,
        &sig.rejected,
        &sig.disliked,
        &sig.shown,
        &sig.liked,
    ] {
        for t in set {
            if let Some(&r) = cat.row.get(t) {
                ok[r] = false;
            }
        }
    }
    let owned: HashSet<&str> = sig
        .library
        .iter()
        .filter_map(|t| cat.row.get(t).and_then(|r| cat.key[*r].as_deref()))
        .collect();
    if !owned.is_empty() {
        for (o, k) in ok.iter_mut().zip(&cat.key) {
            if k.as_deref().is_some_and(|k| owned.contains(k)) {
                *o = false;
            }
        }
    }
    ok
}

/// The candidate rows (ascending) and the per-source counts.
pub(in crate::recipes) fn candidates(
    cat: &Catalog,
    refs: &Refs,
    model: &Model,
    ok: &[bool],
    pool: usize,
    k_max: usize,
) -> (Vec<usize>, Map<String, Value>) {
    let elig: Vec<usize> = (0..ok.len()).filter(|r| ok[*r]).collect();
    if elig.is_empty() {
        return (elig, Map::new());
    }
    let mut picked: HashSet<usize> = HashSet::new();
    // learned-cheap: the model's cheap half over every eligible title
    let cheap_score: Vec<f64> = elig
        .iter()
        .map(|&r| z_cheap(model, &cheap(cat, refs, r, 0)))
        .collect();
    let n_cheap = elig.len().min(pool / 2);
    picked.extend(top_k(&cheap_score, n_cheap).into_iter().map(|i| elig[i]));
    // multi-interest content neighbours, quota ~ sqrt(interest size)
    let k = k_max.min((refs.pos.len() / 25).max(1));
    let (cent, sizes) = interests(cat, &refs.pos, k);
    let roots: Vec<f64> = sizes.iter().map(|s| (*s as f64).sqrt()).collect();
    let total = roots.iter().sum::<f64>().max(f64::from(EMBED_EPS));
    for (c, centroid) in cent.iter().enumerate() {
        let share = roots[c] / total;
        let q = elig
            .len()
            .min(((share * (pool - n_cheap) as f64).round_ties_even() as usize).max(1));
        let sims: Vec<f64> = elig
            .iter()
            .map(|&r| f64::from(dot(cat.emb(r), centroid)))
            .collect();
        picked.extend(top_k(&sims, q).into_iter().map(|i| elig[i]));
    }
    // fresh: the best recent releases by the cheap model, so the slate's
    // fresh floor has stock
    let fresh: Vec<usize> = (0..elig.len()).filter(|i| cat.fresh[elig[*i]]).collect();
    let n_fresh = fresh.len().min(pool / 8);
    if n_fresh > 0 {
        let fs: Vec<f64> = fresh.iter().map(|i| cheap_score[*i]).collect();
        picked.extend(top_k(&fs, n_fresh).into_iter().map(|i| elig[fresh[i]]));
    }
    let mut rows: Vec<usize> = picked.into_iter().collect();
    rows.sort_unstable();
    let src = diag(json!({
        "cheap": n_cheap, "interests": cent.len(), "fresh": n_fresh, "pool": rows.len(),
    }));
    (rows, src)
}

/// Each row's weight spread evenly over its genres (dense, genre columns).
pub(in crate::recipes) fn genre_dist(m: &Sparse, r: usize) -> Vec<f64> {
    let mut g = vec![0f64; m.ncols];
    for &(c, v) in &m.rows[r] {
        g[c] = f64::from(v);
    }
    let s: f64 = g.iter().sum::<f64>().max(1.0);
    g.iter_mut().for_each(|x| *x /= s);
    g
}

/// Greedy slate over the inputs (their indices, best first). Each pick
/// maximizes (1 - lam) * P(want) - lam * KL(target || slate genre mix) -
/// redundancy * max similarity to the picked titles. Running constraints,
/// each relaxed only when nothing else is left: one title per collection,
/// kids share <= cap at every prefix, fresh share >= floor at every prefix
/// (the floor rounds down, so the first card is never forced).
#[allow(clippy::too_many_arguments)]
pub(in crate::recipes) fn slate(
    z: &[f64],
    emb: &[&[f32]],
    gdist: &[Vec<f64>],
    target: &[f64],
    collection: &[i64],
    kids: &[bool],
    fresh: &[bool],
    n: usize,
    p: &SlateParams,
) -> Vec<usize> {
    let (lam, mu) = (p.calibration, p.redundancy);
    let rel: Vec<f64> = z
        .iter()
        .map(|z| 1.0 / (1.0 + (-z.clamp(-30.0, 30.0)).exp()))
        .collect();
    let has_target: Vec<usize> = (0..target.len()).filter(|g| target[*g] > 0.0).collect();
    let mut qsum = vec![0f64; target.len()];
    let mut best_sim = vec![0f64; z.len()];
    let mut left = vec![true; z.len()];
    let mut seen_coll: HashSet<i64> = HashSet::new();
    let mut chosen = Vec::new();
    let (mut n_kids, mut n_fresh) = (0usize, 0usize);
    while chosen.len() < n && left.iter().any(|l| *l) {
        let m = chosen.len() + 1;
        let mut allowed = left.clone();
        let narrow = |allowed: &mut Vec<bool>, keep: &dyn Fn(usize) -> bool| {
            if (0..allowed.len()).any(|i| allowed[i] && keep(i)) {
                (0..allowed.len()).for_each(|i| allowed[i] &= keep(i));
            }
        };
        narrow(&mut allowed, &|i| {
            !(collection[i] != 0 && seen_coll.contains(&collection[i]))
        });
        if (n_kids + 1) as f64 > p.kids_genre_cap * m as f64 {
            narrow(&mut allowed, &|i| !kids[i]);
        }
        if (n_fresh as f64) < (p.fresh_share * m as f64).trunc() {
            narrow(&mut allowed, &|i| fresh[i]);
        }
        let obj = (0..z.len()).map(|i| {
            if !allowed[i] {
                return f64::NEG_INFINITY;
            }
            let kl: f64 = has_target
                .iter()
                .map(|&g| {
                    let q = (1.0 - CALIBRATION_SMOOTHING) * (qsum[g] + gdist[i][g]) / m as f64
                        + CALIBRATION_SMOOTHING * target[g];
                    target[g] * (target[g] / q).ln()
                })
                .sum();
            (1.0 - lam) * rel[i] - lam * kl - mu * best_sim[i]
        });
        let i = argmax(obj);
        chosen.push(i);
        left[i] = false;
        qsum.iter_mut().zip(&gdist[i]).for_each(|(q, g)| *q += g);
        for (b, e) in best_sim.iter_mut().zip(emb) {
            *b = b.max(f64::from(dot(emb[i], e)));
        }
        n_kids += usize::from(kids[i]);
        n_fresh += usize::from(fresh[i]);
        if collection[i] != 0 {
            seen_coll.insert(collection[i]);
        }
    }
    chosen
}

/// The slate over the best-scored rows (plus the best fresh ones, so the
/// floor can be met), each pick with its top-2 positives by affinity.
pub(in crate::recipes) fn pick_slate(
    cat: &Catalog,
    refs: &Refs,
    rows: &[usize],
    z: &[f64],
    affinity: &[Vec<f32>],
    n: usize,
    sp: &SlateParams,
) -> Vec<Picked> {
    let mut by_score: Vec<usize> = (0..rows.len()).collect();
    by_score.sort_by(|a, b| z[*b].total_cmp(&z[*a]));
    let mut top: Vec<usize> = by_score.iter().take(SLATE_INPUT).copied().collect();
    let seen: HashSet<usize> = top.iter().copied().collect();
    top.extend(
        by_score
            .iter()
            .filter(|i| cat.fresh[rows[**i]])
            .take(FRESH_INPUT)
            .filter(|i| !seen.contains(i)),
    );
    let cr: Vec<usize> = top.iter().map(|i| rows[*i]).collect();
    let kids: Vec<bool> = cr.iter().map(|r| is_kids(&cat.genres[*r])).collect();
    let mut target = vec![0f64; cat.genre.ncols];
    for &r in &refs.pos {
        target
            .iter_mut()
            .zip(genre_dist(&cat.genre, r))
            .for_each(|(t, g)| *t += g);
    }
    target
        .iter_mut()
        .for_each(|t| *t /= refs.pos.len().max(1) as f64);
    let picks = slate(
        &top.iter().map(|i| z[*i]).collect::<Vec<_>>(),
        &cr.iter().map(|r| cat.emb(*r)).collect::<Vec<_>>(),
        &cr.iter()
            .map(|r| genre_dist(&cat.genre, *r))
            .collect::<Vec<_>>(),
        &target,
        &cr.iter().map(|r| cat.collection[*r]).collect::<Vec<_>>(),
        &kids,
        &cr.iter().map(|r| cat.fresh[*r]).collect::<Vec<_>>(),
        n,
        sp,
    );
    picks
        .into_iter()
        .map(|k| {
            let i = top[k];
            let aff = &affinity[i];
            let mut nb: Vec<usize> = (0..aff.len()).collect();
            nb.sort_by(|a, b| aff[*b].total_cmp(&aff[*a]));
            Picked {
                tmdb_id: cat.ids[rows[i]],
                z: z[i],
                emb: cat.emb(rows[i]).to_vec(),
                kids: kids[k],
                fresh: cat.fresh[rows[i]],
                neighbours: nb
                    .into_iter()
                    .take(2)
                    .map(|j| (cat.ids[refs.pos[j]], aff[j]))
                    .collect(),
            }
        })
        .collect()
}
