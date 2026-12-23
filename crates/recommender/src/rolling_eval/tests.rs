//! rolling-eval over synthetic snapshots. Every id, date and member here is
//! made up, and the numbers these tests produce say nothing about any real
//! household: they exist to catch leaks and arithmetic mistakes.

use std::cell::Cell as StdCell;

use super::tonight::{Events, Mark, Play, RecentlyAdded, Recipe, TonightRanker};
use super::*;
use crate::rng::Generator;

const OWNER: &str = "local:synth-owner";
const OTHER: &str = "local:synth-other";
const START: &str = "2030-01-01";
/// Entries from before the synthetic record begins.
const PREHISTORY: &str = "2029-06-01T10:00:00Z";

fn day(n: u64) -> NaiveDate {
    plus(NaiveDate::parse_from_str(START, "%Y-%m-%d").unwrap(), n)
}

fn args(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| s.to_string()).collect()
}

/// A made-up household: `days` of history from 2030-01-01 with `per_day`
/// judgments a day per kind, written as a real snapshot directory.
struct Synth {
    dir: tempfile::TempDir,
    /// When each title entered the record.
    dated: HashMap<(&'static str, i64), String>,
    /// Whether the household liked it (judged titles only).
    label: HashMap<(&'static str, i64), bool>,
    seed: u64,
}

impl Synth {
    async fn build(days: u64, per_day: f64, seed: u64) -> Synth {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open(&dir.path().join("exchange.db"))
            .await
            .unwrap();
        let mut rng = Generator::new(u128::from(seed));
        let mut roll = move |n: u64| rng.integers(n, 1)[0];
        let mut dated = HashMap::new();
        let mut label = HashMap::new();
        let mut library = json!({"movie": [], "tv": []});
        let mut feedback = json!({"movie": {"liked": [], "disliked": []},
                                  "tv": {"liked": [], "disliked": []}});
        let mut rejections = json!({"movie": [], "tv": []});
        let mut plays = Vec::new();
        let push = |v: &mut Value, x: Value| v.as_array_mut().unwrap().push(x);

        for (k, kind) in ["movie", "tv"].into_iter().enumerate() {
            let mut next = 500_000 + 100_000 * k as i64;
            let mut fresh = || {
                next += 1;
                next
            };
            let mut owned = Vec::new();
            for _ in 0..30 {
                let id = fresh();
                dated.insert((kind, id), PREHISTORY.to_string());
                push(
                    &mut library[kind],
                    json!({"tmdbId": id, "title": format!("Synthetic {id}"), "added": PREHISTORY}),
                );
                owned.push(id);
            }
            // Undated entries of the backend lists.
            for list in ["liked", "disliked", "rejected"] {
                for _ in 0..5 {
                    let id = fresh();
                    dated.insert((kind, id), PREHISTORY.to_string());
                    if list == "rejected" {
                        push(&mut rejections[kind], json!({"id": id}));
                    } else {
                        push(&mut feedback[kind][list], json!({"id": id}));
                    }
                }
            }
            for d in 0..days {
                let date = day(d);
                let ts = format!("{date}T12:00:00.000000+00:00");
                let n = (per_day * (d + 1) as f64).floor() - (per_day * d as f64).floor();
                for _ in 0..n as usize {
                    let id = fresh();
                    let pos = roll(10) < 6;
                    dated.insert((kind, id), ts.clone());
                    label.insert((kind, id), pos);
                    let channel = roll(10);
                    let via_rec = (pos && channel >= 8) || (!pos && channel >= 7);
                    if via_rec {
                        // Shown three days before the outcome: the outcome's
                        // date is the one that counts.
                        let shown = format!("{}T09:30:00.000000+00:00", day(d.saturating_sub(3)));
                        let rec: i64 = sqlx::query_scalar(
                            "INSERT INTO rec_log(sub, kind, tmdb_id, rank, score, provenance, model_version, ts)
                             VALUES (?, ?, ?, 1, 0.5, 'discover', 'v', ?) RETURNING id",
                        )
                        .bind(OWNER)
                        .bind(kind)
                        .bind(id)
                        .bind(&shown)
                        .fetch_one(&pool)
                        .await
                        .unwrap();
                        sqlx::query(
                            "INSERT INTO rec_outcomes(rec_id, outcome, ts) VALUES (?, ?, ?)",
                        )
                        .bind(rec)
                        .bind(if pos { "added" } else { "disliked" })
                        .bind(&ts)
                        .execute(&pool)
                        .await
                        .unwrap();
                        if !pos {
                            push(&mut rejections[kind], json!({"id": id}));
                        }
                        continue;
                    }
                    let signal = match (pos, channel) {
                        (false, _) => "dislike",
                        (true, 0..=3) => "clicked",
                        (true, 4..=5) => "watched",
                        (true, _) => "added",
                    };
                    sqlx::query(
                        "INSERT INTO user_feedback(sub, kind, tmdb_id, signal, ts) VALUES (?, ?, ?, ?, ?)",
                    )
                    .bind(OWNER)
                    .bind(kind)
                    .bind(id)
                    .bind(signal)
                    .bind(&ts)
                    .execute(&pool)
                    .await
                    .unwrap();
                    if signal == "added" {
                        push(
                            &mut library[kind],
                            json!({"tmdbId": id, "title": format!("Synthetic {id}"),
                                   "added": format!("{date}T10:00:00Z")}),
                        );
                        owned.push(id);
                    }
                    if !pos {
                        push(&mut feedback[kind]["disliked"], json!({"id": id}));
                        push(&mut rejections[kind], json!({"id": id}));
                    }
                }
                // A dated like now and then: context, never a judgment.
                if d % 9 == 4 {
                    let id = fresh();
                    dated.insert((kind, id), ts.clone());
                    sqlx::query(
                        "INSERT INTO user_feedback(sub, kind, tmdb_id, signal, ts) VALUES (?, ?, ?, 'like', ?)",
                    )
                    .bind(OWNER)
                    .bind(kind)
                    .bind(id)
                    .bind(&ts)
                    .execute(&pool)
                    .await
                    .unwrap();
                    push(&mut feedback[kind]["liked"], json!({"id": id}));
                }
                // Something owned gets played most evenings.
                if d % 2 == 0 {
                    let id = owned[roll(owned.len() as u64) as usize];
                    let sub = if d % 6 == 0 { OTHER } else { OWNER };
                    plays.push(json!({"sub": sub, "kind": kind, "tmdbId": id,
                                      "ts": format!("{date}T20:15:00+00:00")}));
                }
            }
        }
        sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;
        let write = |name: &str, v: Value| {
            std::fs::write(dir.path().join(name), v.to_string()).unwrap();
        };
        write("library.json", library);
        write(
            "user-feedback.json",
            json!({OWNER: feedback, OTHER: {"movie": {"liked": [{"id": 1}]}}}),
        );
        write("rejections.json", rejections);
        write("plays.json", Value::Array(plays));
        Synth {
            dir,
            dated,
            label,
            seed,
        }
    }

    fn opts(&self, extra: &[&str]) -> Opts {
        let mut a = args(&["--snap", self.dir.path().to_str().unwrap()]);
        a.extend(args(extra));
        Opts::parse(&a, |_| None).unwrap()
    }

    async fn run(&self, engine: &Planted<'_>, extra: &[&str]) -> Result<Value> {
        let pool = crate::db::open_snapshot(&self.dir.path().join("exchange.db"))
            .await
            .unwrap();
        let out = run_with(
            engine,
            &pool,
            &self.opts(extra),
            OWNER.into(),
            "2030-12-31T00:00:00Z",
        )
        .await;
        pool.close().await;
        out
    }
}

/// A stand-in recipe: score = skill * (liked ? 1 : -1) + unit noise, and a
/// future add reaches the slate more often the higher the skill. It also
/// polices every cell it is handed: nothing in the context may be dated at
/// or after the cutoff, every test title must fall in the window, and no
/// title may come from the wrong side of the seal.
struct Planted<'a> {
    synth: &'a Synth,
    skill: Vec<(&'static str, f64)>,
    seal: Option<&'static str>,
    grader: bool,
    cells: StdCell<usize>,
    context_titles: StdCell<usize>,
}

impl<'a> Planted<'a> {
    fn new(synth: &'a Synth, skill: &[(&'static str, f64)]) -> Self {
        Planted {
            synth,
            skill: skill.to_vec(),
            seal: None,
            grader: false,
            cells: StdCell::new(0),
            context_titles: StdCell::new(0),
        }
    }

