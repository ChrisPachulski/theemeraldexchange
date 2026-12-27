//! `eex-recommender prior-eval`: a prior scored on users its build never saw.
//!
//! * `heldout`: each user's first 80% of ratings (by time) is folded in as a
//!   household (3 stars and up are positives, 2 and down negatives) and the
//!   rest is what happened next.
//! * `newhousehold`: the household is the user's first k liked titles, for
//!   k = 0, 3, 5 and 10, and everything after the tenth is what happened
//!   next (the same targets for every k). k = 0 is the quality / popularity
//!   prior alone.
//!
//! Three rankings are scored on the same candidates (every title with a
//! vector that the household has not already rated): the prior, public
//! popularity, and no prior. MovieLens carries none of the TMDB metadata the
//! content ranker reads, so "no prior" here is a ranking with no information
//! (a per-user hashed order); the household's own no-prior number is
//! `replay-eval --recipe ranker` against `--recipe ranker_prior`.
//!
//! recall@20 is the share of the later liked titles (4 stars and up) in the
//! top 20, nDCG@10 the same titles with binary gain, AUC later liked against
//! later disliked (2 stars and down) among titles with a vector. Intervals
//! are percentile bootstraps over users.

use std::collections::BTreeMap;
use std::path::PathBuf;

use rayon::prelude::*;
use serde::Serialize;

use super::file::PriorFile;
use super::index::{Household, PriorIndex};
use super::logit::auc;
use super::movielens::{
    DISLIKED, Event, Histories, LIKED, Slice, read_links, read_ratings, sort_histories, splitmix64,
    time_split, unit,
};
use super::{Args, default_threads, parse, thread_pool};
use crate::{Error, Result};

pub const USAGE: &str = "usage: eex-recommender prior-eval --movielens DIR --prior FILE \
--slice heldout|newhousehold [--seal | --grader] [--max-users N] [--bootstrap N] [--threads N]";

