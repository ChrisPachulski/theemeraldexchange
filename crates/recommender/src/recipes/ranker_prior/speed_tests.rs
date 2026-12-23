//! The request path against its reference (ranker/reference.rs): identical
//! output bit for bit over randomized synthetic households, and the timed
//! comparison of a whole warm request. Synthetic data finds bugs and shows
//! cost; it says nothing about the picks.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use sqlx::SqlitePool;

use super::super::{ScoredItem, score as run_recipe};
use super::reference as old_prior;
use super::*;
use crate::context::{Params, load_user_context};
use crate::db::{EMBED_DIM, serialize_f32};
use crate::http::validate::{LibraryItem, Score};
use crate::prior::movielens::{splitmix64, unit};
use crate::prior::store;
use crate::prior::tests::hand_made;
use crate::recipes::ranker::reference as old;

const FIRST_ID: i64 = 1000;
const N: usize = 20;

/// Seeded draws.
struct Rnd(u64);

impl Rnd {
    fn unit(&mut self) -> f64 {
        self.0 = self.0.wrapping_add(1);
        unit(splitmix64(self.0))
    }
    fn below(&mut self, n: usize) -> usize {
        ((self.unit() * n as f64) as usize).min(n - 1)
    }
}

struct World {
    _dir: tempfile::TempDir,
    pool: SqlitePool,
    n: usize,
    /// Topic of each title: households draw most of their titles from a few.
    topic: Vec<usize>,
}

fn title(i: usize) -> String {
    // Repeats, so "an exact owned title under another id" happens.
    format!("Title {}", i % (i / 3 + 700))
}

