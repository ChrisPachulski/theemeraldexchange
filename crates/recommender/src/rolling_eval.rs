//! `eex-recommender rolling-eval`: the household replay of `replay-eval`,
//! repeated over rolling cutoffs and pooled, with honest error bars.
//!
//! One cutoff on a one-household server judges a couple of dozen titles; its
//! AUC cannot tell a real improvement from luck. This harness replays every
//! cutoff T in `--from..--to` (every `--step-days`), scores what was judged
//! or added in [T, T + `--horizon-days`), and pools:
//!
//! * judgment AUC: (positive, negative) pairs are compared only inside one
//!   (cutoff, kind) cell, then pooled by pair count;
//! * recall@20 / recall@50 and nDCG@10 of the titles added to the library in
//!   the window, against the recipe's slate at T;
//! * 95% percentile bootstrap intervals, the wider of two schemes: judged
//!   titles resampled inside their cutoff, and whole cutoffs resampled;
//! * with `--versus`, both recipes on identical cutoffs and the same
//!   resamples: the AUC and recall@20 differences, the error ratio
//!   (1 - AUC_recipe) / (1 - AUC_versus) (0.5 = ranking error halved) and a
//!   verdict, "win", "loss" or "cannot tell" (a win or loss needs the whole
//!   interval on one side of zero, and at least ten judged titles a class);
//! * a power report: the smallest AUC gain these class sizes can detect at
//!   80% power, and how much more history a halving of the error needs;
//! * the "tonight" check (see [`tonight`]) when the snapshot has plays.json:
//!   the real recipe and "recently added" on identical plays, with a paired
//!   verdict on their Hit@5.
//!
//! # Sealing
//!
//! `--seal-after DATE` (or a `seal-after` file in the snapshot, which the
//! flag may tighten but never loosen) closes everything dated on or after
//! DATE: such rows are filtered out in SQL or dropped while parsing, no
//! window may reach past the date, and titles touched in the sealed period
//! are kept out of the undated context lists. A run without a seal must say
//! `--unsealed`. `--grader` is the opposite: it scores only the sealed
//! period, prints totals only, and appends one line (timestamp, recipe,
//! config hash, totals) to `grader-log.jsonl` in the snapshot, so every look
//! at the final period leaves a trace.
//!
//! # Snapshot directory
//!
//! Written by `scripts/export-recommender-snapshot.sh`; it never enters the
//! repo.
//!
//! * `exchange.db`: a consistent copy of the recommender's database
//!   (`sqlite3 .backup`), opened read-only and immutable. Read: the catalog
//!   tables, `user_feedback(sub, kind, tmdb_id, signal, ts)`,
//!   `rec_log(id, sub, kind, tmdb_id, ts)`, `rec_outcomes(rec_id, outcome,
//!   ts)` and `household_rejections(kind, tmdb_id, ts)`.
//! * `library.json`: `{"movie": [...], "tv": [...]}`, each entry
//!   `{"tmdbId": 603, "title": "...", "added": "2026-01-31T10:00:00Z"}`: the
//!   Radarr `/api/v3/movie` and Sonarr `/api/v3/series` lists the gateway
//!   reads as the library (extra fields are ignored; `added` is required).
//! * `user-feedback.json`: the gateway's USER_FEEDBACK_PATH file,
//!   `{"<sub>": {"movie": {"liked": [{"id": 1, "title": "..."}],
//!   "disliked": [...]}, "tv": {...}}}`.
//! * `rejections.json`: the gateway's REJECTIONS_PATH file,
//!   `{"movie": [{"id": 1, "title": "..."}], "tv": [...]}`.
//! * `plays.json` (optional): `[{"sub": "<member>", "kind": "movie" | "tv",
//!   "tmdbId": 603, "ts": "2026-02-01T20:15:00+00:00"}, ...]`, one row per
//!   known play; an episode is a play of its show (`kind` "tv", the show's
//!   TMDB id). Timestamps are UTC, RFC 3339.
//! * `seal-after` (optional): one line, `YYYY-MM-DD`.
//! * `grader-log.jsonl`: appended by `--grader`.
//!
//! The two JSON lists carry no timestamps. An entry counts as known at T
//! when exchange.db dates it before T, or does not date it at all and holds
//! no judgment of that title on or after T.
//!
//! # What a replay cannot undo
//!
//! The catalog (popularity, votes, which titles exist) is the snapshot's,
//! not T's. `user_feedback` keeps one timestamp per (title, signal), so a
//! repeated signal moves to its latest date and leaves the earlier context.
//! Both recipes of a comparison see the same context, so neither favours one.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{Days, NaiveDate};
use serde_json::{Map, Value, json};
use sqlx::SqlitePool;

use crate::context::Params;
use crate::recipes::{self, Caches};
use crate::replay_eval::{self, Household, Snapshot, parse_params};
use crate::{Error, Result};

pub(crate) mod stats;
pub(crate) mod tonight;

use stats::{Boot, Cell, Estimate, Judged, Layout, Target, num};
use tonight::Title;

/// The snapshot file that seals a final period (one `YYYY-MM-DD` line).
pub const SEAL_FILE: &str = "seal-after";
/// Where `--grader` leaves its trace, inside the snapshot.
pub const GRADER_LOG: &str = "grader-log.jsonl";

const POS_SIGNALS: &[&str] = &["added", "clicked", "watched"];
const POS_OUTCOMES: &[&str] = &["added", "clicked"];
/// The fewest judged positives, negatives (or future adds, for recall) a
/// scope needs before its intervals may call a win or a loss.
const MIN_CLASS: usize = 10;
/// Later than any timestamp: the upper bound of an unsealed read.
const OPEN: &str = "9999-12-31";

pub(crate) fn kind_static(kind: &str) -> Option<&'static str> {
    match kind {
        "movie" => Some("movie"),
        "tv" => Some("tv"),
        _ => None,
    }
}

fn invalid(msg: impl Into<String>) -> Error {
    Error::Invalid(msg.into())
}

fn parse_date(flag: &str, s: &str) -> std::result::Result<NaiveDate, String> {
    // The strict form only: dates are compared as strings against timestamps.
    NaiveDate::parse_from_str(s, "%Y-%m-%d")
        .ok()
        .filter(|d| d.to_string() == s)
        .ok_or_else(|| format!("{flag} {s:?}: want YYYY-MM-DD"))
}

fn plus(d: NaiveDate, days: u64) -> NaiveDate {
    d.checked_add_days(Days::new(days))
        .unwrap_or(NaiveDate::MAX)
}

