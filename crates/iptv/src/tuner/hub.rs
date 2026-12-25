//! One upstream per tuner channel. A [`Hub`] holds the only HTTP connection
//! this service opens for a (device, channel), keeps the last seconds of raw
//! TS in memory, and serves any number of [`Reader`]s from that ring.
//!
//! # Lifetime
//!
//! A hub lives exactly as long as somebody holds a shared lease on its channel
//! (`pool::TunerPool::join`): a viewer's session, a recording, or the warmer.
//! [`Hubs::open`] returns the running hub or starts it. When the last lease
//! goes the hub lingers for [`GRACE`] (a new viewer or the warmer usually takes
//! over within it), or closes at once when its tuner is needed.
//!
//! # Losing the device
//!
//! The hub redials for as long as it is held, with a short backoff. Readers
//! are not told by an error but by data: a [`Event::Gap`] stands where bytes
//! are missing. A refusal that will not go away by itself (all tuners in use
//! by another app, protected, unknown channel) is in [`Hub::refusal`].
//!
//! # Whole frequencies
//!
//! With [`super::carrier`] a hub can be fed from a connection it shares with
//! other hubs instead of one of its own. Nothing else about it differs.
//!
//! # Readers
//!
//! Readers never hold the upstream back: the hub writes to the ring and moves
//! on. A reader that falls out of the ring gets a `Gap` with
//! [`GapReason::Overrun`] and continues at a random access point, or, when it
//! is a recording, at the oldest byte still there. The ring keeps more than
//! usual for a recording that lags, up to a hard limit.
//!
//! # For the recorder
//!
//! ```ignore
//! let ch = tuners.candidates(&db, stream_id).await?.remove(0);
//! // One call: the tuner lease (Purpose::Record) and the reader. The lease
//! // is freed when `rec` is dropped. Joins a hub a viewer already has open.
//! let mut rec = tuners.record(&ch, &format!("record:{id}"), Join::Within(pre_roll))?;
//! while let Some(ev) = rec.next().await {
//!     match ev {
//!         Event::Data(d) => file.write_all(&d.bytes).await?,      // d.wall: arrival time
//!         Event::Gap(g) => journal.gap(g.reason, g.from, g.to, g.lost_bytes),
//!         Event::Format(_) => {}
//!     }
//! }
//! ```

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use axum::body::Bytes;
use serde::Serialize;
use tokio::sync::watch;
use tokio::time::Instant;

use super::TunerChannel;
use super::carrier::{self, Bad, Carrier, Plan};
use super::device::{DeviceClient, StreamRefusal, stream_refusal};
use super::pool::{Lease, Purpose, TunerPool, Unit};
use super::sync::Mutex;
use super::ts::{Indexer, Key, PACKET, StreamInfo};

/// How long a hub nobody holds stays open for whoever comes next.
const GRACE: Duration = Duration::from_millis(400);
/// A device that accepted the request but sends nothing: first try, and later
/// ones. A tuner can need some seconds to lock.
const LOCK_TIMEOUT: Duration = Duration::from_secs(6);
const LOCK_TIMEOUT_MAX: Duration = Duration::from_secs(15);
/// Silence on an open stream before it is redialed.
const SILENCE: Duration = Duration::from_secs(3);
const BACKOFF_MAX: Duration = Duration::from_secs(2);
/// The device answers 805 for a moment after a socket closed on its side.
const BUSY_SETTLE: Duration = Duration::from_secs(2);
/// The first try again, and the longest pause between later ones: usually it
/// has caught up within milliseconds, and somebody is waiting.
const BUSY_RETRY: Duration = Duration::from_millis(8);
const BUSY_RETRY_MAX: Duration = Duration::from_millis(60);
/// Wait this long for the socket this hub replaces to close.
const SLOT_WAIT: Duration = Duration::from_millis(500);

/// A viewer that fell out of the ring continues at most this far back.
const SKIP_TO: Duration = Duration::from_secs(2);

