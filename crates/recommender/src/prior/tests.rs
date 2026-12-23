//! A tiny fabricated MovieLens-format dataset (made-up ids, planted taste
//! groups) to find bugs in the build, the split, the file, the import and
//! the evaluation. Nothing measured on it says anything about real data.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use super::build::{self, Opts};
use super::eval;
use super::file::{Calibration, Dataset, Header, Manifest, Method, PriorFile, Scalar, Users};
use super::index::{NP, Own, PriorIndex, dot};
use super::logit::{auc, standardize, zscore};
use super::movielens::{
    FileStats, Slice, Split, read_links, read_ratings, splitmix64, unit, user_unit,
};
use super::store;

const GROUPS: usize = 5;
const PER_GROUP: usize = 12;
const USERS: u32 = 700;
/// A title with a link but too few ratings for a vector.
const RARE_MOVIE: u32 = 1900;
/// A rated title links.csv gives no tmdbId.
const UNLINKED_MOVIE: u32 = 1901;

fn movie(group: usize, k: usize) -> u32 {
    1000 + (group * PER_GROUP + k) as u32
}

fn tmdb(movie: u32) -> i64 {
    500_000 + i64::from(movie) * 7
}

fn group_of(tmdb_id: i64) -> usize {
    ((tmdb_id - 500_000) / 7 - 1000) as usize / PER_GROUP
}

/// Each user likes one group (4 to 5 stars on about ten of its titles) and
/// pans a few titles of the next group. `flip` rewrites the ratings of
/// exactly the users for which it returns true (a different taste).
fn write_dataset(dir: &Path, flip: impl Fn(u32) -> bool) {
    let mut links = String::from("movieId,imdbId,tmdbId\r\n");
    for g in 0..GROUPS {
        for k in 0..PER_GROUP {
            let m = movie(g, k);
            links += &format!("{m},{:07},{}\r\n", m * 3, tmdb(m));
        }
    }
    links += &format!("{RARE_MOVIE},0000001,{}\n", tmdb(RARE_MOVIE));
    links += &format!("{UNLINKED_MOVIE},0000002,\n");
    std::fs::write(dir.join("links.csv"), links).unwrap();

    let mut ratings = String::from("userId,movieId,rating,timestamp\n");
    for user in 1..=USERS {
        let h = |salt: u64| splitmix64(u64::from(user) * 1_000_003 + salt);
        let mut group = (h(0) % GROUPS as u64) as usize;
        if flip(user) {
            group = (group + 2) % GROUPS;
        }
        let mut ts = 1_000_000 + i64::from(user);
        let mut row = |m: u32, stars: f32| {
            ts += 60;
            ratings += &format!("{user},{m},{stars:.1},{ts}\n");
        };
        for k in 0..PER_GROUP {
            if unit(h(10 + k as u64)) < 0.85 {
                row(
                    movie(group, k),
                    if h(40 + k as u64) % 2 == 0 { 5.0 } else { 4.0 },
                );
            }
            if unit(h(70 + k as u64)) < 0.25 {
                let stars = if h(90 + k as u64) % 2 == 0 { 1.0 } else { 2.0 };
                row(movie((group + 1) % GROUPS, k), stars);
            }
        }
        if user % 250 == 0 {
            row(RARE_MOVIE, 3.5);
        }
        if user % 9 == 0 {
            row(UNLINKED_MOVIE, 4.0);
        }
    }
    ratings += "\n";
    std::fs::write(dir.join("ratings.csv"), ratings).unwrap();
}

fn opts(dir: &Path, out: &str) -> Opts {
    let mut o = Opts::new(dir.to_path_buf(), dir.join(out));
    o.method.dim = 8;
    o.method.iters = 12;
    o.method.min_count = 5;
    o.split = Split::new(7, 0.10, 0.20, 0.10, 0.5);
    o.threads = 2;
    o.dataset = Some("fabricated-test".into());
    o
}

fn built() -> (tempfile::TempDir, PriorFile) {
    let dir = tempfile::tempdir().unwrap();
    write_dataset(dir.path(), |_| false);
    let file = build::run(&opts(dir.path(), "prior.bin"), false).unwrap();
    (dir, file)
}

