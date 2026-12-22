//! `TunerPool`: who holds which tuner.
//!
//! Each device has a budget of connections equal to its `TunerCount`. It is
//! separate from the Xtream upstream cap (`IPTV_MAX_UPSTREAM_CONNECTIONS`): a
//! tuner session never counts there and an Xtream session never counts here.
//!
//! # Model
//!
//! One lease = one HTTP connection to the device = one physical tuner. The
//! device spends a tuner per connection even when two connections carry the
//! same channel, and this service still opens one upstream connection per
//! viewer (the remux index is keyed by channel AND viewer), so two viewers on
//! one channel hold two leases. [`TunerPool::channels_in_use`] groups leases by
//! (device, channel) for whoever wants to show or later share them; when an
//! upstream is shared between viewers, the sharer takes ONE lease for it.
//!
//! # API for callers (live grants today, the DVR next)
//!
//! - [`TunerPool::capacity`] / [`TunerPool::in_use`] / [`TunerPool::free`]:
//!   the budget of one device.
//! - [`TunerPool::leases`]: the current leases (all, or one device's), oldest
//!   first, each with its purpose, holder and channel.
//! - [`TunerPool::try_lease`]`(device, channel, purpose, holder)`: take a
//!   tuner, or get a [`TunerBusy`] naming the holders. The returned [`Lease`]
//!   frees the tuner when dropped. A recording keeps the `Lease` next to its
//!   ffmpeg child and drops it when the child exits.
//! - [`Lease::detach`]: for a live session, tie the lease to the tracker
//!   session named by `holder` instead of to a Rust value. It is then freed
//!   when that session ends (released, replaced by a retune, idled out), with
//!   no hook needed: the pool checks the tracker whenever it is read.
//! - [`TunerPool::release_holder`]: free a holder's leases now.
//! - [`TunerPool::touch`]: a viewer is still pulling bytes (keeps the lease
//!   from reading as idle).
//! - [`TunerPool::preempt_for_record`]`(device)`: a recording needs a tuner
//!   and none is free. Ends the oldest *preview* lease, else the oldest live
//!   lease that has been idle for [`IDLE_AFTER`]; never an active watch and
//!   never another recording. The victim's session is torn down through the
//!   evictor ([`TunerPool::set_evictor`], wired by `Streams`), and its lease
//!   is gone when this returns, but the device only frees the tuner once the
//!   victim's socket closes (about a second): retry `try_lease`, and treat a
//!   device 805 during that window as "not yet", not as a failure.
//!
//! Holder strings are the tracker session id for live (`live:<id>:<sub>:...`)
//! and whatever the recorder uses for itself (`record:<recording id>`).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use serde::Serialize;
use tokio::time::Instant;

use crate::concurrency::Tracker;

/// A live lease nobody has pulled bytes on for this long is idle (the remux
/// playlist is polled every couple of seconds, the raw proxy beats every 5).
pub const IDLE_AFTER: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Purpose {
    /// A viewer watching.
    Live,
    /// A guide preview: a viewer, but the first to give way to a recording.
    Preview,
    /// A DVR recording.
    Record,
}

/// One held tuner.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LeaseInfo {
    #[serde(skip)]
    pub id: u64,
    pub device_id: String,
    /// The tuner channel's stream id.
    pub channel: i64,
    pub purpose: Purpose,
    /// The tracker session id (live) or the recorder's own id.
    pub holder: String,
    /// What is on it, for the "who holds the tuners" message.
    pub title: Option<String>,
    /// Epoch milliseconds.
    pub since_ms: i64,
    /// No bytes pulled for [`IDLE_AFTER`] (always false for a recording).
    pub idle: bool,
}

/// No tuner free on `device_id`.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TunerBusy {
    pub device_id: String,
    /// The device's tuner count (0 for a device the pool does not know).
    pub capacity: usize,
    /// Everything holding one of its tuners, oldest first.
    pub holders: Vec<LeaseInfo>,
}

struct Held {
    info: LeaseInfo,
    /// Lifetime follows the holder's tracker session, not a `Lease` value.
    detached: bool,
    last_active: Instant,
}

#[derive(Default)]
struct State {
    capacity: HashMap<String, usize>,
    leases: Vec<Held>,
}

type Evictor = Box<dyn Fn(&LeaseInfo) + Send + Sync>;

struct Inner {
    st: Mutex<State>,
    tracker: Option<Arc<Tracker>>,
    evictor: RwLock<Option<Evictor>>,
    ids: AtomicU64,
}

/// Cheap to clone; every clone is the same pool.
#[derive(Clone)]
pub struct TunerPool(Arc<Inner>);

