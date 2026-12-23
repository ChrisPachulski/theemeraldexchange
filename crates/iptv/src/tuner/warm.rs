//! Channels kept tuned because somebody may switch to them next.
//!
//! A warm channel costs a tuner nobody is using, about 20 Mbit/s of LAN
//! traffic and its ring in memory; nothing is decoded. What is wanted, best
//! first: channels a client says it may open (the pointer rests on one: a
//! grant with `intent=warm`), the channel each viewer came from (after the next
//! one in the same direction, for someone stepping through the channels), then
//! the neighbours of what is being watched, near ones first, then what was
//! watched earlier.
//!
//! Warm holds never compete. They are [`Purpose::Warm`] leases, which the pool
//! gives to any viewer or recording that needs a tuner, within the same call.
//! Here they only ever take tuners nobody holds, leave one free while a
//! recording is about to start ([`RECORDING_SOON`]), and stay away from a
//! device for [`BACK_OFF`] after it says another app has its tuners.

use std::collections::HashMap;
use std::time::Duration;

use sqlx::SqlitePool;
use tokio::time::Instant;

use super::device::StreamRefusal;
use super::pool::{Lease, Purpose, Unit};
use super::sync::Mutex;
use super::{TunerError, Tuners, store};

/// An intent not renewed for this long is over.
const INTENT_TTL: Duration = Duration::from_secs(20);
/// The channel a viewer left stays wanted this long.
const PREVIOUS_TTL: Duration = Duration::from_secs(10 * 60);
const RECORDING_SOON: &str = "+5 minutes";
const BACK_OFF: Duration = Duration::from_secs(60);
const MAX_INTENTS: usize = 4;
const MAX_PREVIOUS: usize = 4;
/// Neighbours up to this far away.
const REACH: i64 = 3;
/// How often holds are checked against what is wanted.
pub const EVERY: Duration = Duration::from_secs(3);

/// IPTV_TUNER_WARM and friends.
#[derive(Clone, Copy, Debug)]
pub struct Policy {
    /// Warm tuners per device at most. 0: off.
    pub max: usize,
    /// Tuners always left free on each device, for apps this service does not
    /// know about.
    pub spare: usize,
}

struct Seen {
    channel: i64,
    at: Instant,
}

#[derive(Default)]
struct State {
    intents: Vec<Seen>,
    /// Viewer -> what they watch now.
    watching: HashMap<String, i64>,
    /// Viewer -> what they watched before that, latest first.
    previous: HashMap<String, Vec<Seen>>,
    held: HashMap<(String, i64), Lease>,
    avoid: HashMap<String, Instant>,
}

pub struct Warmer {
    pub policy: Policy,
    st: Mutex<State>,
    one: tokio::sync::Mutex<()>,
}

impl Warmer {
    pub fn new(policy: Policy) -> Self {
        Warmer {
            policy,
            st: Mutex::default(),
            one: tokio::sync::Mutex::new(()),
        }
    }

    /// `viewer` now watches `channel`.
    pub fn watching(&self, viewer: &str, channel: i64) {
        let mut st = self.st.lock().unwrap();
        let old = st.watching.insert(viewer.to_string(), channel);
        if let Some(old) = old
            && old != channel
        {
            let before = st.previous.entry(viewer.to_string()).or_default();
            before.retain(|p| p.channel != old && p.channel != channel);
            before.insert(
                0,
                Seen {
                    channel: old,
                    at: Instant::now(),
                },
            );
            before.truncate(MAX_PREVIOUS);
        }
        // It is not "maybe next" any more.
        st.intents.retain(|i| i.channel != channel);
    }

    /// Somebody may open `channel` next.
    pub fn intent(&self, channel: i64) {
        let mut st = self.st.lock().unwrap();
        st.intents.retain(|i| i.channel != channel);
        st.intents.insert(
            0,
            Seen {
                channel,
                at: Instant::now(),
            },
        );
        st.intents.truncate(MAX_INTENTS);
    }

    /// What is held warm on `device`.
    pub fn held(&self, device: &str) -> Vec<i64> {
        let st = self.st.lock().unwrap();
        let mut v: Vec<i64> = st
            .held
            .keys()
            .filter(|(d, _)| d == device)
            .map(|(_, c)| *c)
            .collect();
        v.sort();
        v
    }

