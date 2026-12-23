//! The "Tonight" row: ranks titles the household already owns for the members
//! in the room. `/score` never does this (retrieval excludes the library).
//!
//! The gateway sends every owned candidate with what it knows (date added,
//! runtime, each present member's watch state); this recipe adds taste from
//! exchange.db and orders them:
//!
//! 1. Finished by everyone present, or vetoed (dislike/reject) by anyone
//!    present: left out. Finished by some: a second tier, used only to fill.
//! 2. Each member's taste is the ranker's 18 features over that member's own
//!    positives (like/clicked/added/watched, old plays included) and negatives (dislike/reject),
//!    scored by a per-member model, standardized over the candidates and
//!    squashed to -1..1. A member without signals is neutral (0). A low
//!    score is forgiven for a title that member is currently watching.
//! 3. The room's taste leans on its least happy member:
//!    `MISERY * min + (1 - MISERY) * mean`.
//! 4. Plus catalog quality, how recently the title was added, whether what is
//!    left of it fits the evening, and a resume term for a half-watched movie
//!    or a show the room is part-way through (its next unwatched episode).
//! 5. A greedy pass trades score against similarity to what is already picked.
//!
//! Nothing is fitted per request: a member's references, model and candidate
//! scores are cached until their feedback changes ([`TasteCache`]). Every
//! step is deterministic for a given request and database.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::SqlitePool;

use super::Caches;
use super::fused::dot;
use super::ranker::{self, Catalog, Model, Refs};
use crate::context::{POSITIVE_FEEDBACK_SIGNALS, load_title_rows};
use crate::reasons::genre_label;
use crate::{Error, Result};

pub const MAX_MEMBERS: usize = 8;
pub const MAX_CANDIDATES: usize = 5000;
pub const MAX_N: usize = 100;

/// Share of the room's taste taken from its least happy member.
const MISERY: f64 = 0.7;
const W_TASTE: f64 = 0.45;
const W_QUALITY: f64 = 0.20;
const W_FRESH: f64 = 0.15;
const W_RUNTIME: f64 = 0.12;
const W_RESUME: f64 = 0.35;
/// A show whose members are on different episodes.
const MISALIGNED_PENALTY: f64 = 0.10;
/// Days for the "just added" lift to fall to 1/e.
const FRESH_DAYS: f64 = 21.0;
/// Days for a resume candidate to fall to 1/e.
const RESUME_DAYS: f64 = 14.0;
/// A position past this is finished (credits), before it is not started.
const FINISHED_AT: f64 = 0.92;
const STARTED_AT: f64 = 0.03;
/// Penalty per unit of cosine similarity to the closest picked title.
const REDUNDANCY: f64 = 0.25;
const SAME_GENRE_PENALTY: f64 = 0.05;
const SAME_KIND_RUN_PENALTY: f64 = 0.06;
const SAME_COLLECTION_PENALTY: f64 = 0.30;
/// The diversity pass chooses from this many of the best, at least.
const SLATE_INPUT: usize = 60;
/// The ranker's default pull toward its prior weights.
const RIDGE: f64 = 10.0;
const MODEL_TTL: Duration = Duration::from_secs(12 * 3600);
/// Room taste at which the reason names what the title matches.
const TASTE_REASON: f64 = 0.30;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Movie,
    Tv,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Movie => "movie",
            Kind::Tv => "tv",
        }
    }
}

/// What one member has done with one title. For a show, `watched` means no
/// owned episode is left, `started` that at least one was finished, and
/// `season`/`episode`/`progress` describe the member's next episode.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MemberState {
    pub watched: bool,
    /// 0..1 through the movie, or through the next episode.
    pub progress: Option<f64>,
    /// Unix seconds.
    pub last_played: Option<i64>,
    pub started: bool,
    pub season: Option<i64>,
    pub episode: Option<i64>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Candidate {
    pub tmdb_id: i64,
    pub kind: Kind,
    /// Unix seconds the title entered the library.
    #[serde(default)]
    pub added_at: Option<i64>,
    /// The movie's runtime, or the next episode's.
    #[serde(default)]
    pub runtime_min: Option<f64>,
    /// By member sub; a member not named has not touched the title.
    #[serde(default)]
    pub members: HashMap<String, MemberState>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub members: Vec<String>,
    pub candidates: Vec<Candidate>,
    /// The household's wall clock, 0..=23.
    pub local_hour: u32,
    #[serde(default)]
    pub local_minute: u32,
    /// 0 = Monday .. 6 = Sunday.
    pub weekday: u32,
    /// Unix seconds; the server clock when absent.
    #[serde(default)]
    pub now: Option<i64>,
    #[serde(default = "default_n")]
    pub n: usize,
}

