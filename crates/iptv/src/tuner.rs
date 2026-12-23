//! HDHomeRun-class network tuners: the second live-TV source next to the
//! Xtream provider. Only the device's published HTTP interface is used
//! (discover.json, lineup.json, lineup_status.json, lineup.post, status.json
//! and the `/auto/v<GuideNumber>` MPEG-TS stream) plus its UDP discovery
//! broadcast.
//!
//! # What lives where
//!
//! - [`device`]: the HTTP client and the UDP discovery packet.
//! - [`store`]: `tuner_devices` / `tuner_lineup` (migration 0019) and the
//!   projection of the enabled lineup into `channels` (`source = 'tuner'`).
//! - [`pool`]: [`TunerPool`], the per-device connection budget (see below).
//! - [`hub`]: the one upstream connection per tuner channel, its in-memory ring
//!   and the readers on it. Everything that plays or records a tuner channel
//!   reads from here.
//! - [`warm`]: idle tuners hold the channels likely to be opened next.
//! - [`ts`]: the TS indexer behind the hub (random access points, formats).
//! - [`api`]: the admin routes under `/api/iptv/tuners`.
//! - this file: channel ids, the [`Tuners`] registry that ties those together.
//!
//! # Channel ids and sources
//!
//! A tuner channel's id is `TUNER_ID_BASE + slot * DEVICE_SPAN + guide key`,
//! where `slot` is the device's never-reassigned row number and the guide key
//! is `major * 1000 + minor` ("5.1" -> 5001). It is a digits-only positive
//! i64 like every Xtream id, no Xtream id reaches the range, it does not
//! change when the device is rescanned or moves address, and
//! `id / 100_000_000` (the feed checks' source group) is distinct per device.
//! [`is_tuner_id`] / [`is_tuner_stream`] / [`Source::of_stream`] answer "which
//! source is this channel" without a database read.
//!
//! # Protected channels
//!
//! A lineup entry with `DRM` set (ATSC 1.0 or 3.0) is never stored, listed,
//! resolved or tuned; only the count is kept (`skipped_protected`). An
//! unprotected ATSC 3.0 entry (HEVC + AC-4) is imported with its codecs on the
//! row so the player layer can decide what to do with it.
//!
//! # For the DVR (and anything else that reads a tuner channel)
//!
//! Read from the hub: [`Tuners::record`] leases a tuner and returns a reader,
//! and costs no second tuner when the channel is already being watched. See
//! [`hub`] for the loop. When it answers `TunerBusy`,
//! `leases.preempt_for_record(&busy.device_id)` ends a preview or an idle
//! viewer, and the next `record` call succeeds at once: the hub itself waits
//! for the old socket to close. (`leases.try_lease` is for a caller that opens
//! its own connection.)
//!
//! A tuner connection is NOT an Xtream connection: it must not be counted
//! against `IPTV_MAX_UPSTREAM_CONNECTIONS`. The tracker's live kind cap, the
//! remux's cap and the raw live proxy already leave tuner sessions out
//! (`is_tuner_stream(resource_id)`).

pub mod api;
pub mod carrier;
pub mod device;
pub mod hub;
pub mod pool;
pub mod store;
mod sync;
pub mod trust;
pub mod ts;
pub mod warm;

#[cfg(test)]
mod live_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
pub(crate) mod testsupport;

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use chrono::Utc;
use emerald_fetch::Url;
use serde::Serialize;
use sqlx::SqlitePool;

use crate::concurrency::Tracker;
use crate::config::Config;
use crate::egress::authority as authority_of;

pub use device::{DeviceClient, Discovered, LineupEntry, ScanStatus, TunerStatus};
pub use hub::{Hub, Hubs};
pub use pool::{Lease, LeaseInfo, Purpose, TunerBusy, TunerPool};
pub use store::{DeviceRow, ImportStats, LineupRow};
use sync::Mutex;
use trust::DeviceTrust;