/// How much the ring keeps.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub keep: Duration,
    pub max_bytes: usize,
    /// While a recording lags. Past this it loses data, and is told.
    pub max_bytes_recording: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            keep: Duration::from_secs(10),
            max_bytes: 32 << 20,
            max_bytes_recording: 96 << 20,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GapReason {
    /// The connection to the device was lost and made again.
    Upstream,
    /// The reader was too slow and the ring moved past it.
    Overrun,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Gap {
    pub reason: GapReason,
    /// Arrival time of the last byte before and the first byte after.
    pub from: SystemTime,
    pub to: SystemTime,
    /// Bytes that were received and not delivered. 0 for `Upstream`: what the
    /// device sent meanwhile is unknown.
    pub lost_bytes: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Data {
    /// Whole TS packets, exactly as received.
    pub bytes: Bytes,
    pub at: Instant,
    /// Arrival time.
    pub wall: SystemTime,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    Data(Data),
    Gap(Gap),
    /// The stream is (now) this: sent before the first data, and again when
    /// the picture format or the sound layout changes at the random access
    /// point `.offset`. A change can be reported a few packets late.
    Format(Key),
}

/// Where a new reader starts.
#[derive(Clone, Copy, Debug)]
pub enum Join {
    /// The newest random access point.
    Latest,
    /// The oldest one that is at most this old, else (long picture groups) the
    /// newest there is.
    Within(Duration),
    /// The first one at or after this offset.
    From(u64),
    /// The oldest byte in the ring, start of a picture or not; never waits.
    Oldest,
}

struct Chunk {
    off: u64,
    data: Data,
}

struct Mark {
    key: Key,
    at: Instant,
}

struct GapMark {
    off: u64,
    seq: u64,
    gap: Gap,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    /// Connecting, or waiting for the first byte.
    Tuning,
    Live,
    /// It was live; the device is being redialed.
    Reconnecting,
    Closed,
}

struct State {
    ring: VecDeque<Chunk>,
    keys: VecDeque<Mark>,
    gaps: VecDeque<GapMark>,
    gap_seq: u64,
    tail: u64,
    head: u64,
    preamble: Bytes,
    pids: (Option<u16>, Option<u16>),
    indexer: Indexer,
    /// Set while the next bytes follow a lost connection.
    lost_since: Option<SystemTime>,
    last_byte: Option<Data>,
    info: Option<StreamInfo>,
    phase: Phase,
    refusal: Option<StreamRefusal>,
    reconnects: u64,
    lock_ms: Option<u64>,
    first_data_ms: Option<u64>,
    /// Reader id -> (position, is a recording).
    readers: BTreeMap<u64, (u64, bool)>,
}

pub struct Hub {
    pub channel: TunerChannel,
    limits: Limits,
    st: Mutex<State>,
    /// The connection it is fed from.
    unit: Mutex<Unit>,
    /// Bumped whenever a reader may have something to do.
    tick: watch::Sender<u64>,
    ids: AtomicU64,
    opened: Instant,
}

/// For the tuner status page.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HubStatus {
    pub channel: i64,
    pub guide_number: String,
    pub phase: Phase,
    pub purpose: Option<super::pool::Purpose>,
    pub readers: usize,
    pub buffered_ms: u64,
    pub buffered_bytes: usize,
    /// Tune to first byte, for the last connection.
    pub lock_ms: Option<u64>,
    pub reconnects: u64,
    pub continuity_errors: u64,
    /// Hz, when it is fed from a connection to the whole frequency.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub whole_frequency: Option<i64>,
}

impl Hub {
    pub(crate) fn new(channel: TunerChannel, limits: Limits) -> Arc<Hub> {
        Arc::new(Hub {
            unit: Mutex::new(Unit::Channel(channel.stream_id)),
            channel,
            limits,
            st: Mutex::new(State {
                ring: VecDeque::new(),
                keys: VecDeque::new(),
                gaps: VecDeque::new(),
                gap_seq: 0,
                tail: 0,
                head: 0,
                preamble: Bytes::new(),
                pids: (None, None),
                indexer: Indexer::default(),
                lost_since: None,
                last_byte: None,
                info: None,
                phase: Phase::Tuning,
                refusal: None,
                reconnects: 0,
                lock_ms: None,
                first_data_ms: None,
                readers: BTreeMap::new(),
            }),
            tick: watch::Sender::new(0),
            ids: AtomicU64::new(1),
            opened: Instant::now(),
        })
    }

    fn wake(&self) {
        self.tick.send_modify(|n| *n += 1);
    }

    /// Bytes from the device.
    pub(crate) fn push(&self, data: &[u8]) {
        let (at, wall) = (Instant::now(), SystemTime::now());
        let mut guard = self.st.lock().unwrap();
        let st = &mut *guard;
        // These bytes come off the air. Whatever a parser makes of them, the
        // channel goes on for everybody who has it.
        let parsed = catch_unwind(AssertUnwindSafe(|| st.indexer.push(data)));
        let Ok((bytes, keys)) = parsed else {
            tracing::error!(
                channel = self.channel.stream_id,
                "a piece of the broadcast could not be read; going on after it"
            );
            st.indexer = Indexer::starting_at(st.head);
            let before = st.last_byte.as_ref().map_or(wall, |d| d.wall);
            st.lost_since.get_or_insert(before);
            return;
        };
        if !bytes.is_empty() {
            if let Some(from) = st.lost_since.take() {
                st.gap_seq += 1;
                st.gaps.push_back(GapMark {
                    off: st.head,
                    seq: st.gap_seq,
                    gap: Gap {
                        reason: GapReason::Upstream,
                        from,
                        to: wall,
                        lost_bytes: 0,
                    },
                });
            }
            let data = Data {
                bytes: Bytes::from(bytes),
                at,
                wall,
            };
            let off = st.head;
            st.head += data.bytes.len() as u64;
            st.last_byte = Some(Data {
                bytes: Bytes::new(),
                ..data
            });
            st.ring.push_back(Chunk { off, data });
            st.phase = Phase::Live;
            st.refusal = None;
            st.first_data_ms
                .get_or_insert_with(|| self.opened.elapsed().as_millis() as u64);
        }
        if st.preamble.is_empty() || !keys.is_empty() {
            let p = st.indexer.preamble();
            if st.preamble != p {
                st.preamble = p.into();
            }
            st.pids = (st.indexer.audio_pid(), st.indexer.video_pid());
        }
        for key in keys {
            st.info = Some(key.info);
            // Its age is that of its first packet, which may be a chunk ago.
            let at = st.chunk_at(key.offset).map_or(at, |i| st.ring[i].data.at);
            st.keys.push_back(Mark { key, at });
        }
        st.trim(&self.limits, at);
        drop(guard);
        self.wake();
    }

    pub(crate) fn lost(&self) {
        let mut st = self.st.lock().unwrap();
        st.indexer.reconnect();
        if let Some(last) = &st.last_byte {
            let wall = last.wall;
            st.lost_since.get_or_insert(wall);
            st.phase = Phase::Reconnecting;
        }
    }

    fn close(&self) {
        self.st.lock().unwrap().phase = Phase::Closed;
        self.wake();
    }

    fn refuse(&self, r: Option<StreamRefusal>) {
        self.st.lock().unwrap().refusal = r;
        self.wake();
    }

    /// Something happened (data, a refusal, the end), or `max` passed.
    pub async fn stirred(&self, max: Duration) {
        let mut rx = self.tick.subscribe();
        let _ = tokio::time::timeout(max, rx.changed()).await;
    }

    /// Why the device does not give this channel, while it does not.
    pub fn refusal(&self) -> Option<StreamRefusal> {
        self.st.lock().unwrap().refusal
    }

    pub fn is_closed(&self) -> bool {
        self.phase() == Phase::Closed
    }

    pub fn phase(&self) -> Phase {
        self.st.lock().unwrap().phase
    }

    /// When the last byte came in.
    pub fn last_data(&self) -> Option<Instant> {
        self.st.lock().unwrap().last_byte.as_ref().map(|d| d.at)
    }

    /// PIDs of the programme's sound and picture, once its tables were seen.
    pub fn pids(&self) -> (Option<u16>, Option<u16>) {
        self.st.lock().unwrap().pids
    }

    pub fn status(&self) -> HubStatus {
        let st = self.st.lock().unwrap();
        HubStatus {
            channel: self.channel.stream_id,
            guide_number: self.channel.guide_number.clone(),
            phase: st.phase,
            purpose: None,
            readers: st.readers.len(),
            buffered_ms: match (st.ring.front(), st.ring.back()) {
                (Some(a), Some(b)) => (b.data.at - a.data.at).as_millis() as u64,
                _ => 0,
            },
            buffered_bytes: (st.head - st.tail) as usize,
            lock_ms: st.lock_ms,
            reconnects: st.reconnects,
            continuity_errors: st.indexer.counters.cc_errors,
            whole_frequency: match *self.unit.lock().unwrap() {
                Unit::Carrier(f) => Some(f),
                Unit::Channel(_) => None,
            },
        }
    }

    /// The stream's format, once a random access point was seen. The channel
    /// layout is 0 until the first AC-3 frame.
    pub fn info(&self) -> Option<StreamInfo> {
        let st = self.st.lock().unwrap();
        st.info.map(|i| StreamInfo {
            audio: st.indexer.audio_info(),
            ..i
        })
    }

    /// The first random access point at or after `off`.
    pub fn key_from(&self, off: u64) -> Option<Key> {
        let st = self.st.lock().unwrap();
        st.keys.iter().map(|k| k.key).find(|k| k.offset >= off)
    }

    pub fn reader(self: &Arc<Self>, join: Join, record: bool) -> Reader {
        let id = self.ids.fetch_add(1, Ordering::SeqCst);
        Reader {
            hub: self.clone(),
            id,
            join,
            record,
            pos: None,
            gap_seq: 0,
            format: None,
            last: None,
            preamble: false,
            limit: None,
            pending: VecDeque::new(),
            rx: self.tick.subscribe(),
            lease: None,
        }
    }
}

impl State {
    /// Index of the chunk holding `off`.
    fn chunk_at(&self, off: u64) -> Option<usize> {
        if off < self.tail || off >= self.head {
            return None;
        }
        Some(self.ring.partition_point(|c| c.off <= off) - 1)
    }

    /// The tables to put in front of what a reader gets from `pos` (in chunk
    /// `i`) on. They are the newest ones, and the reader may be behind them:
    /// they are numbered to lead up to the next of their PID it will get, or
    /// it would see a lost packet where there is none.
    fn tables_before(&self, i: usize, pos: u64) -> Bytes {
        let mut out = self.preamble.to_vec();
        let pid = |p: &[u8]| (p[1] as u16 & 0x1F) << 8 | p[2] as u16;
        let skip = (pos - self.ring[i].off) as usize;
        let mut ahead = self
            .ring
            .range(i..)
            .flat_map(|c| c.data.bytes.chunks_exact(PACKET))
            .skip(skip / PACKET)
            // Only what the continuity count goes by, as in the indexer.
            .filter(|p| p[1] & 0x80 == 0 && p[3] & 0xD0 == 0x10);
        let mut next: BTreeMap<u16, u8> = BTreeMap::new();
        let mut wanted: BTreeSet<u16> = out.chunks_exact(PACKET).map(pid).collect();
        while !wanted.is_empty()
            && let Some(p) = ahead.next()
        {
            if wanted.remove(&pid(p)) {
                next.insert(pid(p), p[3] & 0x0F);
            }
        }
        // None to come yet: the newest are the last ones, numbered right.
        for p in out.chunks_exact_mut(PACKET).rev() {
            if let Some(cc) = next.get_mut(&pid(p)) {
                *cc = cc.wrapping_sub(1) & 0x0F;
                p[3] = p[3] & 0xF0 | *cc;
            }
        }
        out.into()
    }

    fn trim(&mut self, l: &Limits, now: Instant) {
        let recording_at = self
            .readers
            .values()
            .filter(|(_, record)| *record)
            .map(|(pos, _)| *pos)
            .min();
        while let Some(c) = self.ring.front() {
            let size = (self.head - self.tail) as usize;
            let end = c.off + c.data.bytes.len() as u64;
            if end == self.head {
                break;
            }
            let over = size > l.max_bytes || now.duration_since(c.data.at) > l.keep;
            let wanted = recording_at.is_some_and(|p| p < end);
            if !(over && (!wanted || size > l.max_bytes_recording)) {
                break;
            }
            self.tail = end;
            self.ring.pop_front();
        }
        while self.keys.front().is_some_and(|k| k.key.offset < self.tail) {
            self.keys.pop_front();
        }
        while self.gaps.front().is_some_and(|g| g.off < self.tail) {
            self.gaps.pop_front();
        }
    }

    /// Where `join` lands now; None until there is such a place.
    fn find(&self, join: Join, now: Instant) -> Option<u64> {
        // Across a gap there is nothing to decode towards: start after it.
        let from = self.gaps.back().map_or(self.tail, |g| g.off);
        let keys = || self.keys.iter().filter(|k| k.key.offset >= from);
        match join {
            Join::Oldest => (self.head > self.tail).then_some(self.tail),
            Join::Latest => keys().next_back().map(|k| k.key.offset),
            Join::From(o) => self.keys.iter().map(|k| k.key.offset).find(|k| *k >= o),
            Join::Within(d) => keys()
                .find(|k| now.duration_since(k.at) <= d)
                .or_else(|| keys().next_back())
                .map(|k| k.key.offset),
        }
    }
}

/// One consumer of a hub. Dropping it (and its lease, if it holds one) is all
/// it takes to leave.
pub struct Reader {
    hub: Arc<Hub>,
    id: u64,
    join: Join,
    record: bool,
    pos: Option<u64>,
    /// The last upstream gap this reader was told of (or started after).
    gap_seq: u64,
    format: Option<StreamInfo>,
    /// Arrival time of the last byte delivered.
    last: Option<SystemTime>,
    preamble: bool,
    /// Nothing from here on is delivered.
    limit: Option<u64>,
    pending: VecDeque<Event>,
    rx: watch::Receiver<u64>,
    lease: Option<Lease>,
}

impl Reader {
    pub fn hub(&self) -> &Arc<Hub> {
        &self.hub
    }

    /// There is a random access point after what was delivered.
    pub fn newer_start(&self) -> bool {
        let st = self.hub.st.lock().unwrap();
        let newest = st.keys.back().map(|k| k.key.offset);
        self.pos.is_some_and(|p| newest.is_some_and(|n| n > p))
    }

    /// It has found its place in the stream.
    pub fn started(&self) -> bool {
        self.pos.is_some()
    }

    /// The offset of the next byte to deliver, once it has started.
    pub fn position(&self) -> Option<u64> {
        self.pos
    }

    /// Deliver nothing from `offset` on, until told to continue elsewhere.
    pub fn stop_at(&mut self, offset: u64) {
        self.limit = Some(offset);
    }

    /// Tie a tuner lease to this reader's life.
    pub(crate) fn holding(mut self, lease: Lease) -> Self {
        self.lease = Some(lease);
        self
    }

    pub fn lease(&self) -> Option<&Lease> {
        self.lease.as_ref()
    }

    /// How far behind the newest byte the next one is.
    pub fn lag(&self) -> Duration {
        let st = self.hub.st.lock().unwrap();
        let now = self
            .pos
            .and_then(|p| st.chunk_at(p.max(st.tail)))
            .map(|i| st.ring[i].data.at);
        match (now, st.ring.back()) {
            (Some(a), Some(b)) => b.data.at.duration_since(a),
            _ => Duration::ZERO,
        }
    }

    /// Continue at `offset` (a `Format` event's), when it is still there, with
    /// the tables a fresh decoder needs in front.
    pub fn seek(&mut self, offset: u64) {
        self.pos = Some(offset);
        self.limit = None;
        self.preamble = false;
        self.format = None;
        self.pending.clear();
    }

    /// Continue at the next random access point after what was delivered.
    pub fn next_start(&mut self) {
        let from = self.pos.unwrap_or(0);
        self.rejoin(Join::From(from));
    }

    /// Start over as if newly joined.
    pub fn rejoin(&mut self, join: Join) {
        self.join = join;
        self.pos = None;
        self.limit = None;
        self.preamble = false;
        self.format = None;
        self.pending.clear();
    }

    /// The next event, waiting for one. None once the hub closed (its last
    /// lease went, which a reader that holds a lease never sees).
    pub async fn next(&mut self) -> Option<Event> {
        loop {
            self.rx.borrow_and_update();
            if let Some(ev) = self.step() {
                return Some(ev);
            }
            if self.hub.is_closed() || self.rx.changed().await.is_err() {
                return None;
            }
        }
    }

    /// Find the place in the stream and describe it, before any data is taken.
    pub async fn start(&mut self) -> Option<Key> {
        while let Some(ev) = self.next().await {
            if let Event::Format(key) = ev {
                return Some(key);
            }
        }
        None
    }

    /// The next event if there is one already.
    pub fn ready(&mut self) -> Option<Event> {
        self.step()
    }

    fn step(&mut self) -> Option<Event> {
        if let Some(ev) = self.pending.pop_front() {
            return Some(ev);
        }
        let hub = self.hub.clone();
        let mut guard = hub.st.lock().unwrap();
        let st = &mut *guard;
        let pos = match self.pos {
            Some(p) if p >= st.tail => p,
            Some(p) => {
                // The ring moved on without this reader.
                let to = if self.record {
                    st.tail
                } else {
                    // Waits when the ring has no start at all.
                    st.find(Join::Within(SKIP_TO), Instant::now())?
                };
                let wall = st.chunk_at(to).map(|i| st.ring[i].data.wall)?;
                self.pos = Some(to);
                st.readers.insert(self.id, (to, self.record));
                return Some(Event::Gap(Gap {
                    reason: GapReason::Overrun,
                    from: self.last.unwrap_or(wall),
                    to: wall,
                    lost_bytes: to - p,
                }));
            }
            None => {
                let to = st.find(self.join, Instant::now())?;
                self.pos = Some(to);
                self.gap_seq = st
                    .gaps
                    .iter()
                    .rev()
                    .find(|g| g.off <= to)
                    .map_or(self.gap_seq, |g| g.seq);
                st.readers.insert(self.id, (to, self.record));
                to
            }
        };
        if self.limit.is_some_and(|l| pos >= l) {
            return None;
        }
        // An upstream gap right here.
        if let Some(g) = st
            .gaps
            .iter()
            .find(|g| g.seq > self.gap_seq && g.off <= pos)
        {
            // A viewer continues at the next picture that stands by itself.
            if !self.record {
                let next = st.keys.iter().map(|k| k.key.offset).find(|o| *o >= g.off)?;
                self.pos = Some(next);
            }
            self.gap_seq = g.seq;
            return Some(Event::Gap(g.gap.clone()));
        }
        let here = st.keys.iter().rev().find(|k| k.key.offset <= pos);
        if let Some(k) = here
            && self.format != Some(k.key.info)
        {
            self.format = Some(k.key.info);
            return Some(Event::Format(k.key));
        }
        if !self.preamble && !st.preamble.is_empty() {
            self.preamble = true;
            let i = st.chunk_at(pos)?;
            return Some(Event::Data(Data {
                bytes: st.tables_before(i, pos),
                ..st.ring[i].data
            }));
        }
        let i = st.chunk_at(pos)?;
        let c = &st.ring[i];
        // Stop where the reader has to be told something first.
        let mut end = c.off + c.data.bytes.len() as u64;
        if let Some(g) = st.gaps.iter().find(|g| g.off > pos) {
            end = end.min(g.off);
        }
        if let Some(k) = st
            .keys
            .iter()
            .find(|k| k.key.offset > pos && Some(k.key.info) != self.format)
        {
            end = end.min(k.key.offset);
        }
        end = end.min(self.limit.unwrap_or(end));
        let bytes = c
            .data
            .bytes
            .slice((pos - c.off) as usize..(end - c.off) as usize);
        self.last = Some(c.data.wall);
        let ev = Event::Data(Data { bytes, ..c.data });
        self.pos = Some(end);
        st.readers.insert(self.id, (end, self.record));
        Some(ev)
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        self.hub.st.lock().unwrap().readers.remove(&self.id);
    }
}

// ---- the upstream ------------------------------------------------------------------

type Id = (String, i64);

struct Registry {
    hubs: Mutex<HashMap<Id, Arc<Hub>>>,
    pool: TunerPool,
    client: DeviceClient,
    limits: Limits,
    /// Where each channel is now: a device can get a new address while a hub
    /// is open on it.
    addresses: Mutex<HashMap<Id, String>>,
    /// A device does not answer where it was.
    unreachable: tokio::sync::Notify,
    /// Open whole-frequency connections, and what is known for making them.
    carriers: Mutex<HashMap<(String, i64), Arc<Carrier>>>,
    plans: Mutex<HashMap<String, Plan>>,
    on_bad: std::sync::OnceLock<OnBad>,
}

type OnBad = Box<dyn Fn(&str, i64, Bad) + Send + Sync>;

/// Every open hub of this process. Cheap to clone.
#[derive(Clone)]
pub struct Hubs(Arc<Registry>);

impl Hubs {
    pub fn new(pool: TunerPool, client: DeviceClient, limits: Limits) -> Self {
        Hubs(Arc::new(Registry {
            hubs: Mutex::default(),
            pool,
            client,
            limits,
            addresses: Mutex::default(),
            unreachable: tokio::sync::Notify::new(),
            carriers: Mutex::default(),
            plans: Mutex::default(),
            on_bad: std::sync::OnceLock::new(),
        }))
    }

    /// Where the channels are, for hubs that dial again from now on.
    pub fn set_addresses(&self, all: HashMap<Id, String>) {
        *self.0.addresses.lock().unwrap() = all;
    }

    /// Resolves when a device in use could not be reached: it may have a new
    /// address.
    pub async fn unreachable(&self) {
        self.0.unreachable.notified().await;
    }

    /// What may be tuned whole, on every device.
    pub fn set_plans(&self, plans: HashMap<String, Plan>) {
        *self.0.plans.lock().unwrap() = plans;
    }

    /// Told when a frequency in use turned out not to be fit for it.
    pub fn on_bad(&self, f: impl Fn(&str, i64, Bad) + Send + Sync + 'static) {
        let _ = self.0.on_bad.set(Box::new(f));
    }

    /// The running hub of `ch`, started now when there is none. The caller (or
    /// the session it works for) must hold a shared lease on the channel.
    /// `ch.url` must come from the resolver, which checks it is the device's.
    pub fn open(&self, ch: &TunerChannel) -> Arc<Hub> {
        let id = (ch.device_id.clone(), ch.stream_id);
        let mut hubs = self.0.hubs.lock().unwrap();
        if let Some(h) = hubs.get(&id)
            && !h.is_closed()
        {
            return h.clone();
        }
        let hub = Hub::new(ch.clone(), self.0.limits);
        hubs.insert(id, hub.clone());
        tokio::spawn(run(self.0.clone(), hub.clone()));
        hub
    }

    pub fn get(&self, device: &str, channel: i64) -> Option<Arc<Hub>> {
        self.0
            .hubs
            .lock()
            .unwrap()
            .get(&(device.to_string(), channel))
            .cloned()
    }

    pub fn status(&self, device: &str) -> Vec<HubStatus> {
        let hubs: Vec<Arc<Hub>> = self
            .0
            .hubs
            .lock()
            .unwrap()
            .iter()
            .filter(|((d, _), _)| d == device)
            .map(|(_, h)| h.clone())
            .collect();
        let mut out: Vec<HubStatus> = hubs
            .iter()
            .map(|h| HubStatus {
                purpose: self.0.pool.purpose_of(device, h.channel.stream_id),
                ..h.status()
            })
            .collect();
        out.sort_by_key(|s| s.channel);
        out
    }
}

/// Resolves when nobody wants this hub any more.
async fn unwanted(reg: &Registry, hub: &Hub) {
    let (dev, ch) = (&hub.channel.device_id, hub.channel.stream_id);
    let mut since: Option<Instant> = None;
    loop {
        // Registered before the checks, so a change in between is not missed.
        let changed = reg.pool.changed();
        tokio::pin!(changed);
        changed.as_mut().enable();
        let unit = *hub.unit.lock().unwrap();
        if reg.pool.must_close(dev, unit) {
            return;
        }
        // A session that merely timed out is only noticed by looking.
        let mut nap = Duration::from_secs(1);
        if reg.pool.is_held(dev, ch) {
            since = None;
        } else {
            let idle = since.get_or_insert_with(Instant::now).elapsed();
            if idle >= GRACE {
                return;
            }
            nap = GRACE - idle;
        }
        let _ = tokio::time::timeout(nap, changed).await;
    }
}

/// Takes the hub out of service when its task ends in a panic, so that its
/// tuner is free and the next viewer gets a new hub.
struct Unwound {
    reg: Arc<Registry>,
    hub: Arc<Hub>,
    done: bool,
}

impl Drop for Unwound {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        let ch = &self.hub.channel;
        let id = (ch.device_id.clone(), ch.stream_id);
        let unit = *self.hub.unit.lock().unwrap();
        if matches!(unit, Unit::Channel(_)) {
            self.reg.pool.socket_closed(&id.0, unit);
        }
        let mut hubs = self.reg.hubs.lock().unwrap();
        if hubs.get(&id).is_some_and(|h| Arc::ptr_eq(h, &self.hub)) {
            hubs.remove(&id);
        }
        self.hub.close();
    }
}