fn default_n() -> usize {
    20
}

impl Request {
    /// The first problem with the request, if any.
    pub fn check(&self) -> std::result::Result<(), String> {
        if self.members.is_empty() || self.members.len() > MAX_MEMBERS {
            return Err(format!("members must hold 1..={MAX_MEMBERS} subs"));
        }
        let unique: HashSet<&str> = self.members.iter().map(String::as_str).collect();
        if unique.len() != self.members.len() {
            return Err("members must be distinct".into());
        }
        if let Some(bad) = self
            .members
            .iter()
            .find(|m| emerald_contracts::sub::parse_sub(m).is_err())
        {
            return Err(format!("not a member sub: {bad:?}"));
        }
        if self.candidates.len() > MAX_CANDIDATES {
            return Err(format!("at most {MAX_CANDIDATES} candidates"));
        }
        if self.local_hour > 23 || self.local_minute > 59 || self.weekday > 6 {
            return Err("local_hour 0..=23, local_minute 0..=59, weekday 0..=6".into());
        }
        if self.n == 0 || self.n > MAX_N {
            return Err(format!("n must be 1..={MAX_N}"));
        }
        if self
            .candidates
            .iter()
            .any(|c| c.tmdb_id <= 0 || c.runtime_min.is_some_and(|r| !r.is_finite() || r < 0.0))
        {
            return Err("candidates need a positive tmdb_id and a finite runtime".into());
        }
        Ok(())
    }
}

/// The share of each term in an item's score, before the diversity pass.
#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct Parts {
    pub taste: f64,
    pub quality: f64,
    pub fresh: f64,
    pub runtime: f64,
    pub resume: f64,
}

#[derive(Clone, Debug, Serialize)]
pub struct Item {
    pub tmdb_id: i64,
    pub kind: Kind,
    pub score: f64,
    pub reason: String,
    /// "unwatched" (nobody present finished it) or "partly_watched".
    pub tier: &'static str,
    /// Someone present is part-way through it.
    pub resume: bool,
    /// The show's next episode for the room (its furthest-behind member).
    pub season: Option<i64>,
    pub episode: Option<i64>,
    pub parts: Parts,
}

pub struct Ranked {
    pub items: Vec<Item>,
    pub diag: Value,
}

// --- per-member taste, cached ------------------------------------------------

/// A fingerprint of one member's feedback rows for one kind.
type Generation = (i64, Option<String>, f64);

#[derive(Clone, Copy)]
struct Scored {
    z: f64,
    /// Catalog rows of the two closest positives, usize::MAX for none.
    near: [usize; 2],
}

/// One member's taste for one kind: reference sets, model, and the model
/// score of every candidate row seen so far.
pub struct Taste {
    generation: Generation,
    /// The catalog the rows index. A Weak: it keeps the address from being
    /// reused by a later catalog, not the catalog in memory.
    catalog: Weak<Catalog>,
    refs: Refs,
    model: Arc<Model>,
    vetoed: HashSet<i64>,
    scores: Mutex<HashMap<usize, Scored>>,
}

impl Taste {
    /// Whether this was built from these rows over this very catalog.
    fn is_for(&self, cat: &Arc<Catalog>, generation: &Generation) -> bool {
        self.catalog.ptr_eq(&Arc::downgrade(cat)) && self.generation == *generation
    }

    /// Whether the member has any judgment the catalog knows.
    fn active(&self) -> bool {
        !self.refs.pos.is_empty() || !self.refs.neg.is_empty()
    }

    /// Model scores for `rows`, computing and caching the ones not seen yet.
    fn scores(&self, cat: &Catalog, rows: &[usize]) -> Vec<Scored> {
        let missing: Vec<usize> = {
            let known = self.scores.lock().unwrap();
            rows.iter()
                .copied()
                .filter(|r| !known.contains_key(r))
                .collect()
        };
        if !missing.is_empty() {
            let (x, affinity) = ranker::features(cat, &self.refs, &missing);
            let fresh: Vec<Scored> = x
                .iter()
                .zip(&affinity)
                .map(|(x, aff)| Scored {
                    z: self.model.z(x),
                    near: nearest(aff, &self.refs.pos),
                })
                .collect();
            let mut known = self.scores.lock().unwrap();
            for (r, s) in missing.iter().zip(fresh) {
                known.insert(*r, s);
            }
        }
        let known = self.scores.lock().unwrap();
        rows.iter().map(|r| known[r]).collect()
    }
}