    fn sealed(mut self, seal: &'static str, grader: bool) -> Self {
        self.seal = Some(seal);
        self.grader = grader;
        self
    }

    /// Two uniforms in [0, 1) that depend only on (title, recipe, seed).
    fn draws(&self, kind: &str, id: i64, recipe: &str) -> (f64, f64) {
        let salt: u128 = recipe.bytes().chain(kind.bytes()).map(u128::from).sum();
        let mut g =
            Generator::new((id as u128) * 1_000_003 + salt * 7_919 + u128::from(self.synth.seed));
        let mut u = || (g.next_u64() >> 11) as f64 / (1u64 << 53) as f64;
        // Twelve uniforms, centred: close enough to a unit normal.
        let noise = (0..12).map(|_| u()).sum::<f64>() - 6.0;
        (noise, u())
    }
}

impl Engine for Planted<'_> {
    async fn score(&self, cell: &CellInput, recipe: &str, _: &Params) -> Result<Scored> {
        let skill = self
            .skill
            .iter()
            .find(|(n, _)| *n == recipe)
            .unwrap_or_else(|| panic!("unplanted recipe {recipe}"))
            .1;
        let (t, end) = (cell.cutoff.as_str(), cell.end.as_str());
        let when = |id: &i64| self.synth.dated[&(cell.kind, *id)].as_str();
        let hh = &cell.hh;
        let context = hh
            .library
            .iter()
            .map(|(i, _)| i)
            .chain(&hh.engaged)
            .chain(&hh.liked)
            .chain(&hh.disliked)
            .chain(&hh.rejected);
        let mut n_ctx = 0;
        for id in context {
            n_ctx += 1;
            assert!(
                when(id) < t,
                "{} {id} dated {} leaked into the context at {t}",
                cell.kind,
                when(id)
            );
        }
        self.context_titles.set(self.context_titles.get() + n_ctx);
        for id in hh
            .test_pos
            .iter()
            .chain(&hh.test_neg)
            .chain(&hh.future_adds)
        {
            assert!(
                when(id) >= t && when(id) < end,
                "{id} dated {} is outside {t}..{end}",
                when(id)
            );
            match (self.seal, self.grader) {
                (Some(s), false) => assert!(when(id) < s, "{id} is from the sealed period"),
                (Some(s), true) => assert!(when(id) >= s, "{id} is from before the seal"),
                _ => {}
            }
        }
        if let (Some(s), false) = (self.seal, self.grader) {
            assert!(end <= s, "window {t}..{end} reaches past the seal {s}");
        }
        self.cells.set(self.cells.get() + 1);

        let mut scores = HashMap::new();
        for id in hh.test_pos.iter().chain(&hh.test_neg) {
            let liked = self.synth.label[&(cell.kind, *id)];
            assert_eq!(liked, hh.test_pos.contains(id));
            let (noise, _) = self.draws(cell.kind, *id, recipe);
            scores.insert(*id, skill * if liked { 1.0 } else { -1.0 } + noise);
        }
        let mut hits: Vec<i64> = hh
            .future_adds
            .iter()
            .copied()
            .filter(|id| self.draws(cell.kind, *id, recipe).1 < (0.2 * skill).min(0.9))
            .collect();
        hits.sort_unstable();
        hits.extend((1..=50).map(|i| -i));
        Ok(Scored {
            scores,
            ranked: hits,
            targets: hh.future_adds.clone(),
        })
    }
}

fn width(e: &Value) -> f64 {
    e["hi"].as_f64().unwrap() - e["lo"].as_f64().unwrap()
}