/// A hand-made prior over the given (tmdb_id, vector) rows plus scalar-only
/// titles, for recipe tests.
pub(crate) fn hand_made(
    dim: usize,
    vectors: &[(i64, Vec<f32>)],
    scalar_only: &[i64],
    ratings: &HashMap<i64, (u32, f32)>,
) -> PriorFile {
    let mut vecs: Vec<(i64, Vec<f32>)> = vectors.to_vec();
    vecs.sort_by_key(|v| v.0);
    let mut ids: Vec<i64> = vecs
        .iter()
        .map(|v| v.0)
        .chain(scalar_only.iter().copied())
        .collect();
    ids.sort_unstable();
    let scalars: Vec<Scalar> = ids
        .iter()
        .map(|t| {
            let (n, mean) = ratings.get(t).copied().unwrap_or((100, 3.5));
            Scalar {
                tmdb_id: *t,
                n_ratings: n,
                mean_rating: mean,
            }
        })
        .collect();
    PriorFile {
        header: Header {
            kind: "movie".into(),
            dim,
            n_items: scalars.len(),
            n_vectors: vecs.len(),
            dataset: Dataset {
                name: "hand-made-test".into(),
                ratings: FileStats::default(),
                links: FileStats::default(),
                max_timestamp: 0,
                licence: String::new(),
            },
            method: Method {
                name: "hand".into(),
                dim,
                iters: 0,
                alpha: 10.0,
                neg_alpha: 5.0,
                mid_weight: 0.25,
                reg: 0.003,
                min_count: 1,
                shrink: 25.0,
            },
            split: Split::new(1, 0.05, 0.1, 0.02, 0.5),
            users: Users::default(),
            train_ratings: 0,
            global_mean: 3.5,
            calibration: None,
        },
        scalars,
        vec_ids: vecs.iter().map(|v| v.0).collect(),
        vectors: vecs.into_iter().flat_map(|v| v.1).collect(),
    }
}

#[test]
fn csv_reader_skips_header_blank_lines_and_crlf_and_names_a_bad_line() {
    let dir = tempfile::tempdir().unwrap();
    write_dataset(dir.path(), |_| false);
    let (links, stats) = read_links(&dir.path().join("links.csv")).unwrap();
    assert_eq!(
        links.len(),
        GROUPS * PER_GROUP + 1,
        "the unlinked row is skipped"
    );
    assert_eq!(stats.rows as usize, GROUPS * PER_GROUP + 2);
    assert_eq!(links[&movie(0, 0)], tmdb(movie(0, 0)));
    let mut n = 0u64;
    let stats = read_ratings(&dir.path().join("ratings.csv"), |r| {
        n += 1;
        assert!((1..=10).contains(&r.stars2) && r.ts > 1_000_000);
    })
    .unwrap();
    assert_eq!(stats.rows, n);
    assert_eq!(stats.sha256.len(), 64);

    let bad = dir.path().join("bad.csv");
    std::fs::write(
        &bad,
        "userId,movieId,rating,timestamp\n1,2,4.0,10\n1,x,4.0,10\n",
    )
    .unwrap();
    let err = read_ratings(&bad, |_| {}).unwrap_err().to_string();
    assert!(err.contains("line 3"), "{err}");
}

#[test]
fn split_is_a_pure_function_of_seed_and_user() {
    let s = Split::new(7, 0.10, 0.20, 0.10, 0.5);
    let mut counts = [0usize; 5];
    for user in 1..=20_000u32 {
        let slice = s.slice(user);
        assert_eq!(slice, s.slice(user));
        let u = user_unit(7, user);
        assert!((0.0..1.0).contains(&u));
        counts[match slice {
            Slice::NewHousehold => 0,
            Slice::Heldout { sealed: false } => 1,
            Slice::Heldout { sealed: true } => 2,
            Slice::Calibration => 3,
            Slice::Train => 4,
        }] += 1;
        // The sealed tail is the upper half of the held-out band.
        if let Slice::Heldout { sealed } = slice {
            assert_eq!(sealed, u >= 0.20);
        }
    }
    for (got, want) in counts.iter().zip([0.10, 0.10, 0.10, 0.10, 0.60]) {
        let share = *got as f64 / 20_000.0;
        assert!((share - want).abs() < 0.02, "{counts:?}");
    }
    // Another seed is another split.
    let other = Split::new(8, 0.10, 0.20, 0.10, 0.5);
    assert!((1..=200u32).any(|u| s.slice(u) != other.slice(u)));
    assert!(Split::new(1, 0.5, 0.4, 0.2, 0.5).validate().is_err());
}

