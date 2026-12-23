//! ranker_prior against the shared synthetic catalog (recipes/tests.rs) and
//! hand-made priors: the no-prior contract, missing vectors, co-engagement,
//! day one, activation, and the per-request timings. Synthetic data finds
//! bugs; none of these numbers is a result.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use serde_json::Value;
use sqlx::SqlitePool;

use super::super::tests::{
    CAND_FAR, CAND_NEAR, DEF, DISLIKED, LIB_A1, LIB_A2, LOW_VOTE, SHOWN, SUB, UNRELEASED, VETOED,
    add_title, axis_vec, cold, ctx, ctx_with, fixture, ids_of, lib, req,
};
use super::super::{Params, REGISTRY, score as run_recipe};
use super::*;
use crate::config::Config;
use crate::context::select_model_config_for_context;
use crate::http::validate::Score;
use crate::prior::file::PriorFile;
use crate::prior::store;
use crate::prior::tests::hand_made;
use crate::recipes::ranker::Sparse;

/// Content-far (comedy axis) twins: identical metadata and embedding, but
/// only CO_ENGAGED shares the library's direction in the prior.
const CO_ENGAGED: i64 = 801;
const STRANGER: i64 = 802;

async fn add_twins(pool: &SqlitePool) {
    let far = axis_vec(&[(1, 1.0)]);
    add_title(pool, CO_ENGAGED, "Quiet Orbit", &far, DEF).await;
    add_title(pool, STRANGER, "Loud Orbit", &far, DEF).await;
}

/// Library and its neighbours along axis 0, strangers along axis 2;
/// CAND_FAR has scalars only, CAND_NEAR is unknown to the dataset.
fn prior_file() -> PriorFile {
    let ratings = HashMap::from([
        (CO_ENGAGED, (400, 3.6)),
        (STRANGER, (400, 3.6)),
        (CAND_FAR, (3, 4.5)),
    ]);
    hand_made(
        4,
        &[
            (LIB_A1, vec![1.0, 0.0, 0.0, 0.0]),
            (LIB_A2, vec![0.9, 0.1, 0.0, 0.0]),
            (CO_ENGAGED, vec![0.9, 0.0, 0.1, 0.0]),
            (STRANGER, vec![0.0, 0.0, 1.0, 0.0]),
            (VETOED, vec![0.0, 0.0, 0.9, 0.3]),
            (DISLIKED, vec![0.0, 0.1, 0.9, 0.0]),
        ],
        &[CAND_FAR],
        &ratings,
    )
}

async fn run(pool: &SqlitePool, recipe: &str, c: &UserContext, n: usize) -> RecipeResult {
    run_recipe(recipe, pool, &Default::default(), c, n, &Params::new())
        .await
        .unwrap()
        .unwrap()
}

async fn activate(pool: &SqlitePool, recipe: &str) {
    sqlx::query("DELETE FROM model_config")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO model_config(version, recipe, params_json, active, created_at)
         VALUES ('v-test', ?, '{}', 1, '2026-01-01')",
    )
    .bind(recipe)
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn without_a_prior_it_is_the_ranker() {
    let f = fixture().await;
    add_twins(&f.pool).await;
    let contexts = [
        ctx(&f.pool).await,
        // No dislikes or vetoes: the starting weights, no fit.
        ctx_with(
            &f.pool,
            Score {
                feedback: Some(vec![]),
                household_rejections: Some(vec![]),
                ..req()
            },
        )
        .await,
        // Nothing at all: both fall back to trending.
        ctx_with(&f.pool, cold(req())).await,
    ];
    for c in &contexts {
        let base = run(&f.pool, "ranker", c, 20).await;
        let mine = run(&f.pool, NAME, c, 20).await;
        assert_eq!(ids_of(&mine), ids_of(&base));
        for (a, b) in mine.items.iter().zip(&base.items) {
            assert_eq!(
                (a.score, a.provenance, &a.reason),
                (b.score, b.provenance, &b.reason)
            );
        }
        assert_eq!(mine.diag["path"], base.diag["path"]);
        assert_eq!(mine.diag["prior"], Value::from("not_loaded"));
        let mut d = mine.diag.clone();
        d.remove("prior");
        d.remove("model_age_s");
        let mut want = base.diag.clone();
        want.remove("model_age_s");
        assert_eq!(d, want);

        let caches = Arc::new(Caches::default());
        let probe = [CAND_FAR, CAND_NEAR, CO_ENGAGED, 999_999];
        let a = score_ids(&f.pool, &caches, c, &probe, &Params::new())
            .await
            .unwrap();
        let b = ranker::score_ids(&f.pool, &caches, c, &probe, &Params::new())
            .await
            .unwrap();
        assert_eq!(a, b);
    }
    // A prior for films is no prior for shows.
    store::load(&f.pool, &prior_file()).await.unwrap();
    let caches = Caches::default();
    assert!(
        caches
            .prior(&f.pool, "movie", false)
            .await
            .unwrap()
            .is_some()
    );
    assert!(caches.prior(&f.pool, "tv", false).await.unwrap().is_none());
}