    /// What may be opened next, best first. `watched`: channels being viewed.
    /// `lineup`: enabled channels of each device in channel order.
    fn wanted(&self, watched: &[i64], lineup: &HashMap<String, Vec<i64>>) -> Vec<i64> {
        let mut st = self.st.lock().unwrap();
        let now = Instant::now();
        st.intents.retain(|i| now - i.at < INTENT_TTL);
        st.previous.retain(|_, before| {
            before.retain(|p| now - p.at < PREVIOUS_TTL);
            !before.is_empty()
        });
        let mut out: Vec<i64> = st.intents.iter().map(|i| i.channel).collect();
        let mut add = |c: i64| {
            if !out.contains(&c) && !watched.contains(&c) {
                out.push(c);
            }
        };
        let step = |c: i64, by: i64| -> Option<i64> {
            let list = lineup.values().find(|l| l.contains(&c))?;
            let at = list.iter().position(|x| *x == c)? as i64;
            Some(list[(at + by).rem_euclid(list.len() as i64) as usize])
        };
        // Latest change first; only of someone who still watches.
        let mut before: Vec<(i64, &Vec<Seen>)> = st
            .previous
            .iter()
            .filter_map(|(v, before)| {
                let c = st.watching.get(v)?;
                watched.contains(c).then_some((*c, before))
            })
            .collect();
        before.sort_by_key(|(_, b)| std::cmp::Reverse(b[0].at));
        for (current, before) in &before {
            for by in [1, -1] {
                if step(before[0].channel, by) == Some(*current)
                    && let Some(next) = step(*current, by)
                {
                    add(next);
                }
            }
            add(before[0].channel);
        }
        for by in (1..=REACH).flat_map(|n| [n, -n]) {
            for c in watched {
                step(*c, by).into_iter().for_each(&mut add);
            }
        }
        for p in before.iter().flat_map(|(_, b)| b.iter().skip(1)) {
            add(p.channel);
        }
        out
    }
}

/// Recordings starting within [`RECORDING_SOON`] on a tuner channel.
pub(super) async fn recordings_soon(db: &SqlitePool) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM dvr_recordings WHERE status = 'scheduled' AND channel_stream_id >= ?1 \
         AND julianday(start_utc) - COALESCE(pad_start_secs, 0) / 86400.0 <= julianday('now', ?2) AND julianday(stop_utc) > julianday('now')",
    )
    .bind(super::TUNER_ID_BASE)
    .bind(RECORDING_SOON)
    .fetch_one(db)
    .await
}