#[test]
fn build_recovers_planted_neighbours() {
    let (_dir, file) = built();
    let index = PriorIndex::from_file(&file, String::new());
    assert_eq!(
        index.ids.len(),
        GROUPS * PER_GROUP,
        "every planted title has a vector"
    );
    let mut clean = 0;
    for r in 0..index.ids.len() {
        let mut others: Vec<usize> = (0..index.ids.len()).filter(|o| *o != r).collect();
        others.sort_by(|a, b| {
            dot(index.unit(r), index.unit(*b)).total_cmp(&dot(index.unit(r), index.unit(*a)))
        });
        let g = group_of(index.ids[r]);
        clean += usize::from(others[..3].iter().all(|o| group_of(index.ids[*o]) == g));
    }
    assert!(
        clean * 10 >= index.ids.len() * 9,
        "only {clean} of {} titles have their three nearest neighbours in their own group",
        index.ids.len()
    );
}

#[test]
fn build_is_deterministic_across_runs_and_thread_counts() {
    let dir = tempfile::tempdir().unwrap();
    write_dataset(dir.path(), |_| false);
    let a = build::run(&opts(dir.path(), "a.bin"), false).unwrap();
    let mut o = opts(dir.path(), "b.bin");
    o.threads = 1;
    let b = build::run(&o, false).unwrap();
    assert_eq!(a, b);
    assert_eq!(
        std::fs::read(dir.path().join("a.bin")).unwrap(),
        std::fs::read(dir.path().join("b.bin")).unwrap()
    );
}

#[test]
fn split_never_leaks_heldout_or_newhousehold_users() {
    let (dir, file) = built();
    let split = file.header.split.clone();

    // Scalars count training users only.
    let (links, _) = read_links(&dir.path().join("links.csv")).unwrap();
    let mut want: HashMap<i64, u32> = HashMap::new();
    let mut users: [HashSet<u32>; 5] = Default::default();
    read_ratings(&dir.path().join("ratings.csv"), |r| {
        let slot = match split.slice(r.user) {
            Slice::Train => 0,
            Slice::Heldout { sealed: false } => 1,
            Slice::Heldout { sealed: true } => 2,
            Slice::NewHousehold => 3,
            Slice::Calibration => 4,
        };
        if let Some(t) = links.get(&r.movie) {
            users[slot].insert(r.user);
            if slot == 0 {
                *want.entry(*t).or_default() += 1;
            }
        }
    })
    .unwrap();
    assert!(
        users.iter().all(|u| !u.is_empty()),
        "every slice is populated"
    );
    let got: HashMap<i64, u32> = file
        .scalars
        .iter()
        .map(|s| (s.tmdb_id, s.n_ratings))
        .collect();
    assert_eq!(got, want);
    assert_eq!(
        file.header.users,
        Users {
            train: users[0].len() as u64,
            heldout: (users[1].len() + users[2].len()) as u64,
            heldout_sealed: users[2].len() as u64,
            newhousehold: users[3].len() as u64,
            calibration: users[4].len() as u64,
        }
    );

    // Rewriting every held-out and brand-new-household user's ratings
    // changes nothing the build learned.
    let other = tempfile::tempdir().unwrap();
    write_dataset(other.path(), |user| {
        matches!(
            split.slice(user),
            Slice::Heldout { .. } | Slice::NewHousehold
        )
    });
    let rebuilt = build::run(&opts(other.path(), "prior.bin"), false).unwrap();
    assert_ne!(
        rebuilt.header.dataset.ratings.sha256, file.header.dataset.ratings.sha256,
        "the datasets do differ"
    );
    assert_eq!(rebuilt.scalars, file.scalars);
    assert_eq!(rebuilt.vec_ids, file.vec_ids);
    assert_eq!(rebuilt.vectors, file.vectors);
    assert_eq!(rebuilt.header.calibration, file.header.calibration);
    // ...while a training user's ratings do.
    let third = tempfile::tempdir().unwrap();
    let a_train_user = *users[0].iter().min().unwrap();
    write_dataset(third.path(), |user| user == a_train_user);
    let moved = build::run(&opts(third.path(), "prior.bin"), false).unwrap();
    assert_ne!(moved.vectors, file.vectors);
}

