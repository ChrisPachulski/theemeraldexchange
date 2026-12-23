//! The nightly tuner: does another ranking config suit this household better
//! than the active one? It runs at 03:30 inside the service (or by hand,
//! `eex-recommender tune`), reads only exchange.db, sends nothing anywhere,
//! and ends in a sentence for the owner, never in a change:
//!
//! * it writes `tuner_report` rows and, at most, an INACTIVE `model_config`
//!   row. It never sets `active` or `challenger`, never updates or deletes a
//!   `model_config` row, and seeds none;
//! * `eex-recommender tuner-report` prints the latest report, the command
//!   that starts the candidate as the interleaving challenger, and, once a
//!   challenger has run, what the household's own clicks say.
//!
//! # What is compared
//!
//! One member's judgments (whoever has judged most) are replayed with
//! `rolling-eval`'s engine: at each cutoff a config ranks what was judged or
//! added after it, knowing only what came before. The candidates are a fixed
//! list of single moves from the active config ([`candidates`]):
//!
//! | name            | move                                              | judged by |
//! |-----------------|---------------------------------------------------|-----------|
//! | `looser`        | `ridge` / 3: trust the household's own data more  | AUC       |
//! | `firmer`        | `ridge` x 3: trust the starting weights more      | AUC       |
//! | `varied`        | `calibration` + 0.2, `redundancy` + 0.1           | recall@20 |
//! | `public-prior`  | `ranker_prior`, when a prior is loaded            | AUC       |
//! | `no-prior`      | `ranker`, when `ranker_prior` is active           | AUC       |
//! | `prior-looser`  | `prior_ridge` / 4, when `ranker_prior` is active  | AUC       |
//! | `ranker`        | `ranker`, when an older recipe is active          | AUC       |
//!
//! At most five apply at a time. `varied` only reorders the slate, which AUC
//! cannot see, so it is judged by the titles later added.
//!
//! # Why the best of five is not enough
//!
//! Try enough configs on the same few dozen judgments and one will look
//! better by luck; look again every night and it will happen sooner or later.
//! Three things keep that rate at or below [`decide::FALSE_WIN_RATE`] (5%) for
//! the whole life of an active config, not per night:
//!
//! 1. **Search and confirmation never share a title's judgment.** The search
//!    reads only what is dated before a day S (later rows are filtered out in
//!    SQL). It may be as greedy as it likes: it nominates the one candidate
//!    with the largest gain in standard errors. Only judgments dated from S
//!    on can confirm it. On the first run S splits the history that exists
//!    (the newest 40%, at least 80 titles, are kept back); later S is always
//!    "today", so a confirmation waits for new judgments. No day that a
//!    run has scored can ever be in a later confirmation window.
//! 2. **One candidate, one look.** The size of the confirmation is fixed at
//!    nomination (80% power for the gain the search saw, 80 to 200 titles).
//!    Until it is reached a night only counts titles; the difference is
//!    neither computed nor shown. Then it is tested once. Win or lose, that
//!    window is spent.
//! 3. **A shrinking budget.** The j-th confirmation against one active config
//!    may err with probability 5% / (j (j + 1)): 2.5%, 0.83%, 0.42%, ... These
//!    sum to 5% however many there are. Activating a config starts anew.
//!
//! A candidate is recommended only when the whole interval of its gain, at
//! that level, lies above zero, the gain is at least 0.01, and the other
//! metric did not get significantly worse. The interval is the widest of four
//! bootstrap intervals (see [`decide`]). At these sample sizes only large
//! gains can pass: "cannot tell" is the expected answer, not a failure.
//!
//! Limits: the replay inherits rolling-eval's (today's catalog; judgments the
//! household made on what the active config chose to show, which favours the
//! active config), every cutoff here also uses this year's release ages, and
//! people's habits change. So the replay earns a candidate a live trial, not
//! activation.
//!
//! # The live trial
//!
//! With a challenger flagged, strips are interleaved (`crate::interleave`) and
//! each strip in which one arm drew more engagement is a win for it. If the
//! arms are equally good that is a fair coin, whatever came before. The report
//! shows a 95% *confidence sequence* for the challenger's share of the decided
//! strips ([`decide::win_share`]): an anytime-valid rule, so it may be read
//! every day and the trial stopped the day the interval leaves one half. The
//! plain 95% intervals printed beside it are for one look only.
//!
//! # Cost
//!
//! Most nights only count titles. A search (at most 8 cutoffs x 2 kinds x 6
//! configs) or a confirmation (6 x 2 x 2) runs one step at a time on one
//! blocking thread, idles for half as long as it worked after each step, and
//! gives up after [`BUDGET`]; the attempt is not repeated until something new
//! is judged. It shares the server's catalogs and holds no lock and no
//! transaction while it scores; its reads go through their own read-only
//! connection.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use chrono::{DateTime, Days, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sqlx::SqlitePool;