#[tokio::test]
async fn it_is_registered_but_nothing_selects_it() {
    assert!(REGISTRY.iter().any(|r| r.name == NAME));
    // Same ranker params and defaults, plus the prior's own.
    for (k, v) in ranker::DEFAULTS {
        let mine = DEFAULTS.iter().find(|(m, _)| m == k).expect("ranker param");
        assert_eq!(format!("{:?}", mine.1), format!("{v:?}"), "{k}");
    }
    assert_eq!(DEFAULTS.len(), ranker::DEFAULTS.len() + 2);
    // Not the default, not the optimizer's to propose.
    let config = Config::from_lookup(|_| None).unwrap();
    assert_ne!(config.default_recipe, NAME);
    assert!(!crate::optimizer::eligible_recipes().contains(&NAME));
    let proposal = serde_json::json!({ "recipe": NAME, "params": {} });
    assert!(
        crate::optimizer::validate_proposal(&proposal, "ranker", &Params::new(), 0.2).is_none()
    );
    // Loading a prior activates nothing: the served recipe is unchanged.
    let f = fixture().await;
    let c = ctx_with(
        &f.pool,
        Score {
            library: lib(&(0..12).map(|i| (5000 + i, "Owned")).collect::<Vec<_>>()),
            ..req()
        },
    )
    .await;
    let before = select_model_config_for_context(&f.pool, &config, &c, None)
        .await
        .unwrap();
    store::load(&f.pool, &prior_file()).await.unwrap();
    let after = select_model_config_for_context(&f.pool, &config, &c, None)
        .await
        .unwrap();
    assert_eq!(before, after);
    assert_ne!(after.1, NAME);
    // And a thin household still cold-starts.
    let thin = ctx_with(&f.pool, cold(req())).await;
    let got = select_model_config_for_context(&f.pool, &config, &thin, None)
        .await
        .unwrap();
    assert_eq!(got.1, "cold_start_trending");
}