/// The catalog rows of the two positives with the highest positive affinity.
fn nearest(affinity: &[f32], pos: &[usize]) -> [usize; 2] {
    let mut best = [(f32::NEG_INFINITY, usize::MAX); 2];
    for (j, &a) in affinity.iter().enumerate() {
        if !a.is_finite() || a <= 0.0 {
            continue;
        }
        if a > best[0].0 {
            best[1] = best[0];
            best[0] = (a, pos[j]);
        } else if a > best[1].0 {
            best[1] = (a, pos[j]);
        }
    }
    [best[0].1, best[1].1]
}

/// Process-wide per-(member, kind) taste. An entry is rebuilt when the
/// member's feedback rows or the catalog change; the model inside is refit
/// only on real drift (the ranker's rule), since a fit is the slow part.
#[derive(Default)]
pub struct TasteCache {
    members: Mutex<HashMap<(String, Kind), Arc<Taste>>>,
    /// One build at a time: concurrent cold requests must not each fit the
    /// same model on a small box.
    building: Mutex<()>,
    /// Counters for the tests and the diag block.
    pub builds: AtomicUsize,
    pub fits: AtomicUsize,
}

impl TasteCache {
    fn get(&self, sub: &str, kind: Kind) -> Option<Arc<Taste>> {
        self.members
            .lock()
            .unwrap()
            .get(&(sub.to_string(), kind))
            .cloned()
    }

    fn build(
        &self,
        sub: &str,
        kind: Kind,
        cat: &Arc<Catalog>,
        generation: Generation,
        pos: &HashSet<i64>,
        neg: &HashSet<i64>,
    ) -> Arc<Taste> {
        let refs = ranker::refs(cat, pos, neg);
        let (n_pos, n_neg) = (refs.pos.len(), refs.neg.len());
        let prior = self.get(sub, kind).map(|t| t.model.clone()).filter(|m| {
            m.fitted_at.elapsed() < MODEL_TTL
                && ((m.n_pos.abs_diff(n_pos) + m.n_neg.abs_diff(n_neg)) as f64)
                    < 10f64.max(0.02 * (n_pos + n_neg) as f64)
                // A model fitted on nothing has no scale to reuse.
                && (m.n_pos + m.n_neg > 0) == (n_pos + n_neg > 0)
        });
        let model = prior.unwrap_or_else(|| {
            self.fits.fetch_add(1, Ordering::Relaxed);
            Arc::new(ranker::fit_model(sub, cat, &refs, RIDGE))
        });
        self.builds.fetch_add(1, Ordering::Relaxed);
        let taste = Arc::new(Taste {
            generation,
            catalog: Arc::downgrade(cat),
            refs,
            model,
            vetoed: neg.clone(),
            scores: Mutex::default(),
        });
        self.members
            .lock()
            .unwrap()
            .insert((sub.to_string(), kind), taste.clone());
        taste
    }
}

/// Every row a member's taste is made of: their feedback, and the titles the
/// gateway says they finished before (`watch_history`, which only this row
/// reads). ?1 is the subs as a JSON array.
const TASTE_ROWS_SQL: &str = "(
    SELECT sub, kind, tmdb_id, signal, ts FROM user_feedback
     WHERE sub IN (SELECT value FROM json_each(?1))
       AND signal IN ('like','dislike','reject','clicked','added','watched')
    UNION ALL
    SELECT sub, kind, tmdb_id, 'watched', ts FROM watch_history
     WHERE sub IN (SELECT value FROM json_each(?1)))";

fn subs_json(subs: &[String]) -> String {
    serde_json::to_string(subs).expect("strings serialize")
}

async fn generations(
    pool: &SqlitePool,
    subs: &[String],
) -> Result<HashMap<(String, String), Generation>> {
    let rows: Vec<(String, String, i64, Option<String>, f64)> =
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT sub, kind, COUNT(*), MAX(ts), TOTAL(tmdb_id * length(signal))
             FROM {TASTE_ROWS_SQL} GROUP BY sub, kind"
        )))
        .bind(subs_json(subs))
        .fetch_all(pool)
        .await?;
    Ok(rows
        .into_iter()
        .map(|(sub, kind, n, ts, sum)| ((sub, kind), (n, ts, sum)))
        .collect())
}