/// Seed counts of the brand-new-household slice.
pub const SEEDS: [usize; 4] = [0, 3, 5, 10];
const SEED_MAX: usize = 10;
const METHODS: [&str; 3] = ["prior", "popularity", "no_prior"];
const METRICS: [&str; 3] = ["recall@20", "ndcg@10", "auc"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Which {
    Heldout,
    NewHousehold,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Every user of the slice.
    Open,
    /// The working mode under `--seal`: no brand-new-household slice and no
    /// sealed held-out tail.
    Sealed,
    /// Only the reserved users, totals only.
    Grader,
}

#[derive(Clone, Debug)]
pub struct Opts {
    pub movielens: PathBuf,
    pub prior: PathBuf,
    pub slice: Which,
    pub mode: Mode,
    pub max_users: Option<usize>,
    pub bootstrap: usize,
    pub threads: usize,
}

impl Opts {
    pub fn parse(rest: &[String]) -> Result<Self> {
        let mut o = Opts {
            movielens: PathBuf::new(),
            prior: PathBuf::new(),
            slice: Which::Heldout,
            mode: Mode::Open,
            max_users: None,
            bootstrap: 1000,
            threads: default_threads(),
        };
        let (mut slice, mut seal, mut grader) = (None, false, false);
        for (flag, v) in Args::new(rest, &["--seal", "--grader"]).pairs()? {
            match flag {
                "--movielens" => o.movielens = parse::<PathBuf>(flag, v)?,
                "--prior" => o.prior = parse::<PathBuf>(flag, v)?,
                "--slice" => {
                    slice = Some(match v {
                        Some("heldout") => Which::Heldout,
                        Some("newhousehold") => Which::NewHousehold,
                        _ => {
                            return Err(Error::Invalid(
                                "--slice is heldout or newhousehold".into(),
                            ));
                        }
                    })
                }
                "--seal" => seal = true,
                "--grader" => grader = true,
                "--max-users" => o.max_users = Some(parse(flag, v)?),
                "--bootstrap" => o.bootstrap = parse(flag, v)?,
                "--threads" => o.threads = parse(flag, v)?,
                _ => return Err(Error::Invalid(format!("unknown flag {flag}"))),
            }
        }
        o.slice = slice.ok_or_else(|| Error::Invalid("--slice is required".into()))?;
        if o.movielens.as_os_str().is_empty() || o.prior.as_os_str().is_empty() {
            return Err(Error::Invalid(
                "--movielens and --prior are required".into(),
            ));
        }
        o.mode = match (seal, grader) {
            (true, true) => {
                return Err(Error::Invalid(
                    "--seal (the working mode) and --grader exclude each other".into(),
                ));
            }
            (true, false) => Mode::Sealed,
            (false, true) => Mode::Grader,
            (false, false) => Mode::Open,
        };
        if o.mode == Mode::Sealed && o.slice == Which::NewHousehold {
            return Err(Error::Invalid(
                "sealed: the newhousehold slice is reserved for the grader".into(),
            ));
        }
        Ok(o)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Stat {
    pub mean: f64,
    pub lo: f64,
    pub hi: f64,
    /// Users the mean is over.
    pub n: usize,
}

#[derive(Clone, Debug, Serialize)]
pub struct Block {
    /// Seed titles (newhousehold); None for heldout.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seeds: Option<usize>,
    pub users: usize,
    /// method -> metric -> stat.
    pub methods: BTreeMap<String, BTreeMap<String, Stat>>,
    /// metric -> the prior minus popularity, paired by user.
    pub prior_minus_popularity: BTreeMap<String, Stat>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Bucket {
    pub history: String,
    pub users: usize,
    pub prior_recall_at_20: f64,
    pub popularity_recall_at_20: f64,
}

#[derive(Clone, Debug, Serialize)]
pub struct Report {
    pub slice: String,
    pub mode: String,
    pub dataset: String,
    pub prior_vectors: usize,
    pub calibrated: bool,
    pub bootstrap: usize,
    pub totals: Vec<Block>,
    /// Working modes only: recall by how much history was folded in.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub by_history: Vec<Bucket>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

/// One user's metrics: `[method][metric]`, None where undefined.
type UserMetrics = [[Option<f64>; 3]; 3];

/// Score one household (None: nothing folded in, the day-one prior) on what
/// the user did next. `seen` titles are never candidates.
fn score_case(
    index: &PriorIndex,
    counts: &[f64],
    user: u32,
    hh: Option<&Household>,
    seen: &[Event],
    targets: &[Event],
) -> UserMetrics {
    let n = index.ids.len();
    let mut mask = vec![false; n];
    for e in seen {
        if let Some(&r) = index.row.get(&e.tmdb) {
            mask[r] = true;
        }
    }
    let mut relevant = vec![false; n];
    let mut n_rel = 0usize;
    let (mut liked, mut disliked) = (Vec::new(), Vec::new());
    for e in targets {
        let row = index.row.get(&e.tmdb).copied().filter(|r| !mask[*r]);
        if e.stars2 >= LIKED {
            n_rel += 1;
            if let Some(r) = row {
                relevant[r] = true;
                liked.push(r);
            }
        } else if e.stars2 <= DISLIKED
            && let Some(r) = row
        {
            disliked.push(r);
        }
    }
    let scores: [Vec<f64>; 3] = [
        (0..n)
            .map(|r| match hh {
                Some(h) => f64::from(index.score(h, r)),
                None => index.day_one(index.ids[r]).unwrap_or(f64::NEG_INFINITY),
            })
            .collect(),
        counts.to_vec(),
        (0..n)
            .map(|r| unit(splitmix64(u64::from(user) << 32 | r as u64)))
            .collect(),
    ];
    let mut out: UserMetrics = [[None; 3]; 3];
    for (m, s) in scores.iter().enumerate() {
        if n_rel > 0 {
            let mut cand: Vec<usize> = (0..n).filter(|r| !mask[*r]).collect();
            let by = |a: &usize, b: &usize| s[*b].total_cmp(&s[*a]).then(a.cmp(b));
            let k = 20.min(cand.len());
            if k > 0 && k < cand.len() {
                cand.select_nth_unstable_by(k - 1, by);
            }
            cand.truncate(k);
            cand.sort_by(by);
            let hits = cand.iter().filter(|r| relevant[**r]).count();
            out[m][0] = Some(hits as f64 / n_rel as f64);
            let gain = |i: usize| 1.0 / ((i + 2) as f64).log2();
            let dcg: f64 = cand
                .iter()
                .take(10)
                .enumerate()
                .filter(|(_, r)| relevant[**r])
                .map(|(i, _)| gain(i))
                .fold(0.0, |a, g| a + g);
            let ideal: f64 = (0..n_rel.min(10)).map(gain).sum();
            out[m][1] = Some(dcg / ideal);
        }
        let of = |rows: &[usize]| rows.iter().map(|r| s[*r]).collect::<Vec<_>>();
        out[m][2] = auc(&of(&liked), &of(&disliked));
    }
    out
}

/// Mean and percentile-bootstrap 95% interval over users.
fn bootstrap(vals: &[f64], b: usize, seed: u64) -> Stat {
    let n = vals.len();
    if n == 0 {
        return Stat {
            mean: f64::NAN,
            lo: f64::NAN,
            hi: f64::NAN,
            n: 0,
        };
    }
    let mean = vals.iter().sum::<f64>() / n as f64;
    let mut state = seed;
    let mut means: Vec<f64> = (0..b)
        .map(|_| {
            let mut s = 0f64;
            for _ in 0..n {
                state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
                let i = ((u128::from(splitmix64(state)) * n as u128) >> 64) as usize;
                s += vals[i];
            }
            s / n as f64
        })
        .collect();
    means.sort_by(f64::total_cmp);
    let q = |p: f64| {
        if means.is_empty() {
            mean
        } else {
            means[((means.len() - 1) as f64 * p).round() as usize]
        }
    };
    Stat {
        mean,
        lo: q(0.025),
        hi: q(0.975),
        n,
    }
}

fn block(seeds: Option<usize>, users: &[UserMetrics], b: usize) -> Block {
    let mut methods = BTreeMap::new();
    for (m, method) in METHODS.iter().enumerate() {
        let mut per = BTreeMap::new();
        for (k, metric) in METRICS.iter().enumerate() {
            let vals: Vec<f64> = users.iter().filter_map(|u| u[m][k]).collect();
            per.insert(metric.to_string(), bootstrap(&vals, b, 15 + k as u64));
        }
        methods.insert(method.to_string(), per);
    }
    let mut delta = BTreeMap::new();
    for (k, metric) in METRICS.iter().enumerate() {
        let vals: Vec<f64> = users
            .iter()
            .filter_map(|u| Some(u[0][k]? - u[1][k]?))
            .collect();
        delta.insert(metric.to_string(), bootstrap(&vals, b, 15 + k as u64));
    }
    Block {
        seeds,
        users: users.len(),
        methods,
        prior_minus_popularity: delta,
    }
}

/// The slice's users from ratings.csv, as time-ordered histories.
fn histories(opts: &Opts, file: &PriorFile) -> Result<Histories> {
    let (links, _) = read_links(&opts.movielens.join("links.csv"))?;
    let split = &file.header.split;
    let mut h = Histories::new();
    read_ratings(&opts.movielens.join("ratings.csv"), |r| {
        let wanted = match (split.slice(r.user), opts.slice, opts.mode) {
            (Slice::NewHousehold, Which::NewHousehold, Mode::Open | Mode::Grader) => true,
            (Slice::Heldout { sealed }, Which::Heldout, mode) => match mode {
                Mode::Open => true,
                Mode::Sealed => !sealed,
                Mode::Grader => sealed,
            },
            _ => false,
        };
        if wanted && let Some(&tmdb) = links.get(&r.movie) {
            h.entry(r.user).or_default().push(Event {
                ts: r.ts,
                tmdb,
                stars2: r.stars2,
            });
        }
    })?;
    sort_histories(&mut h);
    if let Some(max) = opts.max_users {
        let cut = h.keys().nth(max).copied();
        if let Some(cut) = cut {
            h.split_off(&cut);
        }
    }
    Ok(h)
}

pub fn run(opts: &Opts) -> Result<Report> {
    let file = PriorFile::read(&opts.prior)?;
    let index = PriorIndex::from_file(&file, String::new());
    let hist = histories(opts, &file)?;
    let counts: Vec<f64> = index.ids.iter().map(|t| index.count(*t)).collect();
    let pool = thread_pool(opts.threads)?;
    let users: Vec<(&u32, &Vec<Event>)> = hist.iter().collect();
    let mut notes = Vec::new();
    let mut by_history = Vec::new();

    let totals = match opts.slice {
        Which::Heldout => {
            let scored: Vec<(usize, UserMetrics)> = pool.install(|| {
                users
                    .par_iter()
                    .filter_map(|(user, events)| {
                        let (early, late) = time_split(events);
                        if early.is_empty() || late.is_empty() {
                            return None;
                        }
                        let hh = index.household_of(early);
                        let hh = (!hh.pos.is_empty()).then_some(&hh);
                        Some((
                            early.len(),
                            score_case(&index, &counts, **user, hh, early, late),
                        ))
                    })
                    .collect()
            });
            if opts.mode != Mode::Grader {
                for (name, lo, hi) in [
                    ("under 20 ratings", 0, 20),
                    ("20 to 99", 20, 100),
                    ("100 and up", 100, usize::MAX),
                ] {
                    let of = |m: usize| {
                        let v: Vec<f64> = scored
                            .iter()
                            .filter(|(n, _)| (lo..hi).contains(n))
                            .filter_map(|(_, u)| u[m][0])
                            .collect();
                        (v.len(), v.iter().sum::<f64>() / v.len().max(1) as f64)
                    };
                    by_history.push(Bucket {
                        history: name.into(),
                        users: of(0).0,
                        prior_recall_at_20: of(0).1,
                        popularity_recall_at_20: of(1).1,
                    });
                }
            }
            let metrics: Vec<UserMetrics> = scored.into_iter().map(|s| s.1).collect();
            vec![block(None, &metrics, opts.bootstrap)]
        }
        Which::NewHousehold => {
            let per_user: Vec<[UserMetrics; 4]> = pool.install(|| {
                users
                    .par_iter()
                    .filter_map(|(user, events)| {
                        let liked: Vec<usize> = (0..events.len())
                            .filter(|i| events[*i].stars2 >= LIKED)
                            .take(SEED_MAX)
                            .collect();
                        let cut = *liked.get(SEED_MAX - 1)?;
                        let (seen, targets) = events.split_at(cut + 1);
                        if targets.is_empty() {
                            return None;
                        }
                        Some(SEEDS.map(|k| {
                            let ids: Vec<i64> =
                                liked[..k].iter().map(|i| events[*i].tmdb).collect();
                            let rows = index.rows(&ids);
                            let hh = (!rows.is_empty()).then(|| index.fold_in(&rows, &[]));
                            score_case(&index, &counts, **user, hh.as_ref(), seen, targets)
                        }))
                    })
                    .collect()
            });
            SEEDS
                .iter()
                .enumerate()
                .map(|(j, k)| {
                    let m: Vec<UserMetrics> = per_user.iter().map(|u| u[j]).collect();
                    block(Some(*k), &m, opts.bootstrap)
                })
                .collect()
        }
    };
    if opts.mode != Mode::Grader {
        notes.push(format!(
            "{} users in the slice, {} scored (the rest had too little history)",
            hist.len(),
            totals.first().map_or(0, |b| b.users)
        ));
        notes.push(
            "no_prior is an uninformed ranking: MovieLens has no content metadata for the \
             content ranker; compare replay-eval --recipe ranker against ranker_prior for the \
             household's own no-prior number"
                .into(),
        );
    }
    Ok(Report {
        slice: match opts.slice {
            Which::Heldout => "heldout",
            Which::NewHousehold => "newhousehold",
        }
        .into(),
        mode: match opts.mode {
            Mode::Open => "open",
            Mode::Sealed => "sealed-working",
            Mode::Grader => "grader",
        }
        .into(),
        dataset: file.header.dataset.name.clone(),
        prior_vectors: file.header.n_vectors,
        calibrated: index.calibrated,
        bootstrap: opts.bootstrap,
        totals,
        by_history,
        notes,
    })
}