#[test]
fn output_holds_item_aggregates_and_a_manifest_without_user_rows() {
    let (dir, file) = built();
    let path = dir.path().join("prior.bin");
    let read = PriorFile::read(&path).unwrap();
    assert_eq!(read, file);
    let h = &read.header;
    assert_eq!(h.dataset.name, "fabricated-test");
    assert_eq!(h.dataset.ratings.sha256.len(), 64);
    assert!(h.dataset.licence.contains("non-commercial"));
    assert_eq!((h.kind.as_str(), h.dim), ("movie", 8));
    // The rare title has scalars but no vector; the unlinked one is absent.
    assert!(read.scalars.iter().any(|s| s.tmdb_id == tmdb(RARE_MOVIE)));
    assert!(!read.vec_ids.contains(&tmdb(RARE_MOVIE)));
    assert_eq!(read.vectors.len(), read.vec_ids.len() * 8);
    assert!(read.vectors.iter().all(|v| v.is_finite()));
    // Size is items, not users: header + 16 bytes a title + vectors + hash.
    let bytes = std::fs::read(&path).unwrap();
    let body = read.scalars.len() * 16 + read.vec_ids.len() * (8 + 8 * 4);
    assert!(bytes.len() < body + 4096, "{} bytes", bytes.len());

    let manifest: Manifest =
        serde_json::from_slice(&std::fs::read(dir.path().join("prior.bin.split.json")).unwrap())
            .unwrap();
    assert_eq!(manifest.split, h.split);
    assert_eq!(manifest.split.seed, 7);
    assert!(manifest.split.rule.contains("splitmix64"));
    assert_eq!(manifest.users, h.users);

    // A flipped byte or a truncation is refused.
    let mut edited = bytes.clone();
    let at = edited.len() / 2;
    edited[at] ^= 1;
    assert!(PriorFile::from_bytes(&edited).is_err());
    assert!(PriorFile::from_bytes(&bytes[..bytes.len() - 5]).is_err());
    assert!(PriorFile::from_bytes(b"not a prior").is_err());
}

#[test]
fn calibration_weights_come_from_calibration_users() {
    let (_dir, file) = built();
    let c: &Calibration = file
        .header
        .calibration
        .as_ref()
        .expect("fixture calibrates");
    assert_eq!(c.weights.len(), NP);
    assert!(c.weights.iter().chain(&c.day_one).all(|w| w.is_finite()));
    assert!(c.users > 0 && c.users <= file.header.users.calibration);
    // Planted: affinity separates a group's liked titles from the panned ones.
    assert!(c.weights[0] > 0.0, "{:?}", c.weights);
    let index = PriorIndex::from_file(&file, String::new());
    assert!(index.calibrated);
}

fn group_rows(index: &PriorIndex, g: usize) -> Vec<usize> {
    (0..index.ids.len())
        .filter(|r| group_of(index.ids[*r]) == g)
        .collect()
}

#[test]
fn fold_in_prefers_the_household_group_and_respects_dislikes() {
    let (_dir, file) = built();
    let index = PriorIndex::from_file(&file, String::new());
    let (g0, g3) = (group_rows(&index, 0), group_rows(&index, 3));
    let hh = index.fold_in(&g0[..3], &[]);
    let mean = |hh: &super::index::Household, rows: &[usize]| {
        rows.iter()
            .map(|r| f64::from(index.score(hh, *r)))
            .sum::<f64>()
            / rows.len() as f64
    };
    assert!(mean(&hh, &g0[3..]) > mean(&hh, &g3) + 0.1);
    // A dislike is a confident zero: panning some of the household's own
    // group pulls the rest of that group down...
    let soured = index.fold_in(&g0[..3], &g0[3..7]);
    assert!(mean(&soured, &g0[7..]) < mean(&hh, &g0[7..]) - 0.01);
    // ...while panning a group it never went near leaves its own alone.
    let elsewhere = index.fold_in(&g0[..3], &g3[..4]);
    assert!((mean(&elsewhere, &g0[3..]) - mean(&hh, &g0[3..])).abs() < 0.05);
    // A title in both lists is a positive.
    let both = index.fold_in(&g0[..3], &g0[..1]);
    assert!(both.neg.is_empty());
}

