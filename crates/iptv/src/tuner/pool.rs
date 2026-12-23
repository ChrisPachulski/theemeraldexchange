//! `TunerPool`: who holds which tuner.
//!
//! Each device has a budget of connections equal to its `TunerCount`. It is
//! separate from the Xtream upstream cap (`IPTV_MAX_UPSTREAM_CONNECTIONS`): a
//! tuner session never counts there and an Xtream session never counts here.
//!
//! # Model
//!
//! A device spends one physical tuner per HTTP connection, even when two
//! connections carry the same channel. There are two kinds of lease:
//!
//! - *shared* ([`TunerPool::join`]): for whoever reads the channel through the
//!   hub ([`super::hub`]). All shared leases on one (device, channel) stand for
//!   the hub's single connection and count as one tuner, whose purpose is the
//!   strongest among them (Record > Live > Preview > Warm).
//! - *exclusive* ([`TunerPool::try_lease`]): for a caller that opens its own
//!   connection. One lease, one tuner.
//!
//! A tuner held only by [`Purpose::Background`] or [`Purpose::Warm`] leases is
//! idle capacity: any stronger lease that finds the device full takes it, inside
//! the same call. The hub
//! that was warm is told to close at once ([`TunerPool::must_close`]) and the
//! new hub waits for that socket before it dials ([`TunerPool::wait_slot`]).
//!
//! With whole-frequency tuning ([`super::carrier`], off by default) channels
//! that are broadcast on one frequency can share one connection. The tuner is
//! then a [`Unit::Carrier`]: shared leases on any of its channels count as one.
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
//!   and none is free. Ends the oldest tuner used only by *previews*, else the
//!   oldest whose viewers have all been idle for [`IDLE_AFTER`]; never an
//!   active watch and never another recording. The victim's session is torn down through the
//!   evictor ([`TunerPool::set_evictor`], wired by `Streams`), and its lease
//!   is gone when this returns, but the device only frees the tuner once the
//!   victim's socket closes (about a second): retry `try_lease`, and treat a
//!   device 805 during that window as "not yet", not as a failure.
//!
//! Holder strings are the tracker session id for live (`live:<id>:<sub>:...`)
//! and whatever the recorder uses for itself (`record:<recording id>`).

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use serde::Serialize;
use tokio::sync::Notify;
use tokio::time::Instant;

use super::sync::Mutex;
use crate::concurrency::Tracker;

/// A live lease nobody has pulled bytes on for this long is idle (the remux
/// playlist is polled every couple of seconds, the raw proxy beats every 5).
pub const IDLE_AFTER: Duration = Duration::from_secs(30);

/// Weakest first, so `max` is the strongest.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Purpose {
    /// This service's own reading (the broadcast's guide). It never costs
    /// anybody a tuner, a warm channel included, and has to go on later when it
    /// lost its own.
    Background,
    /// Nobody is watching: kept tuned because somebody may be about to.
    Warm,
    /// A guide preview: a viewer, but the first to give way to a recording.
    Preview,
    /// A viewer watching.
    Live,
    /// A DVR recording.
    Record,
}

impl Purpose {
    /// Nobody is waiting for it: it is never a reason to refuse a viewer.
    pub fn is_idle(self) -> bool {
        self <= Purpose::Warm
    }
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

/// What one connection to the device carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Unit {
    /// One channel, as the device picks it out of the broadcast.
    Channel(i64),
    /// Everything on this frequency (Hz).
    Carrier(i64),
}

struct Held {
    info: LeaseInfo,
    unit: Unit,
    /// Lifetime follows the holder's tracker session, not a `Lease` value.
    detached: bool,
    /// Reads through the hub: one tuner with every other shared lease on the
    /// same device and unit.
    shared: bool,
    last_active: Instant,
}

/// The leases that stand for one physical tuner.
type Group<'a> = Vec<&'a Held>;
type Socket = (String, Unit);