async fn run(reg: Arc<Registry>, hub: Arc<Hub>) {
    let id = (hub.channel.device_id.clone(), hub.channel.stream_id);
    let mut unwound = Unwound {
        reg: reg.clone(),
        hub: hub.clone(),
        done: false,
    };
    loop {
        tokio::select! {
            biased;
            () = unwanted(&reg, &hub) => {}
            () = fed(&reg, &hub) => {}
        }
        // Dropping `fed` closed the socket. Gone for good only if nobody
        // leased the channel in this very moment.
        let unit = *hub.unit.lock().unwrap();
        if matches!(unit, Unit::Channel(_)) {
            reg.pool.socket_closed(&id.0, unit);
        }
        let mut hubs = reg.hubs.lock().unwrap();
        if reg.pool.is_held(&id.0, id.1) {
            drop(hubs);
            hub.lost();
            continue;
        }
        if hubs.get(&id).is_some_and(|h| Arc::ptr_eq(h, &hub)) {
            hubs.remove(&id);
        }
        hub.close();
        unwound.done = true;
        return;
    }
}

/// Keep the hub supplied, from its own connection or one it shares. Never
/// returns by itself.
async fn fed(reg: &Arc<Registry>, hub: &Arc<Hub>) {
    let (dev, ch) = (&hub.channel.device_id, hub.channel.stream_id);
    loop {
        let unit = reg.pool.unit_of(dev, ch);
        let shared = match unit {
            Unit::Carrier(f) => carrier_of(reg, hub, f),
            Unit::Channel(_) => None,
        };
        let Some(attached) = shared else {
            *hub.unit.lock().unwrap() = Unit::Channel(ch);
            upstream(reg, &**hub).await;
            continue;
        };
        *hub.unit.lock().unwrap() = unit;
        let mut over = attached.carrier().over.subscribe();
        let _ = over.wait_for(Option::is_some).await;
        drop(attached);
        hub.lost();
        // There may be fewer tuners than channels now: recordings first.
        if reg.pool.purpose_of(dev, ch) != Some(Purpose::Record) {
            tokio::time::sleep(SLOT_WAIT / 2).await;
        }
    }
}