use crate::config::Config;
use crate::context::{
    ModelConfig, Param, Params, get_active_model_config, get_challenger_model_config,
    sanitize_model_params,
};
use crate::recipes::{self, Caches, Def};
use crate::rolling_eval::{
    CellInput, Engine, Measured, Mode, Plan, RecipeEngine, Scored, Timeline, measure_cells,
};
use crate::{Error, Result, household, metrics};

mod decide;
use decide::{Metric, Nomination, Pair, Verdict};

/// Wall clock for one night's scoring: 03:30 to 03:50, before the hourly and
/// the TMDB jobs at 04:00.
pub const BUDGET: Duration = Duration::from_secs(20 * 60);
/// Idle time after each step, as a share of the time it took.
const REST: f64 = 0.5;
const SEARCH_CUTOFFS: u64 = 8;
const CONFIRM_CUTOFFS: u64 = 6;
/// The shortest replay window, in days.
const MIN_HORIZON: u64 = 7;
/// Judged titles a search wants, and how many new ones make another search
/// worth its CPU.
const SEARCH_MIN: usize = 60;
const SEARCH_AGAIN: usize = 10;
/// The share of the history that is kept back on the first run.
const HOLD_BACK: f64 = 0.4;
const SEED: u64 = 20_260_101;
const KEEP_REPORTS: i64 = 400;
const KINDS: [&str; 2] = ["movie", "tv"];
/// Later than any timestamp.
const OPEN: &str = "9999-12-31";
/// Where compose puts /data on the host (DEPLOY.md).
const HOST_DB: &str = "/mnt/user/appdata/exchange-backend/recommender-db/exchange.db";

// --- candidates ---------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
struct Candidate {
    name: &'static str,
    recipe: &'static str,
    params: Params,
    metric: Metric,
}

fn to_f64(p: &Param) -> f64 {
    match p {
        Param::Int(i) => *i as f64,
        Param::Float(f) => *f,
    }
}

fn params_json(params: &Params) -> Map<String, Value> {
    params
        .iter()
        .map(|(k, p)| {
            let v = match p {
                Param::Int(i) => json!(i),
                Param::Float(f) => json!(f),
            };
            (k.clone(), v)
        })
        .collect()
}

/// Every param of `recipe`: `params` where it has the key, else the default.
fn resolved(recipe: &recipes::Recipe, params: &Params) -> Params {
    recipe
        .defaults
        .iter()
        .map(|(k, d)| {
            let p = params.get(*k).cloned().unwrap_or(match d {
                Def::Int(i) => Param::Int(*i),
                Def::Float(f) => Param::Float(*f),
            });
            (k.to_string(), p)
        })
        .collect()
}

/// The fixed moves of the module doc that apply to the active config. A
/// ranker's shared params carry over; anything else starts at the defaults.
fn candidates(active: &str, params: &Params, prior_loaded: bool) -> Vec<Candidate> {
    const RANKER: &str = "ranker";
    const PRIOR: &str = recipes::ranker_prior::NAME;
    let is_ranker = active == RANKER || active == PRIOR;
    let none = Params::new();
    let make = |name, recipe: &'static str, metric, moves: &[(&str, &dyn Fn(f64) -> f64)]| {
        let r = recipes::get(recipe).expect("a registered recipe");
        let mut p = resolved(r, if is_ranker { params } else { &none });
        for (key, change) in moves {
            let v = change(to_f64(&p[*key]));
            p.insert((*key).into(), Param::Float(v));
        }
        // The bounds the server applies when it reads the row back.
        let params = sanitize_model_params(r.defaults, &params_json(&p), "tuner candidate");
        Candidate {
            name,
            recipe,
            params,
            metric,
        }
    };
    let mut out = Vec::new();
    if !is_ranker {
        out.push(make("ranker", RANKER, Metric::Auc, &[]));
        if prior_loaded {
            out.push(make("public-prior", PRIOR, Metric::Auc, &[]));
        }
        return out;
    }
    let same = if active == PRIOR { PRIOR } else { RANKER };
    out.push(make(
        "looser",
        same,
        Metric::Auc,
        &[("ridge", &|x| x / 3.0)],
    ));
    out.push(make(
        "firmer",
        same,
        Metric::Auc,
        &[("ridge", &|x| x * 3.0)],
    ));
    out.push(make(
        "varied",
        same,
        Metric::Recall20,
        &[("calibration", &|x| x + 0.2), ("redundancy", &|x| x + 0.1)],
    ));
    if prior_loaded && active == RANKER {
        out.push(make("public-prior", PRIOR, Metric::Auc, &[]));
    }
    if prior_loaded && active == PRIOR {
        out.push(make("no-prior", RANKER, Metric::Auc, &[]));
        out.push(make(
            "prior-looser",
            PRIOR,
            Metric::Auc,
            &[("prior_ridge", &|x| x / 4.0)],
        ));
    }
    // A move that hits a bound is no move.
    let here = resolved(recipes::get(same).expect("registered"), params);
    out.retain(|c| c.recipe != same || c.params != here);
    out
}

