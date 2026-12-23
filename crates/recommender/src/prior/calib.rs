//! Calibration: the weights a household's prior features start from, learned
//! on public users the vectors never trained on (and who are neither held
//! out nor in the brand-new-household slice).

use rayon::prelude::*;

use super::file::{Calibration, r9};
use super::index::{FEATURES, NP, Own, PriorIndex};
use super::logit::{fit_logistic, standardize, zscore};
use super::movielens::{DISLIKED, Histories, LIKED, splitmix64, time_split};

/// Rows of each class a fit needs before it is trusted over the defaults.
const MIN_ROWS_PER_CLASS: usize = 20;

#[derive(Default)]
struct UserRows {
    judged: Vec<([f64; NP], f64)>,
    day_one: Vec<([f64; 2], f64)>,
}

/// Each calibration user's early 80% folded in as a household; its later
/// liked and disliked titles are the household model's labels, and its later
/// liked titles against random unseen ones are the day-one labels.
pub fn calibrate(
    index: &PriorIndex,
    hist: &Histories,
    seed: u64,
    pool: &rayon::ThreadPool,
) -> Option<Calibration> {
    let users: Vec<(&u32, &Vec<super::movielens::Event>)> = hist.iter().collect();
    let per_user: Vec<UserRows> = pool.install(|| {
        users
            .par_iter()
            .map(|(user, events)| user_rows(index, **user, events, seed))
            .collect()
    });
    let n_users = per_user.iter().filter(|u| !u.judged.is_empty()).count() as u64;
    let judged: Vec<([f64; NP], f64)> = per_user.iter().flat_map(|u| u.judged.clone()).collect();
    let day_one: Vec<([f64; 2], f64)> = per_user.iter().flat_map(|u| u.day_one.clone()).collect();
    let enough = |ys: &mut dyn Iterator<Item = f64>| {
        let (mut p, mut n) = (0usize, 0usize);
        for y in ys {
            if y == 1.0 { p += 1 } else { n += 1 }
        }
        p >= MIN_ROWS_PER_CLASS && n >= MIN_ROWS_PER_CLASS
    };
    if !enough(&mut judged.iter().map(|r| r.1)) || !enough(&mut day_one.iter().map(|r| r.1)) {
        return None;
    }
    let xs: Vec<[f64; NP]> = judged.iter().map(|r| r.0).collect();
    let (mean, std) = standardize(&xs);
    let z: Vec<Vec<f64>> = xs
        .iter()
        .map(|r| (0..NP).map(|c| zscore(r[c], mean[c], std[c])).collect())
        .collect();
    let y: Vec<f64> = judged.iter().map(|r| r.1).collect();
    let mut reg = vec![1.0; NP + 1];
    reg[NP] = 1e-6;
    let w = fit_logistic(&z, &y, &reg, &[0.0; NP + 1]);

    let z1: Vec<Vec<f64>> = day_one.iter().map(|r| r.0.to_vec()).collect();
    let y1: Vec<f64> = day_one.iter().map(|r| r.1).collect();
    let w1 = fit_logistic(&z1, &y1, &[1.0, 1.0, 1e-6], &[0.0; 3]);
    Some(Calibration {
        features: FEATURES.iter().map(|f| f.to_string()).collect(),
        weights: w[..NP].iter().copied().map(r9).collect(),
        mean: mean.iter().copied().map(r9).collect(),
        std: std.iter().map(|s| r9(*s).max(1e-9)).collect(),
        day_one: [r9(w1[0]), r9(w1[1])],
        users: n_users,
        rows: judged.len() as u64,
    })
}

fn user_rows(
    index: &PriorIndex,
    user: u32,
    events: &[super::movielens::Event],
    seed: u64,
) -> UserRows {
    let (early, late) = time_split(events);
    let hh = index.household_of(early);
    let mut out = UserRows::default();
    if hh.pos.is_empty() {
        return out;
    }
    for (k, e) in late.iter().enumerate() {
        let y = match e.stars2 {
            s if s >= LIKED => 1.0,
            s if s <= DISLIKED => 0.0,
            _ => continue,
        };
        out.judged.push((index.features(&hh, e.tmdb, Own::No), y));
        if y == 0.0 {
            continue;
        }
        let Some(z) = index.scalar_z(e.tmdb) else {
            continue;
        };
        // One random title the user never rated, as the "did not pick" side.
        let n = index.ids.len() as u64;
        let unseen = (0..8u64).find_map(|attempt| {
            let h = splitmix64(seed ^ splitmix64(u64::from(user) << 20 | k as u64) ^ attempt);
            let id = index.ids[(h % n) as usize];
            (!events.iter().any(|e| e.tmdb == id)).then_some(id)
        });
        if let Some(zn) = unseen.and_then(|id| index.scalar_z(id)) {
            out.day_one.push((z, 1.0));
            out.day_one.push((zn, 0.0));
        }
    }
    out
}
