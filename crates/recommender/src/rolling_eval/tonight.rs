//! The "tonight" check: when a member sat down and played something they
//! owned and had not seen, was it near the top of a ranking of everything
//! they owned and had not seen at that moment?
//!
//! Only the first play of a title by a member is an event (after that the
//! title is no longer unwatched, so it cannot be a candidate). Members who
//! start the same title within four hours of each other are one room.

//!
//! Two rankings are scored on identical plays: the real `tonight` recipe
//! ([`Recipe`]) and "recently added" ([`RecentlyAdded`]), with a paired
//! interval on the difference in Hit@5.
//!
//! # What a replayed play may know
//!
//! Everything is compared as an instant, strictly before the play's own:
//! candidates are what was owned then and nobody in the room had played;
//! taste comes from feedback and plays dated before it, with every member's
//! model refitted for every play and then dropped.
//!
//! Playback is dated by its last saved position while the live `watched`
//! signal is written 40% in, so a play's own signal can carry an earlier date
//! than the play. A member's marks on a title they marked `watched` before
//! the play, but had not played by then, therefore count for nothing. The
//! rule looks at every candidate alike, not at the one that was played.
//!
//! What a replay cannot show: plays.json has no positions, and a title leaves
//! the candidates with its first play, so the recipe's resume and next-episode
//! terms never act here. Episode lengths are unknown (movie lengths come from
//! the catalog). Popularity and votes are the snapshot's, as in the rest of
//! rolling-eval. The time of day is read in this machine's zone (TZ).

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use chrono::{Datelike, Timelike};
use serde_json::{Value, json};
use sqlx::SqlitePool;

use super::stats::{block_ci, mean_ci, num};
use super::{MIN_CLASS, OPEN};
use crate::recipes::Caches;
use crate::recipes::tonight::{self as recipe, Kind};
use crate::{Error, Result};

const ROOM_WINDOW_SECS: i64 = 4 * 3600;
/// Cards in the served row; a title further down was not on screen.
pub(crate) const ROW: usize = 20;
const WEEK_SECS: i64 = 7 * 86_400;

/// A title across kinds (TMDB movie and tv ids collide).
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct Title {
    pub kind: &'static str,
    pub tmdb_id: i64,
}

/// One row of plays.json.
#[derive(Clone, Debug)]
pub(crate) struct Play {
    pub sub: String,
    pub title: Title,
    pub ts: String,
    /// Seconds since the epoch, for ordering across timestamp spellings.
    pub at: i64,
}

/// A ranking for tonight: (members in the room, timestamp, the titles they
/// own and none of them has watched) -> those titles, best first.
pub(crate) trait TonightRanker {
    async fn rank(&self, room: &[String], ts: &str, candidates: &[Title]) -> Result<Vec<Title>>;
}

/// The baseline: newest `added` first.
pub(crate) struct RecentlyAdded {
    pub added: HashMap<Title, i64>,
}

impl TonightRanker for RecentlyAdded {
    async fn rank(&self, _room: &[String], _ts: &str, candidates: &[Title]) -> Result<Vec<Title>> {
        let mut out = candidates.to_vec();
        out.sort_by(|a, b| {
            let at = |t: &Title| self.added.get(t).copied().unwrap_or(i64::MIN);
            at(b).cmp(&at(a)).then_with(|| a.cmp(b))
        });
        Ok(out)
    }
}

/// One dated `user_feedback` row.
#[derive(Clone, Debug)]
pub(crate) struct Mark {
    pub sub: String,
    pub title: Title,
    pub signal: String,
    pub at: i64,
}

/// Every member's marks dated before `seal`. A row whose date cannot be read
/// is left out: it cannot be shown to precede anything.
pub(crate) async fn load_marks(pool: &SqlitePool, seal: Option<&str>) -> Result<Vec<Mark>> {
    let rows: Vec<(String, String, i64, String, String)> = sqlx::query_as(
        "SELECT sub, kind, tmdb_id, signal, ts FROM user_feedback
          WHERE signal IN ('like', 'dislike', 'reject', 'clicked', 'added', 'watched')
            AND ts < ?",
    )
    .bind(seal.unwrap_or(OPEN))
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|(sub, kind, tmdb_id, signal, ts)| {
            Some(Mark {
                sub,
                title: Title {
                    kind: super::kind_static(&kind)?,
                    tmdb_id,
                },
                signal,
                at: epoch(&ts)?,
            })
        })
        .collect())
}

/// Movie lengths in minutes, from the catalog.
pub(crate) async fn load_runtimes(pool: &SqlitePool) -> Result<HashMap<Title, f64>> {
    let rows: Vec<(i64, i64)> =
        sqlx::query_as("SELECT tmdb_id, runtime FROM titles WHERE kind = 'movie' AND runtime > 0")
            .fetch_all(pool)
            .await?;
    let title = |tmdb_id| Title {
        kind: "movie",
        tmdb_id,
    };
    Ok(rows
        .into_iter()
        .map(|(id, m)| (title(id), m as f64))
        .collect())
}