#[tokio::test]
async fn nothing_leaks_past_a_cutoff_or_the_seal() {
    // 240 days of history; the last 60 are sealed.
    let synth = Synth::build(240, 0.5, 1).await;
    let seal = "2030-06-30";
    let engine = Planted::new(&synth, &[("a", 1.0)]).sealed(seal, false);
    let out = synth
        .run(
            &engine,
            &["--recipe", "a", "--seal-after", seal, "--resamples", "200"],
        )
        .await
        .unwrap();
    // The engine's own assertions ran on every cell, over a real context.
    assert!(engine.cells.get() >= 8, "{} cells", engine.cells.get());
    assert!(engine.context_titles.get() > 500);
    assert_eq!(out["mode"], "working");
    let rows = out["per_cutoff"].as_array().unwrap();
    assert!(rows.iter().all(|r| r["end"].as_str().unwrap() <= seal));
    assert!(out["totals"]["all"]["pairs"].as_u64().unwrap() > 0);

    // The sealed 60 days hold judgments; none of them was counted.
    let all = synth.label.len();
    let open = synth
        .label
        .keys()
        .filter(|k| synth.dated[k].as_str() < seal)
        .count();
    assert!(open < all);
    let counted = out["totals"]["all"]["pos"].as_u64().unwrap()
        + out["totals"]["all"]["neg"].as_u64().unwrap();
    assert!(counted as usize <= open);

    // A window that would reach the seal is refused, not clipped.
    let err = synth
        .run(
            &engine,
            &["--recipe", "a", "--seal-after", seal, "--to", "2030-06-15"],
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("sealed"), "{err}");
    // No seal and no --unsealed: refused.
    let err = synth.run(&engine, &["--recipe", "a"]).await.unwrap_err();
    assert!(err.to_string().contains("no seal"), "{err}");
}

#[tokio::test]
async fn the_snapshots_own_seal_cannot_be_loosened() {
    let synth = Synth::build(200, 0.5, 2).await;
    std::fs::write(synth.dir.path().join(SEAL_FILE), "2030-05-31\n").unwrap();
    let engine = Planted::new(&synth, &[("a", 1.0)]).sealed("2030-05-31", false);
    // The file alone seals the run.
    let out = synth
        .run(&engine, &["--recipe", "a", "--resamples", "100"])
        .await
        .unwrap();
    assert_eq!(out["seal_after"], "2030-05-31");
    for bad in [&["--unsealed"][..], &["--seal-after", "2030-06-30"][..]] {
        let mut extra = vec!["--recipe", "a"];
        extra.extend(bad);
        assert!(synth.run(&engine, &extra).await.is_err(), "{bad:?}");
    }
    // An earlier seal is fine.
    let tighter = Planted::new(&synth, &[("a", 1.0)]).sealed("2030-05-01", false);
    let out = synth
        .run(
            &tighter,
            &[
                "--recipe",
                "a",
                "--seal-after",
                "2030-05-01",
                "--resamples",
                "100",
            ],
        )
        .await
        .unwrap();
    assert_eq!(out["seal_after"], "2030-05-01");

    // replay-eval reads everything after its cutoff: it stands aside.
    let opts = crate::replay_eval::Opts::parse(
        &args(&["--snap", synth.dir.path().to_str().unwrap()]),
        |_| None,
    )
    .unwrap();
    let err = crate::replay_eval::run(&opts, OWNER.into())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("sealed"), "{err}");
}

#[tokio::test]
async fn intervals_shrink_with_more_data() {
    let mut widths = Vec::new();
    let mut gains = Vec::new();
    for per_day in [0.3, 3.0] {
        let synth = Synth::build(240, per_day, 3).await;
        let engine = Planted::new(&synth, &[("a", 0.8)]);
        let out = synth
            .run(
                &engine,
                &["--recipe", "a", "--unsealed", "--resamples", "400"],
            )
            .await
            .unwrap();
        let all = &out["totals"]["all"];
        let auc = &all["recipes"]["a"]["auc"];
        let (v, lo, hi) = (
            auc["value"].as_f64().unwrap(),
            auc["lo"].as_f64().unwrap(),
            auc["hi"].as_f64().unwrap(),
        );
        assert!(lo <= v && v <= hi, "{auc}");
        assert!(v > 0.6 && v < 0.95, "{auc}");
        widths.push(width(auc));
        gains.push(all["power"]["min_detectable_auc_gain"].as_f64());
        // Both schemes ran, and the reported one is the wider.
        let (t, b) = (&auc["by_title"], &auc["by_cutoff"]);
        let w = |p: &Value| p[1].as_f64().unwrap() - p[0].as_f64().unwrap();
        assert!((width(auc) - w(t).max(w(b))).abs() < 1e-9, "{auc}");
    }
    assert!(widths[1] < widths[0] * 0.6, "{widths:?}");
    // Ten times the judgments detect a smaller gain.
    assert!(gains[1].unwrap() < gains[0].unwrap_or(1.0), "{gains:?}");
}

#[tokio::test]
async fn paired_verdict_is_cannot_tell_on_noise_and_win_on_a_planted_effect() {
    // Two recipes of the same skill, differing only in their noise.
    let mut cannot = 0;
    for seed in 10..15 {
        let synth = Synth::build(180, 0.4, seed).await;
        let engine = Planted::new(&synth, &[("left", 1.0), ("right", 1.0)]);
        let out = synth
            .run(
                &engine,
                &[
                    "--recipe",
                    "left",
                    "--versus",
                    "right",
                    "--unsealed",
                    "--resamples",
                    "300",
                ],
            )
            .await
            .unwrap();
        let c = &out["totals"]["all"]["comparison"];
        let d = &c["auc_diff"];
        assert!(d["lo"].as_f64().unwrap() <= d["value"].as_f64().unwrap());
        if out["verdict"] == "cannot tell" {
            cannot += 1;
            assert_ne!(c["error_halved"], "yes", "{c}");
        }
    }
    assert!(
        cannot >= 4,
        "noise called a difference in {} of 5",
        5 - cannot
    );

    // A planted effect: the new recipe is much better, on plenty of data.
    let synth = Synth::build(240, 2.0, 20).await;
    let engine = Planted::new(&synth, &[("new", 2.2), ("old", 0.5)]);
    let out = synth
        .run(
            &engine,
            &[
                "--recipe",
                "new",
                "--versus",
                "old",
                "--unsealed",
                "--resamples",
                "300",
            ],
        )
        .await
        .unwrap();
    assert_eq!(
        out["verdict"], "win",
        "{}",
        out["totals"]["all"]["comparison"]
    );
    let c = &out["totals"]["all"]["comparison"];
    assert_eq!(c["error_halved"], "yes", "{c}");
    assert!(c["error_ratio"]["hi"].as_f64().unwrap() < 0.5);
    assert_eq!(c["verdict_recall@20"], "win", "{c}");
    // Swapped, the same data is a loss.
    let out = synth
        .run(
            &engine,
            &[
                "--recipe",
                "old",
                "--versus",
                "new",
                "--unsealed",
                "--resamples",
                "300",
            ],
        )
        .await
        .unwrap();
    assert_eq!(out["verdict"], "loss");
    assert_eq!(out["totals"]["all"]["comparison"]["error_halved"], "no");

    // The same effect on a handful of judgments: the interval may well clear
    // zero, but a few titles do not get to call it.
    let synth = Synth::build(80, 0.2, 21).await;
    let engine = Planted::new(&synth, &[("new", 3.0), ("old", 0.0)]);
    let flags = [
        "--recipe",
        "new",
        "--versus",
        "old",
        "--unsealed",
        "--kind",
        "movie",
        "--resamples",
        "300",
    ];
    let out = synth.run(&engine, &flags).await.unwrap();
    let all = &out["totals"]["all"];
    assert!(
        all["neg"].as_u64().unwrap() < 10 && all["pairs"].as_u64().unwrap() > 0,
        "{all}"
    );
    assert_eq!(out["verdict"], "cannot tell");
    assert_eq!(all["comparison"]["error_halved"], "cannot tell");
    assert!(all["comparison"]["verdict_note"].is_string());
}