/// How much of the snapshot a run may see.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Everything before the seal.
    Working,
    /// Only the sealed period is scored (everything before it is context).
    Grader,
    /// No seal anywhere; the caller said so.
    Unsealed,
}

impl Mode {
    fn name(self) -> &'static str {
        match self {
            Mode::Working => "working",
            Mode::Grader => "grader",
            Mode::Unsealed => "unsealed",
        }
    }
}

/// A dated judgment of the owner's.
struct Judgment {
    kind: &'static str,
    id: i64,
    pos: bool,
    ts: String,
}

struct LibRow {
    id: i64,
    title: Option<String>,
    added: String,
}

/// The undated backend lists of one kind.
#[derive(Default)]
struct Lists {
    liked: HashSet<i64>,
    disliked: HashSet<i64>,
    rejected: HashSet<i64>,
}

/// Everything a run may see, read once.
pub(crate) struct Timeline {
    library: HashMap<&'static str, Vec<LibRow>>,
    judgments: Vec<Judgment>,
    lists: HashMap<&'static str, Lists>,
    /// When a list entry was recorded: (list, kind, id) -> ts.
    dated: HashMap<(&'static str, &'static str, i64), String>,
    /// Titles with any record in the sealed period: never context.
    sealed_ids: HashSet<(&'static str, i64)>,
}

impl Timeline {
    /// Reads the snapshot. With `seal` (working mode) nothing dated on or
    /// after it is selected or kept; the one thing learnt about the sealed
    /// period is which titles it touches, to keep them out of the context.
    pub(crate) async fn load(
        pool: &SqlitePool,
        snap: &Snapshot,
        seal: Option<&str>,
    ) -> Result<Timeline> {
        let lib = replay_eval::read_json(snap, "library.json")?;
        let fb = replay_eval::read_json(snap, "user-feedback.json")?;
        let rej = replay_eval::read_json(snap, "rejections.json")?;
        Self::from_lists(pool, &snap.owner, &lib, &fb[&snap.owner], &rej, seal).await
    }

    /// `load` with the lists already in hand: `lib` and `rej` shaped as
    /// library.json and rejections.json, `fb` as the owner's entry of
    /// user-feedback.json (the tuner reads them from the live database).
    pub(crate) async fn from_lists(
        pool: &SqlitePool,
        owner: &str,
        lib: &Value,
        fb: &Value,
        rej: &Value,
        seal: Option<&str>,
    ) -> Result<Timeline> {
        let bound = seal.unwrap_or(OPEN);

        let mut library = HashMap::new();
        let mut lists = HashMap::new();
        for kind in ["movie", "tv"] {
            let mut rows = Vec::new();
            for x in lib[kind].as_array().into_iter().flatten() {
                let Some(id) = x["tmdbId"].as_i64().filter(|i| *i != 0) else {
                    continue;
                };
                let added = x["added"]
                    .as_str()
                    .ok_or_else(|| invalid(format!("library.json {kind} {id}: no added date")))?;
                if added < bound {
                    rows.push(LibRow {
                        id,
                        title: x["title"].as_str().map(String::from),
                        added: added.into(),
                    });
                }
            }
            library.insert(kind, rows);
            let mine = &fb[kind];
            lists.insert(
                kind,
                Lists {
                    liked: replay_eval::ids(&mine["liked"]),
                    disliked: replay_eval::ids(&mine["disliked"]),
                    rejected: replay_eval::ids(&rej[kind]),
                },
            );
        }

        let mut judgments = Vec::new();
        let mut dated: HashMap<(&'static str, &'static str, i64), String> = HashMap::new();
        let mut note = |list: &'static str, kind: &'static str, id: i64, ts: &str| {
            dated
                .entry((list, kind, id))
                .and_modify(|t| {
                    if ts < t.as_str() {
                        *t = ts.to_string();
                    }
                })
                .or_insert_with(|| ts.to_string());
        };

        let rows: Vec<(String, i64, String, String)> = sqlx::query_as(
            "SELECT kind, tmdb_id, signal, ts FROM user_feedback WHERE sub = ? AND ts < ?",
        )
        .bind(owner)
        .bind(bound)
        .fetch_all(pool)
        .await?;
        for (kind, id, signal, ts) in rows {
            let Some(kind) = kind_static(&kind) else {
                continue;
            };
            match signal.as_str() {
                s if POS_SIGNALS.contains(&s) => judgments.push(Judgment {
                    kind,
                    id,
                    pos: true,
                    ts,
                }),
                "dislike" => {
                    note("disliked", kind, id, &ts);
                    judgments.push(Judgment {
                        kind,
                        id,
                        pos: false,
                        ts,
                    });
                }
                "like" => note("liked", kind, id, &ts),
                _ => {}
            }
        }

        // An outcome is dated by when it happened, not by when the pick was
        // shown: a pick shown before T and disliked after it is not known at T.
        let rows: Vec<(String, i64, String, String)> = sqlx::query_as(
            "SELECT l.kind, l.tmdb_id, o.outcome, o.ts FROM rec_log l
               JOIN rec_outcomes o ON o.rec_id = l.id
              WHERE l.sub = ? AND o.outcome IN ('added', 'clicked', 'disliked') AND o.ts < ?",
        )
        .bind(owner)
        .bind(bound)
        .fetch_all(pool)
        .await?;
        for (kind, id, outcome, ts) in rows {
            let Some(kind) = kind_static(&kind) else {
                continue;
            };
            judgments.push(Judgment {
                kind,
                id,
                pos: POS_OUTCOMES.contains(&outcome.as_str()),
                ts,
            });
        }

        // The household list is fed by every member's dislikes and rejects.
        let rows: Vec<(String, i64, String)> = sqlx::query_as(
            "SELECT kind, tmdb_id, ts FROM household_rejections WHERE ts < ?1
             UNION ALL
             SELECT kind, tmdb_id, ts FROM user_feedback
              WHERE signal IN ('reject', 'dislike') AND ts < ?1",
        )
        .bind(bound)
        .fetch_all(pool)
        .await?;
        for (kind, id, ts) in rows {
            if let Some(kind) = kind_static(&kind) {
                note("rejected", kind, id, &ts);
            }
        }

        let mut sealed_ids = HashSet::new();
        if let Some(seal) = seal {
            let rows: Vec<(String, i64)> = sqlx::query_as(
                "SELECT kind, tmdb_id FROM user_feedback WHERE signal != 'shown' AND ts >= ?1
                 UNION
                 SELECT kind, tmdb_id FROM household_rejections WHERE ts >= ?1
                 UNION
                 SELECT l.kind, l.tmdb_id FROM rec_log l JOIN rec_outcomes o ON o.rec_id = l.id
                  WHERE o.outcome != 'ignored' AND o.ts >= ?1",
            )
            .bind(seal)
            .fetch_all(pool)
            .await?;
            for (kind, id) in rows {
                if let Some(kind) = kind_static(&kind) {
                    sealed_ids.insert((kind, id));
                }
            }
        }
        judgments.sort_by(|a, b| (&a.ts, a.kind, a.id).cmp(&(&b.ts, b.kind, b.id)));
        Ok(Timeline {
            library,
            judgments,
            lists,
            dated,
            sealed_ids,
        })
    }