/// The served recipe, replayed: see the module docs for what it may know.
pub(crate) struct Recipe<'a> {
    pub pool: &'a SqlitePool,
    pub added: &'a HashMap<Title, i64>,
    pub plays: &'a [Play],
    pub marks: Vec<Mark>,
    pub runtimes: HashMap<Title, f64>,
    /// The catalog as dated in the year last asked for ("age" and "fresh" are
    /// relative to it). It holds nothing about any member.
    pub catalog: RefCell<Option<(i32, Arc<Caches>)>>,
}

impl Recipe<'_> {
    fn caches(&self, year: i32) -> Arc<Caches> {
        let mut slot = self.catalog.borrow_mut();
        match &*slot {
            Some((y, c)) if *y == year => c.clone(),
            _ => {
                let mut caches = Caches::default();
                caches.this_year = Some(year);
                let caches = Arc::new(caches);
                *slot = Some((year, caches.clone()));
                caches
            }
        }
    }

    /// What the room had judged and played strictly before `at`.
    fn known(&self, room: &[String], at: i64, candidates: &[Title]) -> recipe::SignalSets {
        let unplayed: HashSet<&Title> = candidates.iter().collect();
        let marks: Vec<&Mark> = self
            .marks
            .iter()
            .filter(|m| m.at < at && room.contains(&m.sub))
            .collect();
        let contradicted: HashSet<(&str, &Title)> = marks
            .iter()
            .filter(|m| m.signal == "watched" && unplayed.contains(&m.title))
            .map(|m| (m.sub.as_str(), &m.title))
            .collect();
        let judged = marks
            .iter()
            .filter(|m| !contradicted.contains(&(m.sub.as_str(), &m.title)))
            .map(|m| (&m.sub, &m.title, m.signal.as_str()));
        let played = self
            .plays
            .iter()
            .take_while(|p| p.at < at)
            .filter(|p| room.contains(&p.sub))
            .map(|p| (&p.sub, &p.title, "watched"));
        recipe::signal_sets(
            judged
                .chain(played)
                .map(|(sub, t, s)| (sub.clone(), t.kind.to_string(), t.tmdb_id, s.to_string())),
        )
    }
}

impl TonightRanker for Recipe<'_> {
    async fn rank(&self, room: &[String], ts: &str, candidates: &[Title]) -> Result<Vec<Title>> {
        let when = epoch(ts)
            .and_then(|at| chrono::DateTime::from_timestamp(at, 0))
            .ok_or_else(|| Error::Invalid("a play without a readable date".into()))?;
        let at = when.timestamp();
        let local = when.with_timezone(&chrono::Local);
        let req = recipe::Request {
            members: room.to_vec(),
            candidates: candidates
                .iter()
                .map(|t| recipe::Candidate {
                    tmdb_id: t.tmdb_id,
                    kind: match t.kind {
                        "movie" => Kind::Movie,
                        _ => Kind::Tv,
                    },
                    added_at: self.added.get(t).copied(),
                    runtime_min: self.runtimes.get(t).copied(),
                    // Nobody in the room has touched any of them.
                    members: HashMap::new(),
                })
                .collect(),
            local_hour: local.hour(),
            local_minute: local.minute(),
            weekday: local.weekday().num_days_from_monday(),
            now: Some(at),
            n: ROW,
        };
        let sets = self.known(room, at, candidates);
        let caches = self.caches(when.year());
        let ranked = recipe::rank_replayed(self.pool, &caches, sets, req).await?;
        Ok(ranked
            .items
            .iter()
            .map(|i| Title {
                kind: i.kind.as_str(),
                tmdb_id: i.tmdb_id,
            })
            .collect())
    }
}

/// Seconds since the epoch for an RFC 3339 timestamp, a naive one (UTC, "T"
/// or a space, optional fraction) or a bare date.
pub(crate) fn epoch(ts: &str) -> Option<i64> {
    use chrono::{DateTime, NaiveDate, NaiveDateTime};
    if let Ok(t) = DateTime::parse_from_rfc3339(ts) {
        return Some(t.timestamp());
    }
    for fmt in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S%.f"] {
        if let Ok(t) = NaiveDateTime::parse_from_str(ts, fmt) {
            return Some(t.and_utc().timestamp());
        }
    }
    NaiveDate::parse_from_str(ts, "%Y-%m-%d")
        .ok()
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .map(|t| t.and_utc().timestamp())
}