// --- state --------------------------------------------------------------------

/// The one candidate waiting for (or facing) its confirmation.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Nominee {
    name: String,
    recipe: String,
    params: Map<String, Value>,
    metric: String,
    /// The search read nothing dated on or after this day; the confirmation
    /// reads nothing else.
    since: String,
    /// Judged titles (or added ones, for recall) its one look waits for.
    needed: usize,
    search_gain: f64,
}

/// What the next night starts from (`tuner_report.state_json`).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct State {
    /// Digest of the active recipe and params: what the error budget is for.
    family: String,
    sub: String,
    /// Confirmations spent against this active config.
    looks: usize,
    /// Judged titles at this run, and at the last search.
    judged: usize,
    searched: usize,
    /// No confirmation window may start before this day: everything earlier
    /// may have been scored. Survives a change of the active config.
    used_through: Option<String>,
    nominee: Option<Nominee>,
    /// The recommended model_config version, while it stands.
    recommended: Option<String>,
}

const CANNOT_TELL: &str = "cannot_tell";
const WAITING: &str = "waiting";
const NO_CANDIDATE: &str = "no_candidate";
const NOT_CONFIRMED: &str = "not_confirmed";
const RECOMMENDED: &str = "recommended";
const UNFINISHED: &str = "unfinished";

struct Outcome {
    status: &'static str,
    message: String,
}

fn family_of(recipe: &str, params: &Params) -> String {
    use sha2::Digest as _;
    let text = format!("{recipe}|{}", Value::Object(params_json(params)));
    let digest = sha2::Sha256::digest(text.as_bytes());
    digest.iter().take(8).map(|b| format!("{b:02x}")).collect()
}

async fn latest_state(pool: &SqlitePool) -> Result<(i64, State)> {
    let row: Option<(i64, String)> =
        sqlx::query_as("SELECT id, state_json FROM tuner_report ORDER BY id DESC LIMIT 1")
            .fetch_optional(pool)
            .await?;
    Ok(match row {
        None => (0, State::default()),
        Some((id, text)) => {
            let state = serde_json::from_str(&text)
                .map_err(|e| Error::Invalid(format!("tuner_report {id} state_json: {e}")))?;
            (id, state)
        }
    })
}

// --- evidence -----------------------------------------------------------------

/// Titles judged or added in a span that the catalog can score.
#[derive(Clone, Copy, Debug, Default)]
struct Counts {
    pos: usize,
    neg: usize,
    adds: usize,
}

impl Counts {
    fn judged(self) -> usize {
        self.pos + self.neg
    }

    fn of(self, metric: Metric) -> usize {
        match metric {
            Metric::Auc => self.judged(),
            Metric::Recall20 => self.adds,
        }
    }

    fn enough(self, metric: Metric, needed: usize) -> bool {
        self.of(metric) >= needed
            && (metric == Metric::Recall20 || self.pos.min(self.neg) >= decide::CONFIRM_CLASS)
    }
}

/// The household's record as the tuner may read it.
struct Record<'a> {
    pool: &'a SqlitePool,
    sub: &'a str,
    lists: household::Household,
    all: Timeline,
    scorable: HashMap<&'static str, HashSet<i64>>,
    first: NaiveDate,
    last: NaiveDate,
}

impl<'a> Record<'a> {
    async fn load(pool: &'a SqlitePool, sub: &'a str) -> Result<Option<Record<'a>>> {
        let Some(lists) = household::load(pool, sub).await? else {
            return Ok(None);
        };
        let mut r = Record {
            pool,
            sub,
            all: Self::timeline(pool, sub, &lists, None).await?,
            lists,
            scorable: HashMap::new(),
            first: NaiveDate::MIN,
            last: NaiveDate::MIN,
        };
        let Some((first, last)) = r.all.span(None) else {
            return Ok(None);
        };
        (r.first, r.last) = (first, last);
        for kind in KINDS {
            let hh = r.all.household(kind, &first.to_string(), OPEN);
            let ids: Vec<i64> = hh.test_pos.union(&hh.test_neg).copied().collect();
            let known: Vec<i64> = sqlx::query_scalar(
                "SELECT tmdb_id FROM title_features
                  WHERE kind = ? AND tmdb_id IN (SELECT value FROM json_each(?))",
            )
            .bind(kind)
            .bind(serde_json::to_string(&ids).expect("ints serialize"))
            .fetch_all(pool)
            .await?;
            r.scorable.insert(kind, known.into_iter().collect());
        }
        Ok(Some(r))
    }

    async fn timeline(
        pool: &SqlitePool,
        sub: &str,
        lists: &household::Household,
        before: Option<&str>,
    ) -> Result<Timeline> {
        let (lib, fb, rej) = (&lists.library, &lists.feedback, &lists.rejections);
        Timeline::from_lists(pool, sub, lib, fb, rej, before).await
    }

    /// What was judged from `day` on.
    fn since(&self, day: NaiveDate) -> Counts {
        let mut c = Counts::default();
        for kind in KINDS {
            let hh = self.all.household(kind, &day.to_string(), OPEN);
            let n = |ids: &HashSet<i64>| ids.intersection(&self.scorable[kind]).count();
            c.pos += n(&hh.test_pos);
            c.neg += n(&hh.test_neg);
            c.adds += n(&hh.future_adds);
        }
        c
    }

    /// The first run's split: the latest day that keeps back enough titles
    /// for a confirmation.
    fn split(&self, total: Counts) -> Option<NaiveDate> {
        let want = decide::CONFIRM_MIN.max((HOLD_BACK * total.judged() as f64).ceil() as usize);
        let mut day = self.last;
        while day > self.first {
            if self.since(day).enough(Metric::Auc, want) {
                return Some(day);
            }
            day = day.pred_opt()?;
        }
        None
    }
}