/// (positives, negatives) by (sub, kind).
pub(crate) type SignalSets = HashMap<(String, String), (HashSet<i64>, HashSet<i64>)>;

async fn signals(pool: &SqlitePool, subs: &[String]) -> Result<SignalSets> {
    let rows: Vec<(String, String, i64, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT sub, kind, tmdb_id, signal FROM {TASTE_ROWS_SQL}"
    )))
    .bind(subs_json(subs))
    .fetch_all(pool)
    .await?;
    Ok(signal_sets(rows))
}

/// Folds (sub, kind, tmdb id, signal) rows into each member's sets.
pub(crate) fn signal_sets(
    rows: impl IntoIterator<Item = (String, String, i64, String)>,
) -> SignalSets {
    let mut out = SignalSets::new();
    for (sub, kind, id, signal) in rows {
        let e = out.entry((sub, kind)).or_default();
        if POSITIVE_FEEDBACK_SIGNALS.contains(&signal.as_str()) {
            e.0.insert(id);
        } else {
            e.1.insert(id);
        }
    }
    // A veto outranks an implicit positive on the same title.
    for (pos, neg) in out.values_mut() {
        pos.retain(|id| !neg.contains(id));
    }
    out
}

// --- the ranking -------------------------------------------------------------

/// Minutes left in the evening for the wall clock; None is daytime, when
/// runtime does not constrain the pick.
pub fn minutes_left(hour: u32, minute: u32, weekday: u32) -> Option<f64> {
    if (5..17).contains(&hour) {
        return None;
    }
    // After midnight still belongs to the evening that started it.
    let (now, night) = if hour < 5 {
        (
            f64::from((hour + 24) * 60 + minute),
            (weekday + 6) % 7, // yesterday
        )
    } else {
        (f64::from(hour * 60 + minute), weekday)
    };
    // Friday and Saturday run late.
    let wind_down = if night == 4 || night == 5 {
        24.5 * 60.0
    } else {
        23.25 * 60.0
    };
    Some((wind_down - now).max(30.0))
}

/// 1 when `remaining` minutes fit in `left`, falling to 0 an hour over.
fn runtime_fit(remaining: Option<f64>, left: Option<f64>) -> f64 {
    match (remaining, left) {
        (_, None) => 1.0,
        (None, Some(_)) => 0.6,
        (Some(r), Some(l)) if r <= l => 1.0,
        (Some(r), Some(l)) => (1.0 - (r - l) / 60.0).max(0.0),
    }
}

struct Scratch {
    idx: usize,
    row: Option<usize>,
    tier: u8,
    base: f64,
    parts: Parts,
    group: f64,
    resume: bool,
    started_show: bool,
    season: Option<i64>,
    episode: Option<i64>,
    remaining: Option<f64>,
    fit: f64,
    quality: f64,
    near: [usize; 2],
}

struct Counts {
    finished: usize,
    vetoed: usize,
    no_catalog: usize,
}

/// One kind's inputs: its catalog and each room member's taste (request
/// member order), None for a member the cache could not serve.
pub struct KindInput {
    pub cat: Arc<Catalog>,
    pub tastes: Vec<Arc<Taste>>,
}

/// By catalog row: the member's affinity in -1..1 and their two nearest
/// positives.
type RowAffinity = HashMap<usize, (f64, [usize; 2])>;