/// Join the open connection to `frequency`, or open it. None when that is not
/// (or no longer) known to work for this channel.
fn carrier_of(reg: &Arc<Registry>, hub: &Arc<Hub>, frequency: i64) -> Option<carrier::Attached> {
    let dev = &hub.channel.device_id;
    let plan = reg.plans.lock().unwrap().get(dev).cloned();
    let programme = plan
        .as_ref()
        .and_then(|p| p.channels.get(&hub.channel.stream_id))
        .filter(|(f, _)| *f == frequency)
        .map(|(_, p)| *p);
    let (Some(plan), Some(programme)) = (plan, programme) else {
        reg.pool.split(dev, frequency);
        return None;
    };
    let id = (dev.clone(), frequency);
    let mut open = reg.carriers.lock().unwrap();
    if let Some(c) = open.get(&id) {
        return Some(c.attach(programme, hub));
    }
    let url = carrier::url(&plan.authority, frequency);
    let c = Carrier::new(dev, frequency, url, plan.protected);
    let attached = c.attach(programme, hub);
    open.insert(id, c.clone());
    tokio::spawn(run_carrier(reg.clone(), c));
    Some(attached)
}

/// Lives as long as a hub is attached, or until the frequency proves unfit.
async fn run_carrier(reg: Arc<Registry>, c: Arc<Carrier>) {
    let unit = Unit::Carrier(c.frequency);
    let mut changed = c.changed.subscribe();
    let bad = loop {
        let empty = async {
            while !c.is_empty() {
                if changed.changed().await.is_err() {
                    return;
                }
            }
        };
        let bad = tokio::select! {
            biased;
            () = empty => None,
            bad = upstream(&reg, &*c) => Some(bad),
        };
        let mut open = reg.carriers.lock().unwrap();
        if bad.is_none() && !c.is_empty() {
            drop(open);
            c.lost();
            continue;
        }
        open.remove(&(c.device.clone(), c.frequency));
        break bad;
    };
    reg.pool.socket_closed(&c.device, unit);
    let Some(bad) = bad else { return };
    tracing::warn!(
        device = c.device,
        frequency = c.frequency,
        why = bad.as_str(),
        "this frequency is no longer tuned whole"
    );
    if let Some(p) = reg.plans.lock().unwrap().get_mut(&c.device) {
        p.channels.retain(|_, (f, _)| *f != c.frequency);
    }
    reg.pool.split(&c.device, c.frequency);
    if let Some(tell) = reg.on_bad.get() {
        tell(&c.device, c.frequency, bad);
    }
    c.over.send_replace(Some(bad));
}

