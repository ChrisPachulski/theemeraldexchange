//! Whole-frequency tuning (IPTV_TUNER_WHOLE, off by default): one connection
//! that delivers everything a broadcaster sends on one frequency, usually
//! several channels, split here into the streams the channels' hubs expect. A
//! second channel of the frequency then costs no tuner and is there at once.
//!
//! The device is asked for `/auto/ch<Hz>`. Whether one delivers the whole
//! frequency, and what is on it, is not documented well enough to rely on, so
//! nothing is assumed: [`Tuners::learn`] finds out with idle tuners, a viewer
//! or a recording only ever uses a frequency that passed, and any of these
//! sends its channels back to `/auto/v`, remembered per frequency
//! ([`Bad`]): the device refuses, it filters the stream to one programme, a
//! channel is not in it, or it has no channel table to tell which is which.
//!
//! # Scrambled programmes
//!
//! Never touched. A frequency is left alone for good as soon as anything on it
//! is protected: a lineup entry with DRM (by its number, or one of the same
//! station), an access-controlled channel in the broadcast's own table, a
//! conditional-access descriptor, or a packet with its scrambling bits set.
//! The connection is closed there and then and nothing of it is kept.
//!
//! Which channel is on which frequency is read from the device's status while
//! it is tuned to the channel, never guessed from the number.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::time::Duration;

use sqlx::SqlitePool;
use tokio::sync::watch;
use tokio::time::Instant;

use super::device::StreamRefusal;
use super::hub::{Event, Hub, Hubs, Join};
use super::pool::{Lease, Purpose, Unit};
use super::sync::Mutex;
use super::ts::{PACKET, Psi, crc32};
use super::{Tuners, store};
use crate::psip::{Channel, Psip, Tables};

const SYNC: u8 = 0x47;
const NULL_PID: u16 = 0x1FFF;
/// PSIP's own PIDs: the base, and the event and text tables below it.
const TABLES_FROM: u16 = 0x1D00;
/// PMTs repeat every 0.4 s, a channel table too.
const DESCRIBED_WITHIN: Duration = Duration::from_millis(2500);

/// Why a frequency is not used whole.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bad {
    /// Something on it is protected. Final.
    Protected,
    /// The device does not serve it.
    Refused,
    /// The device sends one programme only.
    Single,
    /// A channel, or the description of a programme, is not in it.
    Missing,
    /// No channel table.
    NoTable,
}

impl Bad {
    pub fn as_str(self) -> &'static str {
        match self {
            Bad::Protected => "protected",
            Bad::Refused => "refused",
            Bad::Single => "single",
            Bad::Missing => "missing",
            Bad::NoTable => "no_table",
        }
    }
}

/// A lineup's or a channel table's number, "5.1".
pub type Number = (u16, u16);

pub fn number(guide: &str) -> Option<Number> {
    let (a, b) = guide.trim().split_once('.')?;
    Some((a.parse().ok()?, b.parse().ok()?))
}

struct Programme {
    pmt_pid: u16,
    pmt: Psi,
    /// Its streams and its clock; empty until the PMT came.
    pids: HashSet<u16>,
    /// Continuity counter of the table written for it.
    cc: u8,
}

/// Takes a whole transport stream apart by programme.
pub struct Splitter {
    protected: HashSet<Number>,
    carry: Vec<u8>,
    pat: Psi,
    cat: Psi,
    /// Transport stream id and version byte of the last PAT.
    head: [u8; 3],
    programmes: BTreeMap<u16, Programme>,
    psip: Psip,
}

impl Splitter {
    /// `protected`: numbers of the lineup's protected entries.
    pub fn new(protected: HashSet<Number>) -> Self {
        Splitter {
            protected,
            carry: Vec::new(),
            pat: Psi::default(),
            cat: Psi::default(),
            head: [0; 3],
            programmes: BTreeMap::new(),
            psip: Psip::new(Tables::default()),
        }
    }

    /// Every programme was described, and nothing of it is protected.
    pub fn described(&self) -> bool {
        !self.programmes.is_empty() && self.programmes.values().all(|p| !p.pids.is_empty())
    }

    pub fn programmes(&self) -> impl Iterator<Item = u16> {
        self.programmes.keys().copied()
    }