fn plus(d: NaiveDate, days: u64) -> NaiveDate {
    d.checked_add_days(Days::new(days))
        .unwrap_or(NaiveDate::MAX)
}

/// Back-to-back windows over [from, end), at most `most` of them.
fn plan(
    recipes: Vec<(String, String, Params)>,
    from: NaiveDate,
    end: NaiveDate,
    most: u64,
    seal: Option<String>,
) -> Plan {
    let span = (end - from).num_days().max(1) as u64;
    let horizon = span.div_ceil(most).max(MIN_HORIZON);
    let mut cutoffs = vec![from];
    while plus(cutoffs[cutoffs.len() - 1], horizon) < end {
        cutoffs.push(plus(cutoffs[cutoffs.len() - 1], horizon));
    }
    Plan {
        mode: if seal.is_some() {
            Mode::Working
        } else {
            Mode::Unsealed
        },
        recipes,
        kinds: KINDS.to_vec(),
        cutoffs,
        step_days: horizon,
        horizon_days: horizon,
        seal,
        resamples: 0,
        seed: SEED,
    }
}

// --- the engine ---------------------------------------------------------------

/// rolling-eval's engine, paced: shared catalogs, a pause after every step and
/// a deadline.
struct Paced<'a> {
    pool: &'a SqlitePool,
    caches: Caches,
    warmed: tokio::sync::OnceCell<()>,
    deadline: Instant,
    rest: f64,
    expired: AtomicBool,
}

impl<'a> Paced<'a> {
    fn new(pool: &'a SqlitePool, serving: &Caches, budget: Duration, rest: f64) -> Self {
        Paced {
            pool,
            caches: serving.fork(),
            warmed: tokio::sync::OnceCell::new(),
            deadline: Instant::now() + budget,
            rest,
            expired: AtomicBool::new(false),
        }
    }
}

impl Engine for Paced<'_> {
    async fn score(&self, cell: &CellInput, recipe: &str, params: &Params) -> Result<Scored> {
        if Instant::now() >= self.deadline {
            self.expired.store(true, Ordering::Relaxed);
            return Err(Error::Invalid("the tuner's time budget is spent".into()));
        }
        self.warmed
            .get_or_try_init(|| async {
                for kind in KINDS {
                    self.caches.catalog(self.pool, kind, false).await?;
                    self.caches.prior(self.pool, kind, true).await?;
                }
                Ok::<_, Error>(())
            })
            .await?;
        let start = Instant::now();
        let engine = RecipeEngine {
            pool: self.pool,
            shared: Some(&self.caches),
        };
        let scored = engine.score(cell, recipe, params).await;
        tokio::time::sleep(start.elapsed().mul_f64(self.rest)).await;
        scored
    }
}

// --- a night --------------------------------------------------------------------

/// The scheduled job and `eex-recommender tune`. Returns the night's one line.
pub async fn run(pool: &SqlitePool, config: &Config, serving: &Caches) -> Result<String> {
    let live = crate::db::open_live_read_only(&config.db_path).await?;
    let engine = Paced::new(&live, serving, BUDGET, REST);
    let start = Instant::now();
    let res = night(&engine, &engine.expired, &live, pool, config, Utc::now()).await;
    live.close().await;
    let mut line = res?;
    if start.elapsed() >= Duration::from_secs(1) {
        line.push_str(&format!(" ({} s)", start.elapsed().as_secs()));
    }
    if let Some(trial) = trial(pool, config).await? {
        line.push_str(&format!("; {}", trial.verdict));
    }
    Ok(line)
}