/// `n` films with embeddings around topics (some exact twins, so scores
/// tie), credits, keywords, votes and dates, and a prior over two thirds.
async fn world(n: usize, seed: u64) -> World {
    let dir = tempfile::tempdir().unwrap();
    let pool = crate::db::open(&dir.path().join("exchange.db"))
        .await
        .unwrap();
    let mut rnd = Rnd(splitmix64(seed));
    let topics = 40;
    let centres: Vec<Vec<f32>> = (0..topics)
        .map(|_| (0..EMBED_DIM).map(|_| rnd.unit() as f32 - 0.5).collect())
        .collect();
    let topic: Vec<usize> = (0..n).map(|_| rnd.below(topics)).collect();
    let (mut genres, mut cast, mut crew, mut kw) = (vec![], vec![], vec![], vec![]);
    let mut tx = pool.begin().await.unwrap();
    let mut last: Vec<f32> = Vec::new();
    for (i, &t) in topic.iter().enumerate() {
        let id = FIRST_ID + i as i64;
        let year = 2026 - (rnd.unit().powi(2) * 60.0) as i64;
        let votes = 10f64.powf(0.7 + rnd.unit() * 3.6) as i64;
        let raw = if rnd.below(12) == 0 {
            json!({ "belongs_to_collection": { "id": 1 + rnd.below(n / 30 + 1) } })
        } else {
            json!({})
        };
        sqlx::query(
            "INSERT INTO titles(tmdb_id, kind, title, year, release_date, overview, vote_average,
                                vote_count, popularity, status, original_language, adult,
                                fetched_at, raw_json)
             VALUES (?, 'movie', ?, ?, ?, ?, ?, ?, ?, 'Released', ?, 0, 'now', ?)",
        )
        .bind(id)
        .bind(title(i))
        .bind(year)
        .bind(format!("{year}-01-01"))
        .bind("synthetic ".repeat(30))
        .bind(4.0 + (rnd.unit() * 50.0).round() / 10.0)
        .bind(votes)
        .bind(rnd.unit() * 100.0)
        .bind(format!("l{}", (rnd.unit().powi(3) * 25.0) as i64))
        .bind(raw.to_string())
        .execute(&mut *tx)
        .await
        .unwrap();
        if i % 40 != 1 {
            last = centres[t]
                .iter()
                .map(|c| c + 0.9 * (rnd.unit() as f32 - 0.5))
                .collect();
        }
        sqlx::query("INSERT INTO title_features VALUES (?, 'movie', '{}', ?, ?, 'now')")
            .bind(id)
            .bind(serialize_f32(&last))
            .bind(EMBED_DIM as i64)
            .execute(&mut *tx)
            .await
            .unwrap();
        for j in 0..1 + rnd.below(3) {
            let g = [28, 35, 18, 27, 878, 16, 10751, 53, 80, 99][(t + j * rnd.below(4)) % 10];
            genres.push((id, g, 0));
        }
        for j in 0..10 {
            cast.push((id, (rnd.unit().powi(2) * n as f64) as i64, j));
        }
        for _ in 0..4 {
            crew.push((id, (rnd.unit().powi(2) * (n / 2) as f64) as i64, 0));
        }
        for _ in 0..8 {
            kw.push((id, (rnd.unit().powi(2) * 8000.0) as i64, 0));
        }
    }
    let (e0, e1, e2) = (
        "json_extract(value, '$[0]')",
        "json_extract(value, '$[1]')",
        "json_extract(value, '$[2]')",
    );
    for (rows, table, cols) in [
        (&genres, "title_genres", format!("{e0}, 'movie', {e1}")),
        (
            &cast,
            "title_cast",
            format!("{e0}, 'movie', {e1}, 'p', {e2}"),
        ),
        (
            &crew,
            "title_crew",
            format!("{e0}, 'movie', {e1}, 'p', 'Director'"),
        ),
        (&kw, "title_keywords", format!("{e0}, 'movie', {e1}, 'k'")),
    ] {
        let rows: &Vec<(i64, i64, i64)> = rows;
        let sql = format!("INSERT OR IGNORE INTO {table} SELECT {cols} FROM json_each(?)");
        for chunk in rows.chunks(20_000) {
            sqlx::query(sqlx::AssertSqlSafe(sql.clone()))
                .bind(serde_json::to_string(chunk).unwrap())
                .execute(&mut *tx)
                .await
                .unwrap();
        }
    }
    tx.commit().await.unwrap();
    let dim = 64;
    let pcent: Vec<Vec<f32>> = (0..topics)
        .map(|_| (0..dim).map(|_| rnd.unit() as f32 - 0.5).collect())
        .collect();
    let vectors: Vec<(i64, Vec<f32>)> = (0..n)
        .filter(|i| i % 3 != 2)
        .map(|i| {
            let v = pcent[topic[i]]
                .iter()
                .map(|c| 0.4 * (c + rnd.unit() as f32 - 0.5))
                .collect();
            (FIRST_ID + i as i64, v)
        })
        .collect();
    store::load(&pool, &hand_made(dim, &vectors, &[], &HashMap::new()))
        .await
        .unwrap();
    World {
        _dir: dir,
        pool,
        n,
        topic,
    }
}

impl World {
    /// A household as the gateway sends it: `pos` owned or liked titles (four
    /// fifths from a few topics), `neg` dislikes and vetoes.
    fn household(&self, seed: u64, pos: usize, neg: usize) -> Score {
        let mut rnd = Rnd(splitmix64(seed ^ 0xABCD));
        let first = rnd.below(40);
        let mut draw = |k: usize| -> Vec<usize> {
            let mut out = Vec::new();
            while out.len() < k {
                let i = rnd.below(self.n);
                if (self.topic[i] + 40 - first) % 40 < 6 || rnd.below(5) == 0 {
                    out.push(i);
                }
            }
            out
        };
        let (p, q) = (draw(pos), draw(neg));
        let id = |i: &usize| FIRST_ID + *i as i64;
        let (owned, liked) = p.split_at(pos * 5 / 6);
        let (disliked, vetoed) = q.split_at(neg / 2);
        Score {
            sub: format!("plex:{seed}"),
            kind: "movie",
            n: N as i64,
            exclude_recently_shown: true,
            library: Some(
                owned
                    .iter()
                    .map(|i| LibraryItem {
                        tmdb_id: Some(id(i)),
                        title: Some(title(*i)),
                    })
                    .collect(),
            ),
            feedback: Some(
                (liked.iter().map(|i| (id(i), "like")))
                    .chain(disliked.iter().map(|i| (id(i), "dislike")))
                    .collect(),
            ),
            household_rejections: Some(vetoed.iter().map(id).collect()),
        }
    }