/// plays.json, or None when the snapshot has none. Rows dated on or after
/// `seal` are dropped before anything else looks at them.
pub(crate) fn load_plays(dir: &Path, seal: Option<&str>) -> Result<Option<Vec<Play>>> {
    let path = dir.join("plays.json");
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(Error::Invalid(format!("{}: {e}", path.display()))),
    };
    let v: Value = serde_json::from_str(&text)
        .map_err(|e| Error::Invalid(format!("{}: {e}", path.display())))?;
    let rows = v
        .as_array()
        .ok_or_else(|| Error::Invalid(format!("{}: not a list", path.display())))?;
    let mut out = Vec::new();
    for r in rows {
        let (Some(sub), Some(kind), Some(id), Some(ts)) = (
            r["sub"].as_str(),
            r["kind"].as_str().and_then(super::kind_static),
            r["tmdbId"].as_i64().filter(|i| *i > 0),
            r["ts"].as_str(),
        ) else {
            continue;
        };
        if seal.is_some_and(|s| ts >= s) {
            continue;
        }
        let Some(at) = epoch(ts) else { continue };
        out.push(Play {
            sub: sub.into(),
            title: Title { kind, tmdb_id: id },
            ts: ts.into(),
            at,
        });
    }
    out.sort_by(|a, b| (a.at, &a.sub, &a.title).cmp(&(b.at, &b.sub, &b.title)));
    Ok(Some(out))
}

/// Which plays to score and how to resample them.
pub(crate) struct Scope<'a> {
    pub kinds: &'a [&'static str],
    /// Score only plays dated from here on (earlier ones still count as
    /// watched).
    pub from: Option<&'a str>,
    pub resamples: usize,
    pub seed: u64,
}

/// One play to score.
struct Event {
    room: Vec<String>,
    ts: String,
    at: i64,
    title: Title,
    candidates: Vec<Title>,
}

/// The first plays in scope and what the room could have picked at each;
/// every ranking is scored on the same ones.
pub(crate) struct Events {
    events: Vec<Event>,
    pub skipped: Value,
    kinds: Vec<&'static str>,
    resamples: usize,
    seed: u64,
}

/// Where a ranking put each event's title: its 0-based place in the row.
pub(crate) type Places = Vec<Option<usize>>;

fn hit(place: Option<usize>, k: usize) -> f64 {
    f64::from(u8::from(place.is_some_and(|i| i < k)))
}

impl Events {
    /// `library` is every owned title with its `added` time; `plays` is the
    /// whole visible history in time order (earlier plays decide what counts
    /// as watched).
    pub(crate) fn new(library: &HashMap<Title, i64>, plays: &[Play], scope: &Scope<'_>) -> Events {
        let Scope { kinds, from, .. } = *scope;
        // Each member's first play of each title.
        let mut first: HashMap<(&str, &Title), i64> = HashMap::new();
        for p in plays {
            first.entry((p.sub.as_str(), &p.title)).or_insert(p.at);
        }
        let mut owned: Vec<(&Title, i64)> = library
            .iter()
            .filter(|(t, _)| kinds.contains(&t.kind))
            .map(|(t, at)| (t, *at))
            .collect();
        owned.sort();

        let (mut repeats, mut not_owned, mut early) = (0usize, 0usize, 0usize);
        let mut used: HashSet<(&str, &Title)> = HashSet::new();
        let mut events = Vec::new();
        for p in plays {
            if !kinds.contains(&p.title.kind) || from.is_some_and(|f| p.ts.as_str() < f) {
                continue;
            }
            let key = (p.sub.as_str(), &p.title);
            if first[&key] != p.at {
                repeats += 1;
                continue;
            }
            if !used.insert(key) {
                // Joined an earlier room for this title, or a duplicate row.
                continue;
            }
            let Some(added) = library.get(&p.title) else {
                not_owned += 1;
                continue;
            };
            if *added > p.at {
                early += 1;
                continue;
            }
            // The room: everyone whose first play of this title starts within
            // the window after this one.
            let mut room = vec![p.sub.clone()];
            for q in plays {
                let k = (q.sub.as_str(), &q.title);
                if q.title == p.title
                    && q.sub != p.sub
                    && first[&k] == q.at
                    && q.at >= p.at
                    && q.at - p.at <= ROOM_WINDOW_SECS
                    && used.insert(k)
                {
                    room.push(q.sub.clone());
                }
            }
            room.sort();
            let watched: HashSet<&Title> = plays
                .iter()
                .filter(|q| q.at < p.at && room.contains(&q.sub))
                .map(|q| &q.title)
                .collect();
            events.push(Event {
                room,
                ts: p.ts.clone(),
                at: p.at,
                title: p.title.clone(),
                candidates: owned
                    .iter()
                    .filter(|(t, at)| *at <= p.at && !watched.contains(t))
                    .map(|(t, _)| (*t).clone())
                    .collect(),
            });
        }
        Events {
            events,
            skipped: json!({
                "repeat_plays": repeats,
                "title_not_in_library": not_owned,
                "played_before_added": early,
            }),
            kinds: kinds.to_vec(),
            resamples: scope.resamples,
            seed: scope.seed,
        }
    }