fn rank_blocking(
    req: &Request,
    now: i64,
    inputs: &HashMap<Kind, KindInput>,
) -> (Vec<Scratch>, Counts) {
    let room = req.members.len() as f64;
    let left = minutes_left(req.local_hour, req.local_minute, req.weekday);

    // Per kind and member: each candidate row's affinity in -1..1.
    let mut affinity: HashMap<Kind, Vec<RowAffinity>> = HashMap::new();
    for (kind, input) in inputs {
        let mut rows: Vec<usize> = req
            .candidates
            .iter()
            .filter(|c| c.kind == *kind)
            .filter_map(|c| input.cat.row.get(&c.tmdb_id).copied())
            .collect();
        rows.sort_unstable();
        rows.dedup();
        let per_member = input
            .tastes
            .iter()
            .map(|t| {
                if !t.active() || rows.is_empty() {
                    return HashMap::new();
                }
                let scored = t.scores(&input.cat, &rows);
                let n = scored.len() as f64;
                let mean = scored.iter().map(|s| s.z).sum::<f64>() / n;
                let std = (scored.iter().map(|s| (s.z - mean).powi(2)).sum::<f64>() / n).sqrt();
                rows.iter()
                    .zip(&scored)
                    .map(|(r, s)| {
                        let a = if std > 1e-9 {
                            ((s.z - mean) / std / 2.0).tanh()
                        } else {
                            0.0
                        };
                        (*r, (a, s.near))
                    })
                    .collect()
            })
            .collect();
        affinity.insert(*kind, per_member);
    }

    let mut counts = Counts {
        finished: 0,
        vetoed: 0,
        no_catalog: 0,
    };
    let untouched = MemberState::default();
    let mut out = Vec::with_capacity(req.candidates.len());
    for (idx, c) in req.candidates.iter().enumerate() {
        let input = inputs.get(&c.kind);
        if input.is_some_and(|i| i.tastes.iter().any(|t| t.vetoed.contains(&c.tmdb_id))) {
            counts.vetoed += 1;
            continue;
        }
        let states: Vec<&MemberState> = req
            .members
            .iter()
            .map(|m| c.members.get(m).unwrap_or(&untouched))
            .collect();
        let finished = |s: &MemberState| {
            s.watched || (c.kind == Kind::Movie && s.progress.is_some_and(|p| p >= FINISHED_AT))
        };
        let n_finished = states.iter().filter(|s| finished(s)).count();
        if n_finished == states.len() {
            counts.finished += 1;
            continue;
        }
        let tier = u8::from(n_finished > 0);

        let in_progress = |s: &MemberState| {
            s.progress
                .is_some_and(|p| p > STARTED_AT && p < FINISHED_AT)
                || (c.kind == Kind::Tv && s.started)
        };
        // How current a play is: 1 now, fading to 0.
        let currency = |t: Option<i64>| {
            t.map_or(0.5, |t| {
                let days = (now - t).max(0) as f64 / 86_400.0;
                (-days / RESUME_DAYS).exp()
            })
        };

        // --- taste
        let row = input.and_then(|i| i.cat.row.get(&c.tmdb_id).copied());
        if row.is_none() {
            counts.no_catalog += 1;
        }
        let (mut min, mut sum, mut near) = (f64::INFINITY, 0.0, [usize::MAX; 2]);
        for (m, s) in states.iter().enumerate() {
            let hit = row.and_then(|r| affinity.get(&c.kind).and_then(|a| a[m].get(&r)));
            let mut a = hit.map_or(0.0, |h| h.0);
            // The model leaves a title's own history out, so it can call a
            // show its viewer is midway through "not their kind". Watching it
            // says otherwise, for as long as they still are.
            if a < 0.0 && in_progress(s) {
                a *= 1.0 - currency(s.last_played);
            }
            if near[0] == usize::MAX
                && let Some(h) = hit
            {
                near = h.1;
            }
            min = min.min(a);
            sum += a;
        }
        let group = MISERY * min + (1.0 - MISERY) * sum / room;

        // --- quality
        let quality = match (input, row) {
            (Some(i), Some(r)) => {
                0.5 + 0.5 * (0.8 * i.cat.rating[r] + 0.35 * (i.cat.log_pop[r] - 1.0)).tanh()
            }
            _ => 0.5,
        };

        // --- freshness of the add
        let fresh = c.added_at.map_or(0.0, |t| {
            let days = (now - t).max(0) as f64 / 86_400.0;
            (-days / FRESH_DAYS).exp()
        });

        // --- resume / next episode
        let live: Vec<&&MemberState> = states.iter().filter(|s| !finished(s)).collect();
        let resuming: Vec<&&&MemberState> = live.iter().filter(|s| in_progress(s)).collect();
        let recency = currency(resuming.iter().filter_map(|s| s.last_played).max());
        let mut resume = resuming.len() as f64 / room * recency;
        // The room's next episode is its furthest-behind member's.
        let next = live
            .iter()
            .filter_map(|s| Some((s.season?, s.episode?)))
            .min();
        let aligned = live
            .iter()
            .filter_map(|s| Some((s.season?, s.episode?)))
            .all(|e| Some(e) == next);
        let mut penalty = 0.0;
        if c.kind == Kind::Tv && !aligned {
            resume *= 0.6;
            penalty = MISALIGNED_PENALTY;
        }
        // What is left of it: the furthest-behind member's position.
        let progress = live
            .iter()
            .map(|s| s.progress.unwrap_or(0.0).clamp(0.0, 1.0))
            .fold(f64::INFINITY, f64::min);
        let progress = if progress.is_finite() { progress } else { 0.0 };
        let remaining = c.runtime_min.map(|r| r * (1.0 - progress));
        let fit = runtime_fit(remaining, left);

        let parts = Parts {
            taste: W_TASTE * group,
            quality: W_QUALITY * (2.0 * quality - 1.0),
            fresh: W_FRESH * fresh,
            runtime: W_RUNTIME * (2.0 * fit - 1.0),
            resume: W_RESUME * resume,
        };
        let base =
            parts.taste + parts.quality + parts.fresh + parts.runtime + parts.resume - penalty;
        out.push(Scratch {
            idx,
            row,
            tier,
            base,
            parts,
            group,
            resume: !resuming.is_empty(),
            started_show: c.kind == Kind::Tv && live.iter().any(|s| s.started),
            season: next.map(|e| e.0),
            episode: next.map(|e| e.1),
            remaining,
            fit,
            quality,
            near,
        });
    }
    (out, counts)
}

