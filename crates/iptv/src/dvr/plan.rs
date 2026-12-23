//! Conflict resolution across tuners. Pure: recordings and a capacity per
//! source group in, one decision per recording out.
//!
//! A source group is a set of interchangeable tuners (one device, or one
//! provider account's connections). At any instant a group can carry at most
//! `capacity(group)` recordings. Each recording has a hard programme window
//! that is never cut, and soft time around it (start-early / end-late padding
//! and the live-event extension) that is granted only where a tuner is free.
//!
//! Rules, in order:
//! 1. Recordings are considered by rank: priority (higher first), in-progress
//!    before pending, fewer possible airings first (the one with no repeat
//!    takes tonight's slot, the one with a repeat moves), earlier hard stop,
//!    earlier start, id. A recording is never dropped to make room for one
//!    ranked below it.
//! 2. A recording takes its earliest airing whose hard window fits beside the
//!    hard windows already placed; an in-progress one stays where it is. With
//!    no airing that fits it loses, to the best-ranked recording in its way.
//! 3. Soft time is granted in rank order, contiguous with the hard window,
//!    wherever the group still has a free tuner after every hard window and
//!    the soft time granted so far. So padding yields to any programme time,
//!    and to the padding of a better-ranked recording.
//!
//! Two back-to-back programmes on one channel therefore need one tuner: the
//! first one's end padding and the second one's start padding are trimmed at
//! the boundary when no second tuner is free (the first stops, the second
//! starts, and the overrun is at the head of the second file).
//!
//! Same input in any order gives the same output.

use std::collections::BTreeMap;

/// Milliseconds since the epoch.
pub type Ms = i64;

/// Tuners (concurrent captures) a source group has. `usize::MAX` is no limit.
pub trait Capacity {
    fn capacity(&self, group: &str) -> usize;
}

impl<F: Fn(&str) -> usize> Capacity for F {
    fn capacity(&self, group: &str) -> usize {
        self(group)
    }
}

/// One showing of the programme: where and when (hard programme time).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Airing {
    pub channel: i64,
    pub group: String,
    pub start: Ms,
    pub stop: Ms,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    pub id: String,
    pub priority: i64,
    /// Being recorded now: it keeps its airing.
    pub active: bool,
    pub pad_start: Ms,
    /// End padding plus any live-event extension.
    pub pad_stop: Ms,
    /// `airings[0]` is the one it is scheduled on; the rest are alternates
    /// (other showings of the same episode). Never empty.
    pub airings: Vec<Airing>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Placed {
    /// Index into the item's `airings`; not 0 means "move it there".
    pub airing: usize,
    /// The window to capture: the hard window plus the soft time granted.
    pub start: Ms,
    pub stop: Ms,
    /// Soft time asked for and not granted.
    pub trimmed_start: Ms,
    pub trimmed_stop: Ms,
    /// The recording the trimmed padding yielded to.
    pub trimmed_by: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Record(Placed),
    Lose {
        /// The best-ranked recording holding a tuner it needed; None when the
        /// group has no tuner at all.
        lost_to: Option<String>,
        reason: &'static str,
    },
}

impl Outcome {
    pub fn placed(&self) -> Option<&Placed> {
        match self {
            Outcome::Record(p) => Some(p),
            Outcome::Lose { .. } => None,
        }
    }
}

pub const NO_TUNER: &str = "no_tuner";
/// Lost because the tuner device its channel is on is no longer set up
/// (named by the caller, which knows the devices; see `dvr::name_removed`).
pub const TUNER_REMOVED: &str = "tuner_removed";

/// A tuner held over [start, stop) by the item at rank `owner`.
struct Hold {
    start: Ms,
    stop: Ms,
    owner: usize,
}

/// The airing an item is ranked by: where it is for one in progress, else
/// its earliest. Not `airings[0]`, so moving an item to another of its
/// airings does not change the plan (the expander re-runs it after a move).
fn lead(i: &Item) -> Option<&Airing> {
    if i.active {
        i.airings.first()
    } else {
        i.airings
            .iter()
            .min_by_key(|a| (a.start, a.stop, a.channel))
    }
}

/// The order recordings are considered in (indices into `items`).
pub fn rank(items: &[Item]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..items.len()).collect();
    order.sort_by(|&a, &b| {
        let (x, y) = (&items[a], &items[b]);
        let key = |i: &Item| {
            let lead = lead(i);
            (
                std::cmp::Reverse(i.priority),
                !i.active,
                if i.active { 1 } else { i.airings.len() },
                lead.map_or(0, |f| f.stop),
                lead.map_or(0, |f| f.start),
            )
        };
        key(x)
            .cmp(&key(y))
            .then_with(|| x.id.cmp(&y.id))
            // Equal ids are a caller bug; still a total order.
            .then_with(|| x.airings.cmp(&y.airings))
    });
    order
}