#[tokio::test]
async fn with_a_prior_it_scores_co_engagement_and_keeps_the_filters() {
    let f = fixture().await;
    add_twins(&f.pool).await;
    let c = ctx(&f.pool).await;
    let probe = [CO_ENGAGED, STRANGER, CAND_NEAR, CAND_FAR];

    // Content alone cannot tell the twins apart.
    let caches = Arc::new(Caches::default());
    let content = ranker::score_ids(&f.pool, &caches, &c, &probe, &Params::new())
        .await
        .unwrap();
    assert!((content[&CO_ENGAGED] - content[&STRANGER]).abs() < 1e-9);

    store::load(&f.pool, &prior_file()).await.unwrap();
    let caches = Arc::new(Caches::default());
    let z = score_ids(&f.pool, &caches, &c, &probe, &Params::new())
        .await
        .unwrap();
    assert!(
        z[&CO_ENGAGED] > z[&STRANGER] + 0.1,
        "co-engaged {} vs stranger {}",
        z[&CO_ENGAGED],
        z[&STRANGER]
    );
    // Titles without a vector (one unknown, one scalar-only) still score.
    assert!(z[&CAND_NEAR].is_finite() && z[&CAND_FAR].is_finite());

    let r = run(&f.pool, NAME, &c, 20).await;
    assert_eq!(r.diag["path"], Value::from(NAME));
    let ids = ids_of(&r);
    assert!(ids.contains(&CO_ENGAGED) && ids.contains(&CAND_NEAR));
    for banned in [
        VETOED, DISLIKED, SHOWN, LIB_A1, LIB_A2, LOW_VOTE, UNRELEASED,
    ] {
        assert!(!ids.contains(&banned), "{banned}");
    }
    assert!(r.items.iter().all(|i| i.score.is_finite()));
    let weights = r.diag["weights"].as_object().unwrap();
    assert_eq!(weights.len(), NX);
    assert!(feature_names().iter().all(|n| weights.contains_key(*n)));
    assert_eq!(r.diag["prior"]["dataset"], Value::from("hand-made-test"));
    assert_eq!(r.diag["prior"]["household_vectors"], Value::from(2));
    assert!(r.diag["prior"].is_object() && r.diag["pool"].as_u64().unwrap() > 0);
    // The co-engaged twin is explained by the library title it follows.
    let twin = r.items.iter().find(|i| i.tmdb_id == CO_ENGAGED).unwrap();
    assert_eq!(twin.provenance, "personalized");
    let stranger = r.items.iter().find(|i| i.tmdb_id == STRANGER).unwrap();
    assert_eq!(stranger.provenance, "discover");
}

#[tokio::test]
async fn missing_vectors_standardize_to_the_mean_and_carry_a_flag() {
    let f = fixture().await;
    add_twins(&f.pool).await;
    store::load(&f.pool, &prior_file()).await.unwrap();
    let caches = Caches::default();
    let index = caches
        .prior(&f.pool, "movie", false)
        .await
        .unwrap()
        .unwrap();
    let cat = caches.catalog(&f.pool, "movie", false).await.unwrap();
    let c = ctx(&f.pool).await;
    let refs = Signals::from(&c).refs(&cat);
    let st = state(&index, &cat, &refs, 12);
    assert_eq!(st.hh.pos.len(), 2);
    let rows: Vec<usize> = [CAND_NEAR, CAND_FAR, CO_ENGAGED, LIB_A1, VETOED]
        .iter()
        .map(|t| cat.row[t])
        .collect();
    let (x, _) = features(&cat, &refs, &index, &st, &rows);
    let prior = |i: usize| &x[i][NF..];
    // Unknown to the dataset.
    assert!(prior(0)[..4].iter().all(|v| v.is_nan()) && prior(0)[4] == 1.0);
    // Scalars only.
    assert!(prior(1)[0].is_nan() && prior(1)[2].is_finite() && prior(1)[4] == 1.0);
    // Has a vector.
    assert!(prior(2).iter().all(|v| v.is_finite()) && prior(2)[4] == 0.0);
    // A library title is scored as if it were not in the fold-in.
    let own = index.features(&st.hh, LIB_A1, Own::No)[0];
    assert!(prior(3)[0] < own - 0.05, "{} vs {own}", prior(3)[0]);
    // The ranker's eighteen columns are untouched.
    let (base, _) = ranker::features(&cat, &refs, &rows);
    for (a, b) in x.iter().zip(&base) {
        assert_eq!(&a[..NF], &b[..]);
    }

    let model = fit_model(SUB, &cat, &refs, &index, &st, 10.0, 20.0);
    assert!(
        model
            .w
            .iter()
            .chain(&model.mean)
            .chain(&model.std)
            .all(|v| v.is_finite())
    );
    // A missing value adds nothing by itself: z moves only by the flag.
    let mut probe = x[2];
    let with_vector = model.z(&probe);
    probe[NF] = f64::NAN;
    probe[NF + 1] = f64::NAN;
    probe[NX - 1] = 1.0;
    let known = zscore(x[2][NF], model.mean[NF], model.std[NF]) * model.w[NF]
        + zscore(x[2][NF + 1], model.mean[NF + 1], model.std[NF + 1]) * model.w[NF + 1];
    let flag = (zscore(1.0, model.mean[NX - 1], model.std[NX - 1])
        - zscore(0.0, model.mean[NX - 1], model.std[NX - 1]))
        * model.w[NX - 1];
    assert!((model.z(&probe) - (with_vector - known + flag)).abs() < 1e-9);
    // A heavy prior_ridge holds the five weights at their starting point.
    let held = fit_model(SUB, &cat, &refs, &index, &st, 10.0, 1e9);
    for (w, start) in held.w[NF..NX].iter().zip(&index.weights) {
        assert!((w - start).abs() < 1e-4, "{w} vs {start}");
    }
}