    /// First and last day with a judgment dated on or after `from`.
    pub(crate) fn span(&self, from: Option<&str>) -> Option<(NaiveDate, NaiveDate)> {
        let days: Vec<NaiveDate> = self
            .judgments
            .iter()
            .filter(|j| from.is_none_or(|f| j.ts.as_str() >= f))
            .filter_map(|j| NaiveDate::parse_from_str(j.ts.get(..10)?, "%Y-%m-%d").ok())
            .collect();
        Some((*days.iter().min()?, *days.iter().max()?))
    }

    /// The household as it stood at `t`, and what it then judged or added in
    /// [`t`, `end`). Nothing dated on or after `t` reaches the context.
    pub(crate) fn household(&self, kind: &'static str, t: &str, end: &str) -> Household {
        let window = |ts: &str| ts >= t && ts < end;
        let mut before = Vec::new();
        let mut adds = HashSet::new();
        for row in &self.library[kind] {
            if row.added.as_str() < t {
                before.push((row.id, row.title.clone()));
            } else if window(&row.added) {
                adds.insert(row.id);
            }
        }
        let of_kind = || self.judgments.iter().filter(move |j| j.kind == kind);
        let pick = |pos: bool, want: &dyn Fn(&str) -> bool| -> HashSet<i64> {
            of_kind()
                .filter(|j| j.pos == pos && want(&j.ts))
                .map(|j| j.id)
                .collect()
        };
        let mut pos_in = pick(true, &window);
        let neg_in = pick(false, &window);
        pos_in.extend(&adds);
        let conflict: HashSet<i64> = pos_in.intersection(&neg_in).copied().collect();
        let owned: HashSet<i64> = before.iter().map(|(i, _)| *i).collect();
        let minus = |a: &HashSet<i64>, b: &HashSet<i64>| -> HashSet<i64> {
            a.difference(b).copied().collect()
        };
        let test_pos = minus(&minus(&pos_in, &conflict), &owned);
        let test_neg = minus(&minus(&neg_in, &conflict), &owned);
        let test_ids: HashSet<i64> = test_pos.union(&test_neg).copied().collect();

        // Judged at any time from t on (inside the window or past it).
        let later: HashSet<i64> = of_kind()
            .filter(|j| j.ts.as_str() >= t)
            .map(|j| j.id)
            .collect();
        let known = |list: &'static str, ids: &HashSet<i64>| -> HashSet<i64> {
            ids.iter()
                .copied()
                .filter(|id| {
                    !test_ids.contains(id)
                        && !self.sealed_ids.contains(&(kind, *id))
                        && match self.dated.get(&(list, kind, *id)) {
                            Some(ts) => ts.as_str() < t,
                            None => !later.contains(id),
                        }
                })
                .collect()
        };
        let before_t = |ts: &str| ts < t;
        let mut disliked = known("disliked", &self.lists[kind].disliked);
        disliked.extend(minus(&pick(false, &before_t), &test_ids));
        Household {
            library: before,
            engaged: minus(&pick(true, &before_t), &test_ids),
            liked: known("liked", &self.lists[kind].liked),
            disliked,
            rejected: known("rejected", &self.lists[kind].rejected),
            test_pos,
            test_neg,
            test_imp: HashSet::new(),
            future_adds: minus(&adds, &neg_in),
        }
    }
}

/// One (cutoff, kind) to score.
pub(crate) struct CellInput {
    pub kind: &'static str,
    pub cutoff: String,
    /// The window is [cutoff, end); the household already reflects it.
    #[allow(dead_code)]
    pub end: String,
    pub hh: Household,
}

/// What a recipe made of a cell.
pub(crate) struct Scored {
    /// Scores of the judged titles the recipe can score.
    pub scores: HashMap<i64, f64>,
    /// Its slate at T, best first (50).
    pub ranked: Vec<i64>,
    /// The future adds it could have served (in the catalog, not owned).
    pub targets: HashSet<i64>,
}

/// Scores a cell with a named recipe. The CLI's engine runs the real
/// recipes; the tests plant their own.
pub(crate) trait Engine {
    async fn score(&self, cell: &CellInput, recipe: &str, params: &Params) -> Result<Scored>;
}

/// The real recipes over the snapshot's exchange.db.
pub(crate) struct RecipeEngine<'a> {
    pub pool: &'a SqlitePool,
    /// Catalogs and priors to share between cells (the tuner's); None builds
    /// them afresh per cell, dated by its cutoff.
    pub shared: Option<&'a Caches>,
}

impl Engine for RecipeEngine<'_> {
    async fn score(&self, cell: &CellInput, recipe: &str, params: &Params) -> Result<Scored> {
        // Fresh caches per cell and recipe: the ranker caches its fitted
        // model per household, and one fitted at another cutoff would leak.
        // The catalog's "this year" is the cutoff's.
        let caches = Arc::new(match self.shared {
            Some(shared) => shared.fork(),
            None => {
                let mut caches = Caches::default();
                caches.this_year = cell.cutoff.get(..4).and_then(|y| y.parse().ok());
                caches
            }
        });
        let ctx = replay_eval::context(self.pool, &cell.hh, cell.kind).await?;
        let judged: Vec<i64> = cell
            .hh
            .test_pos
            .union(&cell.hh.test_neg)
            .copied()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let scores =
            replay_eval::score_ids(self.pool, &caches, recipe, &ctx, &judged, params).await?;
        let res = recipes::score(recipe, self.pool, &caches, &ctx, 50, params)
            .await?
            .ok_or_else(|| invalid(format!("unknown recipe: {recipe}")))?;
        let wanted: Vec<i64> = cell
            .hh
            .future_adds
            .iter()
            .copied()
            .filter(|i| !ctx.library_ids.contains(i))
            .collect();
        let targets: HashSet<i64> = if wanted.is_empty() {
            HashSet::new()
        } else {
            sqlx::query_scalar(
                "SELECT tmdb_id FROM title_features
                  WHERE kind = ? AND tmdb_id IN (SELECT value FROM json_each(?))",
            )
            .bind(cell.kind)
            .bind(serde_json::to_string(&wanted).expect("ints serialize"))
            .fetch_all(self.pool)
            .await?
            .into_iter()
            .collect()
        };
        Ok(Scored {
            scores,
            ranked: res.items.iter().map(|i| i.tmdb_id).collect(),
            targets,
        })
    }
}