/// Greedy slate over `pool` (best first): each pick is the best base score
/// less its similarity to, and repetition of, what is already picked.
fn diversify(
    req: &Request,
    inputs: &HashMap<Kind, KindInput>,
    pool: Vec<Scratch>,
    n: usize,
) -> Vec<Scratch> {
    let emb = |s: &Scratch| -> Option<&[f32]> {
        let kind = req.candidates[s.idx].kind;
        Some(inputs.get(&kind)?.cat.emb(s.row?))
    };
    let genre = |s: &Scratch| -> Option<i64> {
        let kind = req.candidates[s.idx].kind;
        inputs.get(&kind)?.cat.genres[s.row?].first().copied()
    };
    let collection = |s: &Scratch| -> i64 {
        let kind = req.candidates[s.idx].kind;
        match (inputs.get(&kind), s.row) {
            (Some(i), Some(r)) if kind == Kind::Movie => i.cat.collection[r],
            _ => 0,
        }
    };
    let mut remaining: Vec<Scratch> = pool;
    let mut picked: Vec<Scratch> = Vec::with_capacity(n);
    let mut max_sim = vec![0f32; remaining.len()];
    while picked.len() < n && !remaining.is_empty() {
        let last = picked.last();
        let mut best = (0usize, f64::NEG_INFINITY);
        for (i, s) in remaining.iter().enumerate() {
            let kind = req.candidates[s.idx].kind;
            if let Some(l) = last
                && req.candidates[l.idx].kind == kind
                && let (Some(a), Some(b)) = (emb(s), emb(l))
            {
                max_sim[i] = max_sim[i].max(dot(a, b));
            }
            let mut adj = s.base - REDUNDANCY * f64::from(max_sim[i].max(0.0));
            let tail = &picked[picked.len().saturating_sub(3)..];
            if let Some(g) = genre(s) {
                adj -=
                    SAME_GENRE_PENALTY * tail.iter().filter(|p| genre(p) == Some(g)).count() as f64;
            }
            if tail.len() >= 2
                && tail[tail.len() - 2..]
                    .iter()
                    .all(|p| req.candidates[p.idx].kind == kind)
            {
                adj -= SAME_KIND_RUN_PENALTY;
            }
            let col = collection(s);
            if col != 0 && picked.iter().any(|p| collection(p) == col) {
                adj -= SAME_COLLECTION_PENALTY;
            }
            // Strictly greater: a tie keeps the earlier (better base) row.
            if adj > best.1 {
                best = (i, adj);
            }
        }
        max_sim.remove(best.0);
        picked.push(remaining.remove(best.0));
    }
    picked
}

fn round(x: f64) -> f64 {
    (x * 1e6).round() / 1e6
}

