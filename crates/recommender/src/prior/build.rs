//! `eex-recommender build-prior`: item vectors from co-engagement.
//!
//! The method is implicit-feedback alternating least squares (Hu, Koren and
//! Volinsky 2008) with the frequency-scaled regularization of Rendle et al.
//! 2021: every (user, title) pair is a target (1 for a title the user rated
//! 2.5 stars or more, 0 otherwise) with a confidence, 1 for an unrated pair,
//! 1 + alpha for a liked one, less for a lukewarm one, and 1 + neg_alpha that
//! a disliked title scores 0. It was chosen over a co-occurrence
//! factorization because a brand-new row folds in with one small solve (the
//! household is exactly such a row), dislikes enter that solve with their own
//! confidence instead of being subtracted by hand, the leave-one-out value a
//! household fit needs has a closed form, and memory stays at the ratings
//! themselves (two compressed copies) rather than an item-by-item matrix.
//!
//! Deterministic: a seeded init, users and titles in file / id order, and
//! every row's solve independent of thread scheduling.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::Instant;

use rayon::prelude::*;

use super::file::{
    Dataset, Header, LICENCE_NOTE, Manifest, Method, PriorFile, Scalar, Users, manifest_path, r9,
};
use super::index::PriorIndex;
use super::logit::{cholesky, cholesky_solve};
use super::movielens::{
    DISLIKED, Event, Histories, LIKED, Slice, Split, Stars2, read_links, read_ratings,
    sort_histories, splitmix64, unit,
};
use super::{Args, default_threads, io_err, parse, thread_pool};
use crate::{Error, Result};

pub const USAGE: &str = "usage: eex-recommender build-prior --movielens DIR --out FILE [--dim D] \
[--holdout-users FRACTION] [--seed S] [--newhousehold-users FRACTION] \
[--calibration-users FRACTION] [--sealed-fraction X] [--iters N] [--alpha A] [--neg-alpha A] \
[--reg R] [--min-count N] [--threads N] [--dataset NAME]";

#[derive(Clone, Debug)]
pub struct Opts {
    pub movielens: PathBuf,
    pub out: PathBuf,
    pub method: Method,
    pub split: Split,
    pub threads: usize,
    pub dataset: Option<String>,
}

impl Opts {
    pub fn new(movielens: PathBuf, out: PathBuf) -> Self {
        Self {
            movielens,
            out,
            method: Method {
                name: "implicit-als".into(),
                dim: 64,
                iters: 15,
                alpha: 10.0,
                neg_alpha: 5.0,
                mid_weight: 0.25,
                reg: 0.003,
                min_count: 10,
                shrink: 25.0,
            },
            split: Split::new(15, 0.05, 0.10, 0.02, 0.5),
            threads: default_threads(),
            dataset: None,
        }
    }

    pub fn parse(rest: &[String]) -> Result<Self> {
        let mut o = Self::new(PathBuf::new(), PathBuf::new());
        for (flag, v) in Args::new(rest, &[]).pairs()? {
            match flag {
                "--movielens" => o.movielens = parse::<PathBuf>(flag, v)?,
                "--out" => o.out = parse::<PathBuf>(flag, v)?,
                "--dim" => o.method.dim = parse(flag, v)?,
                "--iters" => o.method.iters = parse(flag, v)?,
                "--alpha" => o.method.alpha = parse(flag, v)?,
                "--neg-alpha" => o.method.neg_alpha = parse(flag, v)?,
                "--reg" => o.method.reg = parse(flag, v)?,
                "--min-count" => o.method.min_count = parse(flag, v)?,
                "--seed" => o.split.seed = parse(flag, v)?,
                "--holdout-users" => o.split.heldout = parse(flag, v)?,
                "--newhousehold-users" => o.split.newhousehold = parse(flag, v)?,
                "--calibration-users" => o.split.calibration = parse(flag, v)?,
                "--sealed-fraction" => o.split.sealed_fraction = parse(flag, v)?,
                "--threads" => o.threads = parse(flag, v)?,
                "--dataset" => o.dataset = Some(parse(flag, v)?),
                _ => return Err(Error::Invalid(format!("unknown flag {flag}"))),
            }
        }
        if o.movielens.as_os_str().is_empty() || o.out.as_os_str().is_empty() {
            return Err(Error::Invalid("--movielens and --out are required".into()));
        }
        let m = &o.method;
        if !(1..=512).contains(&m.dim)
            || m.iters == 0
            || !(m.alpha > 0.0 && m.neg_alpha >= 0.0 && m.reg > 0.0)
        {
            return Err(Error::Invalid(
                "--dim must be 1..=512, --iters positive, --alpha and --reg positive".into(),
            ));
        }
        o.split.validate()?;
        Ok(o)
    }
}