/// Where the bytes of one connection go.
trait Sink: Sync {
    fn device(&self) -> &str;
    fn unit(&self) -> Unit;
    /// Where it is now: asked before every dial.
    fn url(&self, reg: &Registry) -> String;
    /// `Some`: do not ask again.
    fn refuse(&self, why: StreamRefusal) -> Option<Bad>;
    fn locked(&self, after: Duration);
    /// `Some`: this is not a stream to go on with.
    fn push(&self, data: &[u8]) -> Option<Bad>;
    fn lost(&self);
}

impl Sink for Hub {
    fn device(&self) -> &str {
        &self.channel.device_id
    }
    fn unit(&self) -> Unit {
        Unit::Channel(self.channel.stream_id)
    }
    fn url(&self, reg: &Registry) -> String {
        let id = (self.channel.device_id.clone(), self.channel.stream_id);
        let now = reg.addresses.lock().unwrap().get(&id).cloned();
        now.unwrap_or_else(|| self.channel.url.clone())
    }
    fn refuse(&self, why: StreamRefusal) -> Option<Bad> {
        Hub::refuse(self, Some(why));
        None
    }
    fn locked(&self, after: Duration) {
        self.st.lock().unwrap().lock_ms = Some(after.as_millis() as u64);
    }
    fn push(&self, data: &[u8]) -> Option<Bad> {
        Hub::push(self, data);
        None
    }
    fn lost(&self) {
        Hub::lost(self);
        self.st.lock().unwrap().reconnects += 1;
    }
}