#[test]
fn leave_one_out_affinity_equals_refolding_without_the_title() {
    let (_dir, file) = built();
    let index = PriorIndex::from_file(&file, String::new());
    let (g0, g1) = (group_rows(&index, 0), group_rows(&index, 1));
    let (pos, neg) = (&g0[..5], &g1[..3]);
    let hh = index.fold_in(pos, neg);
    for &r in pos {
        let without: Vec<usize> = pos.iter().copied().filter(|p| *p != r).collect();
        let refold = index.fold_in_sized(&without, neg, Some(pos.len() + neg.len()));
        let want = index.features(&refold, index.ids[r], Own::No);
        let got = index.features(&hh, index.ids[r], Own::Positive);
        assert!(
            (got[0] - want[0]).abs() < 1e-4,
            "affinity {} vs {}",
            got[0],
            want[0]
        );
        assert!(
            (got[1] - want[1]).abs() < 1e-6,
            "nn {} vs {}",
            got[1],
            want[1]
        );
        // Without leave-one-out the title vouches for itself.
        assert!(index.features(&hh, index.ids[r], Own::No)[0] > got[0] + 0.05);
    }
    for &r in neg {
        let without: Vec<usize> = neg.iter().copied().filter(|n| *n != r).collect();
        let refold = index.fold_in_sized(pos, &without, Some(pos.len() + neg.len()));
        let want = index.features(&refold, index.ids[r], Own::No)[0];
        let got = index.features(&hh, index.ids[r], Own::Negative)[0];
        assert!((got - want).abs() < 1e-4, "{got} vs {want}");
    }
    // Claiming a title the household does not hold changes nothing.
    let stranger = index.ids[g1[5]];
    assert_eq!(
        index.features(&hh, stranger, Own::Positive),
        index.features(&hh, stranger, Own::No)
    );
}

#[test]
fn a_title_without_a_vector_is_missing_never_zero() {
    let (_dir, file) = built();
    let index = PriorIndex::from_file(&file, String::new());
    let g0 = group_rows(&index, 0);
    let hh = index.fold_in(&g0[..3], &[]);
    // Unknown to the dataset: everything missing, the flag set.
    let unknown = index.features(&hh, 42, Own::No);
    assert!(unknown[..4].iter().all(|v| v.is_nan()), "{unknown:?}");
    assert_eq!(unknown[4], 1.0);
    // Rated but too rare for a vector: scalars present, vector features missing.
    let rare = index.features(&hh, tmdb(RARE_MOVIE), Own::No);
    assert!(rare[0].is_nan() && rare[1].is_nan());
    assert!(rare[2].is_finite() && rare[3].is_finite());
    assert_eq!(rare[4], 1.0);
    // A title with a vector: all present, flag clear.
    let known = index.features(&hh, index.ids[g0[5]], Own::No);
    assert!(known.iter().all(|v| v.is_finite()));
    assert_eq!(known[4], 0.0);
    // A household with no vector of its own has no affinity to offer.
    let empty = index.fold_in(&[], &g0[..2]);
    let orphan = index.features(&empty, index.ids[g0[5]], Own::No);
    assert!(orphan[0].is_nan() && orphan[1].is_nan() && orphan[2].is_finite());
    // Its only positive, left out, likewise.
    let single = index.fold_in(&g0[..1], &[]);
    assert!(index.features(&single, index.ids[g0[0]], Own::Positive)[0].is_nan());

    // Standardizing skips the missing values and lands them on the mean.
    let rows = [unknown, rare, known];
    let (mean, std) = standardize(&rows);
    assert_eq!(mean[0], known[0]);
    assert_eq!(zscore(unknown[0], mean[0], std[0]), 0.0);
    assert!(mean.iter().chain(&std).all(|v| v.is_finite()));
    assert!(index.day_one(42).is_none());
    assert!(index.day_one(tmdb(RARE_MOVIE)).is_some());
}