/// One night. Reads through `live` (read-only); writes one report through
/// `pool`, or nothing when there is nothing new to say.
async fn night<E: Engine>(
    engine: &E,
    expired: &AtomicBool,
    live: &SqlitePool,
    pool: &SqlitePool,
    config: &Config,
    now: DateTime<Utc>,
) -> Result<String> {
    let (version, recipe, params) = get_active_model_config(live, config).await?;
    let active =
        recipes::get(&recipe).ok_or_else(|| Error::Invalid(format!("unknown recipe: {recipe}")))?;
    let params = resolved(active, &params);
    let active: ModelConfig = (version, recipe, params);
    let (read_id, last) = latest_state(live).await?;

    let family = family_of(&active.1, &active.2);
    let mut state = if last.family == family {
        last.clone()
    } else {
        State {
            family,
            used_through: last.used_through.clone(),
            ..Default::default()
        }
    };
    if state.sub.is_empty() {
        let Some(sub) = busiest_member(live).await? else {
            return Ok("nothing judged yet".into());
        };
        state.sub = sub;
    }
    if let Some(v) = &state.recommended {
        let stands: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM model_config WHERE version = ?)")
                .bind(v)
                .fetch_one(live)
                .await?;
        if stands {
            return Ok(format!("{v} is recommended and waits for the owner"));
        }
        // Deleted: the owner said no.
        state.recommended = None;
    }
    let sub = state.sub.clone();
    let Some(record) = Record::load(live, &sub).await? else {
        return Ok("no library or no judgments on record yet".into());
    };
    let total = record.since(record.first);
    if read_id > 0 && last.family == state.family && total.judged() == last.judged {
        return Ok("nothing new was judged; skipped".into());
    }
    state.judged = total.judged();

    let outcome = match judge(engine, &record, &active, total, &mut state, now).await {
        Ok(o) => o,
        Err(_) if expired.load(Ordering::Relaxed) => {
            // `judge` spends a look only once it has its verdict, so what the
            // state holds is still true. The count is kept: the night is not
            // repeated until something new is judged.
            Outcome {
                status: UNFINISHED,
                message: format!(
                    "did not finish within {} minutes; it tries again after the next judgment",
                    BUDGET.as_secs() / 60
                ),
            }
        }
        Err(e) => return Err(e),
    };
    write_report(pool, read_id, &active.0, state, &outcome, now).await?;
    Ok(outcome.message)
}

/// Whoever has judged most: config is household-wide, but one person's taste
/// replays cleanly.
async fn busiest_member(pool: &SqlitePool) -> Result<Option<String>> {
    Ok(sqlx::query_scalar(
        "SELECT sub FROM (
           SELECT sub, kind, tmdb_id FROM user_feedback
            WHERE signal IN ('added', 'clicked', 'watched', 'dislike')
           UNION
           SELECT l.sub, l.kind, l.tmdb_id FROM rec_log l JOIN rec_outcomes o ON o.rec_id = l.id
            WHERE o.outcome IN ('added', 'clicked', 'disliked'))
         GROUP BY sub ORDER BY COUNT(*) DESC, sub LIMIT 1",
    )
    .fetch_optional(pool)
    .await?)
}

fn plural(metric: Metric) -> &'static str {
    match metric {
        Metric::Auc => "judged titles",
        Metric::Recall20 => "added titles",
    }
}