    /// The broadcast's channel table, as far as it came.
    pub fn channels(&self) -> Vec<Channel> {
        self.psip.channels().cloned().collect()
    }

    /// The tables a reader of `programme` needs first.
    pub fn tables(&mut self, programme: u16) -> Vec<u8> {
        let mut out = self.table(programme).unwrap_or_default();
        if let Some(p) = self.programmes.get(&programme) {
            out.extend_from_slice(p.pmt.good());
        }
        out
    }

    /// A PAT with only `programme` in it.
    fn table(&mut self, programme: u16) -> Option<Vec<u8>> {
        let head = self.head;
        let p = self.programmes.get_mut(&programme)?;
        let mut s = vec![0, 0xB0, 13, head[0], head[1], head[2], 0, 0];
        s.extend(programme.to_be_bytes());
        s.extend((p.pmt_pid | 0xE000).to_be_bytes());
        s.extend(crc32(&s).to_be_bytes());
        let mut out = vec![SYNC, 0x40, 0, 0x10 | p.cc, 0];
        p.cc = (p.cc + 1) & 15;
        out.extend(s);
        out.resize(PACKET, 0xFF);
        Some(out)
    }

    /// The stream of each programme in `wanted`. Nothing comes out before all
    /// programmes were described, and then each one's tables first. Once it answered `Err` it is of no more use.
    pub fn push(&mut self, data: &[u8], wanted: &[u16]) -> Result<BTreeMap<u16, Vec<u8>>, Bad> {
        let mut buf = std::mem::take(&mut self.carry);
        buf.extend_from_slice(data);
        let mut out = BTreeMap::new();
        let mut at = 0;
        while at + PACKET <= buf.len() {
            // A 0x47 only counts when the next packet starts with one too.
            if buf[at] != SYNC || buf.get(at + PACKET).is_some_and(|b| *b != SYNC) {
                at += 1;
                continue;
            }
            self.packet(&buf[at..at + PACKET], wanted, &mut out)?;
            at += PACKET;
        }
        buf.drain(..at);
        self.carry = buf;
        self.psip.push(data);
        let protected =
            |c: &Channel| c.access_controlled || self.protected.contains(&(c.major, c.minor));
        if self.psip.channels().any(protected) {
            return Err(Bad::Protected);
        }
        Ok(out)
    }

    fn packet(
        &mut self,
        p: &[u8],
        wanted: &[u16],
        out: &mut BTreeMap<u16, Vec<u8>>,
    ) -> Result<(), Bad> {
        let pid = (p[1] as u16 & 0x1F) << 8 | p[2] as u16;
        // Damaged on the air: neither its PID nor its bits mean anything.
        if pid == NULL_PID || p[1] & 0x80 != 0 {
            return Ok(());
        }
        if p[3] & 0xC0 != 0 {
            return Err(Bad::Protected);
        }
        let pusi = p[1] & 0x40 != 0;
        let body = match p[3] & 0x30 {
            0x10 => &p[4..],
            0x30 => p.get(5 + p[4] as usize..).unwrap_or(&[]),
            _ => &[],
        };
        if pid == 0 {
            if let Some(s) = self.pat.push(p, pusi, body) {
                self.read_pat(&s)?;
                if self.described() {
                    for w in wanted {
                        out.entry(*w)
                            .or_default()
                            .extend(self.table(*w).unwrap_or_default());
                    }
                }
            }
            return Ok(());
        }
        if pid == 1 {
            if let Some(s) = self.cat.push(p, pusi, body)
                && conditional_access(&s[8..s.len() - 4])
            {
                return Err(Bad::Protected);
            }
            return Ok(());
        }
        let described = self.described();
        for prog in self.programmes.values_mut() {
            if prog.pmt_pid == pid
                && let Some(s) = prog.pmt.push(p, pusi, body)
                && s[0] == 2
            {
                prog.pids = streams(&s)?;
            }
        }
        if !described {
            if self.described() {
                // From here on; the packet just read is in its tables.
                for w in wanted {
                    let tables = self.tables(*w);
                    out.entry(*w).or_default().extend(tables);
                }
            }
            return Ok(());
        }
        let shared = pid >= TABLES_FROM
            && !self
                .programmes
                .values()
                .any(|x| x.pmt_pid == pid || x.pids.contains(&pid));
        for w in wanted {
            let Some(prog) = self.programmes.get(w) else {
                continue;
            };
            if shared || prog.pmt_pid == pid || prog.pids.contains(&pid) {
                out.entry(*w).or_default().extend_from_slice(p);
            }
        }
        Ok(())
    }