/// Compressed rows: row r's entries are `idx[ptr[r]..ptr[r + 1]]`.
struct Csr {
    ptr: Vec<usize>,
    idx: Vec<u32>,
    val: Vec<Stars2>,
}

/// Counting sort of (row, col, value) triples; entries keep their input order.
fn csr(n_rows: usize, rows: &[u32], cols: &[u32], vals: &[Stars2]) -> Csr {
    let mut ptr = vec![0usize; n_rows + 1];
    for &r in rows {
        ptr[r as usize + 1] += 1;
    }
    for r in 0..n_rows {
        ptr[r + 1] += ptr[r];
    }
    let mut next = ptr.clone();
    let mut idx = vec![0u32; rows.len()];
    let mut val = vec![0; rows.len()];
    for ((&r, &c), &v) in rows.iter().zip(cols).zip(vals) {
        let at = &mut next[r as usize];
        idx[*at] = c;
        val[*at] = v;
        *at += 1;
    }
    Csr { ptr, idx, val }
}

/// A rating's (target is 1, extra confidence).
fn tier(stars2: Stars2, m: &Method) -> (bool, f32) {
    if stars2 >= LIKED {
        (true, m.alpha)
    } else if stars2 <= DISLIKED {
        (false, m.neg_alpha)
    } else {
        (true, m.alpha * m.mid_weight)
    }
}

/// The lower triangle of sum y y^T over the rows of `f`.
fn gram(f: &[f32], d: usize) -> Vec<f64> {
    let mut g = vec![0f64; d * d];
    for y in f.chunks_exact(d) {
        for r in 0..d {
            let yr = f64::from(y[r]);
            for (gv, yc) in g[r * d..=r * d + r].iter_mut().zip(y) {
                *gv += yr * f64::from(*yc);
            }
        }
    }
    g
}

/// One half-sweep: every row of `out` re-solved against the fixed side.
fn solve_side(out: &mut [f32], fixed: &[f32], obs: &Csr, m: &Method, pool: &rayon::ThreadPool) {
    let d = m.dim;
    let g = gram(fixed, d);
    let n_other = (fixed.len() / d) as f64;
    pool.install(|| {
        out.par_chunks_mut(d).enumerate().for_each_init(
            || (vec![0f32; d * d], vec![0f64; d * d], vec![0f64; d]),
            |(a, a64, b), (row, x)| {
                let (s, e) = (obs.ptr[row], obs.ptr[row + 1]);
                if s == e {
                    x.fill(0.0);
                    return;
                }
                a.fill(0.0);
                b.fill(0.0);
                for k in s..e {
                    let i = obs.idx[k] as usize;
                    let y = &fixed[i * d..(i + 1) * d];
                    let (target, w) = tier(obs.val[k], m);
                    for r in 0..d {
                        let wy = w * y[r];
                        for (av, yc) in a[r * d..=r * d + r].iter_mut().zip(y) {
                            *av += wy * yc;
                        }
                    }
                    if target {
                        for (bv, yv) in b.iter_mut().zip(y) {
                            *bv += f64::from((1.0 + w) * yv);
                        }
                    }
                }
                let reg = f64::from(m.reg) * (f64::from(m.alpha) * (e - s) as f64 + n_other);
                for r in 0..d {
                    for c in 0..=r {
                        a64[r * d + c] = g[r * d + c] + f64::from(a[r * d + c]);
                    }
                    a64[r * d + r] += reg;
                }
                if cholesky(a64, d) {
                    cholesky_solve(a64, d, b);
                    x.iter_mut().zip(b.iter()).for_each(|(x, b)| *x = *b as f32);
                } else {
                    x.fill(0.0);
                }
            },
        );
    });
}