fn reason(
    req: &Request,
    s: &Scratch,
    genres: &[i64],
    neighbours: &[String],
    left: Option<f64>,
) -> String {
    let c = &req.candidates[s.idx];
    let mins = |m: f64| format!("{} min", m.round().max(1.0) as i64);
    if c.kind == Kind::Tv
        && (s.resume || s.started_show)
        && let (Some(se), Some(ep)) = (s.season, s.episode)
    {
        return format!("next up · S{se} E{ep}");
    }
    if s.resume {
        return match s.remaining {
            Some(r) => format!("resume · {} left", mins(r)),
            None => "pick up where you left off".into(),
        };
    }
    if s.tier == 1 {
        return "not everyone here has seen it".into();
    }
    if s.group >= TASTE_REASON && !neighbours.is_empty() {
        return format!("matches {}", neighbours.join(", "));
    }
    if s.parts.fresh >= W_FRESH * 0.7 {
        return "new in the library".into();
    }
    if let (Some(l), Some(r)) = (left, s.remaining)
        && l < 150.0
        && s.fit >= 1.0
    {
        return format!("fits tonight · {}", mins(r));
    }
    let g = genre_label(genres);
    match g {
        Some(g) if s.group >= TASTE_REASON => format!("{g} for the room"),
        Some(g) if s.quality >= 0.7 => format!("well rated {g}"),
        Some(g) => format!("{g} you haven't seen"),
        None => "unwatched in your library".into(),
    }
}

type Catalogs = HashMap<Kind, Arc<Catalog>>;

/// The catalogs of the kinds among `req`'s candidates.
async fn catalogs(pool: &SqlitePool, caches: &Caches, req: &Request) -> Result<Catalogs> {
    let mut cats = Catalogs::new();
    for k in [Kind::Movie, Kind::Tv] {
        if req.candidates.iter().any(|c| c.kind == k) {
            cats.insert(k, caches.catalog(pool, k.as_str(), false).await?);
        }
    }
    Ok(cats)
}

/// Rank `req`'s candidates for its room. Slow only the first time a member is
/// seen, or after their feedback or the catalog changed.
pub async fn rank(pool: &SqlitePool, caches: &Arc<Caches>, req: Request) -> Result<Ranked> {
    let gens = generations(pool, &req.members).await?;
    let cats = catalogs(pool, caches, &req).await?;
    // Which (member, kind) entries are stale.
    let generation_of = |sub: &str, kind: Kind| -> Generation {
        gens.get(&(sub.to_string(), kind.as_str().to_string()))
            .cloned()
            .unwrap_or((0, None, 0.0))
    };
    let mut stale: Vec<(String, Kind)> = Vec::new();
    for (k, cat) in &cats {
        for m in &req.members {
            let fresh = caches
                .tonight
                .get(m, *k)
                .is_some_and(|t| t.is_for(cat, &generation_of(m, *k)));
            if !fresh {
                stale.push((m.clone(), *k));
            }
        }
    }
    let sets = if !stale.is_empty() {
        let subs: Vec<String> = {
            let mut s: Vec<String> = stale.iter().map(|(m, _)| m.clone()).collect();
            s.sort();
            s.dedup();
            s
        };
        signals(pool, &subs).await?
    } else {
        SignalSets::new()
    };

    let stale: Vec<Stale> = stale
        .into_iter()
        .map(|(m, k)| {
            let g = generation_of(&m, k);
            (m, k, g)
        })
        .collect();
    rank_from(pool, cats, caches.tonight.clone(), stale, sets, req).await
}

/// [`rank`] for a replay: each member's judgments are `sets`, never the
/// database's, and every model is fitted here and dropped here, so nothing
/// known at one replayed moment can reach another. `caches` lends only its
/// catalog.
pub(crate) async fn rank_replayed(
    pool: &SqlitePool,
    caches: &Caches,
    sets: SignalSets,
    req: Request,
) -> Result<Ranked> {
    let cats = catalogs(pool, caches, &req).await?;
    let stale = cats
        .keys()
        .flat_map(|k| req.members.iter().map(|m| (m.clone(), *k, (0, None, 0.0))))
        .collect();
    rank_from(pool, cats, Arc::default(), stale, sets, req).await
}

/// A (member, kind) whose taste must be built, and the generation to file it
/// under.
type Stale = (String, Kind, Generation);