#[tokio::test]
async fn runs_are_deterministic_for_a_seed() {
    let synth = Synth::build(150, 0.5, 4).await;
    let engine = Planted::new(&synth, &[("a", 1.0), ("b", 1.2)]);
    let base = [
        "--recipe",
        "a",
        "--versus",
        "b",
        "--unsealed",
        "--resamples",
        "200",
    ];
    let one = synth.run(&engine, &base).await.unwrap();
    let two = synth.run(&engine, &base).await.unwrap();
    assert_eq!(one, two);
    let mut other = base.to_vec();
    other.extend(["--seed", "7"]);
    let three = synth.run(&engine, &other).await.unwrap();
    assert_ne!(one["config_hash"], three["config_hash"]);
    // The point estimates do not depend on the seed; the intervals do.
    let auc = |o: &Value| o["totals"]["all"]["recipes"]["a"]["auc"].clone();
    assert_eq!(auc(&one)["value"], auc(&three)["value"]);
    assert_ne!(auc(&one), auc(&three));
    // The table is what --summary writes for sharing: no title, no member.
    let table = human(&one);
    assert!(table.contains("verdict"));
    // It covers the Tonight row's two rankings and their comparison too.
    assert!(one["tonight"]["rankings"]["tonight"]["all"]["plays"].as_u64() > Some(0));
    for line in [
        "  tonight ",
        "  recently_added ",
        "tonight vs recently_added all",
    ] {
        assert!(table.contains(line), "{line:?} in {table}");
    }
    let tonight = one["tonight"].to_string();
    for text in [&table, &tonight] {
        assert!(!text.contains("Synthetic") && !text.contains(OWNER) && !text.contains(OTHER));
        assert!(
            synth
                .dated
                .keys()
                .all(|(_, id)| !text.contains(&id.to_string()))
        );
    }
}

#[tokio::test]
async fn grader_scores_only_the_sealed_period_and_logs_each_look() {
    let synth = Synth::build(240, 0.5, 5).await;
    let seal = "2030-06-30";
    let engine = Planted::new(&synth, &[("a", 1.0), ("b", 1.0)]).sealed(seal, true);
    let log = synth.dir.path().join(GRADER_LOG);
    assert!(!log.exists());
    let flags = [
        "--recipe",
        "a",
        "--versus",
        "b",
        "--seal-after",
        seal,
        "--grader",
        "--resamples",
        "200",
    ];
    let out = synth.run(&engine, &flags).await.unwrap();
    assert_eq!(out["mode"], "grader");
    assert_eq!(out["from"], seal);
    assert_eq!(out["grader_runs_logged"], 1);
    // Totals only: no per-cutoff rows, and no title id anywhere.
    assert!(out.get("per_cutoff").is_none());
    let text = out.to_string();
    assert!(
        synth
            .label
            .keys()
            .all(|(_, id)| !text.contains(&id.to_string()))
    );
    // Every judged title of the sealed period, and only those.
    let sealed = synth
        .label
        .keys()
        .filter(|k| synth.dated[k].as_str() >= seal)
        .count() as u64;
    let all = &out["totals"]["all"];
    assert_eq!(
        all["pos"].as_u64().unwrap() + all["neg"].as_u64().unwrap(),
        sealed
    );
    // The Tonight check too: the first plays of the sealed period, as totals.
    let plays = tonight::load_plays(synth.dir.path(), None)
        .unwrap()
        .unwrap();
    let mut seen = HashSet::new();
    let sealed_firsts = plays
        .iter()
        .filter(|p| seen.insert((p.sub.clone(), p.title.clone())) && p.ts.as_str() >= seal)
        .count();
    let scored = |name: &str| out["tonight"]["rankings"][name]["all"]["plays"].as_u64();
    assert!(scored("tonight") > Some(0) && scored("tonight") <= Some(sealed_firsts as u64));
    assert_eq!(scored("tonight"), scored("recently_added"));

    let again = synth.run(&engine, &flags).await.unwrap();
    assert_eq!(again["grader_runs_logged"], 2);
    let lines: Vec<Value> = std::fs::read_to_string(&log)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 2);
    for l in &lines {
        assert_eq!(l["recipe"], "a");
        assert_eq!(l["versus"], "b");
        assert_eq!(l["config_hash"], out["config_hash"]);
        assert_eq!(l["ts"], "2030-12-31T00:00:00Z");
        assert_eq!(l["totals"], out["totals"]);
    }
    // The grader will not look before the seal, and needs one.
    let mut early = flags.to_vec();
    early.extend(["--from", "2030-03-01"]);
    assert!(synth.run(&engine, &early).await.is_err());
    assert!(
        synth
            .run(&engine, &["--recipe", "a", "--grader"])
            .await
            .is_err()
    );
    // A working run writes no log line.
    let working = Planted::new(&synth, &[("a", 1.0)]).sealed(seal, false);
    synth
        .run(
            &working,
            &["--recipe", "a", "--seal-after", seal, "--resamples", "100"],
        )
        .await
        .unwrap();
    assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 2);
}