/// Item factors (n_items x dim) from the training observations.
fn train(
    by_user: &Csr,
    by_item: &Csr,
    m: &Method,
    seed: u64,
    pool: &rayon::ThreadPool,
    log: bool,
) -> Vec<f32> {
    let d = m.dim;
    let (n_users, n_items) = (by_user.ptr.len() - 1, by_item.ptr.len() - 1);
    // Uniform with standard deviation 0.1 / sqrt(dim).
    let scale = 0.1 / (d as f64).sqrt() * 3f64.sqrt();
    let mut items: Vec<f32> = (0..n_items * d)
        .map(|k| ((unit(splitmix64(seed ^ splitmix64(k as u64))) * 2.0 - 1.0) * scale) as f32)
        .collect();
    let mut users = vec![0f32; n_users * d];
    for it in 0..m.iters {
        let t = Instant::now();
        solve_side(&mut users, &items, by_user, m, pool);
        solve_side(&mut items, &users, by_item, m, pool);
        if log {
            eprintln!(
                "build-prior: sweep {}/{} in {:.1}s",
                it + 1,
                m.iters,
                t.elapsed().as_secs_f64()
            );
        }
    }
    items
}

/// What one pass over ratings.csv keeps: training triples (dense user and
/// title indices), per-title rating sums, the calibration users' histories
/// and how many users each slice held.
struct Pass {
    us: Vec<u32>,
    is: Vec<u32>,
    rs: Vec<Stars2>,
    count: Vec<u32>,
    sum: Vec<f64>,
    n_users: usize,
    calibration: Histories,
    users: Users,
    max_ts: i64,
    unlinked: u64,
}