    fn read_pat(&mut self, s: &[u8]) -> Result<(), Bad> {
        if s[0] != 0 {
            return Ok(());
        }
        self.head = [s[3], s[4], s[5]];
        let mut seen = HashMap::new();
        for e in s[8..s.len() - 4].chunks_exact(4) {
            let n = (e[0] as u16) << 8 | e[1] as u16;
            if n != 0 {
                seen.insert(n, (e[2] as u16 & 0x1F) << 8 | e[3] as u16);
            }
        }
        if seen.len() < 2 {
            return Err(Bad::Single);
        }
        self.programmes
            .retain(|n, p| seen.get(n) == Some(&p.pmt_pid));
        for (n, pmt_pid) in seen {
            self.programmes.entry(n).or_insert_with(|| Programme {
                pmt_pid,
                pmt: Psi::default(),
                pids: HashSet::new(),
                cc: 0,
            });
        }
        Ok(())
    }
}

/// Is there a CA descriptor among these?
fn conditional_access(mut d: &[u8]) -> bool {
    while d.len() >= 2 {
        if d[0] == 0x09 {
            return true;
        }
        d = d.get(2 + d[1] as usize..).unwrap_or(&[]);
    }
    false
}

/// The PIDs of a PMT section: its streams and its clock.
fn streams(s: &[u8]) -> Result<HashSet<u16>, Bad> {
    let end = s.len() - 4;
    if end < 12 {
        return Err(Bad::Missing);
    }
    let pid = |i: usize| (s[i] as u16 & 0x1F) << 8 | s[i + 1] as u16;
    let len = |i: usize| (s[i] as usize & 0x0F) << 8 | s[i + 1] as usize;
    let mut out = HashSet::from([pid(8)]);
    let mut i = 12 + len(10);
    if conditional_access(s.get(12..i.min(end)).unwrap_or(&[])) {
        return Err(Bad::Protected);
    }
    while i + 5 <= end {
        out.insert(pid(i + 1));
        let next = i + 5 + len(i + 3);
        if conditional_access(s.get(i + 5..next.min(end)).unwrap_or(&[])) {
            return Err(Bad::Protected);
        }
        i = next;
    }
    Ok(out)
}

/// One open whole-frequency connection and the hubs that live on it.
pub(super) struct Carrier {
    pub device: String,
    pub frequency: i64,
    pub url: String,
    st: Mutex<Members>,
    /// Bumped when a hub comes or goes.
    pub changed: watch::Sender<u64>,
    /// Set once: it ended, and its channels need connections of their own.
    pub over: watch::Sender<Option<Bad>>,
}

struct Members {
    split: Splitter,
    protected: HashSet<Number>,
    hubs: BTreeMap<i64, (u16, Arc<Hub>)>,
    /// Members that have had nothing yet.
    fresh: HashSet<i64>,
    since: Option<Instant>,
}

impl Carrier {
    pub fn new(
        device: &str,
        frequency: i64,
        url: String,
        protected: HashSet<Number>,
    ) -> Arc<Carrier> {
        Arc::new(Carrier {
            device: device.into(),
            frequency,
            url,
            st: Mutex::new(Members {
                split: Splitter::new(protected.clone()),
                protected,
                hubs: BTreeMap::new(),
                fresh: HashSet::new(),
                since: None,
            }),
            changed: watch::Sender::new(0),
            over: watch::Sender::new(None),
        })
    }

    pub fn is_empty(&self) -> bool {
        self.st.lock().unwrap().hubs.is_empty()
    }

    /// Feed `hub` from now on, until the returned value is dropped.
    pub fn attach(self: &Arc<Self>, programme: u16, hub: &Arc<Hub>) -> Attached {
        let id = hub.channel.stream_id;
        let mut st = self.st.lock().unwrap();
        st.hubs.insert(id, (programme, hub.clone()));
        st.fresh.insert(id);
        drop(st);
        self.changed.send_modify(|n| *n += 1);
        Attached {
            carrier: self.clone(),
            id,
        }
    }

