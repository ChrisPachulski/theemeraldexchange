//! The error rates the module doc promises, simulated. The households are
//! made up: these numbers say nothing about any real one.

use super::*;
use crate::rng::Generator;

/// A unit normal, near enough (twelve uniforms, centred).
fn normal(g: &mut Generator) -> f64 {
    (0..12)
        .map(|_| (g.next_u64() >> 11) as f64 / (1u64 << 53) as f64)
        .sum::<f64>()
        - 6.0
}

/// `titles` judged titles (60% liked) over six cutoffs, scored by recipes
/// that see the truth with `skill` through noise. `own` is the share of the
/// noise that is each recipe's own: real candidates are variations of one
/// ranker and mostly agree.
fn cells(g: &mut Generator, titles: usize, skill: &[f64], own: f64) -> Vec<Cell> {
    const CUTOFFS: usize = 6;
    let mut out = Vec::new();
    let mut unit = 0;
    for cutoff in 0..CUTOFFS {
        let n = (titles * (cutoff + 1)) / CUTOFFS - (titles * cutoff) / CUTOFFS;
        let (mut judged, mut fresh) = (Vec::new(), [Vec::new(), Vec::new()]);
        for _ in 0..n {
            let pos = g.integers(10, 1)[0] < 6;
            let shared = normal(g) * (1.0 - own).sqrt();
            let scores = skill
                .iter()
                .map(|s| s * if pos { 1.0 } else { -1.0 } + shared + normal(g) * own.sqrt())
                .collect();
            fresh[usize::from(pos)].push(unit);
            judged.push(Judged { unit, pos, scores });
            unit += 1;
        }
        out.push(Cell::new(
            cutoff,
            "movie",
            judged,
            Vec::new(),
            fresh,
            skill.len(),
        ));
    }
    out
}

/// Each candidate (all but the last recipe) against the last.
fn pairs(cells: &[Cell], recipes: usize) -> Vec<(Pair, Metric)> {
    (0..recipes - 1)
        .map(|k| (Pair::of_cells(cells, k, recipes - 1), Metric::Auc))
        .collect()
}

/// The tuner's whole life against one active config: search, one confirmation
/// on fresh titles, again, `looks` times. True when it ever recommends.
fn ever_recommends(seed: u64, skill: &[f64], own: f64, looks: usize, resamples: usize) -> bool {
    let g = &mut Generator::new(u128::from(seed));
    let n = skill.len();
    for look in 1..=looks {
        let past = cells(g, 60 + 80 * look, skill, own);
        let Some(nom) = nominate_with(&pairs(&past, n), look, resamples.min(200), seed) else {
            continue;
        };
        let duel = [skill[nom.index], skill[n - 1]];
        let new = Pair::of_cells(&cells(g, nom.needed, &duel, own), 0, 1);
        if confirm_with(&new, Metric::Auc, look, resamples, seed).holds {
            return true;
        }
    }
    false
}

fn rate(seeds: u64, run: impl Fn(u64) -> bool + Sync) -> f64 {
    const THREADS: u64 = 3;
    let hits: usize = std::thread::scope(|s| {
        let run = &run;
        let jobs: Vec<_> = (0..THREADS)
            .map(|t| s.spawn(move || (t..seeds).step_by(3).filter(|x| run(*x)).count()))
            .collect();
        jobs.into_iter().map(|j| j.join().unwrap()).sum()
    });
    hits as f64 / seeds as f64
}

/// Five candidates exactly as good as the active config.
const EQUAL: [f64; 6] = [0.6; 6];

#[test]
fn pure_noise_is_recommended_no_more_often_than_stated() {
    let r = rate(120, |seed| ever_recommends(seed, &EQUAL, 0.3, 2, 300));
    assert!(r <= FALSE_WIN_RATE, "false recommendations: {r}");
}

// The search's winner read as if it were the only candidate tried: what the
// confirmation window is for.
#[test]
fn the_best_of_five_alone_would_be_wrong_too_often() {
    let r = rate(100, |seed| {
        let g = &mut Generator::new(u128::from(seed));
        pairs(&cells(g, 140, &EQUAL, 0.3), 6)
            .iter()
            .any(|(p, m)| gain_of(p, *m, 0.025, 200, seed).lo > 0.0)
    });
    assert!(r > FALSE_WIN_RATE, "uncorrected: {r}");
}

#[test]
fn a_large_effect_is_recommended() {
    let mut skill = EQUAL;
    skill[2] = 1.6;
    let r = rate(30, |seed| ever_recommends(seed, &skill, 0.3, 1, 400));
    assert!(r >= 0.9, "found: {r}");
}