    /// Where `ranker` puts the title each event went on to play.
    pub(crate) async fn place<R: TonightRanker>(&self, ranker: &R) -> Result<Places> {
        let mut out = Vec::with_capacity(self.events.len());
        for e in &self.events {
            let allowed: HashSet<&Title> = e.candidates.iter().collect();
            let mut seen = HashSet::new();
            out.push(
                ranker
                    .rank(&e.room, &e.ts, &e.candidates)
                    .await?
                    .into_iter()
                    // A ranker may only order what it was handed.
                    .filter(|t| allowed.contains(t) && seen.insert(t.clone()))
                    .take(ROW)
                    .position(|t| t == e.title),
            );
        }
        Ok(out)
    }

    /// `f` of every selected kind and of "all", over that scope's events.
    fn by_scope(&self, f: impl Fn(&[usize]) -> Value) -> Value {
        let pick = |kind: Option<&str>| -> Vec<usize> {
            (0..self.events.len())
                .filter(|i| kind.is_none_or(|k| self.events[*i].title.kind == k))
                .collect()
        };
        let mut out = serde_json::Map::new();
        for k in &self.kinds {
            out.insert((*k).into(), f(&pick(Some(k))));
        }
        out.insert("all".into(), f(&pick(None)));
        Value::Object(out)
    }

    /// Hit@5, Hit@10 and MRR (0 past the row's end) per scope, with bootstrap
    /// intervals by play.
    pub(crate) fn report(&self, places: &Places) -> Value {
        self.by_scope(|ev| {
            let est = |f: &dyn Fn(Option<usize>) -> f64, salt: u64| {
                let values: Vec<f64> = ev.iter().map(|i| f(places[*i])).collect();
                let (v, lo, hi) = mean_ci(&values, self.resamples, self.seed + salt);
                json!({"value": num(v), "lo": num(lo), "hi": num(hi)})
            };
            let mut sizes: Vec<usize> = ev
                .iter()
                .map(|i| self.events[*i].candidates.len())
                .collect();
            sizes.sort_unstable();
            let chance = sizes
                .iter()
                .map(|n| (5.0 / *n as f64).min(1.0))
                .sum::<f64>();
            json!({
                "plays": ev.len(),
                "hit@5": est(&|p| hit(p, 5), 11),
                "hit@10": est(&|p| hit(p, 10), 12),
                "mrr": est(&|p| p.map_or(0.0, |i| 1.0 / (i + 1) as f64), 13),
                // What a shuffled row would score.
                "chance_hit@5": num(chance / ev.len() as f64),
                "median_candidates": sizes.get(sizes.len() / 2),
            })
        })
    }

    /// The difference in Hit@5 (new - old) on the same plays, per scope. The
    /// interval is the wider of two paired bootstraps: plays resampled, and
    /// whole weeks resampled (one member's evenings are not independent).
    ///
    /// Only plays the two rankings disagree on carry information, and a
    /// handful of those can resample to the same sign every time, so below
    /// [`MIN_CLASS`] of them there is no verdict.
    pub(crate) fn compare(&self, new: &Places, old: &Places) -> Value {
        self.by_scope(|ev| {
            let diffs: Vec<f64> = ev
                .iter()
                .map(|i| hit(new[*i], 5) - hit(old[*i], 5))
                .collect();
            let weeks: Vec<i64> = ev
                .iter()
                .map(|i| self.events[*i].at.div_euclid(WEEK_SECS))
                .collect();
            let (value, mut lo, mut hi) = mean_ci(&diffs, self.resamples, self.seed + 14);
            let mut method = "play";
            if let Some(w) = block_ci(&diffs, &weeks, self.resamples, self.seed + 15)
                && w.1 - w.0 > hi - lo
            {
                (lo, hi) = w;
                method = "week";
            }
            let only_new = diffs.iter().filter(|d| **d > 0.0).count();
            let only_old = diffs.iter().filter(|d| **d < 0.0).count();
            let thin = only_new + only_old < MIN_CLASS;
            let verdict = if thin {
                "cannot tell"
            } else if lo > 0.0 {
                "win"
            } else if hi < 0.0 {
                "loss"
            } else {
                "cannot tell"
            };
            json!({
                "plays": ev.len(),
                "hit@5_diff": {"value": num(value), "lo": num(lo), "hi": num(hi), "method": method},
                "only_new_hits": only_new,
                "only_old_hits": only_old,
                "verdict": verdict,
                "verdict_note": thin.then(|| {
                    format!("the rankings differ on fewer than {MIN_CLASS} plays: no verdict")
                }),
            })
        })
    }
}