impl Tuners {
    /// Hold what is wanted, give back what is not.
    pub async fn warm(&self, db: &SqlitePool) -> Result<(), TunerError> {
        let w = &self.warmer;
        if w.policy.max == 0 {
            if let Some(tell) = self.on_warm.get() {
                tell(Vec::new());
            }
            return Ok(());
        }
        let _one = w.one.lock().await;
        let mut lineup: HashMap<String, Vec<i64>> = HashMap::new();
        for d in store::devices(db).await? {
            let rows = store::lineup(db, &d.device_id).await?;
            lineup.insert(
                d.device_id,
                rows.iter()
                    // ATSC 3.0's sound cannot be decoded here.
                    .filter(|r| r.enabled && !r.atsc3)
                    .map(|r| r.stream_id)
                    .collect(),
            );
        }
        let reserve = usize::from(recordings_soon(db).await? > 0);
        let leases = self.leases.leases(None);
        let watched: Vec<i64> = leases
            .iter()
            .filter(|l| l.purpose == Purpose::Live)
            .map(|l| l.channel)
            .collect();
        let wanted = w.wanted(&watched, &lineup);
        for (device, channels) in &lineup {
            // Another app needs this device's tuners more.
            let refused = w.held(device).into_iter().any(|c| {
                self.hubs
                    .get(device, c)
                    .is_some_and(|h| h.refusal() == Some(StreamRefusal::AllTunersInUse))
            });
            let avoid = {
                let mut st = w.st.lock().unwrap();
                if refused {
                    st.avoid.insert(device.clone(), Instant::now() + BACK_OFF);
                }
                st.avoid.get(device).is_some_and(|t| *t > Instant::now())
            };
            let (mut tuned, busy, used) = self.leases.wanted_in_use(device);
            // One stays free to find out which channels share a frequency.
            let learn = usize::from(self.to_learn.lock().unwrap().contains(device));
            let mut free = (self.leases.capacity(device))
                .saturating_sub(used + reserve + learn + w.policy.spare)
                .min(w.policy.max);
            let mut take: Vec<i64> = Vec::new();
            if !avoid && !self.scan_watched(device) {
                for c in wanted.iter().copied() {
                    let unit = self.leases.unit_of(device, c);
                    if !channels.contains(&c) || busy.contains(&c) {
                        continue;
                    }
                    if !tuned.contains(&unit) {
                        if free == 0 {
                            continue;
                        }
                        free -= 1;
                        tuned.insert(unit);
                    }
                    take.push(c);
                }
                // The rest of a frequency that is tuned whole costs no tuner.
                for c in channels {
                    let whole = matches!(self.leases.unit_of(device, *c), u @ Unit::Carrier(_) if tuned.contains(&u));
                    if whole && !busy.contains(c) && !take.contains(c) {
                        take.push(*c);
                    }
                }
            }
            let dropped: Vec<Lease> = {
                let mut st = w.st.lock().unwrap();
                let gone: Vec<_> = st
                    .held
                    .keys()
                    .filter(|(d, c)| {
                        d == device
                            && (!take.contains(c) || self.leases.purpose_of(d, *c).is_none())
                    })
                    .cloned()
                    .collect();
                gone.iter().filter_map(|k| st.held.remove(k)).collect()
            };
            drop(dropped);
            for c in take {
                let key = (device.clone(), c);
                if w.st.lock().unwrap().held.contains_key(&key) {
                    continue;
                }
                let Some(ch) = self.channel(db, c).await? else {
                    continue;
                };
                let holder = format!("warm:{device}:{c}");
                // Busy: a viewer was faster. That is the point.
                if let Ok(lease) = self.leases.join(device, c, Purpose::Warm, &holder) {
                    lease.set_title(Some(format!("{} {}", ch.guide_number, ch.name)));
                    self.hubs.open(&ch);
                    w.st.lock().unwrap().held.insert(key, lease);
                }
            }
        }
        if let Some(tell) = self.on_warm.get() {
            let held: Vec<(String, i64)> = w.st.lock().unwrap().held.keys().cloned().collect();
            tell(
                held.iter()
                    .filter_map(|(d, c)| self.hubs.get(d, *c))
                    .collect(),
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn intents_come_first_then_where_viewers_came_from_then_the_neighbours() {
        let w = Warmer::new(Policy { max: 3, spare: 0 });
        let lineup = HashMap::from([("A".to_string(), vec![1, 2, 3, 4, 5, 6])]);
        assert!(w.wanted(&[], &lineup).is_empty(), "nobody is there");
        w.watching("plex:1", 5);
        assert_eq!(w.wanted(&[5], &lineup), [6, 4, 1, 3, 2]);
        // A jump: back is the best guess. 1's neighbours wrap around.
        w.watching("plex:1", 2);
        assert_eq!(w.wanted(&[2], &lineup), [5, 3, 1, 4, 6]);
        // A step up: the next step up comes before back.
        w.watching("plex:1", 3);
        assert_eq!(w.wanted(&[3], &lineup), [4, 2, 5, 1, 6]);
        w.intent(6);
        w.intent(1);
        assert_eq!(w.wanted(&[3], &lineup), [1, 6, 4, 2, 5]);
        tokio::time::advance(INTENT_TTL).await;
        assert_eq!(w.wanted(&[3], &lineup), [4, 2, 5, 1, 6]);
        tokio::time::advance(PREVIOUS_TTL).await;
        w.watching("plex:1", 1);
        assert_eq!(w.wanted(&[1], &lineup)[0], 3);
        w.intent(1);
        w.watching("plex:1", 1);
        assert!(!w.wanted(&[1], &lineup).contains(&1), "it is being watched");
    }
}