/// First id of the tuner range. Xtream ids are provider stream numbers (the
/// largest source block seen starts at 400_000_000); nothing gets near 9e12,
/// and the top of the range (1e13) is far inside JS's safe integers.
pub const TUNER_ID_BASE: i64 = 9_000_000_000_000;
/// Ids per device: the feed checks' source-group divisor, so each device is
/// its own source group.
pub const DEVICE_SPAN: i64 = 100_000_000;
/// Device slots 1..=MAX_SLOT.
pub const MAX_SLOT: i64 = 9_999;
/// The live category every tuner channel is listed under. In the reserved
/// range, so the Xtream sync neither overwrites nor prunes it.
pub const ANTENNA_CATEGORY_ID: i64 = TUNER_ID_BASE;
pub const ANTENNA_CATEGORY_NAME: &str = "Antenna";
/// Rediscover and refresh lineups this often.
pub const REFRESH_EVERY: Duration = Duration::from_secs(10 * 60);
/// And, when a device in use does not answer, at most this often.
const LOOK_AGAIN: Duration = Duration::from_secs(15);
/// A scan is watched this long before the watcher gives up.
const SCAN_WATCH_LIMIT: Duration = Duration::from_secs(20 * 60);
const SCAN_POLL: Duration = if cfg!(test) {
    Duration::from_millis(40)
} else {
    Duration::from_secs(2)
};

/// Where a live channel comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    Xtream,
    Tuner,
}

impl Source {
    pub fn as_str(self) -> &'static str {
        match self {
            Source::Xtream => "xtream",
            Source::Tuner => "tuner",
        }
    }

    pub fn of_id(stream_id: i64) -> Source {
        if is_tuner_id(stream_id) {
            Source::Tuner
        } else {
            Source::Xtream
        }
    }

    /// The source of a stream id as routes carry it (a decimal string).
    pub fn of_stream(stream_id: &str) -> Source {
        if is_tuner_stream(stream_id) {
            Source::Tuner
        } else {
            Source::Xtream
        }
    }
}

pub fn is_tuner_id(stream_id: i64) -> bool {
    (TUNER_ID_BASE..TUNER_ID_BASE + (MAX_SLOT + 1) * DEVICE_SPAN).contains(&stream_id)
}

/// [`is_tuner_id`] for the string form; anything that is not a plain decimal
/// (a catch-up rid, an episode id) is not a tuner channel.
pub fn is_tuner_stream(stream_id: &str) -> bool {
    tuner_id(stream_id).is_some()
}

/// The numeric id when `stream_id` names a tuner channel.
pub fn tuner_id(stream_id: &str) -> Option<i64> {
    if stream_id.is_empty()
        || stream_id.len() > 15
        || !stream_id.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    stream_id.parse().ok().filter(|id| is_tuner_id(*id))
}

/// "5.1" -> 5001, "12" -> 12000: the channel's place inside its device block
/// and its sort key (`channels.num`). None for anything but `major[.minor]`
/// with major <= 99_999 and minor <= 999.
pub fn guide_key(guide_number: &str) -> Option<i64> {
    let (major, minor) = match guide_number.split_once('.') {
        Some((a, b)) => (a, b),
        None => (guide_number, "0"),
    };
    let part = |s: &str, max_len: usize| -> Option<i64> {
        (!s.is_empty() && s.len() <= max_len && s.bytes().all(|b| b.is_ascii_digit()))
            .then(|| s.parse().ok())
            .flatten()
    };
    Some(part(major, 5)? * 1000 + part(minor, 3)?)
}

/// The id of `guide_number` on the device in `slot`.
pub fn channel_id(slot: i64, guide_number: &str) -> Option<i64> {
    if !(1..=MAX_SLOT).contains(&slot) {
        return None;
    }
    Some(TUNER_ID_BASE + slot * DEVICE_SPAN + guide_key(guide_number)?)
}

/// The [lo, hi) id block of the device in `slot`.
pub fn device_range(slot: i64) -> (i64, i64) {
    let lo = TUNER_ID_BASE + slot * DEVICE_SPAN;
    (lo, lo + DEVICE_SPAN)
}