#[tokio::test]
async fn sealed_titles_stay_out_of_the_undated_lists() {
    // A title rejected in the sealed period sits in rejections.json with no
    // date the working run may read: it must not become context.
    let synth = Synth::build(200, 0.5, 6).await;
    let seal = "2030-06-01";
    let pool = crate::db::open_snapshot(&synth.dir.path().join("exchange.db"))
        .await
        .unwrap();
    let snap = Snapshot {
        dir: synth.dir.path().to_path_buf(),
        owner: OWNER.into(),
    };
    let tl = Timeline::load(&pool, &snap, Some(seal)).await.unwrap();
    assert!(!tl.sealed_ids.is_empty());
    assert!(tl.judgments.iter().all(|j| j.ts.as_str() < seal));
    for kind in ["movie", "tv"] {
        assert!(tl.library[kind].iter().all(|r| r.added.as_str() < seal));
        let hh = tl.household(kind, "2030-05-01", "2030-05-31");
        for id in hh.rejected.iter().chain(&hh.disliked).chain(&hh.liked) {
            assert!(synth.dated[&(kind, *id)].as_str() < "2030-05-01");
        }
        // The undated prehistory entries are still there.
        assert!(hh.rejected.len() >= 5 && hh.liked.len() >= 5);
    }
    pool.close().await;
}