/// Builds the `stale` tastes from `sets` into `tastes`, then ranks.
async fn rank_from(
    pool: &SqlitePool,
    cats: Catalogs,
    tastes: Arc<TasteCache>,
    stale: Vec<Stale>,
    sets: SignalSets,
    req: Request,
) -> Result<Ranked> {
    let now = req.now.unwrap_or_else(|| chrono::Utc::now().timestamp());
    let cold = !stale.is_empty();
    // Off the async threads, and it runs to the end even if the caller hangs
    // up, so a cold build is not wasted.
    let work = tokio::task::spawn_blocking(move || {
        let empty = (HashSet::new(), HashSet::new());
        for (m, k, g) in stale {
            let _one = tastes.building.lock().unwrap();
            if tastes.get(&m, k).is_some_and(|t| t.is_for(&cats[&k], &g)) {
                continue; // a concurrent request built it
            }
            let (pos, neg) = sets
                .get(&(m.clone(), k.as_str().to_string()))
                .unwrap_or(&empty);
            tastes.build(&m, k, &cats[&k], g, pos, neg);
        }
        let inputs: HashMap<Kind, KindInput> = cats
            .iter()
            .map(|(k, cat)| {
                let room = req
                    .members
                    .iter()
                    .filter_map(|m| tastes.get(m, *k))
                    .collect();
                (
                    *k,
                    KindInput {
                        cat: cat.clone(),
                        tastes: room,
                    },
                )
            })
            .collect();
        let (mut scored, counts) = rank_blocking(&req, now, &inputs);
        let eligible = scored.len();
        let key = |s: &Scratch| {
            let c = &req.candidates[s.idx];
            (c.kind.as_str(), c.tmdb_id)
        };
        scored.sort_by(|a, b| {
            a.tier
                .cmp(&b.tier)
                .then(b.base.total_cmp(&a.base))
                .then(key(a).cmp(&key(b)))
        });
        let n = req.n;
        let first: Vec<Scratch> = {
            let cut = scored.partition_point(|s| s.tier == 0);
            let mut rest = scored.split_off(cut);
            let mut top = scored;
            top.truncate(SLATE_INPUT.max(3 * n));
            let mut picked = diversify(&req, &inputs, top, n);
            // Only when the room has too little nobody has seen.
            rest.truncate(n.saturating_sub(picked.len()));
            picked.append(&mut rest);
            picked
        };
        (req, inputs, first, counts, eligible)
    });
    let (req, inputs, picked, counts, eligible) = work
        .await
        .map_err(|e| Error::Invalid(format!("tonight panicked: {e}")))?;

    // Names for the "matches ..." reasons.
    let mut wanted: HashMap<Kind, HashSet<i64>> = HashMap::new();
    for s in &picked {
        let kind = req.candidates[s.idx].kind;
        if s.group >= TASTE_REASON
            && let Some(i) = inputs.get(&kind)
        {
            for r in s.near.iter().filter(|r| **r != usize::MAX) {
                wanted.entry(kind).or_default().insert(i.cat.ids[*r]);
            }
        }
    }
    let mut names: HashMap<(Kind, i64), String> = HashMap::new();
    for (kind, ids) in &wanted {
        for (id, row) in load_title_rows(pool, kind.as_str(), ids).await? {
            names.insert((*kind, id), row.title);
        }
    }

    let left = minutes_left(req.local_hour, req.local_minute, req.weekday);
    let items: Vec<Item> = picked
        .iter()
        .map(|s| {
            let c = &req.candidates[s.idx];
            let input = inputs.get(&c.kind);
            let genres: &[i64] = match (input, s.row) {
                (Some(i), Some(r)) => &i.cat.genres[r],
                _ => &[],
            };
            let neighbours: Vec<String> = s
                .near
                .iter()
                .filter(|r| **r != usize::MAX)
                .filter_map(|r| names.get(&(c.kind, input?.cat.ids[*r])).cloned())
                .collect();
            Item {
                tmdb_id: c.tmdb_id,
                kind: c.kind,
                score: round(s.base),
                reason: reason(&req, s, genres, &neighbours, left),
                tier: if s.tier == 0 {
                    "unwatched"
                } else {
                    "partly_watched"
                },
                resume: s.resume,
                season: s.season,
                episode: s.episode,
                parts: Parts {
                    taste: round(s.parts.taste),
                    quality: round(s.parts.quality),
                    fresh: round(s.parts.fresh),
                    runtime: round(s.parts.runtime),
                    resume: round(s.parts.resume),
                },
            }
        })
        .collect();
    let with_taste = inputs
        .values()
        .flat_map(|i| &i.tastes)
        .filter(|t| t.active())
        .count();
    let diag = json!({
        "path": if with_taste > 0 { "taste" } else { "cold_start" },
        "room": req.members.len(),
        "candidates": req.candidates.len(),
        "eligible": eligible,
        "excluded_finished": counts.finished,
        "excluded_vetoed": counts.vetoed,
        "not_in_catalog": counts.no_catalog,
        "taste_cache": if cold { "cold" } else { "warm" },
        "minutes_left": left,
        "returned": items.len(),
    });
    Ok(Ranked { items, diag })
}

#[cfg(test)]
pub(crate) mod tests;