/// One playable (unprotected, enabled) tuner channel.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TunerChannel {
    pub stream_id: i64,
    pub device_id: String,
    pub guide_number: String,
    pub name: String,
    /// The lineup's stream URL (`http://<device>:5004/auto/v<GuideNumber>`).
    pub url: String,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    pub hd: bool,
    /// HEVC + AC-4: an (unencrypted) ATSC 3.0 service.
    pub atsc3: bool,
}

impl TunerChannel {
    /// MPEG-2 video: the AVPlayer remux has to re-encode it, known up front.
    pub fn is_mpeg2(&self) -> bool {
        self.video_codec
            .as_deref()
            .is_some_and(|c| c.eq_ignore_ascii_case("MPEG2"))
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum TunerError {
    /// Not a bare `host[:port]`.
    BadHost,
    /// The host did not answer, or not with HTTP 200.
    Unreachable(String),
    /// It answered, but not as a tuner (no DeviceID, a foreign BaseURL...).
    NotATuner(String),
    UnknownDevice,
    UnknownChannel,
    /// Viewers or recordings hold tuners; a scan would take them.
    InUse,
    ScanNotPossible,
    /// Enough devices were found by themselves.
    TooMany,
    /// An admin removed it; only naming it brings it back.
    Removed,
    /// It is in HDHOMERUN_HOSTS, which would bring it back.
    Configured,
    Db(String),
}

impl std::fmt::Display for TunerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TunerError::BadHost => f.write_str("bad_host"),
            TunerError::Unreachable(e) => write!(f, "tuner_unreachable: {e}"),
            TunerError::NotATuner(e) => write!(f, "not_a_tuner: {e}"),
            TunerError::UnknownDevice => f.write_str("unknown_device"),
            TunerError::UnknownChannel => f.write_str("unknown_channel"),
            TunerError::InUse => f.write_str("tuner_in_use"),
            TunerError::ScanNotPossible => f.write_str("scan_not_possible"),
            TunerError::TooMany => f.write_str("too_many_tuners"),
            TunerError::Removed => f.write_str("tuner_removed"),
            TunerError::Configured => f.write_str("tuner_configured"),
            TunerError::Db(e) => write!(f, "db: {e}"),
        }
    }
}

impl From<sqlx::Error> for TunerError {
    fn from(e: sqlx::Error) -> Self {
        TunerError::Db(e.to_string())
    }
}

/// What one discovery pass did.
#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Refresh {
    /// Devices that answered this pass.
    pub devices: Vec<String>,
    /// Hosts that did not answer as a tuner, with why (configured hosts and
    /// broadcast replies; never a credential).
    pub failed: Vec<String>,
    pub channels: usize,
    pub skipped_protected: usize,
}

/// The tuner registry: devices, their lineups, the set of trusted addresses and the
/// connection budget. One per process (`Streams::tuners`).
pub struct Tuners {
    /// Per-device connection budget.
    pub leases: TunerPool,
    pub client: DeviceClient,
    /// The one connection per tuned channel.
    pub hubs: Hubs,
    pub warmer: warm::Warmer,
    /// Told which hubs are warm after each pass (`Streams` has encoders wait
    /// for them).
    on_warm: std::sync::OnceLock<OnWarm>,
    trust: DeviceTrust,
    /// IPTV_TUNER_WHOLE.
    whole: bool,
    learning: tokio::sync::Mutex<()>,
    /// Devices with something left to find out, and tuners to do it with.
    to_learn: Mutex<HashSet<String>>,
    /// Channels tuned once to find their frequency since the start or a scan.
    tried: Mutex<HashSet<i64>>,
    hosts: Vec<String>,
    discover: bool,
    enabled: bool,
    /// Where the discovery broadcast goes (tests aim it at a loopback mock).
    broadcast: Mutex<std::net::SocketAddr>,
    /// Devices whose scan a watcher task is following.
    scans: Mutex<HashSet<String>>,
    refreshing: tokio::sync::Mutex<()>,
    /// Devices stored, as of the last [`Tuners::load`].
    known: AtomicUsize,
}

type OnWarm = Box<dyn Fn(Vec<Arc<Hub>>) + Send + Sync>;

impl Tuners {
    pub fn on_warm(&self, f: impl Fn(Vec<Arc<Hub>>) + Send + Sync + 'static) {
        let _ = self.on_warm.set(Box::new(f));
    }