#[test]
fn auc_averages_ties() {
    assert_eq!(auc(&[2.0, 3.0], &[1.0]), Some(1.0));
    assert_eq!(auc(&[1.0], &[1.0]), Some(0.5));
    assert_eq!(auc(&[1.0, 3.0], &[2.0]), Some(0.5));
    assert_eq!(auc(&[], &[1.0]), None);
}

fn eval_args(dir: &Path, extra: &[&str]) -> Vec<String> {
    let mut v: Vec<String> = vec![
        "--movielens".into(),
        dir.display().to_string(),
        "--prior".into(),
        dir.join("prior.bin").display().to_string(),
        "--bootstrap".into(),
        "200".into(),
    ];
    v.extend(extra.iter().map(|s| s.to_string()));
    v
}

#[test]
fn seal_refuses_the_reserved_users_and_the_grader_sees_only_them() {
    let (dir, file) = built();
    let parse = |extra: &[&str]| eval::Opts::parse(&eval_args(dir.path(), extra));
    let err = parse(&["--slice", "newhousehold", "--seal"])
        .unwrap_err()
        .to_string();
    assert!(err.contains("reserved for the grader"), "{err}");
    assert!(parse(&["--slice", "heldout", "--seal", "--grader"]).is_err());
    assert!(parse(&[]).is_err(), "--slice is required");
    assert!(parse(&["--slice", "train"]).is_err());

    let run = |extra: &[&str]| eval::run(&parse(extra).unwrap()).unwrap();
    let open = run(&["--slice", "heldout"]);
    let sealed = run(&["--slice", "heldout", "--seal"]);
    let grader = run(&["--slice", "heldout", "--grader"]);
    let users = |r: &eval::Report| r.totals[0].users;
    assert!(users(&sealed) > 0 && users(&grader) > 0);
    assert_eq!(users(&open), users(&sealed) + users(&grader));
    let h = &file.header.users;
    assert!(users(&grader) as u64 <= h.heldout_sealed);
    assert!(users(&sealed) as u64 <= h.heldout - h.heldout_sealed);
    // The grader prints totals only.
    assert!(grader.by_history.is_empty() && grader.notes.is_empty());
    assert!(!sealed.by_history.is_empty() && !sealed.notes.is_empty());
    assert_eq!(
        (sealed.mode.as_str(), grader.mode.as_str()),
        ("sealed-working", "grader")
    );

    // Planted structure: the prior must beat an uninformed ranking, and its
    // intervals must bracket its mean.
    let stat =
        |r: &eval::Report, method: &str, metric: &str| r.totals[0].methods[method][metric].clone();
    for metric in ["recall@20", "ndcg@10", "auc"] {
        let (p, none) = (
            stat(&open, "prior", metric),
            stat(&open, "no_prior", metric),
        );
        assert!(
            p.n > 0 && p.lo <= p.mean && p.mean <= p.hi,
            "{metric}: {p:?}"
        );
        assert!(p.mean > none.mean, "{metric}: prior {p:?} vs none {none:?}");
    }
    assert!(stat(&open, "prior", "auc").mean > 0.9);
    assert!(open.totals[0].prior_minus_popularity["recall@20"].mean > 0.0);
    // Same input, same report.
    let again = run(&["--slice", "heldout"]);
    assert_eq!(
        serde_json::to_string(&open).unwrap(),
        serde_json::to_string(&again).unwrap()
    );
}

#[test]
fn newhousehold_slice_scores_each_seed_count() {
    let (dir, _file) = built();
    let opts = eval::Opts::parse(&eval_args(
        dir.path(),
        &["--slice", "newhousehold", "--grader"],
    ))
    .unwrap();
    let r = eval::run(&opts).unwrap();
    let seeds: Vec<usize> = r.totals.iter().map(|b| b.seeds.unwrap()).collect();
    assert_eq!(seeds, eval::SEEDS);
    assert!(
        r.totals
            .iter()
            .all(|b| b.users == r.totals[0].users && b.users > 0)
    );
    let recall = |k: usize| r.totals[k].methods["prior"]["recall@20"].mean;
    // Planted: knowing ten liked titles beats knowing none.
    assert!(recall(3) > recall(0), "{} vs {}", recall(3), recall(0));
    // --max-users caps the users read.
    let capped = eval::run(&eval::Opts {
        max_users: Some(5),
        ..opts
    })
    .unwrap();
    assert!(capped.totals[0].users <= 5);
}