#[tokio::test]
async fn day_one_picks_come_from_the_prior_once_the_owner_activates_it() {
    let f = fixture().await;
    add_twins(&f.pool).await;
    let config = Config::from_lookup(|_| None).unwrap();
    let nothing = ctx_with(&f.pool, cold(req())).await;
    let select = |c: &UserContext| {
        let (pool, config, c) = (f.pool.clone(), config.clone(), c.clone());
        async move {
            select_model_config_for_context(&pool, &config, &c, None)
                .await
                .unwrap()
        }
    };

    // Active but no prior loaded: today's trending fallback.
    activate(&f.pool, NAME).await;
    assert_eq!(select(&nothing).await.1, "cold_start_trending");
    let r = run(&f.pool, NAME, &nothing, 10).await;
    assert_eq!(r.diag["path"], Value::from("cold_start"));

    // Prior loaded, another recipe active: still trending.
    let mut file = prior_file();
    for s in &mut file.scalars {
        if s.tmdb_id == STRANGER {
            (s.n_ratings, s.mean_rating) = (5000, 4.6);
        }
    }
    store::load(&f.pool, &file).await.unwrap();
    activate(&f.pool, "ranker").await;
    assert_eq!(select(&nothing).await.1, "cold_start_trending");

    // Both: an empty household is ranked by public quality and popularity.
    activate(&f.pool, NAME).await;
    let (version, recipe, _) = select(&nothing).await;
    assert_eq!((version.as_str(), recipe.as_str()), ("v-test", NAME));
    let r = run(&f.pool, NAME, &nothing, 20).await;
    assert_eq!(r.diag["path"], Value::from("prior_day_one"));
    assert_eq!(ids_of(&r)[0], STRANGER, "the best-loved public title leads");
    assert!(
        r.items
            .iter()
            .all(|i| i.provenance == "discover" && i.score.is_finite())
    );
    assert!(!ids_of(&r).contains(&UNRELEASED) && !ids_of(&r).contains(&LOW_VOTE));
    // A title the public never rated still competes (on content).
    assert!(ids_of(&r).contains(&CAND_NEAR));

    // A library and no judgments: the folded-in prior, not trending.
    let library_only = ctx_with(
        &f.pool,
        Score {
            library: lib(&[(LIB_A1, "Emerald Heist"), (LIB_A2, "Steel Vengeance")]),
            ..cold(req())
        },
    )
    .await;
    assert_eq!(select(&library_only).await.1, NAME);
    let r = run(&f.pool, NAME, &library_only, 10).await;
    assert_eq!(r.diag["path"], Value::from(NAME));
    assert_eq!(
        (r.diag["pos"].as_u64(), r.diag["neg"].as_u64()),
        (Some(2), Some(0))
    );
    let ids = ids_of(&r);
    let at = |t: i64| ids.iter().position(|i| *i == t).unwrap();
    assert!(at(CO_ENGAGED) < at(STRANGER), "{ids:?}");
    // Shows have no prior: a thin household of shows cold-starts as before.
    let shows = ctx_with(
        &f.pool,
        Score {
            kind: "tv",
            ..cold(req())
        },
    )
    .await;
    assert_eq!(select(&shows).await.1, "cold_start_trending");
}