    pub fn new(config: &Config, tracker: Arc<Tracker>) -> Self {
        let leases = TunerPool::new(Some(tracker));
        let client = DeviceClient::new();
        let mib = |n: u64| (n as usize) << 20;
        let limits = hub::Limits {
            keep: Duration::from_secs(config.iptv_tuner_ring_secs),
            max_bytes: mib(config.iptv_tuner_ring_mb),
            max_bytes_recording: mib(config.iptv_tuner_ring_recording_mb)
                .max(mib(config.iptv_tuner_ring_mb)),
        };
        Tuners {
            hubs: Hubs::new(leases.clone(), client.clone(), limits),
            warmer: warm::Warmer::new(warm::Policy {
                max: config.iptv_tuner_warm as usize,
                spare: config.iptv_tuner_warm_spare as usize,
            }),
            on_warm: std::sync::OnceLock::new(),
            leases,
            client,
            trust: DeviceTrust::default(),
            whole: config.iptv_tuner_whole,
            learning: tokio::sync::Mutex::new(()),
            to_learn: Mutex::default(),
            tried: Mutex::default(),
            hosts: config.hdhomerun_hosts.clone(),
            discover: config.hdhomerun_discover,
            enabled: config.tuners_enabled(),
            broadcast: Mutex::new(device::BROADCAST),
            scans: Mutex::default(),
            refreshing: tokio::sync::Mutex::new(()),
            known: AtomicUsize::new(0),
        }
    }

    /// A tuner is stored. Without one there is nothing to keep warm and nobody
    /// to fetch a guide for.
    pub fn any(&self) -> bool {
        self.known.load(Ordering::Relaxed) > 0
    }

    /// HDHOMERUN_DISCOVER, for the admin UI.
    pub fn discovery_on(&self) -> bool {
        self.enabled && self.discover
    }

    /// The `host[:port]` authorities a stream may be read from because a known
    /// device lives there, sorted.
    pub fn trusted(&self) -> Vec<String> {
        self.trust.list()
    }

    #[cfg(test)]
    pub(crate) fn aim_broadcast_at(&self, addr: std::net::SocketAddr) {
        *self.broadcast.lock().unwrap() = addr;
    }

    /// Read the known devices into memory: each one's tuner count (the pool's
    /// capacity) and its two trusted authorities. Call after anything changes
    /// `tuner_devices`; boot calls it before serving.
    pub async fn load(&self, db: &SqlitePool) -> Result<Vec<DeviceRow>, TunerError> {
        let devices = store::devices(db).await?;
        self.leases.set_capacities(
            devices
                .iter()
                .map(|d| (d.device_id.clone(), d.tuner_count.max(0) as usize)),
        );
        self.trust.replace(devices.iter().flat_map(|d| {
            let base = Url::parse(&d.base_url).ok().map(|u| authority_of(&u));
            base.into_iter().chain(d.stream_authority.clone())
        }));
        self.known.store(devices.len(), Ordering::Relaxed);
        self.hubs.set_addresses(store::addresses(db).await?);
        self.load_whole(db).await?;
        Ok(devices)
    }

    /// Dial `host` (`host[:port]`), check it answers as a tuner, record it and
    /// import its lineup. `origin`: "configured", "manual" (both name the
    /// host), or "discovered".
    ///
    /// A DeviceID is no secret, so another machine can claim to be a known
    /// device. It is only believed to have moved when [`Tuners::moved`].
    pub async fn add_host(
        &self,
        db: &SqlitePool,
        host: &str,
        origin: &str,
    ) -> Result<DeviceRow, TunerError> {
        let asked = origin != "discovered";
        let found = self.client.discover(host, asked).await?;
        if !asked && store::is_removed(db, &found.device_id).await? {
            return Err(TunerError::Removed);
        }
        if let Some(old) = store::device(db, &found.device_id).await?
            && old.base_url != found.base_url
            && !self.moved(&old, origin).await
        {
            tracing::warn!(
                device = old.device_id,
                "another address answers as this tuner, which is still where it was; ignored"
            );
            return Ok(old);
        }
        let row = store::upsert_device(db, &found, origin, &now_iso()).await?;
        self.load(db).await?;
        // A device that is mid-scan or briefly deaf is still a device.
        if let Err(e) = self.sync_lineup(db, &row.device_id).await {
            tracing::warn!(device = row.device_id, "tuner lineup fetch failed: {e}");
        }
        store::device(db, &row.device_id)
            .await?
            .ok_or(TunerError::UnknownDevice)
    }