/// Search if no candidate is waiting, then confirm if its window is full.
async fn judge<E: Engine>(
    engine: &E,
    record: &Record<'_>,
    active: &ModelConfig,
    total: Counts,
    state: &mut State,
    now: DateTime<Utc>,
) -> Result<Outcome> {
    let today = now.date_naive();
    if state.nominee.is_none() {
        let since = match &state.used_through {
            // Judgments no run has read yet, and only those.
            Some(used) => {
                let used = used
                    .parse()
                    .map_err(|e| Error::Invalid(format!("tuner_report used_through: {e}")))?;
                today.max(used)
            }
            None => match record.split(total) {
                Some(day) => day,
                None => return Ok(too_little(total)),
            },
        };
        let kept_back = record.since(since).judged();
        let old = total.judged().saturating_sub(kept_back);
        if old < SEARCH_MIN {
            return Ok(too_little(total));
        }
        if state.searched > 0 && old < state.searched + SEARCH_AGAIN {
            return Ok(Outcome {
                status: NO_CANDIDATE,
                message: format!(
                    "no candidate looked better at {} judged titles; {old} now, the next search \
                     is at {}",
                    state.searched,
                    state.searched + SEARCH_AGAIN
                ),
            });
        }
        let found = search(engine, record, active, since, state.looks + 1).await?;
        state.searched = old;
        state.used_through = Some(since.to_string());
        let Some((c, n)) = found else {
            return Ok(Outcome {
                status: NO_CANDIDATE,
                message: format!(
                    "cannot tell yet: no candidate looks better than the active config on {old} \
                     judged titles"
                ),
            });
        };
        state.nominee = Some(Nominee {
            name: c.name.into(),
            recipe: c.recipe.into(),
            params: params_json(&c.params),
            metric: c.metric.name().into(),
            since: since.to_string(),
            needed: n.needed,
            search_gain: n.gain.value,
        });
    }

    let nominee = state.nominee.clone().expect("set above");
    let metric = Metric::parse(&nominee.metric);
    let since: NaiveDate = nominee
        .since
        .parse()
        .map_err(|e| Error::Invalid(format!("tuner_report nominee: {e}")))?;
    let have = record.since(since);
    let waiting = |have: Counts| {
        let classes = match metric {
            Metric::Auc => format!(
                " ({} liked, {} disliked, at least {} of each)",
                have.pos,
                have.neg,
                decide::CONFIRM_CLASS
            ),
            Metric::Recall20 => String::new(),
        };
        Outcome {
            status: WAITING,
            message: format!(
                "cannot tell yet: `{}` looked better on older titles and is being checked on \
                 titles from {since} on: {} {}{classes}, about {} needed",
                nominee.name,
                have.of(metric),
                plural(metric),
                nominee.needed
            ),
        }
    };
    if !have.enough(metric, nominee.needed) {
        return Ok(waiting(have));
    }
    let look = state.looks + 1;
    let pair = replay_nominee(engine, record, active, &nominee, since, today).await?;
    if !pair.enough(metric, decide::CONFIRM_CLASS) {
        // Not every counted title could be scored. No difference was looked
        // at, so the look is not spent.
        return Ok(waiting(have));
    }
    let n = pair.count(metric);
    let v: Verdict = blocking(move || decide::confirm(&pair, metric, look, SEED)).await?;
    state.looks = look;
    state.nominee = None;
    // Today is partly read: the next confirmation starts tomorrow.
    state.used_through = Some(plus(today, 1).to_string());
    let gain = format!(
        "{:+.3} {} [{:+.3}, {:+.3}] ({}% interval, {n} {})",
        v.gain.value,
        metric.name(),
        v.gain.lo,
        v.gain.hi,
        percent(1.0 - 2.0 * decide::alpha(look)),
        plural(metric),
    );
    if v.holds {
        let version = format!(
            "tuner-{}-{}-{:06x}",
            now.format("%Y%m%d"),
            nominee.name,
            rand::random::<u32>() >> 8
        );
        // write_report inserts the (inactive) row in the report's transaction.
        state.recommended = Some(version.clone());
        state.nominee = Some(nominee.clone());
        return Ok(Outcome {
            status: RECOMMENDED,
            message: format!(
                "candidate `{}` ({version}) beats the active config by {gain} on the \
                 confirmation window, {since} to {today}. Nothing was switched on",
                nominee.name
            ),
        });
    }
    let why = if v.hurts_other {
        ", and the other metric got worse"
    } else {
        ""
    };
    Ok(Outcome {
        status: NOT_CONFIRMED,
        message: format!(
            "cannot tell: `{}` did not hold up on the confirmation window, {since} to {today}: \
             {gain}{why}. The active config stays",
            nominee.name
        ),
    })
}

fn percent(x: f64) -> String {
    format!("{:.1}", x * 100.0)
}

fn too_little(total: Counts) -> Outcome {
    let short = if total.neg < decide::CONFIRM_CLASS || total.pos < decide::CONFIRM_CLASS {
        format!(
            ", with at least {} liked and {} disliked among the newest {}",
            decide::CONFIRM_CLASS,
            decide::CONFIRM_CLASS,
            decide::CONFIRM_MIN
        )
    } else {
        String::new()
    };
    Outcome {
        status: CANNOT_TELL,
        message: format!(
            "cannot tell yet: {} judged titles ({} liked, {} disliked), about {} needed{short}",
            total.judged(),
            total.pos,
            total.neg,
            SEARCH_MIN + decide::CONFIRM_MIN
        ),
    }
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| Error::Invalid(format!("tuner statistics panicked: {e}")))
}

fn entry(label: &str, recipe: &str, params: &Params) -> (String, String, Params) {
    (label.into(), recipe.into(), params.clone())
}

/// Score every candidate and the active config on what is dated before
/// `since`, and nominate.
async fn search<E: Engine>(
    engine: &E,
    record: &Record<'_>,
    active: &ModelConfig,
    since: NaiveDate,
    look: usize,
) -> Result<Option<(Candidate, Nomination)>> {
    let mut prior = false;
    for kind in KINDS {
        prior |= crate::prior::store::generation(record.pool, kind)
            .await?
            .is_some();
    }
    let cands = candidates(&active.1, &active.2, prior);
    let seal = since.to_string();
    let tl = Record::timeline(record.pool, record.sub, &record.lists, Some(&seal)).await?;
    // The first stretch is only context: a model needs a past.
    let span = (since - record.first).num_days().max(1) as u64;
    let lead = span.div_ceil(SEARCH_CUTOFFS + 1).max(MIN_HORIZON);
    let from = plus(record.first, lead);
    if from >= since {
        return Ok(None);
    }
    let mut recipes: Vec<_> = cands
        .iter()
        .map(|c| entry(c.name, c.recipe, &c.params))
        .collect();
    recipes.push(entry("active", &active.1, &active.2));
    let plan = plan(recipes, from, since, SEARCH_CUTOFFS, Some(seal));
    let m: Measured = measure_cells(engine, &tl, &plan).await?;
    let metrics: Vec<Metric> = cands.iter().map(|c| c.metric).collect();
    let picked = blocking(move || {
        let pairs: Vec<(Pair, Metric)> = metrics
            .iter()
            .enumerate()
            .map(|(i, metric)| (Pair::of(&m, i, metrics.len()), *metric))
            .collect();
        decide::nominate(&pairs, look, SEED)
    })
    .await?;
    Ok(picked.map(|n| (cands[n.index].clone(), n)))
}