    pub fn hubs(&self) -> Vec<Arc<Hub>> {
        let st = self.st.lock().unwrap();
        st.hubs.values().map(|(_, h)| h.clone()).collect()
    }

    /// Bytes from the device.
    pub fn push(&self, data: &[u8]) -> Option<Bad> {
        let mut st = self.st.lock().unwrap();
        let st = &mut *st;
        let since = *st.since.get_or_insert_with(Instant::now);
        let wanted: Vec<u16> = st.hubs.values().map(|(p, _)| *p).collect();
        // Who has just joined gets the tables first, numbered before any that
        // come in `data`.
        let mut first: HashMap<i64, Vec<u8>> = HashMap::new();
        if st.split.described() {
            for id in st.fresh.drain() {
                if let Some((programme, _)) = st.hubs.get(&id) {
                    first.insert(id, st.split.tables(*programme));
                }
            }
        }
        // As in Hub::push: what comes off the air must not end the channels.
        let parsed = catch_unwind(AssertUnwindSafe(|| st.split.push(data, &wanted)));
        let mut parts = match parsed {
            Ok(Ok(p)) => p,
            Ok(Err(bad)) => return Some(bad),
            Err(_) => {
                tracing::error!(
                    frequency = self.frequency,
                    "a piece of the broadcast could not be read; going on after it"
                );
                st.split = Splitter::new(st.protected.clone());
                st.since = None;
                return None;
            }
        };
        // Of a stream just described the tables came first anyway.
        st.fresh.clear();
        if !st.split.described() {
            return (since.elapsed() > DESCRIBED_WITHIN).then_some(Bad::Missing);
        }
        for (id, (programme, hub)) in &st.hubs {
            if !st.split.programmes.contains_key(programme) {
                return Some(Bad::Missing);
            }
            let mut bytes = first.remove(id).unwrap_or_default();
            bytes.append(parts.entry(*programme).or_default());
            if !bytes.is_empty() {
                hub.push(&bytes);
            }
        }
        None
    }

    pub fn lost(&self) {
        let mut st = self.st.lock().unwrap();
        let protected = st.protected.clone();
        st.split = Splitter::new(protected);
        st.since = None;
        st.fresh = st.hubs.keys().copied().collect();
        for (_, hub) in st.hubs.values() {
            hub.lost();
        }
    }
}

/// A hub's place on a connection.
pub(super) struct Attached {
    carrier: Arc<Carrier>,
    id: i64,
}

impl Attached {
    pub fn carrier(&self) -> &Carrier {
        &self.carrier
    }
}

impl Drop for Attached {
    fn drop(&mut self) {
        self.carrier.st.lock().unwrap().hubs.remove(&self.id);
        self.carrier.changed.send_modify(|n| *n += 1);
    }
}

/// What is known about a device's frequencies, for the hubs.
#[derive(Clone, Default)]
pub struct Plan {
    /// `host:port` of its streams.
    pub authority: String,
    pub protected: HashSet<Number>,
    /// Channel -> (frequency, programme), of the frequencies that passed.
    pub channels: HashMap<i64, (i64, u16)>,
}

pub(super) fn url(authority: &str, frequency: i64) -> String {
    format!("http://{authority}/auto/ch{frequency}")
}

// ---- finding out ---------------------------------------------------------------------

/// A tuner must lock and send within this.
const LEARN_LOCK: Duration = Duration::from_secs(8);
/// A test of a frequency listens at least this long for scrambled packets, and
/// waits at most this long for the channel table.
const LISTEN: Duration = Duration::from_millis(1500);
const TABLE_WITHIN: Duration = Duration::from_secs(5);

/// What a test of a frequency found: the programme of each channel number.
type Found = BTreeMap<Number, u16>;