    /// Has `old` left its address? What HDHOMERUN_HOSTS names is right in any
    /// case; what an admin names unless a configured host still answers as the
    /// device; what merely turned up only when the old address does not either.
    async fn moved(&self, old: &DeviceRow, origin: &str) -> bool {
        if origin == "configured" {
            return true;
        }
        if self.configured(&old.device_id).await {
            return false;
        }
        let there = match device::host_of(&old.base_url) {
            Some(h) => self.client.id_at(&h).await,
            None => None,
        };
        origin == "manual" || there.as_deref() != Some(old.device_id.as_str())
    }

    /// One of HDHOMERUN_HOSTS answers as this device.
    async fn configured(&self, device_id: &str) -> bool {
        for h in &self.hosts {
            if self.client.id_at(h).await.as_deref() == Some(device_id) {
                return true;
            }
        }
        false
    }

    /// Forget a device. Refused while somebody watches or records with it, and
    /// for one that HDHOMERUN_HOSTS would bring back.
    pub async fn remove(&self, db: &SqlitePool, device_id: &str) -> Result<(), TunerError> {
        let dev = store::device(db, device_id)
            .await?
            .ok_or(TunerError::UnknownDevice)?;
        let named = device::host_of(&dev.base_url).is_some_and(|h| self.hosts.contains(&h));
        if named || self.configured(device_id).await {
            return Err(TunerError::Configured);
        }
        self.leases.release_idle(device_id);
        if !self.leases.leases(Some(device_id)).is_empty() {
            return Err(TunerError::InUse);
        }
        store::remove(db, device_id, &now_iso()).await?;
        self.load(db).await?;
        Ok(())
    }

    /// Fetch the device's lineup and import it. Protected entries are counted
    /// and dropped here, before anything is stored.
    pub async fn sync_lineup(
        &self,
        db: &SqlitePool,
        device_id: &str,
    ) -> Result<ImportStats, TunerError> {
        let dev = store::device(db, device_id)
            .await?
            .ok_or(TunerError::UnknownDevice)?;
        // A lineup read during a scan is partial: add what it has, prune
        // nothing. Only a device that said it was idle on both sides of the
        // reading gave a whole one.
        let idle = async || {
            let status = self.client.lineup_status(&dev.base_url).await;
            status.is_ok_and(|s| !s.in_progress)
        };
        let before = idle().await;
        let entries = self.client.lineup(&dev.lineup_url).await?;
        let whole = before && idle().await;
        let stats = store::import_lineup(db, &dev, &entries, whole, &now_iso()).await?;
        self.load(db).await?;
        Ok(stats)
    }

    /// One discovery pass: every configured host, every known device, and (when
    /// on) whatever answers the UDP broadcast. Finding nothing is not an error.
    pub async fn refresh(&self, db: &SqlitePool) -> Refresh {
        let _one = self.refreshing.lock().await;
        let mut out = Refresh::default();
        // (host, origin); a known device is re-dialed at its last address.
        let mut targets: Vec<(String, &str)> = self
            .hosts
            .iter()
            .map(|h| (h.clone(), "configured"))
            .collect();
        if self.discover {
            let to = *self.broadcast.lock().unwrap();
            for base in device::udp_discover(to, device::UDP_WAIT).await {
                if let Some(host) = device::host_of(&base) {
                    targets.push((host, "discovered"));
                }
            }
        }
        match store::devices(db).await {
            Ok(known) => {
                for d in known {
                    if let Some(host) = device::host_of(&d.base_url) {
                        targets.push((host, "known"));
                    }
                }
            }
            Err(e) => tracing::warn!("tuner_devices read failed: {e}"),
        }
        let mut seen = HashSet::new();
        for (host, origin) in targets {
            if !seen.insert(host.clone()) {
                continue;
            }
            // "known" keeps whatever origin the row already has.
            let origin = if origin == "known" {
                "discovered"
            } else {
                origin
            };
            match self.add_host(db, &host, origin).await {
                Ok(d) => {
                    if !out.devices.contains(&d.device_id) {
                        out.channels += d.channels as usize;
                        out.skipped_protected += d.skipped_protected.max(0) as usize;
                        out.devices.push(d.device_id);
                    }
                }
                Err(TunerError::Removed) => {}
                Err(e) => {
                    tracing::warn!(host, "tuner did not answer: {e}");
                    out.failed.push(format!("{host}: {e}"));
                }
            }
        }
        if let Err(e) = self.load(db).await {
            tracing::warn!("tuner registry reload failed: {e}");
        }
        out
    }