/// A held tuner. Dropping it frees the tuner unless it was [detached](Lease::detach).
pub struct Lease {
    pool: TunerPool,
    info: LeaseInfo,
    armed: bool,
}

impl Lease {
    pub fn info(&self) -> &LeaseInfo {
        &self.info
    }

    /// Say what is playing (shown to whoever is refused a tuner).
    pub fn set_title(&self, title: Option<String>) {
        let mut st = self.pool.0.st.lock().unwrap();
        if let Some(h) = st.leases.iter_mut().find(|h| h.info.id == self.info.id) {
            h.info.title = title;
        }
    }

    /// Hand the lease's lifetime to the tracker session named by its holder:
    /// it is freed when that session is gone (or on `release_holder`).
    pub fn detach(mut self) {
        self.armed = false;
        let mut st = self.pool.0.st.lock().unwrap();
        if let Some(h) = st.leases.iter_mut().find(|h| h.info.id == self.info.id) {
            h.detached = true;
        }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        if self.armed {
            let mut st = self.pool.0.st.lock().unwrap();
            st.leases.retain(|h| h.info.id != self.info.id);
        }
    }
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

impl TunerPool {
    /// With a tracker, a detached live lease ends with its tracker session.
    pub fn new(tracker: Option<Arc<Tracker>>) -> Self {
        TunerPool(Arc::new(Inner {
            st: Mutex::default(),
            tracker,
            evictor: RwLock::new(None),
            ids: AtomicU64::new(1),
        }))
    }

    /// How a pre-empted live lease's session is actually stopped (its tracker
    /// slot released, its ffmpeg or byte proxy ended). Called outside the
    /// pool's lock.
    pub fn set_evictor(&self, f: impl Fn(&LeaseInfo) + Send + Sync + 'static) {
        *self.0.evictor.write().unwrap() = Some(Box::new(f));
    }

    /// Replace every device's tuner count (the registry reloads them from
    /// `tuner_devices`). Leases on a device that vanished stay until released.
    pub fn set_capacities(&self, caps: impl IntoIterator<Item = (String, usize)>) {
        self.0.st.lock().unwrap().capacity = caps.into_iter().collect();
    }

    pub fn set_capacity(&self, device: &str, tuners: usize) {
        self.0
            .st
            .lock()
            .unwrap()
            .capacity
            .insert(device.to_string(), tuners);
    }

    /// Drop detached leases whose tracker session ended.
    fn reap(&self, st: &mut State) {
        let Some(tracker) = &self.0.tracker else {
            return;
        };
        st.leases.retain(|h| {
            !h.detached || h.info.purpose == Purpose::Record || tracker.has(&h.info.holder)
        });
    }

    fn snapshot(h: &Held) -> LeaseInfo {
        let mut info = h.info.clone();
        info.idle = h.info.purpose != Purpose::Record && h.last_active.elapsed() >= IDLE_AFTER;
        info
    }

    fn on_device<'a>(st: &'a State, device: &'a str) -> impl Iterator<Item = &'a Held> {
        st.leases.iter().filter(move |h| h.info.device_id == device)
    }

    /// The device's tuner count; 0 for an unknown device.
    pub fn capacity(&self, device: &str) -> usize {
        self.0
            .st
            .lock()
            .unwrap()
            .capacity
            .get(device)
            .copied()
            .unwrap_or(0)
    }

    /// Tuners held on `device` right now.
    pub fn in_use(&self, device: &str) -> usize {
        let mut st = self.0.st.lock().unwrap();
        self.reap(&mut st);
        Self::on_device(&st, device).count()
    }

    pub fn free(&self, device: &str) -> usize {
        self.capacity(device).saturating_sub(self.in_use(device))
    }

    /// Current leases, oldest first; all devices when `device` is None.
    pub fn leases(&self, device: Option<&str>) -> Vec<LeaseInfo> {
        let mut st = self.0.st.lock().unwrap();
        self.reap(&mut st);
        st.leases
            .iter()
            .filter(|h| device.is_none_or(|d| h.info.device_id == d))
            .map(Self::snapshot)
            .collect()
    }

    /// (channel, leases on it) for `device`: more than one lease on a channel
    /// is more than one upstream connection carrying the same thing.
    pub fn channels_in_use(&self, device: &str) -> Vec<(i64, usize)> {
        let mut out: Vec<(i64, usize)> = Vec::new();
        for l in self.leases(Some(device)) {
            match out.iter_mut().find(|(c, _)| *c == l.channel) {
                Some((_, n)) => *n += 1,
                None => out.push((l.channel, 1)),
            }
        }
        out
    }