impl Sink for Carrier {
    fn device(&self) -> &str {
        &self.device
    }
    fn unit(&self) -> Unit {
        Unit::Carrier(self.frequency)
    }
    fn url(&self, reg: &Registry) -> String {
        let plans = reg.plans.lock().unwrap();
        match plans.get(&self.device) {
            Some(p) => carrier::url(&p.authority, self.frequency),
            None => self.url.clone(),
        }
    }
    fn refuse(&self, why: StreamRefusal) -> Option<Bad> {
        // Another app has the tuners: that says nothing about the frequency.
        if why == StreamRefusal::AllTunersInUse {
            for h in self.hubs() {
                Hub::refuse(&h, Some(why));
            }
            return None;
        }
        Some(match why {
            StreamRefusal::Protected => Bad::Protected,
            _ => Bad::Refused,
        })
    }
    fn locked(&self, after: Duration) {
        for h in self.hubs() {
            Sink::locked(&*h, after);
        }
    }
    fn push(&self, data: &[u8]) -> Option<Bad> {
        Carrier::push(self, data)
    }
    fn lost(&self) {
        Carrier::lost(self);
        for h in self.hubs() {
            h.st.lock().unwrap().reconnects += 1;
        }
    }
}

/// Dial, read, redial. Returns only when `to` says it is no use.
async fn upstream(reg: &Registry, to: &impl Sink) -> Bad {
    let (dev, unit) = (to.device(), to.unit());
    let mut backoff = Duration::ZERO;
    let mut lock_limit = LOCK_TIMEOUT;
    let mut busy_since: Option<Instant> = None;
    let mut busy_nap = BUSY_RETRY;
    loop {
        reg.pool.wait_slot(dev, unit, SLOT_WAIT).await;
        let dialed = Instant::now();
        let url = to.url(reg);
        let open = async {
            let res = reg.client.open_stream(&url).await?;
            Ok::<_, emerald_fetch::FetchError>(res)
        };
        let mut res = match tokio::time::timeout(lock_limit, open).await {
            Ok(Ok(res)) if res.status().is_success() => res,
            Ok(Ok(res)) => {
                let why = stream_refusal(
                    res.status().as_u16(),
                    res.headers()
                        .get("x-hdhomerun-error")
                        .and_then(|v| v.to_str().ok()),
                );
                drop(res);
                let settling = why == StreamRefusal::AllTunersInUse
                    && busy_since.get_or_insert(dialed).elapsed() < BUSY_SETTLE
                    && reg.pool.settling(dev);
                if settling {
                    tokio::time::sleep(busy_nap).await;
                    busy_nap = (busy_nap * 2).min(BUSY_RETRY_MAX);
                    continue;
                }
                if let Some(bad) = to.refuse(why) {
                    return bad;
                }
                backoff = next(backoff);
                tokio::time::sleep(backoff).await;
                continue;
            }
            failed => {
                let timed_out = failed.is_err();
                tracing::warn!(?unit, timed_out, "tuner stream did not open; dialing again");
                reg.unreachable.notify_one();
                if timed_out {
                    lock_limit = (lock_limit * 2).min(LOCK_TIMEOUT_MAX);
                } else {
                    backoff = next(backoff);
                    tokio::time::sleep(backoff).await;
                }
                continue;
            }
        };
        busy_since = None;
        busy_nap = BUSY_RETRY;
        let mut got = false;
        let why = loop {
            let limit = if got { SILENCE } else { lock_limit };
            match tokio::time::timeout(limit, res.chunk()).await {
                Ok(Ok(Some(bytes))) => {
                    if !got {
                        got = true;
                        to.locked(dialed.elapsed());
                        lock_limit = LOCK_TIMEOUT;
                    }
                    if let Some(bad) = to.push(&bytes) {
                        return bad;
                    }
                }
                Ok(Ok(None)) => break "the device ended the stream",
                Ok(Err(_)) => break "the connection was lost",
                Err(_) if got => break "no data",
                Err(_) => {
                    lock_limit = (lock_limit * 2).min(LOCK_TIMEOUT_MAX);
                    break "no lock";
                }
            }
        };
        drop(res);
        to.lost();
        tracing::warn!(?unit, "{why}; reconnecting to the tuner");
        backoff = if got { Duration::ZERO } else { next(backoff) };
        tokio::time::sleep(backoff.max(Duration::from_millis(50))).await;
    }
}

fn next(backoff: Duration) -> Duration {
    (backoff * 2).clamp(Duration::from_millis(100), BACKOFF_MAX)
}

#[cfg(test)]
pub(crate) mod tests;