/// The real recipes, end to end, over the replay goldens' snapshot: one
/// cutoff with a window to the end of the data is replay-eval's own AUC.
#[tokio::test]
async fn one_open_window_matches_replay_eval() {
    let g: Value =
        serde_json::from_str(include_str!("../../tests/fixtures/replay-goldens.json")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    crate::replay_eval::tests::build_snapshot(dir.path(), &g["snapshot"]).await;
    let owner = g["snapshot"]["owner"].as_str().unwrap().to_string();
    let pool = crate::db::open_snapshot(&dir.path().join("exchange.db"))
        .await
        .unwrap();
    let opts = Opts::parse(
        &args(&[
            "--snap",
            dir.path().to_str().unwrap(),
            "--recipe",
            "fused",
            "--versus",
            "ranker",
            "--unsealed",
            "--from",
            "2026-07-01",
            "--to",
            "2026-07-01",
            "--horizon-days",
            "3000",
            "--resamples",
            "200",
        ]),
        |_| None,
    )
    .unwrap();
    let out = run_with(
        &RecipeEngine {
            pool: &pool,
            shared: None,
        },
        &pool,
        &opts,
        owner,
        "now",
    )
    .await
    .unwrap();
    for case in g["cases"].as_array().unwrap() {
        if case["cutoff"] != "2026-07-01" || !case["params"].as_object().unwrap().is_empty() {
            continue;
        }
        let (recipe, kind) = (
            case["recipe"].as_str().unwrap(),
            case["kind"].as_str().unwrap(),
        );
        let row = out["per_cutoff"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["kind"] == kind)
            .unwrap();
        let want = &case["out"]["auc_all"];
        assert_eq!(row["pos"], want[2], "{recipe}/{kind}");
        assert_eq!(row["neg"], want[3], "{recipe}/{kind}");
        let (got, want) = (
            row["auc"][recipe].as_f64().unwrap(),
            want[0].as_f64().unwrap(),
        );
        assert!(
            (got - want).abs() < 1e-3,
            "{recipe}/{kind}: {got} vs {want}"
        );
        assert_eq!(
            row["future_adds"], case["out"]["future_n"],
            "{recipe}/{kind}"
        );
    }
    assert!(out["totals"]["all"]["recipes"]["ranker"]["auc"]["value"].is_number());
    assert!(out["verdict"].is_string());
    pool.close().await;
}

fn cell_of(labels: &[(bool, f64)]) -> Cell {
    let judged = labels
        .iter()
        .enumerate()
        .map(|(i, (pos, s))| Judged {
            unit: i,
            pos: *pos,
            scores: vec![*s],
        })
        .collect();
    Cell::new(0, "movie", judged, Vec::new(), [Vec::new(), Vec::new()], 1)
}

#[test]
fn pooled_auc_compares_only_inside_a_cell() {
    let layout = Layout {
        scopes: vec!["movie", "all"],
        recipes: 1,
    };
    // Replay-eval's tie case: 3.5 of 4 pairs.
    let a = cell_of(&[(true, 0.9), (true, 0.5), (false, 0.5), (false, 0.1)]);
    let point = stats::measure(std::slice::from_ref(&a), &layout, None, None);
    assert_eq!(point[layout.at(0, 0, stats::AUC)], 0.875);
    // A second cell on a far higher scale, perfectly ordered inside: pooling
    // by pairs gives (3.5 + 2) / (4 + 2), where one global ranking would
    // count its negatives above the first cell's positives.
    let mut b = cell_of(&[(true, 100.0), (false, 50.0), (false, 40.0)]);
    b.cutoff = 1;
    let both = [a, b];
    let point = stats::measure(&both, &layout, None, None);
    assert!((point[layout.at(1, 0, stats::AUC)] - 5.5 / 6.0).abs() < 1e-12);
    // Counting the second cutoff twice is the same as having it twice.
    let twice = stats::measure(&both, &layout, Some(&[1, 2]), None);
    assert!((twice[layout.at(1, 0, stats::AUC)] - 7.5 / 8.0).abs() < 1e-12);
    // Weighting a title is the same as repeating it.
    let w = stats::measure(&both[..1], &layout, None, Some(&[2, 1, 1, 0]));
    // (0.9 twice) beats the one negative left; 0.5 ties it: 2.5 of 3 pairs.
    assert_eq!(w[layout.at(0, 0, stats::AUC)], 2.5 / 3.0);
}

#[test]
fn recall_and_ndcg_follow_the_slate() {
    let layout = Layout {
        scopes: vec!["all"],
        recipes: 2,
    };
    let targets = vec![
        Target {
            unit: 0,
            ranks: vec![Some(0), Some(25)],
        },
        Target {
            unit: 1,
            ranks: vec![Some(30), None],
        },
        Target {
            unit: 2,
            ranks: vec![None, None],
        },
        Target {
            unit: 3,
            ranks: vec![Some(19), Some(9)],
        },
    ];
    let cell = Cell::new(0, "tv", Vec::new(), targets, [Vec::new(), Vec::new()], 2);
    let p = stats::measure(&[cell], &layout, None, None);
    assert_eq!(p[layout.at(0, 0, stats::R20)], 0.5);
    assert_eq!(p[layout.at(0, 0, stats::R50)], 0.75);
    assert_eq!(p[layout.at(0, 1, stats::R20)], 0.25);
    assert_eq!(p[layout.at(0, 1, stats::R50)], 0.5);
    let ideal: f64 = (0..4).map(|i| 1.0 / ((i + 2) as f64).log2()).sum();
    assert!((p[layout.at(0, 0, stats::NDCG)] - 1.0 / ideal).abs() < 1e-12);
    assert!((p[layout.at(0, 1, stats::NDCG)] - (1.0 / 11f64.log2()) / ideal).abs() < 1e-12);
    assert_eq!(p[layout.paired(0, stats::D_R20)], 0.25);
    // No judged titles: no AUC, and no ratio.
    assert!(p[layout.at(0, 0, stats::AUC)].is_nan());
    assert!(p[layout.paired(0, stats::RATIO)].is_nan());
}

#[test]
fn power_needs_less_gain_with_more_judgments() {
    assert_eq!(stats::quantile(&[1.0, 2.0, 3.0, 4.0, 5.0], 0.5), 3.0);
    assert_eq!(stats::quantile(&[1.0, 2.0], 0.25), 1.25);
    // A dozen judgments cannot detect a halving from 0.83 (a gain of 0.085).
    let small = [(8, 5)];
    let mde = stats::mde_independent(0.83, &small);
    assert!(mde.is_none_or(|d| d > 0.085), "{mde:?}");
    // Six such cutoffs do better than one, sixty better still.
    let six = stats::mde_independent(0.83, &[(8, 5); 6]);
    let sixty = stats::mde_independent(0.83, &[(8, 5); 60]).unwrap();
    assert!(six.is_none_or(|d| d > sixty));
    assert!(sixty < 0.085, "{sixty}");
    // One cell's pooled SE is Hanley-McNeil's.
    let se = stats::pooled_se(0.875, &[(2, 2)]);
    assert!((se - crate::replay_eval::auc_se(0.875, 2, 2)).abs() < 1e-12);
    assert!((stats::history_multiple(0.2, 0.1) - 4.0).abs() < 1e-12);
    assert!(stats::percentile_ci([f64::NAN, f64::NAN, 1.0].into_iter()).is_none());
}

#[test]
fn opts_flags_and_dates() {
    let o = Opts::parse(&[], |k| (k == "HOME").then(|| "/home/x".to_string())).unwrap();
    assert_eq!(o.snap, PathBuf::from("/home/x/eex-recsys-snap"));
    assert_eq!((o.recipe.as_str(), o.resamples), ("fused", 2000));
    assert!(o.versus.is_none() && !o.grader && !o.unsealed);
    let o = Opts::parse(
        &args(&[
            "--grader",
            "--seal-after",
            "2030-06-30",
            "--versus",
            "ranker",
            "--kind",
            "tv",
            "--step-days",
            "14",
            "--horizon-days",
            "28",
            "--versus-params",
            "{\"ridge\":2}",
        ]),
        |_| None,
    )
    .unwrap();
    assert!(o.grader);
    assert_eq!(o.kinds, ["tv"]);
    assert_eq!((o.step_days, o.horizon_days), (Some(14), Some(28)));
    assert_eq!(o.seal_after.unwrap().to_string(), "2030-06-30");
    for bad in [
        &["--seal-after", "2030-6-30"][..],
        &["--seal-after", "30/06/2030"],
        &["--step-days", "0"],
        &["--resamples", "5"],
        &["--versus-params", "{}"],
        &["--kind", "show"],
        &["--from"],
    ] {
        assert!(Opts::parse(&args(bad), |_| None).is_err(), "{bad:?}");
    }
}

struct FnRanker<F>(F);

impl<F> TonightRanker for FnRanker<F>
where
    F: Fn(&[String], &str, &[Title]) -> Vec<Title>,
{
    async fn rank(&self, room: &[String], ts: &str, candidates: &[Title]) -> Result<Vec<Title>> {
        Ok((self.0)(room, ts, candidates))
    }
}

fn scope(from: Option<&'static str>) -> tonight::Scope<'static> {
    tonight::Scope {
        kinds: &["movie", "tv"],
        from,
        resamples: 200,
        seed: 1,
    }
}

fn play(sub: &str, kind: &'static str, id: i64, ts: &str) -> Play {
    Play {
        sub: sub.into(),
        title: Title { kind, tmdb_id: id },
        ts: ts.into(),
        at: tonight::epoch(ts).unwrap(),
    }
}

#[tokio::test]
async fn tonight_ranks_what_was_owned_and_unwatched() {
    // Movies 1..=8, added one a day from 2030-01-01; a show (tv 1) added last.
    let mut library: HashMap<Title, i64> = (1..=8)
        .map(|i| {
            let at = tonight::epoch(&format!("2030-01-0{i}T10:00:00Z")).unwrap();
            (
                Title {
                    kind: "movie",
                    tmdb_id: i,
                },
                at,
            )
        })
        .collect();
    library.insert(
        Title {
            kind: "tv",
            tmdb_id: 1,
        },
        tonight::epoch("2030-01-09 10:00:00").unwrap(),
    );
    let mut plays = vec![
        // The newest of what is owned then (1..=4): top of "recently added".
        play("m:a", "movie", 4, "2030-01-04T20:00:00+00:00"),
        // Owned 1..=8 and the show; a has seen 4. Movie 1 is the oldest of
        // the eight candidates left: rank 8, outside the top 5.
        play("m:a", "movie", 1, "2030-01-10T20:00:00+00:00"),
        // b joins a within the hour for the show: one room, one event. The
        // show is the newest title, rank 1.
        play("m:a", "tv", 1, "2030-01-11T20:00:00+00:00"),
        play("m:b", "tv", 1, "2030-01-11T20:30:00+00:00"),
        // A second episode: the show is watched now, not an event.
        play("m:a", "tv", 1, "2030-01-12T20:00:00+00:00"),
        // Not in the library; and played before it was added.
        play("m:a", "movie", 99, "2030-01-12T21:00:00+00:00"),
        play("m:b", "movie", 8, "2030-01-02T20:00:00+00:00"),
    ];
    plays.sort_by_key(|p| p.at);
    let ranker = RecentlyAdded {
        added: library.clone(),
    };
    let events = Events::new(&library, &plays, &scope(None));
    let out = events.report(&events.place(&ranker).await.unwrap());
    let all = &out["all"];
    assert_eq!(all["plays"], 3, "{out}");
    assert_eq!(all["hit@5"]["value"], num(2.0 / 3.0));
    assert_eq!(all["hit@10"]["value"], 1.0);
    assert_eq!(all["mrr"]["value"], num((1.0 + 1.0 / 8.0 + 1.0) / 3.0));
    assert_eq!(out["tv"]["plays"], 1);
    assert_eq!(events.skipped["repeat_plays"], 1);
    assert_eq!(events.skipped["title_not_in_library"], 1);
    assert_eq!(events.skipped["played_before_added"], 1);
    let (lo, hi) = (
        all["hit@5"]["lo"].as_f64().unwrap(),
        all["hit@5"]["hi"].as_f64().unwrap(),
    );
    assert!(lo <= 2.0 / 3.0 && 2.0 / 3.0 <= hi);

    // What a ranker returns outside its candidates is ignored.
    let rooms = std::cell::RefCell::new(Vec::new());
    let oldest_first = FnRanker(|room: &[String], ts: &str, c: &[Title]| {
        rooms
            .borrow_mut()
            .push((room.to_vec(), ts.to_string(), c.len()));
        let mut v = c.to_vec();
        v.sort();
        v.insert(
            0,
            Title {
                kind: "movie",
                tmdb_id: 99,
            },
        );
        v
    });
    let out = events.report(&events.place(&oldest_first).await.unwrap());
    // Movie 4 is last of four, movie 1 first, the show last of six (the room
    // has seen movies 1, 4 and 8 between them).
    assert_eq!(
        out["all"]["mrr"]["value"],
        num((0.25 + 1.0 + 1.0 / 6.0) / 3.0)
    );
    assert_eq!(oldest_first.rank(&[], "", &[]).await.unwrap().len(), 1);
    let rooms = rooms.into_inner();
    assert_eq!(
        rooms[0],
        (
            vec!["m:a".to_string()],
            "2030-01-04T20:00:00+00:00".to_string(),
            4
        )
    );
    assert_eq!(rooms[2].0, ["m:a", "m:b"]);
    assert_eq!(rooms[2].2, 6);

    // Scoring from a date on (the grader) still counts earlier plays as seen.
    let late = Events::new(&library, &plays, &scope(Some("2030-01-11")));
    assert_eq!(late.place(&ranker).await.unwrap().len(), 1);
    assert_eq!(late.skipped["repeat_plays"], 1);
}

const T: &str = "2030-03-04T20:00:00+00:00";

fn movie(tmdb_id: i64) -> Title {
    Title {
        kind: "movie",
        tmdb_id,
    }
}

fn mark(sub: &str, id: i64, signal: &str, ts: &str) -> Mark {
    Mark {
        sub: sub.into(),
        title: movie(id),
        signal: signal.into(),
        at: tonight::epoch(ts).unwrap(),
    }
}

/// The real recipe over a made-up catalog: 160 movies in 8 clusters (id % 8),
/// all owned since before the record. `A` likes cluster 1 before `T`.
struct Room {
    db: crate::recipes::tonight::tests::Db,
    added: HashMap<Title, i64>,
}

const A: &str = "local:synth-a";
const B: &str = "local:synth-b";

impl Room {
    async fn new() -> Room {
        let at = tonight::epoch(PREHISTORY).unwrap();
        Room {
            db: crate::recipes::tonight::tests::db(160, 0).await,
            added: (1..=160).map(|i| (movie(i), at)).collect(),
        }
    }

    fn recipe<'a>(&'a self, marks: &[Mark], plays: &'a [Play]) -> Recipe<'a> {
        Recipe {
            pool: &self.db.pool,
            added: &self.added,
            plays,
            marks: marks.to_vec(),
            runtimes: HashMap::new(),
            catalog: Default::default(),
        }
    }

    /// The row at `ts`, over titles 41..=160.
    async fn row(&self, r: &Recipe<'_>, room: &[&str], ts: &str) -> Vec<i64> {
        let room: Vec<String> = room.iter().map(|m| m.to_string()).collect();
        let candidates: Vec<Title> = (41..=160).map(movie).collect();
        let ranked = r.rank(&room, ts, &candidates).await.unwrap();
        ranked.into_iter().map(|t| t.tmdb_id).collect()
    }
}

fn before() -> Vec<Mark> {
    (0..5)
        .map(|i| mark(A, 1 + 8 * i, "like", "2030-02-01T12:00:00+00:00"))
        .chain((0..3).map(|i| mark(A, 2 + 8 * i, "dislike", "2030-02-02T12:00:00+00:00")))
        .collect()
}

/// Everything a member could still do from `ts` on, all of it pointing away
/// from what they liked before: judge the candidates and their neighbours,
/// and play cluster 2 through.
fn after(ts: &str) -> (Vec<Mark>, Vec<Play>) {
    let mut marks = Vec::new();
    let mut plays = Vec::new();
    for sub in [A, B] {
        for i in 0..20 {
            marks.push(mark(sub, 1 + 8 * i, "dislike", ts));
            marks.push(mark(sub, 4 + 8 * i, "reject", ts));
            marks.push(mark(sub, 5 + 8 * i, "clicked", ts));
            plays.push(play(sub, "movie", 2 + 8 * i, ts));
        }
        marks.push(mark(sub, 200, "watched", ts));
    }
    (marks, plays)
}

#[tokio::test]
async fn a_future_signal_never_moves_an_earlier_tonight_row() {
    let r = Room::new().await;
    let known = before();
    let clean = r.recipe(&known, &[]);
    let alone = r.row(&clean, &[A], T).await;
    assert_eq!(alone.len(), tonight::ROW);
    // The taste is at work: cluster 1 leads, cluster 2 does not.
    assert_eq!(alone[0] % 8, 1, "{alone:?}");
    let both = r.row(&clean, &[A, B], T).await;

    // At the very second of the play, a day later and a year later.
    for ts in [T, "2030-03-05T20:00:00+00:00", "2031-03-04T20:00:00+00:00"] {
        let (marks, plays) = after(ts);
        let marks: Vec<Mark> = known.iter().cloned().chain(marks).collect();
        let spoiled = r.recipe(&marks, &plays);
        assert_eq!(r.row(&spoiled, &[A], T).await, alone, "planted at {ts}");
        assert_eq!(r.row(&spoiled, &[A, B], T).await, both, "planted at {ts}");
        // Nor does having ranked a later evening first, with one member's
        // taste and models built from all of it.
        let later = r.row(&spoiled, &[A], "2031-06-01T20:00:00+00:00").await;
        assert_ne!(later, alone);
        assert_eq!(r.row(&spoiled, &[A], T).await, alone, "after a later play");
    }

    // The same signals one second earlier are fair to use, and do count.
    let (marks, plays) = after("2030-03-04T19:59:59+00:00");
    let marks: Vec<Mark> = known.iter().cloned().chain(marks).collect();
    let informed = r.recipe(&marks, &plays);
    let row = r.row(&informed, &[A], T).await;
    assert!(row.iter().all(|id| id % 8 != 1 && id % 8 != 4), "{row:?}");
}

#[tokio::test]
async fn a_plays_own_early_signal_does_not_give_it_away() {
    // The live `watched` signal lands 40% in, before the play's own date, and
    // a verdict can follow it. For a title nobody had played, neither counts.
    let r = Room::new().await;
    let known = before();
    let clean = r.row(&r.recipe(&known, &[]), &[A], T).await;
    let mut marks = known.clone();
    marks.push(mark(A, 60, "watched", "2030-03-04T19:20:00+00:00"));
    marks.push(mark(A, 60, "like", "2030-03-04T19:50:00+00:00"));
    let early = r.recipe(&marks, &[]);
    assert_eq!(r.row(&early, &[A], T).await, clean);
    // A click with no such mark was known before the play and stays.
    let mut clicked = known;
    clicked.extend((0..8).map(|i| mark(A, 44 + 8 * i, "clicked", "2030-03-01T19:00:00+00:00")));
    assert_ne!(r.row(&r.recipe(&clicked, &[]), &[A], T).await, clean);
}

#[tokio::test]
async fn sealed_rows_do_not_reach_the_tonight_check() {
    let synth = Synth::build(200, 0.5, 8).await;
    let seal = "2030-06-01";
    let engine = Planted::new(&synth, &[("a", 1.0)]).sealed(seal, false);
    let flags = ["--recipe", "a", "--seal-after", seal, "--resamples", "100"];
    let honest = synth.run(&engine, &flags).await.unwrap();
    assert!(honest["tonight"]["rankings"]["tonight"]["all"]["plays"].as_u64() > Some(0));

    // Rewrite the sealed period: every owned title vetoed and played.
    let pool = crate::db::open(&synth.dir.path().join("exchange.db"))
        .await
        .unwrap();
    let path = synth.dir.path().join("plays.json");
    let mut plays: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let owned = plays.as_array().unwrap().clone();
    for p in &owned {
        sqlx::query(
            "INSERT OR IGNORE INTO user_feedback(sub, kind, tmdb_id, signal, ts)
             VALUES (?, ?, ?, 'reject', '2030-06-01T00:00:00.000000+00:00')",
        )
        .bind(p["sub"].as_str())
        .bind(p["kind"].as_str())
        .bind(p["tmdbId"].as_i64())
        .execute(&pool)
        .await
        .unwrap();
        let mut late = p.clone();
        late["ts"] = json!("2030-06-01T20:15:00+00:00");
        plays.as_array_mut().unwrap().push(late);
    }
    sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
    std::fs::write(&path, plays.to_string()).unwrap();
    let out = synth.run(&engine, &flags).await.unwrap();
    assert_eq!(out["tonight"], honest["tonight"]);
}

#[tokio::test]
async fn the_tonight_verdict_needs_enough_plays_that_differ() {
    // One first play a day of a different movie, 40 candidates throughout.
    let library: HashMap<Title, i64> = (1..=100)
        .map(|i| (movie(i), tonight::epoch(PREHISTORY).unwrap()))
        .collect();
    let plays: Vec<Play> = (0..60)
        .map(|d| {
            let ts = format!("{}T20:00:00+00:00", day(d));
            play("m:a", "movie", 1 + d as i64, &ts)
        })
        .collect();
    let events = Events::new(&library, &plays, &scope(None));
    // The old ranking always misses; the new one hits the first `n` plays.
    let miss: Vec<Option<usize>> = vec![Some(12); 60];
    let hits = |n: usize| -> Vec<Option<usize>> {
        (0..60).map(|i| Some(if i < n { 0 } else { 12 })).collect()
    };
    let call = |new: &Vec<Option<usize>>, old: &Vec<Option<usize>>| {
        events.compare(new, old)["all"].clone()
    };
    // Nine hits against none is a tidy interval above zero, and too few.
    let nine = call(&hits(9), &miss);
    assert!(nine["hit@5_diff"]["value"].as_f64() > Some(0.0));
    assert_eq!(nine["verdict"], "cannot tell");
    assert!(nine["verdict_note"].is_string());
    let win = call(&hits(40), &miss);
    assert_eq!(
        (&win["verdict"], &win["verdict_note"]),
        (&json!("win"), &Value::Null)
    );
    assert_eq!(win["only_new_hits"], 40);
    assert_eq!(call(&miss, &hits(40))["verdict"], "loss");
    // Two rankings that each win half the plays: plenty of data, no winner.
    let split = |odd: bool| -> Vec<Option<usize>> {
        (0..60)
            .map(|i| Some(if (i % 2 == 1) == odd { 0 } else { 12 }))
            .collect()
    };
    let even = call(&split(true), &split(false));
    assert_eq!(
        (&even["verdict"], &even["verdict_note"]),
        (&json!("cannot tell"), &Value::Null)
    );
    // Wins bunched in a few weeks widen the interval past the by-play one.
    assert_eq!(call(&hits(20), &miss)["hit@5_diff"]["method"], "week");
}

#[test]
fn sealed_plays_are_dropped_on_load() {
    let dir = tempfile::tempdir().unwrap();
    assert!(tonight::load_plays(dir.path(), None).unwrap().is_none());
    std::fs::write(
        dir.path().join("plays.json"),
        json!([
            {"sub": "m:a", "kind": "movie", "tmdbId": 2, "ts": "2030-02-01T20:00:00+00:00"},
            {"sub": "m:a", "kind": "tv", "tmdbId": 3, "ts": "2030-01-01 20:00:00"},
            {"sub": "m:a", "kind": "movie", "tmdbId": 4, "ts": "2030-03-01T00:00:00Z"},
            {"sub": "m:a", "kind": "episode", "tmdbId": 5, "ts": "2030-01-01T00:00:00Z"},
            {"sub": "m:a", "kind": "movie", "tmdbId": 6, "ts": "yesterday"},
        ])
        .to_string(),
    )
    .unwrap();
    let all = tonight::load_plays(dir.path(), None).unwrap().unwrap();
    assert_eq!(
        all.iter().map(|p| p.title.tmdb_id).collect::<Vec<_>>(),
        [3, 2, 4]
    );
    let open = tonight::load_plays(dir.path(), Some("2030-03-01"))
        .unwrap()
        .unwrap();
    assert_eq!(open.len(), 2);
    assert!(open.iter().all(|p| p.ts.as_str() < "2030-03-01"));
}