    async fn show(&self, sub: &str, ids: impl Iterator<Item = i64>) {
        for t in ids {
            sqlx::query(
                "INSERT OR REPLACE INTO recently_shown VALUES (?, 'movie', ?, datetime('now'))",
            )
            .bind(sub)
            .bind(t)
            .execute(&self.pool)
            .await
            .unwrap();
        }
    }
}

/// (name, wall ms, CPU ms)
type Phases = Vec<(&'static str, f64, f64)>;

/// Wall and process-CPU milliseconds per phase of one request.
#[derive(Default)]
struct Laps {
    at: Option<(Instant, f64)>,
    phases: Phases,
}

impl Laps {
    fn start(&mut self) {
        self.at = Some((Instant::now(), cpu_ms()));
    }
    fn lap(&mut self, name: &'static str) {
        let (t, c) = self.at.unwrap();
        let (wall, cpu) = (t.elapsed().as_secs_f64() * 1000.0, cpu_ms() - c);
        self.phases.push((name, wall, cpu));
        self.start();
    }
}

/// CPU time of every thread of this process: unlike the wall clock it does
/// not count the time other processes held the core.
fn cpu_ms() -> f64 {
    #[repr(C)]
    struct Ts(i64, i64);
    unsafe extern "C" {
        fn clock_gettime(clock: i32, ts: *mut Ts) -> i32;
    }
    let mut t = Ts(0, 0);
    // CLOCK_PROCESS_CPUTIME_ID on Linux (the timed test runs only there).
    // SAFETY: the libc signature on 64-bit Linux, with a valid out pointer.
    if cfg!(all(target_os = "linux", target_pointer_width = "64")) {
        unsafe { clock_gettime(2, &mut t) };
    }
    t.0 as f64 * 1000.0 + t.1 as f64 / 1e6
}

struct Outcome {
    rows: Vec<usize>,
    src: Map<String, Value>,
    x: Vec<Vec<f64>>,
    affinity: Vec<Vec<f32>>,
    z: Vec<f64>,
    items: Vec<ScoredItem>,
}

/// One request, phase by phase, over the reference or the current code: the
/// body of `score` with the default params.
async fn request(w: &World, caches: &Caches, req: &Score, prior: bool, new: bool) -> Outcome {
    timed_request(w, caches, req, prior, new, &mut Laps::default()).await
}

async fn timed_request(
    w: &World,
    caches: &Caches,
    req: &Score,
    prior: bool,
    new: bool,
    laps: &mut Laps,
) -> Outcome {
    let none = Params::new();
    let p = P {
        defaults: DEFAULTS,
        params: &none,
    };
    let (ridge, prior_ridge) = (p.num("ridge"), p.num("prior_ridge"));
    let (pool_size, k_max) = (
        p.int("pool_size") as usize,
        p.int("interest_clusters") as usize,
    );
    let extra = p.int("prior_candidates") as usize;
    let sp = SlateParams {
        calibration: p.num("calibration"),
        redundancy: p.num("redundancy"),
        kids_genre_cap: p.num("kids_genre_cap"),
        fresh_share: p.num("fresh_share"),
    };
    laps.start();
    let ctx = load_user_context(&w.pool, req, true).await.unwrap();
    laps.lap("context load");
    assert!(ctx.positive_centroid().is_some());
    let cat = caches.catalog(&w.pool, "movie", false).await.unwrap();
    let index = caches
        .prior(&w.pool, "movie", false)
        .await
        .unwrap()
        .unwrap();
    let sig = Signals::from(&ctx);
    let refs = if new {
        sig.refs(&cat)
    } else {
        let pos = sig.library.union(&sig.liked).copied().collect();
        let neg = sig.disliked.union(&sig.rejected).copied().collect();
        old::refs(&cat, &pos, &neg)
    };
    laps.lap("reference sets");
    let min_votes = p.int("min_vote_count");
    let ok = if new {
        eligible(&sig, &cat, min_votes)
    } else {
        old::eligible(&sig, &cat, min_votes)
    };
    laps.lap("eligibility");
    let (rows, src, x, affinity, z);
    if prior {
        let st = caches.prior_state(&sig.sub, "movie", &index, &cat, &refs, k_max);
        let model = caches.prior_model(
            &sig.sub,
            "movie",
            &cat,
            &refs,
            &index,
            &st,
            ridge,
            prior_ridge,
        );
        laps.lap("model + fold-in");
        (rows, src) = if new {
            let near = caches.near(&sig.sub, "movie", &cat, &refs, k_max, pool_size);
            let base = ranker::candidates_near(&cat, &refs, &model.base(), &ok, pool_size, &near);
            fuse(&cat, &ok, &st, extra, base)
        } else {
            old_prior::candidates(&cat, &refs, &model, &ok, pool_size, k_max, &st, extra)
        };
        laps.lap("candidates");
        let f = if new {
            features(&cat, &refs, &index, &st, &rows)
        } else {
            old_prior::features(&cat, &refs, &index, &st, &rows)
        };
        z = f.0.iter().map(|x| model.z(x)).collect::<Vec<_>>();
        laps.lap("features + score");
        x = f.0.iter().map(|x| x.to_vec()).collect();
        affinity = f.1;
    } else {
        let model = caches.model(&sig.sub, "movie", &cat, &refs, ridge);
        laps.lap("model + fold-in");
        (rows, src) = if new {
            let near = caches.near(&sig.sub, "movie", &cat, &refs, k_max, pool_size);
            ranker::candidates_near(&cat, &refs, &model, &ok, pool_size, &near)
        } else {
            old::candidates(&cat, &refs, &model, &ok, pool_size, k_max)
        };
        laps.lap("candidates");
        let f = if new {
            ranker::features(&cat, &refs, &rows)
        } else {
            old::features(&cat, &refs, &rows)
        };
        z = f.0.iter().map(|x| model.z(x)).collect();
        laps.lap("features + score");
        x = f.0.iter().map(|x| x.to_vec()).collect();
        affinity = f.1;
    }
    laps.start();
    let picked = if new {
        pick_slate(&cat, &refs, &rows, &z, &affinity, N, &sp)
    } else {
        old::pick_slate(&cat, &refs, &rows, &z, &affinity, N, &sp)
    };
    laps.lap("slate");
    let tau = p.num("personalized_threshold") as f32;
    let (_, items) = ranker::items(&w.pool, &ctx, tau, picked).await.unwrap();
    laps.lap("response items");
    Outcome {
        rows,
        src,
        x,
        affinity,
        z,
        items,
    }
}

fn percentile(v: &[f64], q: f64) -> f64 {
    let mut s = v.to_vec();
    s.sort_by(f64::total_cmp);
    s[((s.len() - 1) as f64 * q).round() as usize]
}

/// Warm requests on a production-shaped synthetic catalog in SQLite (30k
/// films x 384, 20k prior vectors x 64; 300 positives, 40 negatives, 100
/// recently shown), the reference and the current code alternating so both
/// see the same machine. Run pinned to one core, in release:
///
/// `taskset -c 0 cargo test --release -p recommender timed_warm -- --ignored --nocapture`
#[tokio::test]
#[ignore = "a measurement, not a check"]
async fn timed_warm_requests() {
    let repeats: usize = std::env::var("SPEED_REPEATS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(60);
    let w = world(30_000, 1).await;
    let req = w.household(7, 300, 40);
    w.show(&req.sub, (0..100).map(|i| FIRST_ID + i * 211)).await;
    let caches = Arc::new(Caches::default());
    let cat = caches.catalog(&w.pool, "movie", false).await.unwrap();
    let ctx = load_user_context(&w.pool, &req, true).await.unwrap();
    let refs = Signals::from(&ctx).refs(&cat);
    eligible(&Signals::from(&ctx), &cat, 50);
    let near = caches.near("size", "movie", &cat, &refs, 12, 600);
    println!(
        "kept beside a {:.1} MB embedding matrix: {:.0} KB for the catalog, \
         {:.0} KB per household (at most {})",
        cat.emb.len() as f64 * 4.0 / 1e6,
        cat.derived_bytes() as f64 / 1e3,
        near.bytes() as f64 / 1e3,
        ranker::NEAR_HOUSEHOLDS,
    );
    for prior in [false, true] {
        let name = if prior { NAME } else { "ranker" };
        // (label, new code, one more like than the request before)
        for (label, liked) in [("warm", false), ("after one new like", true)] {
            let mut runs: [Vec<Phases>; 2] = [vec![], vec![]];
            let mut whole = vec![];
            for i in 0..repeats + 2 {
                let mut req = w.household(7, 300, 40);
                if liked {
                    let extra = FIRST_ID + 17 + i as i64 * 37;
                    req.feedback.as_mut().unwrap().push((extra, "like"));
                }
                // The run before must not have paid for this household's work.
                let forget = || {
                    if liked {
                        caches.prior_states.lock().unwrap().clear();
                        *caches.near.lock().unwrap() = Default::default();
                    }
                };
                for new in [false, true] {
                    forget();
                    let mut laps = Laps::default();
                    timed_request(&w, &caches, &req, prior, new, &mut laps).await;
                    if i >= 2 {
                        runs[usize::from(new)].push(laps.phases);
                    }
                }
                forget();
                // The served path itself, spawn_blocking and diag included.
                let (t, c) = (Instant::now(), cpu_ms());
                let ctx = load_user_context(&w.pool, &req, true).await.unwrap();
                run_recipe(name, &w.pool, &caches, &ctx, N, &Params::new())
                    .await
                    .unwrap()
                    .unwrap();
                if i >= 2 {
                    whole.push((t.elapsed().as_secs_f64() * 1000.0, cpu_ms() - c));
                }
            }
            println!("\n{name}, {label}: ms, p50 / p95 of {repeats} (CPU time; wall clock)");
            for (new, runs) in runs.iter().enumerate() {
                println!("  {}", ["reference", "current"][new]);
                let show = |what: &str, cpu: Vec<f64>, wall: Vec<f64>| {
                    println!(
                        "    {what:<18} {:7.2} / {:7.2}   {:7.2} / {:7.2}",
                        percentile(&cpu, 0.5),
                        percentile(&cpu, 0.95),
                        percentile(&wall, 0.5),
                        percentile(&wall, 0.95),
                    );
                };
                for (i, (what, _, _)) in runs[0].iter().enumerate() {
                    show(
                        what,
                        runs.iter().map(|r| r[i].2).collect(),
                        runs.iter().map(|r| r[i].1).collect(),
                    );
                }
                show(
                    "TOTAL",
                    runs.iter()
                        .map(|r| r.iter().map(|p| p.2).sum::<f64>())
                        .collect(),
                    runs.iter()
                        .map(|r| r.iter().map(|p| p.1).sum::<f64>())
                        .collect(),
                );
                if new == 1 {
                    show(
                        "TOTAL as served",
                        whole.iter().map(|r| r.1).collect(),
                        whole.iter().map(|r| r.0).collect(),
                    );
                }
            }
        }
    }
}

// --- equivalence ---------------------------------------------------------------

fn bits(v: &[f64]) -> Vec<u64> {
    v.iter().map(|x| x.to_bits()).collect()
}

fn assert_same(got: &Outcome, want: &Outcome, what: &str) {
    assert_eq!(got.rows, want.rows, "{what}: candidates");
    assert_eq!(got.src, want.src, "{what}: sources");
    for (i, (g, w)) in got.x.iter().zip(&want.x).enumerate() {
        assert_eq!(bits(g), bits(w), "{what}: features of candidate {i}");
    }
    for (i, (g, w)) in got.affinity.iter().zip(&want.affinity).enumerate() {
        let f = |v: &[f32]| v.iter().map(|x| x.to_bits()).collect::<Vec<_>>();
        assert_eq!(f(g), f(w), "{what}: affinity of candidate {i}");
    }
    assert_eq!(bits(&got.z), bits(&want.z), "{what}: scores");
    assert_items(&got.items, &want.items, what);
}

fn assert_items(got: &[ScoredItem], want: &[ScoredItem], what: &str) {
    let f = |v: &[ScoredItem]| -> Vec<(u64, Value)> {
        v.iter()
            .map(|i| (i.score.to_bits(), serde_json::to_value(i).unwrap()))
            .collect()
    };
    assert_eq!(f(got), f(want), "{what}: items");
}

/// Ids, scores, order and reasons of the served path equal the reference's
/// to the last bit, on a first request and on a cached one, as the
/// household's signals change under a warm cache.
#[tokio::test]
async fn requests_equal_the_reference_bit_for_bit() {
    // An unoptimized build runs a slice of what a release build does.
    let quick = cfg!(debug_assertions);
    let sizes = [(1, 0), (40, 12), (130, 40), (9, 3), (330, 25)];
    let sizes = &sizes[..if quick { 3 } else { 5 }];
    for seed in 0..if quick { 1 } else { 3u64 } {
        let w = world(1200 + 400 * seed as usize, seed).await;
        let caches = Arc::new(Caches::default());
        for (h, &(pos, neg)) in sizes.iter().enumerate() {
            let mut req = w.household(seed * 100 + h as u64, pos, neg);
            for step in 0..4 {
                match step {
                    // Cold, then the same request warm.
                    0 | 1 => {}
                    // What the last response showed is now excluded.
                    2 => {
                        let shown = request(&w, &caches, &req, false, false).await.items;
                        assert!(!shown.is_empty());
                        w.show(&req.sub, shown.iter().map(|i| i.tmdb_id)).await;
                    }
                    // One more like and one more dislike.
                    _ => {
                        let f = req.feedback.as_mut().unwrap();
                        f.push((FIRST_ID + 3 + h as i64, "like"));
                        f.push((FIRST_ID + 603 + h as i64, "dislike"));
                    }
                }
                for prior in [false, true] {
                    let what = format!("world {seed}, household {h}, step {step}, prior {prior}");
                    let got = request(&w, &caches, &req, prior, true).await;
                    let want = request(&w, &caches, &req, prior, false).await;
                    assert_same(&got, &want, &what);
                    let ctx = load_user_context(&w.pool, &req, true).await.unwrap();
                    let name = if prior { NAME } else { "ranker" };
                    let served = run_recipe(name, &w.pool, &caches, &ctx, N, &Params::new())
                        .await
                        .unwrap()
                        .unwrap();
                    assert_items(&served.items, &want.items, &format!("{what}: served"));
                }
            }
        }
    }
}

/// The fitted weights are the same, from the same features.
#[tokio::test]
async fn fits_equal_the_reference_bit_for_bit() {
    let w = world(1500, 11).await;
    let caches = Caches::default();
    let cat = caches.catalog(&w.pool, "movie", false).await.unwrap();
    let index = caches
        .prior(&w.pool, "movie", false)
        .await
        .unwrap()
        .unwrap();
    for (seed, pos, neg) in [(1, 60, 20), (2, 200, 1), (3, 5, 0)] {
        let req = w.household(seed, pos, neg);
        let ctx = load_user_context(&w.pool, &req, true).await.unwrap();
        let refs = Signals::from(&ctx).refs(&cat);
        let got = ranker::fit_model("s", &cat, &refs, 10.0);
        let want = old::fit_model("s", &cat, &refs, 10.0);
        assert_eq!(bits(&got.w), bits(&want.w));
        assert_eq!(bits(&got.mean), bits(&want.mean));
        assert_eq!(bits(&got.std), bits(&want.std));
        let st = state(&index, &cat, &refs, 12);
        let got = fit_model("s", &cat, &refs, &index, &st, 10.0, 20.0);
        let want = old_prior::fit_model("s", &cat, &refs, &index, &st, 10.0, 20.0);
        assert_eq!(bits(&got.w), bits(&want.w));
        assert_eq!(bits(&got.mean), bits(&want.mean));
        assert_eq!(bits(&got.std), bits(&want.std));
    }
}

/// The kept neighbour lists hold only titles nearest an interest; when the
/// filters eat them all the quota still fills with exactly the reference's
/// titles.
#[tokio::test]
async fn a_short_neighbour_list_falls_back_to_the_whole_catalog() {
    let w = world(1500, 21).await;
    let caches = Caches::default();
    let cat = caches.catalog(&w.pool, "movie", false).await.unwrap();
    let ctx = load_user_context(&w.pool, &w.household(5, 120, 20), true)
        .await
        .unwrap();
    let refs = Signals::from(&ctx).refs(&cat);
    let model = ranker::fit_model("s", &cat, &refs, 10.0);
    let (pool, k_max) = (60, 12);
    let near = caches.near("s", "movie", &cat, &refs, k_max, pool);
    // Nothing the lists keep is eligible; then every other title of them.
    for keep in [0, 2] {
        let mut ok = vec![true; cat.ids.len()];
        for (i, r) in near.listed().into_iter().enumerate() {
            ok[r] = keep != 0 && i % keep == 0;
        }
        let got = ranker::candidates_near(&cat, &refs, &model, &ok, pool, &near);
        let want = old::candidates(&cat, &refs, &model, &ok, pool, k_max);
        assert!(!got.0.is_empty());
        assert_eq!(got, want, "keep {keep}");
        let uncached = ranker::candidates(&cat, &refs, &model, &ok, pool, k_max);
        assert_eq!(uncached, want, "keep {keep}, no cache");
    }
}

#[tokio::test]
async fn cached_interests_follow_feedback_and_the_catalog_and_stay_bounded() {
    let w = world(1200, 31).await;
    let caches = Arc::new(Caches::default());
    let cat = caches.catalog(&w.pool, "movie", false).await.unwrap();
    let mut req = w.household(5, 90, 20);
    let refs_of = async |req: &Score, cat: &Catalog| {
        let ctx = load_user_context(&w.pool, req, true).await.unwrap();
        Signals::from(&ctx).refs(cat)
    };
    let refs = refs_of(&req, &cat).await;
    let near = |cat: &Arc<Catalog>, refs: &Refs| caches.near("a", "movie", cat, refs, 12, 600);
    let first = near(&cat, &refs);
    assert!(Arc::ptr_eq(&first, &near(&cat, &refs)), "warm");
    // The params it depends on.
    let other = caches.near("a", "movie", &cat, &refs, 2, 600);
    assert!(!Arc::ptr_eq(&first, &other));
    // Another member or kind has its own entry.
    let first = near(&cat, &refs);
    caches.near("b", "movie", &cat, &refs, 12, 600);
    caches.near("a", "tv", &cat, &refs, 12, 600);
    assert!(Arc::ptr_eq(&first, &near(&cat, &refs)));

    // A new like changes the positives; a dislike does not touch them.
    req.feedback
        .as_mut()
        .unwrap()
        .push((FIRST_ID + 7, "dislike"));
    let soured = refs_of(&req, &cat).await;
    assert_ne!(soured.neg, refs.neg);
    assert!(Arc::ptr_eq(&first, &near(&cat, &soured)));
    req.feedback.as_mut().unwrap().push((FIRST_ID + 8, "like"));
    let grown = refs_of(&req, &cat).await;
    assert_ne!(grown.pos, refs.pos);
    let second = near(&cat, &grown);
    assert!(!Arc::ptr_eq(&first, &second));

    // The catalog moves under the same positives: new vectors, same rows.
    request(&w, &caches, &req, false, true).await;
    for (a, b) in [(20, 900), (21, 901), (22, 902), (900, 5), (901, 6)] {
        sqlx::query(
            "UPDATE title_features SET computed_at = 'z', embedding =
               (SELECT embedding FROM title_features WHERE tmdb_id = ?) WHERE tmdb_id = ?",
        )
        .bind(FIRST_ID + a)
        .bind(FIRST_ID + b)
        .execute(&w.pool)
        .await
        .unwrap();
    }
    let moved = caches.catalog(&w.pool, "movie", true).await.unwrap();
    assert!(!Arc::ptr_eq(&cat, &moved));
    let same_pos = refs_of(&req, &moved).await;
    assert_eq!(same_pos.pos, grown.pos);
    assert!(!Arc::ptr_eq(&second, &near(&moved, &same_pos)));
    for prior in [false, true] {
        let got = request(&w, &caches, &req, prior, true).await;
        let want = request(&w, &caches, &req, prior, false).await;
        assert_same(&got, &want, "after a catalog change");
    }

    // Bounded, least recently used out first.
    let keep = near(&moved, &same_pos);
    for i in 0..100 {
        let sub = format!("m{i}");
        caches.near(&sub, "movie", &moved, &same_pos, 12, 600);
        assert!(Arc::ptr_eq(&keep, &near(&moved, &same_pos)), "in use, kept");
    }
    assert!(caches.near.lock().unwrap().len() <= ranker::NEAR_HOUSEHOLDS);
}