/// The first instant in [a, b) at which `holds` already use `cap` tuners, and
/// the best-ranked hold there; None when a tuner is free throughout.
fn first_full(holds: &[Hold], a: Ms, b: Ms, cap: usize) -> Option<(Ms, Ms, usize)> {
    if a >= b {
        return None;
    }
    if cap == 0 {
        return Some((a, b, usize::MAX));
    }
    let over: Vec<&Hold> = holds.iter().filter(|h| h.start < b && a < h.stop).collect();
    if over.len() < cap {
        return None;
    }
    // Usage only rises at a hold's start (or at `a`).
    let mut points: Vec<Ms> = over.iter().map(|h| h.start.max(a)).collect();
    points.sort_unstable();
    points.dedup();
    for t in points {
        let at: Vec<&&Hold> = over.iter().filter(|h| h.start <= t && t < h.stop).collect();
        if at.len() >= cap {
            // The full stretch ends when enough of them have ended.
            let mut ends: Vec<Ms> = at.iter().map(|h| h.stop).collect();
            ends.sort_unstable();
            let until = ends[at.len() - cap].min(b);
            let owner = at.iter().map(|h| h.owner).min().unwrap_or(usize::MAX);
            return Some((t, until, owner));
        }
    }
    None
}

/// Every stretch of [a, b) with no free tuner, in time order.
fn full_stretches(holds: &[Hold], a: Ms, b: Ms, cap: usize) -> Vec<(Ms, Ms, usize)> {
    let mut out = Vec::new();
    let mut from = a;
    while let Some((s, e, owner)) = first_full(holds, from, b, cap) {
        out.push((s, e, owner));
        from = e.max(s + 1);
    }
    out
}

/// Decide every recording. See the module doc for the rules.
pub fn assign(items: &[Item], capacity: &impl Capacity) -> BTreeMap<String, Outcome> {
    let order = rank(items);
    let mut holds: BTreeMap<&str, Vec<Hold>> = BTreeMap::new();
    // (rank position, item index, airing index) of what was placed.
    let mut placed: Vec<(usize, usize, usize)> = Vec::new();
    let mut out: BTreeMap<String, Outcome> = BTreeMap::new();

    for (pos, &i) in order.iter().enumerate() {
        let item = &items[i];
        let mut choices: Vec<usize> = (0..item.airings.len()).collect();
        if item.active {
            choices.truncate(1);
        } else {
            choices.sort_by(|&a, &b| {
                let (x, y) = (&item.airings[a], &item.airings[b]);
                (x.start, x.channel, &x.group, x.stop, a)
                    .cmp(&(y.start, y.channel, &y.group, y.stop, b))
            });
        }
        let fit = choices.iter().copied().find(|&a| {
            let air = &item.airings[a];
            let cap = capacity.capacity(&air.group);
            let group = holds.get(air.group.as_str()).map_or(&[][..], |v| v);
            air.start < air.stop && first_full(group, air.start, air.stop, cap).is_none()
        });
        match fit {
            Some(a) => {
                let air = &item.airings[a];
                holds.entry(air.group.as_str()).or_default().push(Hold {
                    start: air.start,
                    stop: air.stop,
                    owner: pos,
                });
                placed.push((pos, i, a));
            }
            None => {
                let lost_to = item.airings.first().and_then(|air| {
                    let cap = capacity.capacity(&air.group);
                    let group = holds.get(air.group.as_str()).map_or(&[][..], |v| v);
                    first_full(group, air.start, air.stop, cap)
                        .and_then(|(_, _, owner)| order.get(owner))
                        .map(|&o| items[o].id.clone())
                });
                out.insert(
                    item.id.clone(),
                    Outcome::Lose {
                        lost_to,
                        reason: NO_TUNER,
                    },
                );
            }
        }
    }

    // Soft time, best-ranked first, over every hard window.
    for &(pos, i, a) in &placed {
        let item = &items[i];
        let air = &item.airings[a];
        let cap = capacity.capacity(&air.group);
        let group = holds.entry(air.group.as_str()).or_default();
        let (pad_start, pad_stop) = (item.pad_start.max(0), item.pad_stop.max(0));
        let mut trimmed_by = None;

        // End padding first: an overrun matters more than a pre-roll.
        let want_stop = air.stop.saturating_add(pad_stop);
        let stop = match first_full(group, air.stop, want_stop, cap) {
            Some((at, _, owner)) => {
                trimmed_by = Some(owner);
                at
            }
            None => want_stop,
        };
        if stop > air.stop {
            group.push(Hold {
                start: air.stop,
                stop,
                owner: pos,
            });
        }
        let want_start = air.start.saturating_sub(pad_start);
        let start = match full_stretches(group, want_start, air.start, cap).last() {
            Some(&(_, until, owner)) => {
                trimmed_by = Some(trimmed_by.map_or(owner, |o: usize| o.min(owner)));
                until
            }
            None => want_start,
        };
        if start < air.start {
            group.push(Hold {
                start,
                stop: air.start,
                owner: pos,
            });
        }
        out.insert(
            item.id.clone(),
            Outcome::Record(Placed {
                airing: a,
                start,
                stop,
                trimmed_start: start - want_start,
                trimmed_stop: want_stop - stop,
                trimmed_by: trimmed_by
                    .and_then(|o| order.get(o))
                    .map(|&o| items[o].id.clone()),
            }),
        );
    }
    out
}

#[cfg(test)]
mod tests;