/// The nominee against the active config on everything from `since` on.
async fn replay_nominee<E: Engine>(
    engine: &E,
    record: &Record<'_>,
    active: &ModelConfig,
    nominee: &Nominee,
    since: NaiveDate,
    today: NaiveDate,
) -> Result<Pair> {
    let r = recipes::get(&nominee.recipe)
        .ok_or_else(|| Error::Invalid(format!("unknown recipe: {}", nominee.recipe)))?;
    let params = sanitize_model_params(r.defaults, &nominee.params, "tuner nominee");
    let recipes = vec![
        entry(&nominee.name, r.name, &params),
        entry("active", &active.1, &active.2),
    ];
    let end = plus(today.max(record.last), 1);
    let plan = plan(recipes, since, end, CONFIRM_CUTOFFS, None);
    let m = measure_cells(engine, &record.all, &plan).await?;
    Ok(Pair::of(&m, 0, 1))
}

/// The report row and, with a recommendation, its inactive model_config row:
/// one short transaction. The only statements here that touch model_config
/// insert that row, and it is neither active nor the challenger.
async fn write_report(
    pool: &SqlitePool,
    read_id: i64,
    active_version: &str,
    mut state: State,
    outcome: &Outcome,
    now: DateTime<Utc>,
) -> Result<()> {
    let recommended = (outcome.status == RECOMMENDED)
        .then(|| state.recommended.clone())
        .flatten();
    let nominee = if recommended.is_some() {
        state.nominee.take()
    } else {
        None
    };
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let newest: i64 = sqlx::query_scalar("SELECT COALESCE(MAX(id), 0) FROM tuner_report")
        .fetch_one(&mut *tx)
        .await?;
    if newest != read_id {
        return Err(Error::Invalid(
            "another tuner run finished first; this one is dropped".into(),
        ));
    }
    let at = now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    if let (Some(version), Some(n)) = (&recommended, &nominee) {
        sqlx::query(
            "INSERT INTO model_config(version, recipe, params_json, active, challenger, created_at, notes)
             VALUES (?, ?, ?, 0, 0, ?, ?)",
        )
        .bind(version)
        .bind(&n.recipe)
        .bind(Value::Object(n.params.clone()).to_string())
        .bind(&at)
        .bind(&outcome.message)
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query(
        "INSERT INTO tuner_report(created_at, status, active_version, candidate_version, message, state_json)
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(&at)
    .bind(outcome.status)
    .bind(active_version)
    .bind(&recommended)
    .bind(&outcome.message)
    .bind(serde_json::to_string(&state).expect("state serializes"))
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "DELETE FROM tuner_report WHERE id NOT IN
           (SELECT id FROM tuner_report ORDER BY id DESC LIMIT ?)",
    )
    .bind(KEEP_REPORTS)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

// --- reading it -----------------------------------------------------------------

/// The /health field: the latest report's status and time.
pub async fn status(pool: &SqlitePool) -> Result<Value> {
    let row: Option<(String, String)> =
        sqlx::query_as("SELECT status, created_at FROM tuner_report ORDER BY id DESC LIMIT 1")
            .fetch_optional(pool)
            .await?;
    Ok(match row {
        Some((status, at)) => json!({ "status": status, "at": at }),
        None => json!({ "status": "never_ran", "at": null }),
    })
}

struct Trial {
    challenger: String,
    /// `metrics::challenger_trial`'s object, or null.
    arms: Value,
    verdict: String,
}

/// The interleaving trial of the flagged challenger, if there is one.
async fn trial(pool: &SqlitePool, config: &Config) -> Result<Option<Trial>> {
    let Some((challenger, _, _)) = get_challenger_model_config(pool).await? else {
        return Ok(None);
    };
    let (active, _, _) = get_active_model_config(pool, config).await?;
    let arms = metrics::challenger_trial(pool, &active, &challenger).await?;
    let wins = |key: &str| arms["preference"][key].as_u64().unwrap_or(0);
    let (a, b) = (wins("a_wins"), wins("b_wins"));
    let (lo, hi) = decide::win_share(a, b);
    let call = if lo > 0.5 {
        "the challenger is better: stop and activate it"
    } else if hi < 0.5 {
        "the active config is better: stop the challenger"
    } else {
        "undecided: keep it running"
    };
    let verdict = format!(
        "live trial: the challenger won {b} of {} decided strips, share [{lo:.2}, {hi:.2}]; {call}",
        a + b
    );
    Ok(Some(Trial {
        challenger,
        arms,
        verdict,
    }))
}

/// `eex-recommender tuner-report`.
pub async fn report(pool: &SqlitePool, config: &Config) -> Result<String> {
    use std::fmt::Write as _;
    let mut out = String::new();
    let row: Option<(String, String, String, String)> = sqlx::query_as(
        "SELECT created_at, active_version, message, state_json
           FROM tuner_report ORDER BY id DESC LIMIT 1",
    )
    .fetch_optional(pool)
    .await?;
    let trial = trial(pool, config).await?;
    let db = match config.db_path.to_str() {
        Some("/data/exchange.db") | None => HOST_DB.to_string(),
        Some(p) => p.to_string(),
    };
    let mut recommended = None;
    match row {
        None => {
            let _ = writeln!(
                out,
                "No report yet. The tuner runs at 03:30, or now with `eex-recommender tune`."
            );
        }
        Some((at, active, message, state)) => {
            let _ = writeln!(out, "{at} (active config: {active})\n{message}.");
            recommended = serde_json::from_str::<State>(&state)
                .ok()
                .and_then(|s| s.recommended);
        }
    }
    let running = trial.as_ref().map(|t| t.challenger.as_str());
    if let Some(v) = recommended.as_deref() {
        let row: Option<(bool, String, String)> = sqlx::query_as(
            "SELECT active, recipe, params_json FROM model_config WHERE version = ?",
        )
        .bind(v)
        .fetch_optional(pool)
        .await?;
        match row {
            None => {
                let _ = writeln!(out, "\n{v} was deleted; the tuner will look again.");
            }
            Some((true, _, _)) => {
                let _ = writeln!(out, "\n{v} is now the active config.");
            }
            Some((false, recipe, params)) => {
                let _ = writeln!(out, "\n{v}: {recipe} {params}");
                if running != Some(v) {
                    let _ = writeln!(
                        out,
                        "\nTo try it live, sharing the strip with the active config:\n  \
                         sqlite3 {db} \\\n    \"BEGIN; UPDATE model_config SET challenger = 0; \
                         UPDATE model_config SET challenger = 1 WHERE version = '{v}' AND active = 0; \
                         COMMIT\""
                    );
                }
                let _ = writeln!(
                    out,
                    "To turn it down (the tuner then looks for another):\n  \
                     sqlite3 {db} \\\n    \"DELETE FROM model_config WHERE version = '{v}' AND active = 0\""
                );
            }
        }
    }
    if let Some(t) = &trial {
        let _ = writeln!(out, "\nChallenger {}\n{}.", t.challenger, t.verdict);
        let _ = writeln!(
            out,
            "That interval holds at every look, so reading this daily is fine: stop when it \
             leaves 0.5. A strip counts {} hours after it was served.",
            metrics::TRIAL_SETTLE_HOURS
        );
        if t.arms.is_null() {
            let _ = writeln!(out, "No settled strip has been shared yet.");
        } else {
            let p = &t.arms["preference"];
            let _ = writeln!(
                out,
                "{} strips: {} for the challenger, {} for the active config, {} tied, {} without \
                 engagement.",
                p["impressions"], p["b_wins"], p["a_wins"], p["ties"], p["no_engagement"]
            );
            for (key, label) in [
                ("added_rate", "adds"),
                ("click_rate", "clicks"),
                ("veto_rate", "vetoes"),
            ] {
                let d = &t.arms["difference"][key];
                if let (Some(x), Some(lo), Some(hi)) = (
                    d["b_minus_a"].as_f64(),
                    d["ci95"][0].as_f64(),
                    d["ci95"][1].as_f64(),
                ) {
                    let _ = writeln!(
                        out,
                        "  {label} per card, challenger minus active: {x:+.3} [{lo:+.3}, {hi:+.3}]"
                    );
                }
            }
            let _ = writeln!(
                out,
                "  (plain 95% intervals, for one look: not a reason to stop)"
            );
        }
        let _ = writeln!(
            out,
            "To stop it:\n  sqlite3 {db} \\\n    \"UPDATE model_config SET challenger = 0\"\n\
             To make it the active config:\n  sqlite3 {db} \\\n    \"BEGIN; UPDATE model_config SET \
             active = 0, challenger = 0; UPDATE model_config SET active = 1 WHERE version = '{}'; \
             COMMIT\"",
            t.challenger
        );
    }
    Ok(out)
}

#[cfg(test)]
mod tests;