    /// The lease `holder` has, if any.
    pub fn lease_of(&self, holder: &str) -> Option<LeaseInfo> {
        let mut st = self.0.st.lock().unwrap();
        self.reap(&mut st);
        st.leases
            .iter()
            .find(|h| h.info.holder == holder)
            .map(Self::snapshot)
    }

    /// Would a new lease on `device` fit, if the holders in `leaving` gave
    /// theirs up first? (A retune replaces the viewer's own session.)
    pub fn would_fit(&self, device: &str, leaving: &[String]) -> bool {
        let mut st = self.0.st.lock().unwrap();
        self.reap(&mut st);
        let cap = st.capacity.get(device).copied().unwrap_or(0);
        Self::on_device(&st, device)
            .filter(|h| !leaving.contains(&h.info.holder))
            .count()
            < cap
    }

    /// Take a tuner on `device` for `channel`. A holder has at most one lease:
    /// asking again for the same device and channel returns the one it has;
    /// asking for another replaces it. `Err` names who holds the tuners.
    pub fn try_lease(
        &self,
        device: &str,
        channel: i64,
        purpose: Purpose,
        holder: &str,
    ) -> Result<Lease, TunerBusy> {
        let mut st = self.0.st.lock().unwrap();
        self.reap(&mut st);
        if let Some(h) = st.leases.iter_mut().find(|h| h.info.holder == holder) {
            if h.info.device_id == device && h.info.channel == channel {
                h.info.purpose = purpose;
                h.last_active = Instant::now();
                return Ok(Lease {
                    pool: self.clone(),
                    info: Self::snapshot(h),
                    // The first handle (or the tracker) owns its lifetime.
                    armed: false,
                });
            }
            st.leases.retain(|h| h.info.holder != holder);
        }
        let capacity = st.capacity.get(device).copied().unwrap_or(0);
        if Self::on_device(&st, device).count() >= capacity {
            return Err(TunerBusy {
                device_id: device.to_string(),
                capacity,
                holders: Self::on_device(&st, device).map(Self::snapshot).collect(),
            });
        }
        let info = LeaseInfo {
            id: self.0.ids.fetch_add(1, Ordering::SeqCst),
            device_id: device.to_string(),
            channel,
            purpose,
            holder: holder.to_string(),
            title: None,
            since_ms: now_ms(),
            idle: false,
        };
        st.leases.push(Held {
            info: info.clone(),
            detached: false,
            last_active: Instant::now(),
        });
        Ok(Lease {
            pool: self.clone(),
            info,
            armed: true,
        })
    }

    /// Free whatever `holder` holds; true when it held something.
    pub fn release_holder(&self, holder: &str) -> bool {
        let mut st = self.0.st.lock().unwrap();
        let before = st.leases.len();
        st.leases.retain(|h| h.info.holder != holder);
        st.leases.len() != before
    }

    /// The holder is still pulling bytes.
    pub fn touch(&self, holder: &str) {
        let mut st = self.0.st.lock().unwrap();
        if let Some(h) = st.leases.iter_mut().find(|h| h.info.holder == holder) {
            h.last_active = Instant::now();
        }
    }

    /// Free a tuner on `device` for a recording by ending a viewer that can
    /// give way: the oldest preview, else the oldest idle live lease. Returns
    /// the lease that was ended, or None when every tuner is held by an active
    /// watch or a recording (the recording then has to wait or fail).
    pub fn preempt_for_record(&self, device: &str) -> Option<LeaseInfo> {
        let victim = {
            let mut st = self.0.st.lock().unwrap();
            self.reap(&mut st);
            let pick = |want_preview: bool| {
                Self::on_device(&st, device)
                    .filter(|h| match h.info.purpose {
                        Purpose::Preview => want_preview,
                        Purpose::Live => !want_preview && h.last_active.elapsed() >= IDLE_AFTER,
                        Purpose::Record => false,
                    })
                    .min_by_key(|h| (h.info.since_ms, h.info.id))
                    .map(Self::snapshot)
            };
            let victim = pick(true).or_else(|| pick(false))?;
            st.leases.retain(|h| h.info.id != victim.id);
            victim
        };
        tracing::info!(
            device,
            holder = victim.holder,
            channel = victim.channel,
            "tuner pre-empted for a recording"
        );
        if let Some(evict) = self.0.evictor.read().unwrap().as_ref() {
            evict(&victim);
        }
        Some(victim)
    }

    #[cfg(test)]
    pub(crate) fn backdate(&self, holder: &str, by: Duration) {
        let mut st = self.0.st.lock().unwrap();
        if let Some(h) = st.leases.iter_mut().find(|h| h.info.holder == holder) {
            h.last_active = h.last_active.checked_sub(by).unwrap_or(h.last_active);
        }
    }
}