/// What to run, after flags, seal and data span are reconciled.
#[derive(Clone, Debug)]
pub(crate) struct Plan {
    pub mode: Mode,
    /// (label, recipe, params): the recipe under test, then `--versus`.
    pub recipes: Vec<(String, String, Params)>,
    pub kinds: Vec<&'static str>,
    pub cutoffs: Vec<NaiveDate>,
    pub step_days: u64,
    pub horizon_days: u64,
    pub seal: Option<String>,
    pub resamples: usize,
    pub seed: u64,
}

impl Plan {
    /// Reconciles the flags with the seal and the data span. A window that
    /// would reach the sealed period is an error, never a silent clip.
    pub(crate) fn new(opts: &Opts, mode: Mode, seal: Option<&str>, tl: &Timeline) -> Result<Plan> {
        let seal_day = seal
            .map(|s| parse_date("seal", s).map_err(invalid))
            .transpose()?;
        let grader_from = if mode == Mode::Grader { seal } else { None };
        let (first, last) = tl.span(grader_from).ok_or_else(|| {
            invalid(match mode {
                Mode::Grader => "the sealed period holds no judgments to grade",
                _ => "the snapshot holds no judgments of this owner (check EEX_OWNER_SUB)",
            })
        })?;
        // The day after the last thing a window may cover.
        let data_end = plus(last, 1);
        let limit = match (mode, seal_day) {
            (Mode::Working, Some(s)) => s,
            _ => data_end,
        };
        let span = (limit - first).num_days().max(1) as u64;

        let (from, to, step, horizon);
        if mode == Mode::Grader {
            let seal_day = seal_day.expect("grader mode has a seal");
            from = opts.from.unwrap_or(seal_day);
            if from < seal_day {
                return Err(invalid(format!(
                    "--grader scores only the sealed period: --from {from} is before the seal {seal_day}"
                )));
            }
            horizon = opts
                .horizon_days
                .unwrap_or_else(|| (data_end - from).num_days().max(1) as u64);
            step = opts.step_days.unwrap_or(horizon);
            to = opts.to.unwrap_or_else(|| {
                let fit = (data_end - from).num_days().max(0) as u64;
                plus(from, fit.saturating_sub(horizon) / step * step)
            });
        } else {
            horizon = opts
                .horizon_days
                .unwrap_or(if span >= 120 { 30 } else { (span / 4).max(7) });
            step = opts.step_days.unwrap_or(horizon);
            // One horizon of history before the first cutoff.
            from = opts.from.unwrap_or_else(|| plus(first, horizon));
            let latest = limit.checked_sub_days(Days::new(horizon));
            to = match (opts.to, latest) {
                (Some(to), _) => to,
                (None, Some(latest)) if latest >= from => latest,
                _ => {
                    return Err(invalid(format!(
                        "not enough history: judgments run {first}..{last}, which leaves no \
                         {horizon}-day window from {from}; pass --from/--horizon-days"
                    )));
                }
            };
            if let (Mode::Working, Some(s)) = (mode, seal_day)
                && plus(to, horizon) > s
            {
                return Err(invalid(format!(
                    "sealed after {s}: a cutoff at {to} with a {horizon}-day window would read \
                     the sealed period (the last cutoff allowed is {})",
                    latest.map_or_else(|| "none".into(), |d| d.to_string())
                )));
            }
        }
        if step == 0 || horizon == 0 {
            return Err(invalid("--step-days and --horizon-days must be at least 1"));
        }
        if to < from {
            return Err(invalid(format!("--to {to} is before --from {from}")));
        }
        let mut cutoffs = Vec::new();
        let mut t = from;
        while t <= to && cutoffs.len() < 10_000 {
            cutoffs.push(t);
            t = plus(t, step);
        }

        let mut recipes = vec![(
            opts.recipe.clone(),
            opts.recipe.clone(),
            opts.params.clone(),
        )];
        if let Some(v) = &opts.versus {
            let params = opts
                .versus_params
                .clone()
                .unwrap_or_else(|| opts.params.clone());
            if *v == opts.recipe && params == opts.params {
                return Err(invalid(
                    "--versus is the same recipe with the same params: nothing to compare",
                ));
            }
            let label = if *v == opts.recipe {
                format!("{v}#versus")
            } else {
                v.clone()
            };
            recipes.push((label, v.clone(), params));
        }
        Ok(Plan {
            mode,
            recipes,
            kinds: opts.kinds.clone(),
            cutoffs,
            step_days: step,
            horizon_days: horizon,
            seal: seal.map(String::from),
            resamples: opts.resamples,
            seed: opts.seed,
        })
    }

    /// A short digest of everything that decides the numbers.
    pub(crate) fn config_hash(&self) -> String {
        use sha2::Digest as _;
        let text = format!(
            "{:?}|{:?}|{:?}|{:?}|{}|{}|{:?}|{}|{}|{}",
            self.mode.name(),
            self.recipes,
            self.kinds,
            self.cutoffs,
            self.step_days,
            self.horizon_days,
            self.seal,
            self.resamples,
            self.seed,
            env!("CARGO_PKG_VERSION"),
        );
        let digest = sha2::Sha256::digest(text.as_bytes());
        digest.iter().take(8).map(|b| format!("{b:02x}")).collect()
    }
}

/// The scored cells of a run and the counts beside them.
pub(crate) struct Measured {
    pub cells: Vec<Cell>,
    pub layout: Layout,
    pub units: usize,
    /// Per cell: (cutoff, end, pos, neg, future adds, unscored, context).
    rows: Vec<Value>,
}