#[tokio::test]
async fn household_state_and_model_are_cached_until_the_signals_change() {
    let f = fixture().await;
    add_twins(&f.pool).await;
    store::load(&f.pool, &prior_file()).await.unwrap();
    let caches = Caches::default();
    let index = caches
        .prior(&f.pool, "movie", false)
        .await
        .unwrap()
        .unwrap();
    let cat = caches.catalog(&f.pool, "movie", false).await.unwrap();
    let c = ctx(&f.pool).await;
    let refs = Signals::from(&c).refs(&cat);
    let a = caches.prior_state(SUB, "movie", &index, &cat, &refs, 12);
    let b = caches.prior_state(SUB, "movie", &index, &cat, &refs, 12);
    assert!(Arc::ptr_eq(&a, &b));
    let m1 = caches.prior_model(SUB, "movie", &cat, &refs, &index, &a, 10.0, 20.0);
    let m2 = caches.prior_model(SUB, "movie", &cat, &refs, &index, &a, 10.0, 20.0);
    assert!(Arc::ptr_eq(&m1, &m2));
    let m3 = caches.prior_model(SUB, "movie", &cat, &refs, &index, &a, 10.0, 30.0);
    assert!(!Arc::ptr_eq(&m1, &m3));

    // One more library title with a vector: a new fold-in.
    let grown = ctx_with(
        &f.pool,
        Score {
            library: lib(&[(LIB_A1, "a"), (LIB_A2, "b"), (CO_ENGAGED, "c")]),
            ..req()
        },
    )
    .await;
    let refs2 = Signals::from(&grown).refs(&cat);
    let c2 = caches.prior_state(SUB, "movie", &index, &cat, &refs2, 12);
    assert!(!Arc::ptr_eq(&a, &c2));
    assert_eq!(c2.hh.pos.len(), 3);

    // A different prior is picked up by the warm, not by a request.
    store::load(&f.pool, &prior_file()).await.unwrap();
    let same = caches
        .prior(&f.pool, "movie", false)
        .await
        .unwrap()
        .unwrap();
    assert!(Arc::ptr_eq(&index, &same));
    let fresh = caches.prior(&f.pool, "movie", true).await.unwrap().unwrap();
    assert!(!Arc::ptr_eq(&index, &fresh));
    assert_ne!(fresh.generation, index.generation);
    store::unload(&f.pool).await.unwrap();
    assert!(
        caches
            .prior(&f.pool, "movie", true)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn candidates_fuse_co_engagement_neighbours_into_the_pool() {
    let f = fixture().await;
    add_twins(&f.pool).await;
    store::load(&f.pool, &prior_file()).await.unwrap();
    let caches = Caches::default();
    let index = caches
        .prior(&f.pool, "movie", false)
        .await
        .unwrap()
        .unwrap();
    let cat = caches.catalog(&f.pool, "movie", false).await.unwrap();
    let c = ctx(&f.pool).await;
    let sig = Signals::from(&c);
    let refs = sig.refs(&cat);
    let st = state(&index, &cat, &refs, 12);
    // The affinity list leads with the library's own direction.
    assert_eq!(st.by_affinity.len(), index.ids.len());
    let lead: HashSet<i64> = st.by_affinity[..3].iter().copied().collect();
    assert_eq!(lead, HashSet::from([LIB_A1, LIB_A2, CO_ENGAGED]));
    let model = fit_model(SUB, &cat, &refs, &index, &st, 10.0, 20.0);
    let ok = eligible(&sig, &cat, 50);
    // A pool too small for the ranker's own sources to reach the twin...
    let (base, _) = ranker::candidates(&cat, &refs, &model.base(), &ok, 2, 12);
    let twin = cat.row[&CO_ENGAGED];
    let (none, src0) = candidates(&cat, &refs, &model, &ok, 2, 12, &st, 0);
    assert_eq!(none, base, "no extra candidates asked, none added");
    assert_eq!(src0["prior"], Value::from(0));
    // ...which co-engagement brings in, never an ineligible title.
    let (rows, src) = candidates(&cat, &refs, &model, &ok, 2, 12, &st, 2);
    assert!(rows.contains(&twin) || base.contains(&twin));
    assert!(rows.iter().all(|r| ok[*r]));
    assert!(base.iter().all(|r| rows.contains(r)));
    assert_eq!(src["pool"], Value::from(rows.len()));
    assert!(rows.windows(2).all(|w| w[0] < w[1]));
}

// --- timings -----------------------------------------------------------------

/// A catalog and prior of production-like shape, made in memory.
fn synthetic(n: usize, n_prior: usize, dim: usize) -> (Catalog, PriorIndex) {
    use crate::prior::movielens::{splitmix64, unit};
    let rnd = |k: u64| (unit(splitmix64(k)) * 2.0 - 1.0) as f32;
    let emb_dim = crate::db::EMBED_DIM;
    let mut emb = Vec::with_capacity(n * emb_dim);
    for r in 0..n {
        let v: Vec<f32> = (0..emb_dim)
            .map(|c| rnd((r * emb_dim + c) as u64))
            .collect();
        emb.extend(crate::context::normalize(v));
    }
    let sparse = |salt: u64, per: usize, ncols: usize| Sparse {
        rows: (0..n)
            .map(|r| {
                let mut row: Vec<(usize, f32)> = (0..per)
                    .map(|j| {
                        let h = splitmix64(salt + (r * per + j) as u64);
                        ((h % ncols as u64) as usize, 1.0 / (per as f32).sqrt())
                    })
                    .collect();
                row.sort_by_key(|e| e.0);
                row.dedup_by_key(|e| e.0);
                row
            })
            .collect(),
        ncols,
        ..Default::default()
    };
    let f = |salt: u64| {
        (0..n)
            .map(|r| unit(splitmix64(salt + r as u64)))
            .collect::<Vec<f64>>()
    };
    let genre = sparse(1 << 40, 2, 19);
    let cat = Catalog {
        ids: (0..n as i64).map(|i| 1000 + i).collect(),
        row: (0..n).map(|i| (1000 + i as i64, i)).collect(),
        dim: emb_dim,
        emb,
        genres: genre
            .rows
            .iter()
            .map(|r| r.iter().map(|e| e.0 as i64).collect())
            .collect(),
        genre,
        lang: sparse(2 << 40, 1, 30),
        decade: sparse(3 << 40, 1, 12),
        rating: f(4 << 40),
        log_votes: f(5 << 40),
        log_vote_rate: f(6 << 40),
        log_pop: f(7 << 40),
        age: f(8 << 40),
        fresh: (0..n).map(|r| r % 9 == 0).collect(),
        vote_count: vec![500.0; n],
        available: vec![true; n],
        collection: vec![0; n],
        key: vec![None; n],
        key_id: Default::default(),
        cast: sparse(9 << 40, 10, 50_000),
        crew: sparse(10 << 40, 4, 20_000),
        kw: sparse(11 << 40, 8, 10_000),
    };
    // Two of every three catalog titles have a prior vector.
    let vectors: Vec<(i64, Vec<f32>)> = (0..n_prior)
        .map(|i| {
            let id = 1000 + (i * 3 / 2) as i64;
            (
                id,
                (0..dim)
                    .map(|c| 0.2 * rnd((12 << 40) + (i * dim + c) as u64))
                    .collect(),
            )
        })
        .collect();
    let file = hand_made(dim, &vectors, &[], &HashMap::new());
    (cat, PriorIndex::from_file(&file, "synthetic".into()))
}

fn ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1000.0
}

/// Times the per-request work on a production-shaped synthetic catalog
/// (30k titles, 20k prior vectors of 64 dims, a household of 300 positives
/// and 40 negatives) and prints it. Run with `--release -- --nocapture` for
/// numbers that mean something; the assertions are loose so a debug build
/// on a busy machine still passes.
#[test]
fn timed_fold_in_and_warm_score_of_300_candidates() {
    let (cat, index) = synthetic(30_000, 20_000, 64);
    let pos: HashSet<i64> = (0..300).map(|i| 1000 + i * 97 % 30_000).collect();
    let neg: HashSet<i64> = (0..40).map(|i| 1000 + (i * 389 + 5) % 30_000).collect();
    let refs = ranker::refs(&cat, &pos, &neg);
    let rows: Vec<usize> = (0..300).map(|i| (i * 83 + 11) % 30_000).collect();

    let t = Instant::now();
    let hh = index.fold_in(
        &prior_rows(&index, &cat, &refs.pos),
        &prior_rows(&index, &cat, &refs.neg),
    );
    let fold_ms = ms(t);
    assert!(!hh.pos.is_empty());

    let t = Instant::now();
    let st = state(&index, &cat, &refs, 12);
    let state_ms = ms(t);

    let t = Instant::now();
    let model = fit_model("timing", &cat, &refs, &index, &st, 10.0, 20.0);
    let fit_ms = ms(t);

    // Warm: fold-in, candidate lists and model are cached; a request pays
    // for features and the dot with the weights.
    let mut warm = Vec::new();
    let mut content = Vec::new();
    let mut z = Vec::new();
    for _ in 0..5 {
        let t = Instant::now();
        let (x, _) = features(&cat, &refs, &index, &st, &rows);
        z = x.iter().map(|x| model.z(x)).collect::<Vec<f64>>();
        warm.push(ms(t));
        let t = Instant::now();
        let _ = ranker::features(&cat, &refs, &rows);
        content.push(ms(t));
    }
    let best = |v: &[f64]| v.iter().copied().fold(f64::INFINITY, f64::min);
    let (warm_ms, content_ms) = (best(&warm), best(&content));
    assert!(z.iter().all(|v| v.is_finite()));

    let ok = vec![true; cat.ids.len()];
    let t = Instant::now();
    let (pool, _) = candidates(&cat, &refs, &model, &ok, 600, 12, &st, 200);
    let cand_ms = ms(t);
    let t = Instant::now();
    let (base_pool, _) = ranker::candidates(&cat, &refs, &model.base(), &ok, 600, 12);
    let base_cand_ms = ms(t);
    assert!(pool.len() > base_pool.len());

    println!(
        "ranker_prior timings ({} build, 30k titles, 20k x 64 prior, 300 pos / 40 neg):\n\
         \x20 fold-in (cold, once per change of signals) ........ {fold_ms:.2} ms\n\
         \x20 fold-in + candidate lists (cold, cached) .......... {state_ms:.2} ms\n\
         \x20 model fit (cold, cached 12 h) ..................... {fit_ms:.2} ms\n\
         \x20 warm score of 300 candidates, all 23 features ..... {warm_ms:.2} ms\n\
         \x20   of which the ranker's own 18 features ........... {content_ms:.2} ms\n\
         \x20 candidate retrieval with prior sources (warm) ..... {cand_ms:.2} ms\n\
         \x20   the ranker's retrieval alone .................... {base_cand_ms:.2} ms",
        if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        },
    );
    let slack = if cfg!(debug_assertions) { 60.0 } else { 1.0 };
    assert!(fold_ms < 100.0 * slack, "fold-in took {fold_ms:.1} ms");
    assert!(warm_ms < 100.0 * slack, "warm score took {warm_ms:.1} ms");
    // The prior's share of a warm score stays small beside the ranker's own.
    assert!(warm_ms < content_ms * 3.0 + 5.0 * slack);
}