impl Tuners {
    /// Load what is known into the pool and the hubs.
    pub async fn load_whole(&self, db: &SqlitePool) -> Result<(), sqlx::Error> {
        if !self.whole {
            return Ok(());
        }
        let mut plans = HashMap::new();
        let mut carriers = HashMap::new();
        for d in store::devices(db).await? {
            let Some(authority) = d.stream_authority else {
                continue;
            };
            let channels = store::whole_channels(db, &d.device_id).await?;
            for (id, (frequency, _)) in &channels {
                carriers.insert((d.device_id.clone(), *id), *frequency);
            }
            let plan = Plan {
                authority,
                protected: store::protected(db, &d.device_id).await?,
                channels,
            };
            plans.insert(d.device_id, plan);
        }
        self.hubs.set_plans(plans);
        self.leases.set_carriers(carriers);
        Ok(())
    }

    /// One step of finding out which channels share a frequency and whether it
    /// can be tuned whole. Uses a tuner only when another one is idle too, gives
    /// it up to anybody, and takes none while a recording is about to start or a scan runs.
    pub async fn learn(&self, db: &SqlitePool) -> Result<(), super::TunerError> {
        if !self.whole {
            return Ok(());
        }
        let Ok(_one) = self.learning.try_lock() else {
            return Ok(());
        };
        if super::warm::recordings_soon(db).await? > 0 {
            return Ok(());
        }
        for d in store::devices(db).await? {
            let id = d.device_id.as_str();
            self.to_learn.lock().unwrap().remove(id);
            let (_, _, used) = self.leases.wanted_in_use(id);
            let idle = self.leases.capacity(id).saturating_sub(used);
            if self.scan_watched(id) || idle < 2 + self.warmer.policy.spare {
                continue;
            }
            let Some(authority) = d.stream_authority.clone() else {
                continue;
            };
            let protected = store::protected(db, id).await?;
            let unplaced: Vec<i64> = {
                let all = store::unplaced(db, id).await?;
                let tried = self.tried.lock().unwrap();
                all.into_iter().filter(|c| !tried.contains(c)).collect()
            };
            let untested = store::untested(db, id).await?;
            if untested.is_some() || !unplaced.is_empty() {
                self.to_learn.lock().unwrap().insert(d.device_id.clone());
                if self.leases.free(id) == 0 {
                    // The warmer gives one back on its next round.
                    continue;
                }
            }
            if let Some((frequency, majors)) = untested {
                let same_station = protected.iter().any(|(major, _)| majors.contains(major));
                let found = if same_station {
                    Some(Err(Bad::Protected))
                } else {
                    let to = url(&authority, frequency);
                    self.test(id, frequency, &to, protected).await
                };
                let Some(found) = found else { continue };
                match &found {
                    Ok(f) => tracing::info!(
                        device = id,
                        frequency,
                        channels = f.len(),
                        "this frequency can be tuned whole"
                    ),
                    Err(why) => tracing::info!(
                        device = id,
                        frequency,
                        why = why.as_str(),
                        "this frequency is not tuned whole"
                    ),
                }
                store::tested(db, id, frequency, found.as_ref().map_err(|b| b.as_str())).await?;
                self.load_whole(db).await?;
                return Ok(());
            }
            if let Some(ch) = unplaced.first().copied() {
                if self.place(db, &d.base_url, ch, &protected).await? {
                    self.tried.lock().unwrap().insert(ch);
                }
                return Ok(());
            }
        }
        Ok(())
    }

    /// Tune `channel` as usual and ask the device where it found it. False: the
    /// tuner was needed for something else, so it has to be tried again.
    async fn place(
        &self,
        db: &SqlitePool,
        base_url: &str,
        channel: i64,
        protected: &HashSet<Number>,
    ) -> Result<bool, super::TunerError> {
        let Some(ch) = self.channel(db, channel).await? else {
            return Ok(true);
        };
        let Some(_lease) = self.learner(&ch.device_id, |pool, holder| {
            pool.join(&ch.device_id, channel, Purpose::Background, holder)
        }) else {
            return Ok(false);
        };
        let holder = format!("learn:{}", ch.device_id);
        let hub = self.hubs.open(&ch);
        let mut reader = hub.reader(Join::Oldest, true);
        let mut psip = Psip::new(Tables::default());
        let listen = async {
            let mut until: Option<Instant> = None;
            loop {
                let next = reader.next();
                let ev = match until {
                    Some(t) => tokio::time::timeout_at(t, next).await.ok().flatten(),
                    None => next.await,
                };
                match ev {
                    Some(Event::Data(d)) => {
                        until.get_or_insert_with(|| Instant::now() + LISTEN);
                        psip.push(&d.bytes);
                    }
                    Some(_) => {}
                    None => return until.is_some(),
                }
            }
        };
        let heard = tokio::time::timeout(LEARN_LOCK, listen).await;
        if !heard.unwrap_or(false) {
            return Ok(self.leases.lease_of(&holder).is_some());
        }
        let rows = self.client.status(base_url).await?;
        let Some(frequency) = rows
            .iter()
            .find(|r| r.channel.as_deref() == Some(ch.guide_number.as_str()))
            .and_then(|r| r.frequency)
            .filter(|f| *f > 0)
        else {
            return Ok(true);
        };
        store::place(db, &ch.device_id, channel, frequency).await?;
        // The channel's own stream may carry the table of its neighbours: then
        // a protected one is known without opening the whole frequency.
        let is = |c: &Channel| c.access_controlled || protected.contains(&(c.major, c.minor));
        if psip.channels().any(is) {
            let bad = Err(Bad::Protected.as_str());
            store::tested(db, &ch.device_id, frequency, bad).await?;
        }
        Ok(true)
    }