/// Scores every (cutoff, kind) with every recipe of the plan.
pub(crate) async fn measure_cells<E: Engine>(
    engine: &E,
    tl: &Timeline,
    plan: &Plan,
) -> Result<Measured> {
    let n = plan.recipes.len();
    let mut scopes = plan.kinds.clone();
    scopes.push("all");
    let layout = Layout { scopes, recipes: n };
    let single = Layout {
        scopes: vec!["all"],
        recipes: n,
    };
    let mut unit_of: HashMap<(&'static str, i64), usize> = HashMap::new();
    let mut cells = Vec::new();
    let mut rows = Vec::new();
    for (ci, t) in plan.cutoffs.iter().enumerate() {
        let (cutoff, end) = (t.to_string(), plus(*t, plan.horizon_days).to_string());
        for &kind in &plan.kinds {
            let input = CellInput {
                kind,
                cutoff: cutoff.clone(),
                end: end.clone(),
                hh: tl.household(kind, &cutoff, &end),
            };
            let mut scored = Vec::with_capacity(n);
            for (_, recipe, params) in &plan.recipes {
                scored.push(engine.score(&input, recipe, params).await?);
            }
            let hh = &input.hh;
            let mut fresh = [Vec::new(), Vec::new()];
            let mut unit = |id: i64, neg: bool| -> usize {
                let next = unit_of.len();
                *unit_of.entry((kind, id)).or_insert_with(|| {
                    fresh[usize::from(!neg)].push(next);
                    next
                })
            };
            let ids: BTreeSet<i64> = hh.test_pos.union(&hh.test_neg).copied().collect();
            let mut judged = Vec::new();
            let mut unscored = 0usize;
            for id in ids {
                // Both recipes must score a title for it to count for either.
                let s: Vec<f64> = scored
                    .iter()
                    .filter_map(|sc| sc.scores.get(&id).copied())
                    .filter(|x| x.is_finite())
                    .collect();
                if s.len() < n {
                    unscored += 1;
                    continue;
                }
                let pos = hh.test_pos.contains(&id);
                judged.push(Judged {
                    unit: unit(id, !pos),
                    pos,
                    scores: s,
                });
            }
            let wanted: BTreeSet<i64> = scored[0]
                .targets
                .iter()
                .copied()
                .filter(|id| scored.iter().all(|sc| sc.targets.contains(id)))
                .collect();
            let targets: Vec<Target> = wanted
                .into_iter()
                .map(|id| Target {
                    unit: unit(id, false),
                    ranks: scored
                        .iter()
                        .map(|sc| sc.ranked.iter().take(50).position(|r| *r == id))
                        .collect(),
                })
                .collect();
            let cell = Cell::new(ci, kind, judged, targets, fresh, n);
            let (pos, neg) = cell.sizes();
            let point = stats::measure(std::slice::from_ref(&cell), &single, None, None);
            let aucs: Map<String, Value> = plan
                .recipes
                .iter()
                .enumerate()
                .map(|(r, (label, _, _))| (label.clone(), num(point[single.at(0, r, stats::AUC)])))
                .collect();
            rows.push(json!({
                "cutoff": cutoff,
                "end": end,
                "kind": kind,
                "pos": pos,
                "neg": neg,
                "pairs": pos * neg,
                "future_adds": cell.targets.len(),
                "unscored": unscored,
                "ctx": {
                    "lib": hh.library.len(),
                    "eng": hh.engaged.len(),
                    "liked": hh.liked.len(),
                    "dis": hh.disliked.len(),
                    "rej": hh.rejected.len(),
                },
                "auc": aucs,
            }));
            cells.push(cell);
        }
    }
    Ok(Measured {
        cells,
        layout,
        units: unit_of.len(),
        rows,
    })
}

/// Totals of one scope: counts, each recipe's metrics, the paired
/// comparison and the power report.
fn scope_totals(m: &Measured, plan: &Plan, point: &[f64], boot: &Boot, s: usize) -> Value {
    let scope = m.layout.scopes[s];
    let mine: Vec<&Cell> = m
        .cells
        .iter()
        .filter(|c| scope == "all" || c.kind == scope)
        .collect();
    let sizes: Vec<(usize, usize)> = mine.iter().map(|c| c.sizes()).collect();
    let pos: usize = sizes.iter().map(|x| x.0).sum();
    let neg: usize = sizes.iter().map(|x| x.1).sum();
    let pairs: usize = sizes.iter().map(|x| x.0 * x.1).sum();
    let adds: usize = mine.iter().map(|c| c.targets.len()).sum();

    let est = |j: usize| Estimate::new(point, boot, j);
    let mut recipes = Map::new();
    for (r, (label, _, _)) in plan.recipes.iter().enumerate() {
        recipes.insert(
            label.clone(),
            json!({
                "auc": est(m.layout.at(s, r, stats::AUC)).json(),
                "recall@20": est(m.layout.at(s, r, stats::R20)).json(),
                "recall@50": est(m.layout.at(s, r, stats::R50)).json(),
                "ndcg@10": est(m.layout.at(s, r, stats::NDCG)).json(),
            }),
        );
    }

    let paired = (plan.recipes.len() == 2).then(|| {
        (
            est(m.layout.paired(s, stats::D_AUC)),
            est(m.layout.paired(s, stats::D_R20)),
            est(m.layout.paired(s, stats::RATIO)),
        )
    });
    let comparison = paired.as_ref().map(|(d_auc, d_r20, ratio)| {
        // A percentile interval over a handful of titles is too narrow to
        // trust (a class of three can resample to the same answer every
        // time), so below the floor no interval gets to call a result.
        let thin = pos.min(neg) < MIN_CLASS;
        let call = |v: &'static str, enough: bool| if enough { v } else { "cannot tell" };
        // The ratio is an error: below 0.5 is "halved", so the test is flipped.
        let halved = match ratio.verdict(0.5) {
            "loss" => "yes",
            "win" => "no",
            _ => "cannot tell",
        };
        let note = thin
            .then(|| format!("fewer than {MIN_CLASS} judged positives or negatives: no verdict"));
        json!({
            "new": plan.recipes[0].0,
            "old": plan.recipes[1].0,
            "auc_diff": d_auc.json(),
            "recall@20_diff": d_r20.json(),
            "error_ratio": ratio.json(),
            "error_halved": call(halved, !thin),
            "verdict": call(d_auc.verdict(0.0), !thin),
            "verdict_recall@20": call(d_r20.verdict(0.0), adds >= MIN_CLASS),
            "verdict_note": note,
        })
    });

    // The baseline is the recipe compared against (the only one, alone).
    let base = plan.recipes.len() - 1;
    let measured = point[m.layout.at(s, base, stats::AUC)];
    let assumed = !(measured.is_finite() && (0.5..1.0).contains(&measured));
    let a0 = if assumed { 0.8 } else { measured };
    let se0 = stats::pooled_se(a0, &sizes);
    let halving = (1.0 - a0) / 2.0;
    let independent = stats::mde_independent(a0, &sizes);
    let paired_mde = paired
        .as_ref()
        .map(|(d, _, _)| stats::mde_from_se(d.se))
        .filter(|x| x.is_finite());
    // First order (the standard error held at the baseline's) when the exact
    // answer is "not even a perfect ranker".
    let today = paired_mde.unwrap_or_else(|| stats::mde_from_se(2f64.sqrt() * se0));
    let multiple = stats::history_multiple(today, halving);
    let days = (plan.cutoffs.len() as u64 - 1) * plan.step_days + plan.horizon_days;
    let power = json!({
        "baseline": plan.recipes[base].0,
        "baseline_auc": num(a0),
        "baseline_auc_assumed": assumed,
        "se_hanley_mcneil": num(se0),
        "min_detectable_auc_gain": independent.map(num),
        "min_detectable_auc_gain_paired": paired_mde.map(num),
        "halving_gain": num(halving),
        "halving_detectable": today.is_finite() && today <= halving,
        "history_days": days,
        "history_multiple_to_detect_halving": num(multiple),
        "history_days_to_detect_halving": num((days as f64 * multiple).ceil()),
    });

    json!({
        "cutoffs": mine.iter().map(|c| c.cutoff).collect::<BTreeSet<_>>().len(),
        "cells_with_pairs": sizes.iter().filter(|x| x.0 * x.1 > 0).count(),
        "pos": pos,
        "neg": neg,
        "pairs": pairs,
        "future_adds": adds,
        "recipes": recipes,
        "comparison": comparison,
        "power": power,
    })
}

/// The whole report. Grader mode leaves the per-cutoff rows out.
pub(crate) async fn evaluate<E: Engine>(engine: &E, tl: &Timeline, plan: &Plan) -> Result<Value> {
    let m = measure_cells(engine, tl, plan).await?;
    let point = stats::measure(&m.cells, &m.layout, None, None);
    let block_len = plan.horizon_days.div_ceil(plan.step_days) as usize;
    let boot = stats::bootstrap(
        &m.cells,
        &m.layout,
        m.units,
        plan.cutoffs.len(),
        block_len,
        plan.resamples,
        plan.seed,
    );
    let mut totals = Map::new();
    for (s, scope) in m.layout.scopes.iter().enumerate() {
        totals.insert((*scope).into(), scope_totals(&m, plan, &point, &boot, s));
    }
    let verdict = totals["all"]["comparison"]["verdict"].clone();
    let mut out = json!({
        "mode": plan.mode.name(),
        "recipe": plan.recipes[0].0,
        "versus": plan.recipes.get(1).map(|r| r.0.clone()),
        "config_hash": plan.config_hash(),
        "seal_after": plan.seal,
        "kinds": plan.kinds,
        "from": plan.cutoffs.first().map(|d| d.to_string()),
        "to": plan.cutoffs.last().map(|d| d.to_string()),
        "step_days": plan.step_days,
        "horizon_days": plan.horizon_days,
        "resamples": plan.resamples,
        "seed": plan.seed,
        "totals": totals,
        "verdict": verdict,
    });
    if plan.mode != Mode::Grader {
        out["per_cutoff"] = Value::Array(m.rows);
    }
    Ok(out)
}

/// The `tonight` recipe against "recently added" over the snapshot's plays:
/// totals only, in every mode. None without plays.json.
async fn tonight_report(
    pool: &SqlitePool,
    snap: &Path,
    tl: &Timeline,
    plan: &Plan,
) -> Result<Option<Value>> {
    let working_seal = match plan.mode {
        Mode::Working => plan.seal.as_deref(),
        _ => None,
    };
    let Some(plays) = tonight::load_plays(snap, working_seal)? else {
        return Ok(None);
    };
    let mut library = HashMap::new();
    for (kind, rows) in &tl.library {
        for row in rows {
            if let Some(at) = tonight::epoch(&row.added) {
                library.insert(
                    Title {
                        kind,
                        tmdb_id: row.id,
                    },
                    at,
                );
            }
        }
    }
    let from = match plan.mode {
        Mode::Grader => plan.seal.as_deref(),
        _ => None,
    };
    let events = tonight::Events::new(
        &library,
        &plays,
        &tonight::Scope {
            kinds: &plan.kinds,
            from,
            resamples: plan.resamples,
            seed: plan.seed,
        },
    );
    let recent = tonight::RecentlyAdded {
        added: library.clone(),
    };
    let recipe = tonight::Recipe {
        pool,
        added: &library,
        plays: &plays,
        marks: tonight::load_marks(pool, working_seal).await?,
        runtimes: tonight::load_runtimes(pool).await?,
        catalog: Default::default(),
    };
    let (new, old) = (events.place(&recipe).await?, events.place(&recent).await?);
    Ok(Some(json!({
        "rankings": {
            "tonight": events.report(&new),
            "recently_added": events.report(&old),
        },
        "comparison": events.compare(&new, &old),
        "skipped": events.skipped,
        "row": tonight::ROW,
        "taste": "refitted for every play, from what was dated before it",
    })))
}

/// The seal a run must honour: the snapshot's `seal-after` file, which
/// `--seal-after` may move earlier but not later.
pub(crate) fn resolve_seal(snap: &Path, flag: Option<NaiveDate>) -> Result<Option<String>> {
    let path = snap.join(SEAL_FILE);
    let file = match std::fs::read_to_string(&path) {
        Ok(text) => Some(parse_date(SEAL_FILE, text.trim()).map_err(invalid)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(invalid(format!("{}: {e}", path.display()))),
    };
    match (flag, file) {
        (Some(f), Some(s)) if f > s => Err(invalid(format!(
            "--seal-after {f} is later than the snapshot's seal {s}"
        ))),
        (Some(f), _) => Ok(Some(f.to_string())),
        (None, s) => Ok(s.map(|d| d.to_string())),
    }
}

pub(crate) fn resolve_mode(opts: &Opts, seal: Option<&str>) -> Result<Mode> {
    match (opts.grader, opts.unsealed, seal) {
        (true, true, _) => Err(invalid("--grader and --unsealed do not go together")),
        (true, _, None) => Err(invalid("--grader needs a seal (--seal-after DATE)")),
        (true, _, Some(_)) => Ok(Mode::Grader),
        (false, true, Some(s)) => Err(invalid(format!(
            "--unsealed, but there is a seal ({s}); drop one of them"
        ))),
        (false, true, None) => Ok(Mode::Unsealed),
        (false, false, Some(_)) => Ok(Mode::Working),
        (false, false, None) => Err(invalid(
            "no seal: pass --seal-after DATE (everything from DATE on stays unread), or \
             --unsealed to say there is no final period to protect",
        )),
    }
}

/// Appends the grader's trace and returns how many runs the log now holds.
fn log_grader_run(snap: &Path, out: &Value, now: &str) -> Result<usize> {
    let path = snap.join(GRADER_LOG);
    let line = json!({
        "ts": now,
        "recipe": out["recipe"],
        "versus": out["versus"],
        "config_hash": out["config_hash"],
        "seal_after": out["seal_after"],
        "totals": out["totals"],
        "tonight": out["tonight"],
    });
    let io = |e: std::io::Error| invalid(format!("{}: {e}", path.display()));
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(io)?;
    writeln!(f, "{line}").map_err(io)?;
    Ok(std::fs::read_to_string(&path).map_err(io)?.lines().count())
}

/// One whole run against a snapshot: seal, plan, scores, tonight, and the
/// grader's log line. `now` is the log's timestamp.
pub(crate) async fn run_with<E: Engine>(
    engine: &E,
    pool: &SqlitePool,
    opts: &Opts,
    owner: String,
    now: &str,
) -> Result<Value> {
    let seal = resolve_seal(&opts.snap, opts.seal_after)?;
    let mode = resolve_mode(opts, seal.as_deref())?;
    let snap = Snapshot {
        dir: opts.snap.clone(),
        owner,
    };
    let read_bound = match mode {
        Mode::Working => seal.as_deref(),
        _ => None,
    };
    let tl = Timeline::load(pool, &snap, read_bound).await?;
    let plan = Plan::new(opts, mode, seal.as_deref(), &tl)?;
    let mut out = evaluate(engine, &tl, &plan).await?;
    out["tonight"] = json!(tonight_report(pool, &opts.snap, &tl, &plan).await?);
    if mode == Mode::Grader {
        out["grader_runs_logged"] = json!(log_grader_run(&opts.snap, &out, now)?);
    }
    Ok(out)
}

fn cell(v: &Value) -> String {
    match v {
        Value::Null => "-".into(),
        Value::Number(n) => n
            .as_f64()
            .map_or_else(|| n.to_string(), |x| format!("{x:.3}")),
        other => other.to_string(),
    }
}

fn interval(e: &Value) -> String {
    format!(
        "{} [{}, {}] {}",
        cell(&e["value"]),
        cell(&e["lo"]),
        cell(&e["hi"]),
        e["method"].as_str().unwrap_or("")
    )
}

/// The short table for people (stderr); the JSON is the record.
pub(crate) fn human(out: &Value) -> String {
    use std::fmt::Write as _;
    let mut s = String::new();
    let _ = writeln!(
        s,
        "rolling-eval ({}): {} {} cutoffs {}..{} every {}d, window {}d, seal {}, config {}",
        out["mode"].as_str().unwrap_or(""),
        out["recipe"].as_str().unwrap_or(""),
        out["versus"]
            .as_str()
            .map_or_else(String::new, |v| format!("vs {v},")),
        out["from"].as_str().unwrap_or("-"),
        out["to"].as_str().unwrap_or("-"),
        out["step_days"],
        out["horizon_days"],
        out["seal_after"].as_str().unwrap_or("none"),
        out["config_hash"].as_str().unwrap_or(""),
    );
    if let Some(rows) = out["per_cutoff"].as_array() {
        let _ = writeln!(s, "  cutoff      kind   pos  neg  adds  auc");
        for r in rows {
            let aucs: Vec<String> = r["auc"]
                .as_object()
                .into_iter()
                .flatten()
                .map(|(k, v)| format!("{k}={}", cell(v)))
                .collect();
            let _ = writeln!(
                s,
                "  {}  {:<5} {:>4} {:>4} {:>5}  {}",
                r["cutoff"].as_str().unwrap_or(""),
                r["kind"].as_str().unwrap_or(""),
                r["pos"].as_u64().unwrap_or(0),
                r["neg"].as_u64().unwrap_or(0),
                r["future_adds"].as_u64().unwrap_or(0),
                aucs.join(" ")
            );
        }
    }
    for (scope, t) in out["totals"].as_object().into_iter().flatten() {
        let _ = writeln!(
            s,
            "{scope}: {} pos, {} neg, {} pairs, {} future adds over {} cutoffs",
            t["pos"], t["neg"], t["pairs"], t["future_adds"], t["cutoffs"]
        );
        for (name, r) in t["recipes"].as_object().into_iter().flatten() {
            for metric in ["auc", "recall@20", "recall@50", "ndcg@10"] {
                let _ = writeln!(s, "  {name:<16} {metric:<10} {}", interval(&r[metric]));
            }
        }
        let c = &t["comparison"];
        if !c.is_null() {
            let _ = writeln!(s, "  auc diff        {}", interval(&c["auc_diff"]));
            let _ = writeln!(s, "  recall@20 diff  {}", interval(&c["recall@20_diff"]));
            let _ = writeln!(
                s,
                "  error ratio     {}  halved: {}",
                interval(&c["error_ratio"]),
                c["error_halved"].as_str().unwrap_or("")
            );
            let _ = writeln!(
                s,
                "  verdict         {}{}",
                c["verdict"].as_str().unwrap_or(""),
                c["verdict_note"]
                    .as_str()
                    .map_or_else(String::new, |n| format!(" ({n})"))
            );
        }
        let p = &t["power"];
        let _ = writeln!(
            s,
            "  power: smallest detectable AUC gain {} (paired {}); halving the error is a gain \
             of {} and needs about {}x this history",
            p["min_detectable_auc_gain"].as_f64().map_or_else(
                || "none, even for a perfect ranker".into(),
                |x| format!("{x:.3}")
            ),
            cell(&p["min_detectable_auc_gain_paired"]),
            cell(&p["halving_gain"]),
            cell(&p["history_multiple_to_detect_halving"]),
        );
    }
    let tonight = &out["tonight"];
    if !tonight.is_null() {
        let ci = |e: &Value| {
            format!(
                "{} [{}, {}]",
                cell(&e["value"]),
                cell(&e["lo"]),
                cell(&e["hi"])
            )
        };
        let _ = writeln!(
            s,
            "tonight: the first {} cards, taste {}",
            tonight["row"],
            tonight["taste"].as_str().unwrap_or("")
        );
        for (name, scopes) in tonight["rankings"].as_object().into_iter().flatten() {
            for (scope, t) in scopes.as_object().into_iter().flatten() {
                let _ = writeln!(
                    s,
                    "  {name:<14} {scope}: {} plays, hit@5 {} (chance {}), hit@10 {}, mrr {}",
                    t["plays"],
                    ci(&t["hit@5"]),
                    cell(&t["chance_hit@5"]),
                    ci(&t["hit@10"]),
                    ci(&t["mrr"]),
                );
            }
        }
        for (scope, c) in tonight["comparison"].as_object().into_iter().flatten() {
            let _ = writeln!(
                s,
                "  tonight vs recently_added {scope}: hit@5 diff {} {}, only tonight hit {}, only \
                 recently_added hit {}, verdict {}{}",
                ci(&c["hit@5_diff"]),
                c["hit@5_diff"]["method"].as_str().unwrap_or(""),
                c["only_new_hits"],
                c["only_old_hits"],
                c["verdict"].as_str().unwrap_or(""),
                c["verdict_note"]
                    .as_str()
                    .map_or_else(String::new, |n| format!(" ({n})"))
            );
        }
    }
    if let Some(n) = out["grader_runs_logged"].as_u64() {
        let _ = writeln!(s, "grader runs on this snapshot so far: {n}");
    }
    s
}

pub struct Opts {
    pub snap: PathBuf,
    pub recipe: String,
    pub versus: Option<String>,
    pub params: Params,
    pub versus_params: Option<Params>,
    pub kinds: Vec<&'static str>,
    pub from: Option<NaiveDate>,
    pub to: Option<NaiveDate>,
    pub step_days: Option<u64>,
    pub horizon_days: Option<u64>,
    pub seal_after: Option<NaiveDate>,
    pub unsealed: bool,
    pub grader: bool,
    pub resamples: usize,
    pub seed: u64,
    /// Also write the printed table here: dates, counts and scores only, so
    /// it can leave the box when the snapshot may not.
    pub summary: Option<PathBuf>,
}

pub const USAGE: &str = "eex-recommender rolling-eval [--snap DIR] [--recipe ranker|ranker_prior|fused] \
    [--versus RECIPE] [--params JSON] [--versus-params JSON] [--kind movie|tv|both] \
    [--from YYYY-MM-DD] [--to YYYY-MM-DD] [--step-days N] [--horizon-days H] \
    (--seal-after YYYY-MM-DD [--grader] | --unsealed) [--resamples N] [--seed N] \
    [--summary FILE]";

impl Opts {
    /// The snapshot defaults to EEX_SNAP, then ~/eex-recsys-snap.
    pub fn parse(
        args: &[String],
        env: impl Fn(&str) -> Option<String>,
    ) -> std::result::Result<Self, String> {
        let home = env("HOME").map(PathBuf::from).unwrap_or_default();
        let mut o = Opts {
            snap: env("EEX_SNAP").map_or_else(|| home.join("eex-recsys-snap"), PathBuf::from),
            recipe: "fused".into(),
            versus: None,
            params: Params::new(),
            versus_params: None,
            kinds: vec!["movie", "tv"],
            from: None,
            to: None,
            step_days: None,
            horizon_days: None,
            seal_after: None,
            unsealed: false,
            grader: false,
            resamples: 2000,
            seed: 20_260_101,
            summary: None,
        };
        let mut it = args.iter();
        while let Some(flag) = it.next() {
            match flag.as_str() {
                "--grader" => {
                    o.grader = true;
                    continue;
                }
                "--unsealed" => {
                    o.unsealed = true;
                    continue;
                }
                _ => {}
            }
            let val = it.next().ok_or_else(|| format!("{flag} needs a value"))?;
            let days = || {
                val.parse::<u64>()
                    .ok()
                    .filter(|n| *n > 0)
                    .ok_or_else(|| format!("{flag} {val:?}: want a number of days"))
            };
            match flag.as_str() {
                "--snap" => o.snap = PathBuf::from(val),
                "--recipe" => o.recipe = val.clone(),
                "--versus" => o.versus = Some(val.clone()),
                "--params" => o.params = parse_params(val).map_err(|e| e.to_string())?,
                "--versus-params" => {
                    o.versus_params = Some(parse_params(val).map_err(|e| e.to_string())?);
                }
                "--kind" => {
                    o.kinds = match val.as_str() {
                        "both" => vec!["movie", "tv"],
                        "movie" => vec!["movie"],
                        "tv" => vec!["tv"],
                        _ => return Err(format!("--kind {val:?}: movie, tv or both")),
                    }
                }
                "--from" => o.from = Some(parse_date(flag, val)?),
                "--to" => o.to = Some(parse_date(flag, val)?),
                "--seal-after" => o.seal_after = Some(parse_date(flag, val)?),
                "--step-days" => o.step_days = Some(days()?),
                "--horizon-days" => o.horizon_days = Some(days()?),
                "--resamples" => {
                    o.resamples = val
                        .parse()
                        .ok()
                        .filter(|n| *n >= 100)
                        .ok_or_else(|| format!("--resamples {val:?}: want at least 100"))?;
                }
                "--summary" => o.summary = Some(PathBuf::from(val)),
                "--seed" => o.seed = val.parse().map_err(|_| format!("--seed {val:?}"))?,
                _ => return Err(format!("unknown flag {flag:?}")),
            }
        }
        if o.versus_params.is_some() && o.versus.is_none() {
            return Err("--versus-params needs --versus".into());
        }
        Ok(o)
    }
}

/// The CLI: one JSON document on stdout, the table on stderr.
pub async fn run(opts: &Opts, owner: String) -> Result<()> {
    let pool = crate::db::open_snapshot(&opts.snap.join("exchange.db")).await?;
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let engine = RecipeEngine {
        pool: &pool,
        shared: None,
    };
    let res = run_with(&engine, &pool, opts, owner, &now).await;
    pool.close().await;
    let out = res?;
    let table = human(&out);
    if let Some(path) = &opts.summary {
        std::fs::write(path, &table).map_err(|e| invalid(format!("{}: {e}", path.display())))?;
    }
    eprint!("{table}");
    println!("{out}");
    Ok(())
}

#[cfg(test)]
mod tests;