    /// Start a channel scan on the device and follow it in the background:
    /// when the device reports it finished, the lineup is fetched again.
    /// Refused while anything holds one of the device's tuners.
    pub async fn start_scan(
        self: &Arc<Self>,
        db: &SqlitePool,
        device_id: &str,
        source: Option<&str>,
    ) -> Result<ScanStatus, TunerError> {
        let dev = store::device(db, device_id)
            .await?
            .ok_or(TunerError::UnknownDevice)?;
        self.leases.release_idle(device_id);
        if !self.leases.leases(Some(device_id)).is_empty() {
            return Err(TunerError::InUse);
        }
        let before = self.client.lineup_status(&dev.base_url).await?;
        if !before.in_progress {
            if !before.possible {
                return Err(TunerError::ScanNotPossible);
            }
            // Only a source the device itself offers goes into the request.
            let source = match source {
                Some(s) if before.source_list.iter().any(|x| x == s) => s.to_string(),
                Some(_) => return Err(TunerError::ScanNotPossible),
                None => before
                    .source
                    .clone()
                    .or_else(|| before.source_list.first().cloned())
                    .unwrap_or_else(|| "Antenna".into()),
            };
            self.client.start_scan(&dev.base_url, &source).await?;
        }
        if self.scans.lock().unwrap().insert(device_id.to_string()) {
            let (me, db, id, base) = (
                self.clone(),
                db.clone(),
                device_id.to_string(),
                dev.base_url.clone(),
            );
            tokio::spawn(async move {
                let deadline = tokio::time::Instant::now() + SCAN_WATCH_LIMIT;
                loop {
                    tokio::time::sleep(SCAN_POLL).await;
                    match me.client.lineup_status(&base).await {
                        Ok(s) if s.in_progress && tokio::time::Instant::now() < deadline => {}
                        _ => break,
                    }
                }
                // Channels can have moved.
                if let Err(e) = store::forget_frequencies(&db, &id).await {
                    tracing::warn!(device = id, "old frequencies were not cleared: {e}");
                }
                me.tried.lock().unwrap().clear();
                me.scans.lock().unwrap().remove(&id);
                match me.sync_lineup(&db, &id).await {
                    Ok(s) => tracing::info!(
                        device = id,
                        channels = s.imported,
                        skipped_protected = s.skipped_protected,
                        "tuner scan finished; lineup imported"
                    ),
                    Err(e) => tracing::warn!(device = id, "lineup fetch after scan failed: {e}"),
                }
            });
        }
        self.client.lineup_status(&dev.base_url).await
    }

    /// True while a watcher follows this device's scan.
    pub fn scan_watched(&self, device_id: &str) -> bool {
        self.scans.lock().unwrap().contains(device_id)
    }

    /// The playable channel behind `stream_id`, after checking its stream URL
    /// is plain http to the device's own stream authority (the only place a
    /// tuner URL is handed out). None for an unknown, disabled or stale row.
    pub async fn channel(
        &self,
        db: &SqlitePool,
        stream_id: i64,
    ) -> Result<Option<TunerChannel>, TunerError> {
        let Some((ch, authority)) = store::channel(db, stream_id).await? else {
            return Ok(None);
        };
        let Ok(url) = Url::parse(&ch.url) else {
            return Ok(None);
        };
        if url.scheme() != "http" || authority.as_deref() != Some(authority_of(&url).as_str()) {
            tracing::warn!(
                stream_id,
                "tuner stream URL is not on its device's stream authority; refusing it"
            );
            return Ok(None);
        }
        // A process that has not loaded the registry yet (or raced an import).
        if !self.trust.allows(&url) {
            self.load(db).await?;
            if !self.trust.allows(&url) {
                return Ok(None);
            }
        }
        Ok(Some(ch))
    }