/// Build the prior and write it with its split manifest. `log` prints
/// progress to stderr.
pub fn run(opts: &Opts, log: bool) -> Result<PriorFile> {
    let t0 = Instant::now();
    let m = &opts.method;
    let (links, links_stats) = read_links(&opts.movielens.join("links.csv"))?;
    let mut tmdb_ids: Vec<i64> = links.values().copied().collect();
    tmdb_ids.sort_unstable();
    tmdb_ids.dedup();
    let item_of: HashMap<u32, u32> = links
        .iter()
        .map(|(movie, tmdb)| (*movie, tmdb_ids.binary_search(tmdb).unwrap() as u32))
        .collect();

    let mut p = Pass {
        us: Vec::new(),
        is: Vec::new(),
        rs: Vec::new(),
        count: vec![0; tmdb_ids.len()],
        sum: vec![0.0; tmdb_ids.len()],
        n_users: 0,
        calibration: Histories::new(),
        users: Users::default(),
        max_ts: 0,
        unlinked: 0,
    };
    let mut user_idx: HashMap<u32, u32> = HashMap::new();
    let mut seen: [HashSet<u32>; 4] = Default::default();
    let ratings_stats = read_ratings(&opts.movielens.join("ratings.csv"), |r| {
        p.max_ts = p.max_ts.max(r.ts);
        let slice = opts.split.slice(r.user);
        let Some(&item) = item_of.get(&r.movie) else {
            p.unlinked += 1;
            return;
        };
        match slice {
            Slice::Train => {
                let next = user_idx.len() as u32;
                p.us.push(*user_idx.entry(r.user).or_insert(next));
                p.is.push(item);
                p.rs.push(r.stars2);
                p.count[item as usize] += 1;
                p.sum[item as usize] += f64::from(r.stars2) / 2.0;
            }
            Slice::Calibration => {
                p.calibration.entry(r.user).or_default().push(Event {
                    ts: r.ts,
                    tmdb: tmdb_ids[item as usize],
                    stars2: r.stars2,
                });
            }
            Slice::Heldout { sealed } => {
                seen[usize::from(sealed)].insert(r.user);
            }
            Slice::NewHousehold => {
                seen[2].insert(r.user);
            }
        }
    })?;
    p.n_users = user_idx.len();
    drop(user_idx);
    p.users = Users {
        train: p.n_users as u64,
        heldout: (seen[0].len() + seen[1].len()) as u64,
        heldout_sealed: seen[1].len() as u64,
        newhousehold: seen[2].len() as u64,
        calibration: p.calibration.len() as u64,
    };
    sort_histories(&mut p.calibration);
    if p.us.is_empty() {
        return Err(Error::Invalid(
            "no training ratings: check ratings.csv, links.csv and the split fractions".into(),
        ));
    }
    if log {
        eprintln!(
            "build-prior: read {} ratings ({} train, {} without a tmdbId) in {:.1}s",
            ratings_stats.rows,
            p.us.len(),
            p.unlinked,
            t0.elapsed().as_secs_f64()
        );
    }

    // Titles with enough training ratings get a vector, in tmdb_id order.
    let mut vec_of = vec![u32::MAX; tmdb_ids.len()];
    let mut vec_ids = Vec::new();
    for (i, &c) in p.count.iter().enumerate() {
        if c >= m.min_count.max(1) {
            vec_of[i] = vec_ids.len() as u32;
            vec_ids.push(tmdb_ids[i]);
        }
    }
    if vec_ids.is_empty() {
        return Err(Error::Invalid(format!(
            "no title has {} training ratings; lower --min-count",
            m.min_count
        )));
    }
    let keep: Vec<usize> = (0..p.us.len())
        .filter(|k| vec_of[p.is[*k] as usize] != u32::MAX)
        .collect();
    let us: Vec<u32> = keep.iter().map(|k| p.us[*k]).collect();
    let is: Vec<u32> = keep.iter().map(|k| vec_of[p.is[*k] as usize]).collect();
    let rs: Vec<Stars2> = keep.iter().map(|k| p.rs[*k]).collect();
    drop(keep);
    let train_ratings = p.us.len() as u64;
    (p.us, p.is, p.rs) = (Vec::new(), Vec::new(), Vec::new());
    let by_user = csr(p.n_users, &us, &is, &rs);
    let by_item = csr(vec_ids.len(), &is, &us, &rs);
    drop((us, is, rs));

    let pool = thread_pool(opts.threads)?;
    let vectors = train(&by_user, &by_item, m, opts.split.seed, &pool, log);
    drop((by_user, by_item));

    let total: f64 = p.sum.iter().sum();
    let scalars: Vec<Scalar> = (0..tmdb_ids.len())
        .filter(|i| p.count[*i] > 0)
        .map(|i| Scalar {
            tmdb_id: tmdb_ids[i],
            n_ratings: p.count[i],
            mean_rating: (p.sum[i] / f64::from(p.count[i])) as f32,
        })
        .collect();
    let name = opts.dataset.clone().unwrap_or_else(|| {
        let dir = std::path::absolute(&opts.movielens).unwrap_or_else(|_| opts.movielens.clone());
        dir.file_name()
            .map_or("movielens".into(), |n| n.to_string_lossy().into_owned())
    });
    let mut file = PriorFile {
        header: Header {
            kind: "movie".into(),
            dim: m.dim,
            n_items: scalars.len(),
            n_vectors: vec_ids.len(),
            dataset: Dataset {
                name,
                ratings: ratings_stats,
                links: links_stats,
                max_timestamp: p.max_ts,
                licence: LICENCE_NOTE.into(),
            },
            method: m.clone(),
            split: opts.split.clone(),
            users: p.users.clone(),
            train_ratings,
            global_mean: r9(total / train_ratings as f64),
            calibration: None,
        },
        scalars,
        vec_ids,
        vectors,
    };
    let index = PriorIndex::from_file(&file, String::new());
    file.header.calibration =
        super::calib::calibrate(&index, &p.calibration, opts.split.seed, &pool);
    if log && file.header.calibration.is_none() {
        eprintln!(
            "build-prior: too few calibration judgments; the file carries no learned weights \
             and the recipe starts from its built-in ones"
        );
    }

    file.write(&opts.out)?;
    let manifest = Manifest {
        dataset: file.header.dataset.name.clone(),
        split: file.header.split.clone(),
        users: file.header.users.clone(),
    };
    let mpath = manifest_path(&opts.out);
    std::fs::write(
        &mpath,
        serde_json::to_string_pretty(&manifest).expect("manifest serializes") + "\n",
    )
    .map_err(|e| io_err(mpath.display(), e))?;
    if log {
        eprintln!(
            "build-prior: wrote {} ({} titles, {} with vectors) and {} in {:.1}s",
            opts.out.display(),
            file.header.n_items,
            file.header.n_vectors,
            mpath.display(),
            t0.elapsed().as_secs_f64()
        );
    }
    Ok(file)
}