    /// A lease that costs nobody a tuner.
    fn learner<E>(
        &self,
        device: &str,
        take: impl Fn(&super::TunerPool, &str) -> Result<Lease, E>,
    ) -> Option<Lease> {
        let lease = take(&self.leases, &format!("learn:{device}")).ok()?;
        lease.set_title(Some("checking a frequency".into()));
        Some(lease)
    }

    /// Open the whole frequency and look. None: could not tell.
    async fn test(
        &self,
        device: &str,
        frequency: i64,
        url: &str,
        protected: HashSet<Number>,
    ) -> Option<Result<Found, Bad>> {
        let holder = format!("learn:{device}");
        let lease = self.learner(device, |pool, holder| {
            pool.join_carrier(device, frequency, Purpose::Background, holder)
        })?;
        let unit = Unit::Carrier(frequency);
        self.leases
            .wait_slot(device, unit, Duration::from_millis(500))
            .await;
        let out = tokio::time::timeout(LEARN_LOCK + TABLE_WITHIN, async {
            let mut res = self.client.open_stream(url).await.ok()?;
            if !res.status().is_success() {
                let why = super::device::stream_refusal(
                    res.status().as_u16(),
                    (res.headers().get("x-hdhomerun-error")).and_then(|v| v.to_str().ok()),
                );
                return match why {
                    StreamRefusal::AllTunersInUse => None,
                    StreamRefusal::Protected => Some(Err(Bad::Protected)),
                    _ => Some(Err(Bad::Refused)),
                };
            }
            let mut split = Splitter::new(protected);
            let mut began: Option<Instant> = None;
            loop {
                let bytes = res.chunk().await.ok()??;
                // A recording needed the tuner.
                self.leases.lease_of(&holder)?;
                if let Err(bad) = split.push(&bytes, &[]) {
                    return Some(Err(bad));
                }
                let t = began.get_or_insert_with(Instant::now).elapsed();
                if t < LISTEN {
                    continue;
                }
                let table = split.channels();
                if split.described() && !table.is_empty() {
                    let there: HashSet<u16> = split.programmes().collect();
                    return Some(Ok(table
                        .iter()
                        .filter(|c| there.contains(&c.program_number))
                        .map(|c| ((c.major, c.minor), c.program_number))
                        .collect()));
                }
                if t > TABLE_WITHIN {
                    return Some(Err(match split.described() {
                        true => Bad::NoTable,
                        false => Bad::Missing,
                    }));
                }
            }
        })
        .await
        .ok()
        .flatten();
        self.leases.socket_closed(device, unit);
        drop(lease);
        out
    }
}

/// Write down what a hub's connection ran into, as soon as it does.
pub(super) fn remember(hubs: &Hubs, db: SqlitePool) {
    hubs.on_bad(move |device, frequency, bad| {
        let (db, device) = (db.clone(), device.to_string());
        tokio::spawn(async move {
            if let Err(e) = store::tested(&db, &device, frequency, Err(bad.as_str())).await {
                tracing::warn!("a frequency's state was not saved: {e}");
            }
        });
    });
}

#[cfg(test)]
mod tests;