/// `cargo test --release -p recommender -- --ignored --nocapture error_rates`:
/// the same rates with the tuner's own resample counts, more seeds and more
/// looks.
#[test]
#[ignore = "minutes; run it when the statistics change"]
fn error_rates_at_full_size() {
    let mut worse = EQUAL;
    worse[..5].fill(0.5);
    for (name, skill, own) in [
        ("equal, mostly agreeing", EQUAL, 0.05),
        ("equal, related", EQUAL, 0.3),
        ("equal, unrelated", EQUAL, 1.0),
        ("all a little worse", worse, 0.3),
    ] {
        let r = rate(2000, |s| {
            ever_recommends(s, &skill, own, 4, CONFIRM_RESAMPLES)
        });
        println!("{name}: {r:.4}");
        assert!(r <= FALSE_WIN_RATE, "{name}: {r}");
    }
    for better in [0.8, 1.0, 1.2, 1.6] {
        let mut skill = EQUAL;
        skill[2] = better;
        let r = rate(500, |s| {
            ever_recommends(s, &skill, 0.3, 1, CONFIRM_RESAMPLES)
        });
        println!("one candidate at skill {better} against 0.6, first look: {r:.3}");
    }
}

#[test]
fn the_budget_adds_up_to_the_stated_rate() {
    assert_eq!(alpha(1), 0.025);
    let spent: f64 = (1..=100_000).map(alpha).sum();
    assert!(spent <= FALSE_WIN_RATE && spent > 0.0499, "{spent}");
    for (p, z) in [
        (0.975, 1.959_964),
        (0.5, 0.0),
        (0.025, -1.959_964),
        (0.001, -3.090_232),
    ] {
        assert!((z_quantile(p) - z).abs() < 1e-5, "{p}: {}", z_quantile(p));
    }
}

#[test]
fn a_handful_of_titles_confirms_nothing() {
    let g = &mut Generator::new(7);
    // A perfect candidate, but fewer than CONFIRM_CLASS of either class.
    let tiny = Pair::of_cells(&cells(g, 24, &[9.0, 0.0], 0.3), 0, 1);
    let v = confirm(&tiny, Metric::Auc, 1, 7);
    assert!(v.gain.lo > 0.0 && !v.holds, "{v:?}");
    // No future adds: recall says nothing.
    assert!(!confirm(&tiny, Metric::Recall20, 1, 7).holds);
}

#[test]
fn a_win_that_costs_the_other_metric_is_no_win() {
    let g = &mut Generator::new(11);
    let mut cs = cells(g, 160, &[3.0, 0.2], 0.3);
    let hit = |mut cs: Vec<Cell>, ranks: [Option<usize>; 2]| {
        for c in &mut cs {
            for j in c.judged.iter().filter(|j| j.pos) {
                let ranks = ranks.to_vec();
                c.targets.push(Target {
                    unit: j.unit,
                    ranks,
                });
            }
        }
        confirm(&Pair::of_cells(&cs, 0, 1), Metric::Auc, 1, 11)
    };
    assert!(hit(cs.clone(), [Some(3), Some(3)]).holds);
    let v = hit(std::mem::take(&mut cs), [None, Some(3)]);
    assert!(v.hurts_other && !v.holds);
}

// Read after every strip, for hundreds of strips, a fair coin still leaves
// one half out in at most 5% of trials.
#[test]
fn peeking_every_day_does_not_manufacture_a_live_win() {
    let trials = 400;
    let mut wrong = 0;
    for seed in 0..trials {
        let g = &mut Generator::new(seed);
        let (mut a, mut b) = (0, 0);
        wrong += u32::from((0..250).any(|_| {
            match g.integers(2, 1)[0] {
                0 => a += 1,
                _ => b += 1,
            }
            let (lo, hi) = win_share(a, b);
            lo > 0.5 || hi < 0.5
        }));
    }
    let r = f64::from(wrong) / trials as f64;
    assert!(r <= FALSE_WIN_RATE, "{r}");
    assert!(wrong > 0, "a rule that never fires is not being tested");
}

#[test]
fn win_share_intervals() {
    assert_eq!(win_share(0, 0), (0.0, 1.0));
    let (lo, hi) = win_share(10, 10);
    assert!(lo < 0.5 && hi > 0.5 && (lo + hi - 1.0).abs() < 1e-9);
    let (lo, hi) = win_share(10, 40);
    assert!(lo > 0.5 && lo < 0.8 && hi > 0.8 && hi < 1.0);
    let (lo, hi) = win_share(9, 0);
    assert!(
        lo == 0.0 && hi < 0.5,
        "nine straight losses settle it: {hi}"
    );
    let (few, many) = (win_share(4, 6), win_share(400, 600));
    assert!(many.1 - many.0 < few.1 - few.0);
}