#[derive(Default)]
struct State {
    capacity: HashMap<String, usize>,
    leases: Vec<Held>,
    /// Channels that are taken from their whole frequency, and which.
    carriers: HashMap<(String, i64), i64>,
    /// Sockets to a device that are open (or being opened).
    open: HashSet<Socket>,
    /// Open ones whose tuner now belongs to someone else.
    closing: HashSet<Socket>,
    /// When this service last gave a tuner of the device back.
    freed: HashMap<String, Instant>,
}

type Evictor = Box<dyn Fn(&LeaseInfo) + Send + Sync>;

struct Inner {
    st: Mutex<State>,
    tracker: Option<Arc<Tracker>>,
    evictor: RwLock<Option<Evictor>>,
    ids: AtomicU64,
    /// A lease went away or a hub opened or closed.
    changed: Notify,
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
            st.freed.insert(self.info.device_id.clone(), Instant::now());
            drop(st);
            self.pool.0.changed.notify_waiters();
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
            changed: Notify::new(),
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

    /// The device's leases by physical tuner, in order of their oldest lease.
    fn tuners<'a>(st: &'a State, device: &str) -> Vec<Group<'a>> {
        let mut out: Vec<Group> = Vec::new();
        for h in st.leases.iter().filter(|h| h.info.device_id == device) {
            let same = |g: &&mut Group| h.shared && g[0].shared && g[0].unit == h.unit;
            match out.iter_mut().find(same) {
                Some(g) => g.push(h),
                None => out.push(vec![h]),
            }
        }
        out
    }

    fn strongest(g: &Group) -> Purpose {
        let all = g.iter().map(|h| h.info.purpose);
        all.max().unwrap_or(Purpose::Background)
    }

    /// Give a tuner back that is only used for something idle and weaker than
    /// `purpose`: the weakest, of those the oldest. False when there is none.
    fn drop_idle(st: &mut State, device: &str, purpose: Purpose) -> bool {
        let Some(unit) = Self::tuners(st, device)
            .iter()
            .filter(|g| Self::strongest(g).is_idle() && Self::strongest(g) < purpose)
            .min_by_key(|g| Self::strongest(g))
            .map(|g| g[0].unit)
        else {
            return false;
        };
        st.leases
            .retain(|h| !(h.shared && h.info.device_id == device && h.unit == unit));
        Self::close_unheld(st, device);
        true
    }

    /// The connection a new shared lease on `channel` reads from. What is open
    /// already stays as it is: a viewer is not moved to another connection.
    fn unit(st: &State, device: &str, channel: i64) -> Unit {
        let same = |h: &&Held| h.shared && h.info.device_id == device && h.info.channel == channel;
        if let Some(h) = st.leases.iter().find(same) {
            return h.unit;
        }
        let own = (device.to_string(), Unit::Channel(channel));
        if st.open.contains(&own) && !st.closing.contains(&own) {
            return own.1;
        }
        let whole = st.carriers.get(&(own.0, channel));
        whole.map_or(own.1, |f| Unit::Carrier(*f))
    }

    /// Hubs that nobody leases any more, on a device whose tuners are needed.
    /// True when that is news to one of them.
    fn close_unheld(st: &mut State, device: &str) -> bool {
        let gone: Vec<Socket> = st
            .open
            .iter()
            .filter(|(d, u)| d == device && !Self::held(st, d, *u))
            .cloned()
            .collect();
        let before = st.closing.len();
        st.closing.extend(gone);
        st.closing.len() != before
    }

    fn held(st: &State, device: &str, unit: Unit) -> bool {
        st.leases
            .iter()
            .any(|h| h.shared && h.info.device_id == device && h.unit == unit)
    }

    /// Physical tuners taken on `device` by anything but `unit`'s socket.
    fn taken(st: &State, device: &str, unit: Option<Unit>) -> usize {
        st.open
            .iter()
            .filter(|(d, u)| d == device && Some(*u) != unit)
            .count()
            + Self::on_device(st, device).filter(|h| !h.shared).count()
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

    /// Tuners held on `device` right now (warm ones included).
    pub fn in_use(&self, device: &str) -> usize {
        let mut st = self.0.st.lock().unwrap();
        self.reap(&mut st);
        Self::tuners(&st, device).len()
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

    /// Each taken tuner's channel and strongest purpose.
    pub fn tuners_in_use(&self, device: &str) -> Vec<(i64, Purpose)> {
        let mut st = self.0.st.lock().unwrap();
        self.reap(&mut st);
        Self::tuners(&st, device)
            .iter()
            .filter_map(|g| {
                let top = g.iter().map(|h| h.info.purpose).max()?;
                Some((g[0].info.channel, top))
            })
            .collect()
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
        Self::staying(&st, device, leaving) < cap
    }

    /// Tuners that stay taken when `leaving` are gone and idle uses give way.
    fn staying(st: &State, device: &str, leaving: &[String]) -> usize {
        Self::tuners(st, device)
            .iter()
            .filter(|g| {
                g.iter()
                    .any(|h| !h.info.purpose.is_idle() && !leaving.contains(&h.info.holder))
            })
            .count()
    }

    /// Would [`TunerPool::join`] succeed once the holders in `leaving` are
    /// gone? A channel that stays tuned for somebody else always fits.
    pub fn would_join(&self, device: &str, channel: i64, leaving: &[String]) -> bool {
        {
            let mut st = self.0.st.lock().unwrap();
            self.reap(&mut st);
            let unit = Self::unit(&st, device, channel);
            if st.leases.iter().any(|h| {
                h.shared
                    && h.info.device_id == device
                    && h.unit == unit
                    && !h.info.purpose.is_idle()
                    && !leaving.contains(&h.info.holder)
            }) {
                return true;
            }
        }
        self.would_fit(device, leaving)
    }

    /// Take a tuner of its own on `device` for `channel`, for a caller that
    /// opens its own connection. A holder has at most one lease: asking again
    /// for the same device and channel returns the one it has; asking for
    /// another replaces it. `Err` names who holds the tuners.
    pub fn try_lease(
        &self,
        device: &str,
        channel: i64,
        purpose: Purpose,
        holder: &str,
    ) -> Result<Lease, TunerBusy> {
        self.take(device, channel, None, purpose, holder, false)
    }

    /// Lease `channel` on `device` for a hub reader. When the channel is
    /// already tuned there this never needs another tuner. Otherwise it needs
    /// a free one, or an idle one, which is taken. A [`Purpose::Warm`] lease
    /// takes only a [`Purpose::Background`] one, which takes nothing.
    pub fn join(
        &self,
        device: &str,
        channel: i64,
        purpose: Purpose,
        holder: &str,
    ) -> Result<Lease, TunerBusy> {
        self.take(device, channel, None, purpose, holder, true)
    }

    /// Lease the whole frequency, to find out whether it can be used.
    pub fn join_carrier(
        &self,
        device: &str,
        frequency: i64,
        purpose: Purpose,
        holder: &str,
    ) -> Result<Lease, TunerBusy> {
        let unit = Some(Unit::Carrier(frequency));
        self.take(device, 0, unit, purpose, holder, true)
    }

    fn take(
        &self,
        device: &str,
        channel: i64,
        unit: Option<Unit>,
        purpose: Purpose,
        holder: &str,
        shared: bool,
    ) -> Result<Lease, TunerBusy> {
        let mut st = self.0.st.lock().unwrap();
        self.reap(&mut st);
        if let Some(h) = st.leases.iter_mut().find(|h| h.info.holder == holder) {
            if h.info.device_id == device && h.info.channel == channel && h.shared == shared {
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
        let unit = match unit {
            Some(u) => u,
            None if shared => Self::unit(&st, device, channel),
            None => Unit::Channel(channel),
        };
        let joins = shared && Self::held(&st, device, unit);
        while !joins && Self::tuners(&st, device).len() >= capacity {
            if !Self::drop_idle(&mut st, device, purpose) {
                return Err(TunerBusy {
                    device_id: device.to_string(),
                    capacity,
                    holders: Self::on_device(&st, device).map(Self::snapshot).collect(),
                });
            }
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
            unit,
            detached: false,
            shared,
            last_active: Instant::now(),
        });
        if shared {
            st.closing.remove(&(device.to_string(), unit));
        }
        // The socket of a channel somebody just left may still be open.
        if Self::taken(&st, device, shared.then_some(unit)) >= capacity {
            Self::close_unheld(&mut st, device);
        }
        drop(st);
        self.0.changed.notify_waiters();
        Ok(Lease {
            pool: self.clone(),
            info,
            armed: true,
        })
    }

    // ---- for the hub -----------------------------------------------------------

    /// Is any shared lease on this channel left?
    pub fn is_held(&self, device: &str, channel: i64) -> bool {
        let mut st = self.0.st.lock().unwrap();
        self.reap(&mut st);
        st.leases
            .iter()
            .any(|h| h.shared && h.info.device_id == device && h.info.channel == channel)
    }

    /// The connection the channel's shared leases read from.
    pub fn unit_of(&self, device: &str, channel: i64) -> Unit {
        Self::unit(&self.0.st.lock().unwrap(), device, channel)
    }

    /// The tuners somebody watches or records with, and the channels they
    /// watch or record.
    pub fn wanted_in_use(&self, device: &str) -> (HashSet<Unit>, HashSet<i64>, usize) {
        let mut st = self.0.st.lock().unwrap();
        self.reap(&mut st);
        let groups = Self::tuners(&st, device);
        let used = groups
            .iter()
            .filter(|g| !Self::strongest(g).is_idle())
            .count();
        let held = Self::on_device(&st, device).filter(|h| !h.info.purpose.is_idle());
        let (mut units, mut channels) = (HashSet::new(), HashSet::new());
        for h in held {
            channels.insert(h.info.channel);
            if h.shared {
                units.insert(h.unit);
            }
        }
        (units, channels, used)
    }

    /// Which channels are taken from their whole frequency from now on, on
    /// every device. Connections that are open stay.
    pub fn set_carriers(&self, all: HashMap<(String, i64), i64>) {
        self.0.st.lock().unwrap().carriers = all;
    }

    /// The whole frequency cannot be used after all. Its channels need a tuner
    /// each now, so what was only kept warm on it goes.
    pub fn split(&self, device: &str, frequency: i64) {
        let mut st = self.0.st.lock().unwrap();
        st.carriers
            .retain(|(d, _), f| d != device || *f != frequency);
        let on_it = |h: &Held| h.info.device_id == device && h.unit == Unit::Carrier(frequency);
        st.leases
            .retain(|h| !(on_it(h) && h.info.purpose.is_idle()));
        for h in st.leases.iter_mut().filter(|h| on_it(h)) {
            h.unit = Unit::Channel(h.info.channel);
        }
        drop(st);
        self.0.changed.notify_waiters();
    }

    /// The strongest purpose among the channel's shared leases.
    pub fn purpose_of(&self, device: &str, channel: i64) -> Option<Purpose> {
        let mut st = self.0.st.lock().unwrap();
        self.reap(&mut st);
        st.leases
            .iter()
            .filter(|h| h.shared && h.info.device_id == device && h.info.channel == channel)
            .map(|h| h.info.purpose)
            .max()
    }

    /// The socket's tuner was given to someone else: close it now.
    pub fn must_close(&self, device: &str, unit: Unit) -> bool {
        let st = self.0.st.lock().unwrap();
        st.closing.contains(&(device.to_string(), unit))
    }

    /// Resolves at the next lease or hub change.
    pub fn changed(&self) -> tokio::sync::futures::Notified<'_> {
        self.0.changed.notified()
    }

    /// This service closed a connection to the device a moment ago, so "all
    /// tuners in use" can be about that one.
    pub fn settling(&self, device: &str) -> bool {
        let st = self.0.st.lock().unwrap();
        st.freed
            .get(device)
            .is_some_and(|t| t.elapsed() < Duration::from_secs(3))
    }

    /// Before a hub dials: mark its socket open, and wait (at most `limit`)
    /// until the sockets it is replacing are closed.
    pub async fn wait_slot(&self, device: &str, unit: Unit, limit: Duration) {
        let until = Instant::now() + limit;
        loop {
            let changed = self.0.changed.notified();
            let told = {
                let mut st = self.0.st.lock().unwrap();
                st.open.insert((device.to_string(), unit));
                let cap = st.capacity.get(device).copied().unwrap_or(0);
                if Self::taken(&st, device, Some(unit)) < cap {
                    return;
                }
                Self::close_unheld(&mut st, device)
            };
            if told {
                self.0.changed.notify_waiters();
                continue;
            }
            if tokio::time::timeout_at(until, changed).await.is_err() {
                return;
            }
        }
    }

    /// The socket is closed.
    pub fn socket_closed(&self, device: &str, unit: Unit) {
        let mut st = self.0.st.lock().unwrap();
        let k = (device.to_string(), unit);
        st.open.remove(&k);
        st.closing.remove(&k);
        st.freed.insert(k.0, Instant::now());
        drop(st);
        self.0.changed.notify_waiters();
    }

    /// Give every idle tuner on `device` back (a channel scan needs them).
    pub fn release_idle(&self, device: &str) {
        let mut st = self.0.st.lock().unwrap();
        while Self::drop_idle(&mut st, device, Purpose::Preview) {}
        drop(st);
        self.0.changed.notify_waiters();
    }

    /// Free whatever `holder` holds; true when it held something.
    pub fn release_holder(&self, holder: &str) -> bool {
        let mut st = self.0.st.lock().unwrap();
        let before = st.leases.len();
        st.leases.retain(|h| h.info.holder != holder);
        let released = st.leases.len() != before;
        drop(st);
        self.0.changed.notify_waiters();
        released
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
        let victims: Vec<LeaseInfo> = {
            let mut st = self.0.st.lock().unwrap();
            self.reap(&mut st);
            let groups = Self::tuners(&st, device);
            let rank = |g: &Group| {
                let top = g.iter().map(|h| h.info.purpose).max()?;
                match top {
                    Purpose::Background | Purpose::Warm => Some(0),
                    Purpose::Preview => Some(1),
                    Purpose::Live => g
                        .iter()
                        .all(|h| h.last_active.elapsed() >= IDLE_AFTER)
                        .then_some(2),
                    Purpose::Record => None,
                }
            };
            let victims: Vec<LeaseInfo> = groups
                .iter()
                .filter_map(|g| Some((rank(g)?, g[0].info.since_ms, g[0].info.id, g)))
                .min_by_key(|(rank, since, id, _)| (*rank, *since, *id))
                .map(|(_, _, _, g)| g.iter().map(|h| Self::snapshot(h)).collect())?;
            st.leases
                .retain(|h| !victims.iter().any(|v| v.id == h.info.id));
            Self::close_unheld(&mut st, device);
            victims
        };
        self.0.changed.notify_waiters();
        for victim in &victims {
            tracing::info!(
                device,
                holder = victim.holder,
                channel = victim.channel,
                "tuner pre-empted for a recording"
            );
            if let Some(evict) = self.0.evictor.read().unwrap().as_ref() {
                evict(victim);
            }
        }
        victims
            .into_iter()
            .max_by_key(|v| (v.purpose, std::cmp::Reverse(v.id)))
    }

    #[cfg(test)]
    pub(crate) fn backdate(&self, holder: &str, by: Duration) {
        let mut st = self.0.st.lock().unwrap();
        if let Some(h) = st.leases.iter_mut().find(|h| h.info.holder == holder) {
            h.last_active = h.last_active.checked_sub(by).unwrap_or(h.last_active);
        }
    }
}