#[tokio::test]
async fn load_prior_round_trips_through_the_database() {
    let (_dir, file) = built();
    let db = tempfile::tempdir().unwrap();
    let pool = crate::db::open(&db.path().join("exchange.db"))
        .await
        .unwrap();
    // Migration 0010 made both tables, empty.
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name LIKE 'title_prior%' ORDER BY name",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(tables, ["title_prior", "title_prior_meta"]);
    let applied: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM schema_migrations WHERE version = 10")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(applied, 1);
    assert!(store::generation(&pool, "movie").await.unwrap().is_none());
    assert!(store::load_index(&pool, "movie").await.unwrap().is_none());

    let (titles, vectors) = store::load(&pool, &file).await.unwrap();
    assert_eq!((titles, vectors), (file.scalars.len(), file.vec_ids.len()));
    let from_db = store::load_index(&pool, "movie").await.unwrap().unwrap();
    let direct = PriorIndex::from_file(&file, String::new());
    assert_eq!(from_db.ids, direct.ids);
    assert_eq!(from_db.dataset, "fabricated-test");
    assert_eq!(from_db.weights, direct.weights);
    assert!(from_db.calibrated && !from_db.generation.is_empty());
    for r in 0..direct.ids.len() {
        assert_eq!(from_db.vec(r), direct.vec(r));
    }
    let g0 = group_rows(&direct, 0);
    let (a, b) = (
        from_db.fold_in(&g0[..3], &g0[5..6]),
        direct.fold_in(&g0[..3], &g0[5..6]),
    );
    assert_eq!(a.x, b.x);
    for t in [direct.ids[7], tmdb(RARE_MOVIE), 42] {
        let (x, y) = (
            from_db.features(&a, t, Own::No),
            direct.features(&b, t, Own::No),
        );
        assert!(
            x.iter()
                .zip(&y)
                .all(|(p, q)| p == q || (p.is_nan() && q.is_nan())),
            "{x:?} {y:?}"
        );
        assert_eq!(from_db.day_one(t), direct.day_one(t));
    }
    assert!(store::load_index(&pool, "tv").await.unwrap().is_none());
    // No user rows anywhere: only titles the file lists.
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM title_prior")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rows as usize, file.scalars.len());

    // Loading again replaces; a smaller prior leaves no stale rows.
    let small = hand_made(2, &[(1, vec![1.0, 0.0])], &[2], &HashMap::new());
    store::load(&pool, &small).await.unwrap();
    let reloaded = store::load_index(&pool, "movie").await.unwrap().unwrap();
    assert_eq!((reloaded.ids.as_slice(), reloaded.dim), (&[1i64][..], 2));
    assert_ne!(reloaded.generation, from_db.generation);
    assert!(!reloaded.calibrated);
    assert!(store::unload(&pool).await.unwrap() > 0);
    assert!(store::generation(&pool, "movie").await.unwrap().is_none());
}

#[test]
fn build_refuses_empty_or_misconfigured_input() {
    let dir = tempfile::tempdir().unwrap();
    write_dataset(dir.path(), |_| false);
    let mut o = opts(dir.path(), "x.bin");
    o.method.min_count = 1_000_000;
    assert!(
        build::run(&o, false)
            .unwrap_err()
            .to_string()
            .contains("--min-count")
    );
    assert!(build::run(&opts(&dir.path().join("nope"), "x.bin"), false).is_err());
    let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    assert!(Opts::parse(&args(&["--movielens", "d"])).is_err());
    assert!(Opts::parse(&args(&["--movielens", "d", "--out", "f", "--dim", "0"])).is_err());
    assert!(
        Opts::parse(&args(&[
            "--movielens",
            "d",
            "--out",
            "f",
            "--holdout-users",
            "0.99"
        ]))
        .is_err()
    );
    let ok = Opts::parse(&args(&[
        "--movielens",
        "d",
        "--out",
        "f",
        "--dim",
        "32",
        "--holdout-users",
        "0.2",
        "--seed",
        "9",
    ]))
    .unwrap();
    assert_eq!(
        (ok.method.dim, ok.split.heldout, ok.split.seed),
        (32, 0.2, 9)
    );
}
