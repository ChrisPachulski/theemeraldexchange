//! The "tonight" check: when a member sat down and played something they
//! owned and had not seen, was it near the top of a ranking of everything
//! they owned and had not seen at that moment?
//!
//! Only the first play of a title by a member is an event (after that the
//! title is no longer unwatched, so it cannot be a candidate). Members who
//! start the same title within four hours of each other are one room.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use serde_json::{Value, json};

use super::stats::{mean_ci, num};
use crate::{Error, Result};

const ROOM_WINDOW_SECS: i64 = 4 * 3600;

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
/// own and none of them has watched) -> those titles, best first. A later
/// `tonight` recipe implements this; a plain function goes through
/// [`FnRanker`].
pub(crate) trait TonightRanker {
    async fn rank(&self, room: &[String], ts: &str, candidates: &[Title]) -> Vec<Title>;
}

#[allow(dead_code)] // the plug-in point; only the tests rank by closure so far
pub(crate) struct FnRanker<F>(pub F);

impl<F> TonightRanker for FnRanker<F>
where
    F: Fn(&[String], &str, &[Title]) -> Vec<Title>,
{
    async fn rank(&self, room: &[String], ts: &str, candidates: &[Title]) -> Vec<Title> {
        (self.0)(room, ts, candidates)
    }
}

/// The baseline: newest `added` first.
pub(crate) struct RecentlyAdded {
    pub added: HashMap<Title, i64>,
}

impl TonightRanker for RecentlyAdded {
    async fn rank(&self, _room: &[String], _ts: &str, candidates: &[Title]) -> Vec<Title> {
        let mut out = candidates.to_vec();
        out.sort_by(|a, b| {
            let at = |t: &Title| self.added.get(t).copied().unwrap_or(i64::MIN);
            at(b).cmp(&at(a)).then_with(|| a.cmp(b))
        });
        out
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

struct Event {
    kind: &'static str,
    hit5: f64,
    hit10: f64,
    rr: f64,
    chance5: f64,
    candidates: usize,
}

/// Hit@5, Hit@10 and MRR of `ranker` over the first plays in `scope`, with
/// bootstrap intervals by play. `library` is every owned
/// title with its `added` time; `plays` is the whole visible history (earlier
/// plays decide what counts as watched).
pub(crate) async fn evaluate<R: TonightRanker>(
    ranker: &R,
    name: &str,
    library: &HashMap<Title, i64>,
    plays: &[Play],
    scope: &Scope<'_>,
) -> Value {
    let Scope {
        kinds,
        from,
        resamples,
        seed,
    } = *scope;
    // Each member's plays of each title, in time order (plays are sorted).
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
        let candidates: Vec<Title> = owned
            .iter()
            .filter(|(t, at)| *at <= p.at && !watched.contains(t))
            .map(|(t, _)| (*t).clone())
            .collect();
        let allowed: HashSet<&Title> = candidates.iter().collect();
        let mut seen = HashSet::new();
        // A ranker may only order what it was handed.
        let ranked: Vec<Title> = ranker
            .rank(&room, &p.ts, &candidates)
            .await
            .into_iter()
            .filter(|t| allowed.contains(t) && seen.insert(t.clone()))
            .collect();
        let pos = ranked.iter().position(|t| *t == p.title);
        let n = candidates.len();
        events.push(Event {
            kind: p.title.kind,
            hit5: f64::from(u8::from(pos.is_some_and(|i| i < 5))),
            hit10: f64::from(u8::from(pos.is_some_and(|i| i < 10))),
            rr: pos.map_or(0.0, |i| 1.0 / (i + 1) as f64),
            chance5: 5.0f64.min(n as f64) / n as f64,
            candidates: n,
        });
    }

    let scope = |kind: Option<&str>| -> Value {
        let ev: Vec<&Event> = events
            .iter()
            .filter(|e| kind.is_none_or(|k| e.kind == k))
            .collect();
        let col = |f: fn(&Event) -> f64| ev.iter().map(|e| f(e)).collect::<Vec<f64>>();
        let est = |f: fn(&Event) -> f64, salt: u64| {
            let (v, lo, hi) = mean_ci(&col(f), resamples, seed + salt);
            json!({"value": num(v), "lo": num(lo), "hi": num(hi)})
        };
        let mut sizes: Vec<usize> = ev.iter().map(|e| e.candidates).collect();
        sizes.sort_unstable();
        let chance = col(|e| e.chance5);
        json!({
            "plays": ev.len(),
            "hit@5": est(|e| e.hit5, 11),
            "hit@10": est(|e| e.hit10, 12),
            "mrr": est(|e| e.rr, 13),
            // What a shuffled row would score.
            "chance_hit@5": num(chance.iter().sum::<f64>() / chance.len().max(1) as f64),
            "median_candidates": sizes.get(sizes.len() / 2),
        })
    };
    let mut scopes = serde_json::Map::new();
    for k in kinds {
        scopes.insert((*k).into(), scope(Some(k)));
    }
    scopes.insert("all".into(), scope(None));
    json!({
        "ranking": name,
        "scopes": scopes,
        "skipped": {
            "repeat_plays": repeats,
            "title_not_in_library": not_owned,
            "played_before_added": early,
        },
    })
}