    /// The devices that can serve `stream_id`'s channel: its own first, then
    /// the same guide number on other devices (a tuner channel's only kind of
    /// sibling). Empty when the channel is unknown or disabled.
    pub async fn candidates(
        &self,
        db: &SqlitePool,
        stream_id: i64,
    ) -> Result<Vec<TunerChannel>, TunerError> {
        let mut out = Vec::new();
        for id in store::same_guide_number(db, stream_id).await? {
            if let Some(ch) = self.channel(db, id).await? {
                out.push(ch);
            }
        }
        Ok(out)
    }

    /// Record `ch`: a tuner (shared with whoever watches the channel already)
    /// and a reader that never skips anything silently. Dropping the reader
    /// ends both. `ch` comes from [`Tuners::candidates`].
    pub fn record(
        &self,
        ch: &TunerChannel,
        holder: &str,
        join: hub::Join,
    ) -> Result<hub::Reader, TunerBusy> {
        let lease = self
            .leases
            .join(&ch.device_id, ch.stream_id, Purpose::Record, holder)?;
        lease.set_title(Some(format!("{} {}", ch.guide_number, ch.name)));
        Ok(self.hubs.open(ch).reader(join, true).holding(lease))
    }

    /// Enable or disable one lineup channel (a disabled one leaves the guide).
    pub async fn set_enabled(
        &self,
        db: &SqlitePool,
        device_id: &str,
        stream_id: i64,
        enabled: bool,
    ) -> Result<(), TunerError> {
        if !store::set_enabled(db, device_id, stream_id, enabled, &now_iso()).await? {
            return Err(TunerError::UnknownChannel);
        }
        Ok(())
    }
}

pub(crate) fn now_iso() -> String {
    crate::xtream::iso(Utc::now())
}

/// Boot and the periodic pass: load what is known, then look for devices now
/// and every [`REFRESH_EVERY`]. Returns None (and does nothing) when the tuner
/// source is off.
pub fn spawn(tuners: Arc<Tuners>, db: SqlitePool) -> Option<tokio::task::JoinHandle<()>> {
    if !tuners.enabled {
        return None;
    }
    if tuners.whole {
        carrier::remember(&tuners.hubs, db.clone());
        let (tuners, db) = (tuners.clone(), db.clone());
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(warm::EVERY).await;
                if let Err(e) = tuners.learn(&db).await {
                    tracing::warn!("looking for whole frequencies failed: {e}");
                }
            }
        });
    }
    Some(tokio::spawn(async move {
        let mut tick = tokio::time::interval(REFRESH_EVERY);
        let mut warm = tokio::time::interval(warm::EVERY);
        let mut looked = tokio::time::Instant::now();
        loop {
            tokio::select! {
                _ = tick.tick() => {}
                // Somebody is watching or recording from a device that is gone:
                // it may have a new address already.
                () = tuners.hubs.unreachable() => {
                    if looked.elapsed() < LOOK_AGAIN {
                        continue;
                    }
                }
                _ = warm.tick() => {
                    if !tuners.any() {
                        continue;
                    }
                    if let Err(e) = tuners.warm(&db).await {
                        tracing::warn!("warming tuners failed: {e}");
                    }
                    continue;
                }
            }
            looked = tokio::time::Instant::now();
            let r = tuners.refresh(&db).await;
            if !r.devices.is_empty() || !r.failed.is_empty() {
                tracing::info!(
                    devices = r.devices.len(),
                    channels = r.channels,
                    skipped_protected = r.skipped_protected,
                    failed = r.failed.len(),
                    "tuner discovery pass"
                );
            }
        }
    }))
}
