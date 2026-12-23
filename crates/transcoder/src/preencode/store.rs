//! On-disk store of complete, pre-encoded HLS titles.
//!
//! ```text
//! <TRANSCODER_PREENCODE_DIR>/
//!   entries/<id>/      one COMPLETE entry per (source file version, argv fingerprint)
//!     index.m3u8       ffmpeg's own playlist, ending in #EXT-X-ENDLIST
//!     init.mp4         (fMP4 plans only)
//!     seg_00000.ts …   every segment the playlist lists
//!     audio_*.m3u8/.ts alternate-audio renditions, when the plan has them
//!     thumb_*.ts       trick-play thumbnails, when produced
//!     meta.json        [`Meta`]
//!   tmp/<id>.<pid>.<n>/  encodes in flight; never read, wiped at startup
//!   queue.json         predictor → worker (see `types`)
//!   plays.jsonl        transcoder → predictor (see `types`)
//! ```
//!
//! ## Invariants
//!
//! * **A partial entry is never served.** Lookups go through the in-memory
//!   index only. The index is filled by [`Store::commit`], which validates the
//!   playlist (ENDLIST present, every listed file on disk) before it renames
//!   the temp directory into `entries/`, and by the startup scan, which
//!   re-validates what it finds and deletes everything else.
//! * **A crashed encode leaves nothing visible.** Encodes write under `tmp/`;
//!   the single `rename(2)` into `entries/` is the publish. `tmp/` is emptied
//!   at startup and a [`PendingEntry`] removes its directory when dropped.
//! * **An entry being served is never evicted.** Each play holds an
//!   [`EntryLease`]; eviction skips leased entries.
//! * **The key changes whenever the output would.** [`EntryKey`] is the source
//!   file's (path, size, mtime) — the identity the keyframe and subtitle caches
//!   use — plus a hash of the full ffmpeg argv with the two paths normalized.
//!   A re-grabbed file, a different encoder, a changed ladder or a new flag all
//!   produce another key, so stale entries simply stop matching.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::types::hex;

/// Bumped when the entry layout or the meaning of the fingerprint changes; it
/// is mixed into the fingerprint, so a bump invalidates every entry.
pub const STORE_FORMAT_VERSION: u32 = 1;

const ENTRIES_DIR: &str = "entries";
const TMP_DIR: &str = "tmp";
/// Entry metadata file. Never served: the session only maps media file names
/// into an entry (see `session_hook`).
pub const META_NAME: &str = "meta.json";
const PLAYLIST_NAME: &str = "index.m3u8";

/// Free and total bytes of the file system under a path; `None` = unknown.
pub type SpaceProbe = Arc<dyn Fn(&Path) -> Option<(u64, u64)> + Send + Sync>;

/// How often the free space is looked at while the store exists.
const GUARD_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

/// Disk the store leaves free, whatever its budget says. The store may share
/// the scratch disk with live sessions, and a film somebody plays can write
/// its whole size there.
fn disk_reserve(total: u64) -> u64 {
    (total / 10).max(10 << 30)
}

#[cfg(not(test))]
fn default_space_probe() -> SpaceProbe {
    Arc::new(crate::session::disk_space)
}

/// Tests set the free space they are about; the machine's own is no part of it.
#[cfg(test)]
fn default_space_probe() -> SpaceProbe {
    Arc::new(|_| Some((1 << 50, 1 << 50)))
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// The version of a source file an entry was encoded from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceIdentity {
    pub path: String,
    pub size: u64,
    pub mtime_secs: u64,
    pub mtime_nanos: u32,
}

impl SourceIdentity {
    /// Stat `path`. `None` when the file is missing or unreadable.
    pub async fn of(path: &str) -> Option<Self> {
        let (mtime_secs, mtime_nanos, size) =
            crate::keyframes::file_identity(Path::new(path)).await?;
        Some(SourceIdentity {
            path: path.to_string(),
            size,
            mtime_secs,
            mtime_nanos,
        })
    }

    fn of_blocking(path: &str) -> Option<Self> {
        let md = std::fs::metadata(path).ok()?;
        let dur = md.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
        Some(SourceIdentity {
            path: path.to_string(),
            size: md.len(),
            mtime_secs: dur.as_secs(),
            mtime_nanos: dur.subsec_nanos(),
        })
    }
}

/// Hash of a full ffmpeg argv, with the source path and the output directory
/// replaced by placeholders so the same encode hashes the same wherever it is
/// written. Anything else in the argv — encoder, filters, bitrates, HLS flags,
/// stream maps — is part of the hash, which is what makes a changed setting
/// invalidate entries without any bookkeeping.
pub fn argv_fingerprint(argv: &[String], input: &str, out_dir: &str) -> String {
    let mut h = Sha256::new();
    h.update(format!("eex-preencode-v{STORE_FORMAT_VERSION}\0"));
    for arg in argv {
        // The output directory first: a scratch path can contain the media path
        // only by accident, but never the reverse once it is replaced.
        let mut a = arg.clone();
        if !out_dir.is_empty() {
            a = a.replace(out_dir, "{OUT}");
        }
        if !input.is_empty() {
            a = a.replace(input, "{IN}");
        }
        h.update(a.as_bytes());
        h.update([0u8]);
    }
    hex(&h.finalize()[..16])
}

/// What a store entry is keyed by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryKey {
    pub source: SourceIdentity,
    /// [`argv_fingerprint`] of the start-0 live argv.
    pub fingerprint: String,
}

impl EntryKey {
    /// Directory name of the entry: 32 hex characters.
    pub fn id(&self) -> String {
        let mut h = Sha256::new();
        h.update(self.source.path.as_bytes());
        h.update([0u8]);
        h.update(self.source.size.to_le_bytes());
        h.update(self.source.mtime_secs.to_le_bytes());
        h.update(self.source.mtime_nanos.to_le_bytes());
        h.update(self.fingerprint.as_bytes());
        hex(&h.finalize()[..16])
    }
}

/// `meta.json` of an entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Meta {
    pub version: u32,
    /// The entry's directory name ([`EntryKey::id`]).
    pub id: String,
    pub fingerprint: String,
    pub source: SourceIdentity,
    /// Unix seconds the entry was committed.
    pub created_at: u64,
    /// Bytes on disk, everything in the entry directory.
    pub bytes: u64,
    /// Sum of the playlist's segment durations.
    pub duration_secs: f64,
    pub segments: u64,
    /// Unix seconds of the last play served from this entry.
    #[serde(default)]
    pub last_served_at: Option<u64>,
    #[serde(default)]
    pub serve_count: u64,
    /// Eviction priority (higher survives longer). Follows the current queue.
    #[serde(default)]
    pub priority: i64,
    /// The transcode plan the entry was encoded with, as the grant reports it.
    #[serde(default)]
    pub plan: serde_json::Value,
    #[serde(default)]
    pub fmp4: bool,
    /// Trick-play thumbnail segments (`thumb_*.ts`) are in the entry.
    #[serde(default)]
    pub has_thumbs: bool,
    /// Every alternate-audio rendition the plan calls for is in the entry.
    #[serde(default)]
    pub has_audio_renditions: bool,
    #[serde(default)]
    pub file_id: Option<i64>,
    #[serde(default)]
    pub profile_key: Option<String>,
    /// Wall-clock seconds the encode took, pauses included.
    #[serde(default)]
    pub encode_secs: Option<f64>,
}

/// What the worker knows about an encode when it commits it.
#[derive(Debug, Clone, Default)]
pub struct EntryExtras {
    pub priority: i64,
    pub plan: serde_json::Value,
    pub has_thumbs: bool,
    pub has_audio_renditions: bool,
    pub file_id: Option<i64>,
    pub profile_key: Option<String>,
    pub encode_secs: Option<f64>,
    /// How long the source is, when known: an encode that ends well before it
    /// is refused.
    pub source_secs: Option<f64>,
}

/// Why a commit was refused. The pending directory is removed in every case.
#[derive(Debug, thiserror::Error)]
pub enum CommitError {
    #[error("encode output is not a complete HLS title: {0}")]
    Incomplete(String),
    #[error("entry of {need} bytes does not fit the {budget} byte budget")]
    OverBudget { need: u64, budget: u64 },
    #[error("an entry with this key is being served")]
    InUse,
    #[error("store io: {0}")]
    Io(#[from] std::io::Error),
}

/// Point-in-time totals for `/health`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct StoreStats {
    pub entries: usize,
    pub bytes: u64,
    pub max_bytes: u64,
    /// Entries with at least one play in progress.
    pub leased: usize,
}

struct Slot {
    meta: Meta,
    leases: usize,
}

/// The store. Cheap to share (`Arc`); every method is safe to call from any task.
pub struct Store {
    root: PathBuf,
    max_bytes: u64,
    index: Mutex<HashMap<String, Slot>>,
    seq: AtomicU64,
    space: Mutex<SpaceProbe>,
}

impl std::fmt::Debug for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Store")
            .field("root", &self.root)
            .field("max_bytes", &self.max_bytes)
            .finish_non_exhaustive()
    }
}

/// A play in progress on one entry. While it lives the entry cannot be
/// evicted; dropping it (the session ended or was reaped) releases the entry.
/// It gives READ access to the entry directory and nothing else: no session
/// code path writes into, or removes, a leased directory.
pub struct EntryLease {
    store: Arc<Store>,
    id: String,
    dir: PathBuf,
    meta: Meta,
}

impl EntryLease {
    pub fn id(&self) -> &str {
        &self.id
    }
    /// The entry directory (read-only by contract).
    pub fn dir(&self) -> &Path {
        &self.dir
    }
    /// The entry's metadata as of the lookup.
    pub fn meta(&self) -> &Meta {
        &self.meta
    }
}

impl std::fmt::Debug for EntryLease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EntryLease").field("id", &self.id).finish()
    }
}

impl Drop for EntryLease {
    fn drop(&mut self) {
        let mut index = self.store.index.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = index.get_mut(&self.id) {
            slot.leases = slot.leases.saturating_sub(1);
        }
    }
}

/// An encode in flight: a private directory under `tmp/`. Dropping it without
/// [`Store::commit`] deletes the directory, so an aborted, failed or panicked
/// encode leaves nothing behind.
pub struct PendingEntry {
    key: EntryKey,
    id: String,
    dir: PathBuf,
    done: bool,
}

impl PendingEntry {
    /// Where ffmpeg writes.
    pub fn dir(&self) -> &Path {
        &self.dir
    }
    pub fn id(&self) -> &str {
        &self.id
    }
}

impl Drop for PendingEntry {
    fn drop(&mut self) {
        if !self.done {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

/// What a finished playlist says about itself.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PlaylistSummary {
    pub duration_secs: f64,
    pub segments: u64,
    pub fmp4: bool,
}

/// A single ordinary file name (no separators, no `..`): the only kind of URI
/// ffmpeg writes into the playlists this store accepts.
fn is_plain_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

/// Check that `dir` holds a COMPLETE HLS title: a playlist that ends in
/// `#EXT-X-ENDLIST`, lists at least one segment, and names only files that are
/// on disk and non-empty (the fMP4 init segment included).
pub(crate) fn validate_entry_dir(dir: &Path) -> Result<PlaylistSummary, String> {
    let text = std::fs::read_to_string(dir.join(PLAYLIST_NAME))
        .map_err(|e| format!("no playlist: {e}"))?;
    if !text.trim_start().starts_with("#EXTM3U") {
        return Err("playlist does not start with #EXTM3U".into());
    }
    if !text.lines().any(|l| l.trim() == "#EXT-X-ENDLIST") {
        return Err("playlist has no #EXT-X-ENDLIST".into());
    }
    let present = |name: &str| -> Result<(), String> {
        if !is_plain_name(name) {
            return Err(format!("playlist names an unsafe file {name:?}"));
        }
        match std::fs::metadata(dir.join(name)) {
            Ok(md) if md.is_file() && md.len() > 0 => Ok(()),
            Ok(_) => Err(format!("{name} is empty")),
            Err(_) => Err(format!("{name} is missing")),
        }
    };
    let mut summary = PlaylistSummary {
        duration_secs: 0.0,
        segments: 0,
        fmp4: false,
    };
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("#EXT-X-MAP:") {
            let uri = rest
                .split("URI=\"")
                .nth(1)
                .and_then(|s| s.split('"').next())
                .ok_or("unreadable #EXT-X-MAP")?;
            present(uri)?;
            summary.fmp4 = true;
        } else if let Some(rest) = line.strip_prefix("#EXTINF:") {
            let secs = rest.split(',').next().unwrap_or("").trim();
            summary.duration_secs += secs.parse::<f64>().map_err(|_| "unreadable #EXTINF")?;
        } else if !line.is_empty() && !line.starts_with('#') {
            present(line)?;
            summary.segments += 1;
        }
    }
    if summary.segments == 0 {
        return Err("playlist lists no segments".into());
    }
    Ok(summary)
}

fn dir_bytes(dir: &Path) -> std::io::Result<u64> {
    let mut total = 0u64;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let md = entry.metadata()?;
        if md.is_file() {
            total += md.len();
        }
    }
    Ok(total)
}

/// fsync every file in `dir`, then the directory itself, so the rename that
/// publishes the entry never points at data still only in the page cache.
fn fsync_dir_contents(dir: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_file() {
            std::fs::File::open(entry.path())?.sync_all()?;
        }
    }
    std::fs::File::open(dir)?.sync_all()
}

fn fsync_dir(dir: &Path) {
    if let Ok(f) = std::fs::File::open(dir) {
        let _ = f.sync_all();
    }
}

fn write_meta(dir: &Path, meta: &Meta) -> std::io::Result<()> {
    use std::io::Write;
    let tmp = dir.join(format!("{META_NAME}.tmp"));
    let json = serde_json::to_vec_pretty(meta).map_err(std::io::Error::other)?;
    let mut f = std::fs::File::create(&tmp)?;
    f.write_all(&json)?;
    f.sync_all()?;
    drop(f);
    std::fs::rename(&tmp, dir.join(META_NAME))
}

/// Eviction order: lowest priority first, then least recently served (an entry
/// never served counts from its creation).
fn eviction_rank(meta: &Meta) -> (i64, u64) {
    (
        meta.priority,
        meta.last_served_at.unwrap_or(meta.created_at),
    )
}

impl Store {
    /// Open (creating if needed) the store at `root` with a byte budget, and
    /// rebuild the index from disk: `tmp/` is emptied, every directory under
    /// `entries/` that is not a valid complete entry is deleted, entries whose
    /// source file has since CHANGED are deleted, and if the budget shrank the
    /// lowest-ranked entries are evicted until the rest fits.
    ///
    /// Blocking (directory scans); call through [`Store::open`] from async code.
    pub fn open_blocking(root: &Path, max_bytes: u64) -> std::io::Result<Arc<Store>> {
        let entries = root.join(ENTRIES_DIR);
        let tmp = root.join(TMP_DIR);
        std::fs::create_dir_all(&entries)?;
        // Nothing under tmp/ is ever complete; a previous process died there.
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp)?;

        let mut index = HashMap::new();
        let mut removed = 0u32;
        for entry in std::fs::read_dir(&entries)? {
            let entry = entry?;
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            match Self::load_entry(&path, &name) {
                Ok(meta) => {
                    index.insert(name, Slot { meta, leases: 0 });
                }
                Err(why) => {
                    tracing::warn!(entry = %name, %why, "pre-encode store: removing invalid entry");
                    let _ = if path.is_dir() {
                        std::fs::remove_dir_all(&path)
                    } else {
                        std::fs::remove_file(&path)
                    };
                    removed += 1;
                }
            }
        }
        let store = Arc::new(Store {
            root: root.to_path_buf(),
            max_bytes,
            index: Mutex::new(index),
            seq: AtomicU64::new(0),
            space: Mutex::new(default_space_probe()),
        });
        let stale = store.prune_stale_blocking();
        let over = store.enforce_budget_blocking();
        let stats = store.stats();
        tracing::info!(
            root = %root.display(),
            entries = stats.entries,
            bytes = stats.bytes,
            max_bytes,
            removed_invalid = removed,
            removed_stale = stale,
            evicted_over_budget = over,
            "pre-encode store opened"
        );
        Ok(store)
    }

    /// Async wrapper over [`Store::open_blocking`].
    pub async fn open(root: PathBuf, max_bytes: u64) -> std::io::Result<Arc<Store>> {
        tokio::task::spawn_blocking(move || Store::open_blocking(&root, max_bytes))
            .await
            .map_err(std::io::Error::other)?
    }

    /// Read and validate one directory under `entries/`.
    fn load_entry(path: &Path, name: &str) -> Result<Meta, String> {
        if !path.is_dir() {
            return Err("not a directory".into());
        }
        let bytes = std::fs::read(path.join(META_NAME)).map_err(|e| format!("no meta: {e}"))?;
        let meta: Meta = serde_json::from_slice(&bytes).map_err(|e| format!("bad meta: {e}"))?;
        if meta.version != STORE_FORMAT_VERSION {
            return Err(format!("format version {}", meta.version));
        }
        if meta.id != name {
            return Err("meta id does not match its directory".into());
        }
        validate_entry_dir(path)?;
        Ok(meta)
    }

    /// The store directory (queue and play log live directly in it).
    pub fn root(&self) -> &Path {
        &self.root
    }

    fn entry_dir(&self, id: &str) -> PathBuf {
        self.root.join(ENTRIES_DIR).join(id)
    }

    fn next_seq(&self) -> u64 {
        self.seq.fetch_add(1, Ordering::Relaxed)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Slot>> {
        self.index.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Totals for `/health`.
    pub fn stats(&self) -> StoreStats {
        let index = self.lock();
        StoreStats {
            entries: index.len(),
            bytes: index.values().map(|s| s.meta.bytes).sum(),
            max_bytes: self.max_bytes,
            leased: index.values().filter(|s| s.leases > 0).count(),
        }
    }

    /// True when a complete entry exists for `key`.
    pub fn contains(&self, key: &EntryKey) -> bool {
        self.lock().contains_key(&key.id())
    }

    /// Metadata of the entry for `key`, if present.
    pub fn meta(&self, key: &EntryKey) -> Option<Meta> {
        self.lock().get(&key.id()).map(|s| s.meta.clone())
    }

    /// Lease the complete entry for `key` for one play, or `None` on a miss.
    /// Marks the entry served (in memory; [`Store::persist_meta`] writes it).
    pub fn lookup(self: &Arc<Self>, key: &EntryKey) -> Option<EntryLease> {
        let id = key.id();
        let mut index = self.lock();
        let slot = index.get_mut(&id)?;
        // The id is a hash; the stored key is the truth.
        if slot.meta.source != key.source || slot.meta.fingerprint != key.fingerprint {
            return None;
        }
        slot.leases += 1;
        slot.meta.last_served_at = Some(now_unix());
        slot.meta.serve_count += 1;
        Some(EntryLease {
            store: Arc::clone(self),
            dir: self.entry_dir(&id),
            meta: slot.meta.clone(),
            id,
        })
    }

    /// Write an entry's current metadata (last-served, priority) to its
    /// `meta.json`. Best effort: losing it only costs eviction-order accuracy
    /// after a restart.
    pub fn persist_meta_blocking(&self, id: &str) {
        let meta = match self.lock().get(id) {
            Some(slot) => slot.meta.clone(),
            None => return,
        };
        if let Err(e) = write_meta(&self.entry_dir(id), &meta) {
            tracing::debug!(entry = %id, error = %e, "pre-encode store: could not persist meta");
        }
    }

    /// Fire-and-forget [`Store::persist_meta_blocking`].
    pub fn persist_meta(self: &Arc<Self>, id: &str) {
        let this = Arc::clone(self);
        let id = id.to_string();
        tokio::task::spawn_blocking(move || this.persist_meta_blocking(&id));
    }

    /// Drop an entry whose files turned out to be gone (deleted behind the
    /// store's back). A leased entry is only un-indexed; its directory, if any
    /// is left, goes at the next startup scan.
    pub fn forget(&self, id: &str) {
        let removed = self.lock().remove(id);
        if let Some(slot) = removed
            && slot.leases == 0
        {
            let _ = std::fs::remove_dir_all(self.entry_dir(id));
        }
    }

    /// Start an encode for `key`: a fresh private directory under `tmp/`.
    pub fn begin(&self, key: &EntryKey) -> std::io::Result<PendingEntry> {
        let id = key.id();
        let dir = self.root.join(TMP_DIR).join(format!(
            "{id}.{}.{}",
            std::process::id(),
            self.next_seq()
        ));
        std::fs::create_dir_all(&dir)?;
        Ok(PendingEntry {
            key: key.clone(),
            id,
            dir,
            done: false,
        })
    }

    /// Entries evictable to make room for a newcomer of `priority`, cheapest
    /// loss first. Never a leased entry, never one that outranks the newcomer.
    fn victims_for(
        index: &HashMap<String, Slot>,
        skip: &str,
        priority: i64,
        mut need: u64,
    ) -> Option<Vec<String>> {
        if need == 0 {
            return Some(Vec::new());
        }
        let mut candidates: Vec<(&String, &Slot)> = index
            .iter()
            .filter(|(id, s)| id.as_str() != skip && s.leases == 0 && s.meta.priority <= priority)
            .collect();
        candidates.sort_by_key(|(_, s)| eviction_rank(&s.meta));
        let mut victims = Vec::new();
        for (id, slot) in candidates {
            victims.push(id.clone());
            need = need.saturating_sub(slot.meta.bytes);
            if need == 0 {
                return Some(victims);
            }
        }
        None
    }

    /// Bytes that must be freed before an entry of `bytes` replacing `skip`
    /// (if present) fits the budget.
    fn shortfall(&self, index: &HashMap<String, Slot>, skip: &str, bytes: u64) -> u64 {
        let used: u64 = index
            .iter()
            .filter(|(id, _)| id.as_str() != skip)
            .map(|(_, s)| s.meta.bytes)
            .sum();
        (used + bytes).saturating_sub(self.max_bytes)
    }

    /// Replace the free-space reading (tests).
    #[doc(hidden)]
    pub fn set_space_probe(&self, probe: SpaceProbe) {
        *self.space.lock().unwrap_or_else(|e| e.into_inner()) = probe;
    }

    fn space(&self) -> Option<(u64, u64)> {
        let probe = self.space.lock().unwrap_or_else(|e| e.into_inner()).clone();
        probe(&self.root)
    }

    /// Bytes that may be written before the disk is down to [`disk_reserve`].
    /// Unknown reads as none.
    pub fn spare(&self) -> u64 {
        self.space()
            .map_or(0, |(free, total)| free.saturating_sub(disk_reserve(total)))
    }

    /// Does what is stored plus the encode in progress in `dir` exceed the
    /// budget? Blocking (stats every file in `dir`).
    pub fn over_budget_with(&self, dir: &Path) -> bool {
        self.stats().bytes + dir_bytes(dir).unwrap_or(0) > self.max_bytes
    }

    /// Bytes to free, for the budget or for the disk, before `bytes` more fit.
    fn needed(&self, index: &HashMap<String, Slot>, skip: &str, bytes: u64) -> u64 {
        self.shortfall(index, skip, bytes)
            .max(bytes.saturating_sub(self.spare()))
    }

    /// Free room for an encode of about `bytes` BEFORE it is written, so the
    /// store and the encode together stay inside the budget. `false`: it would
    /// not fit, and nothing was removed.
    pub fn make_room_blocking(&self, key: &EntryKey, bytes: u64, priority: i64) -> bool {
        if bytes > self.max_bytes {
            return false;
        }
        let id = key.id();
        let victims = {
            let index = self.lock();
            let need = self.needed(&index, &id, bytes);
            Self::victims_for(&index, &id, priority, need)
        };
        let Some(victims) = victims else {
            return false;
        };
        self.evict_ids(&victims);
        self.spare() >= bytes
    }

    /// Give disk back when something else has used it up: below half the
    /// reserve, the lowest-ranked entries go until it is met again. Whoever is
    /// playing needs the space now; a stored title only saves time later.
    pub fn relieve_blocking(&self) -> u32 {
        let Some((free, total)) = self.space() else {
            return 0;
        };
        let need = (disk_reserve(total) / 2).saturating_sub(free);
        let victims = Self::cheapest(&self.lock(), need);
        if victims.is_empty() {
            return 0;
        }
        tracing::warn!(
            free,
            entries = victims.len(),
            "disk is running low; dropping pre-encoded titles"
        );
        self.evict_ids(&victims)
    }

    /// Run [`Store::relieve_blocking`] every few seconds.
    pub fn spawn_guard(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let store = Arc::clone(self);
        tokio::spawn(async move {
            let mut checks = tokio::time::interval(GUARD_INTERVAL);
            checks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                checks.tick().await;
                let store = Arc::clone(&store);
                let _ = tokio::task::spawn_blocking(move || store.relieve_blocking()).await;
            }
        })
    }

    /// The lowest-ranked entries nobody is watching that together free `need`
    /// bytes, or all of them if they do not.
    fn cheapest(index: &HashMap<String, Slot>, mut need: u64) -> Vec<String> {
        let mut candidates: Vec<(&String, &Slot)> =
            index.iter().filter(|(_, s)| s.leases == 0).collect();
        candidates.sort_by_key(|(_, s)| eviction_rank(&s.meta));
        let mut victims = Vec::new();
        for (id, slot) in candidates {
            if need == 0 {
                break;
            }
            victims.push(id.clone());
            need = need.saturating_sub(slot.meta.bytes);
        }
        victims
    }

    /// Would an entry of about `bytes` at `priority` be accepted right now?
    /// The worker asks before spending hours on an encode the budget would
    /// then refuse.
    pub fn would_admit(&self, key: &EntryKey, bytes: u64, priority: i64) -> bool {
        if bytes > self.max_bytes {
            return false;
        }
        let id = key.id();
        let index = self.lock();
        let need = self.needed(&index, &id, bytes);
        Self::victims_for(&index, &id, priority, need).is_some()
    }

    /// Publish a finished encode. Validates it, records its metadata, fsyncs
    /// it, evicts lower-ranked entries if the budget requires, and renames it
    /// into `entries/`. On any error the pending directory is removed and the
    /// store is unchanged.
    ///
    /// Blocking; call through [`Store::commit`] from async code.
    pub fn commit_blocking(
        &self,
        mut pending: PendingEntry,
        extras: EntryExtras,
    ) -> Result<Meta, CommitError> {
        let summary = validate_entry_dir(&pending.dir).map_err(CommitError::Incomplete)?;
        // ffmpeg ends its playlist properly, and may exit 0, when it stops
        // early on a damaged source or a full disk.
        if let Some(source) = extras.source_secs
            && summary.duration_secs + (source * 0.02).max(10.0) < source
        {
            return Err(CommitError::Incomplete(format!(
                "{:.0} s of a {source:.0} s title",
                summary.duration_secs
            )));
        }
        // Leftovers of the passes that must not be published.
        for entry in std::fs::read_dir(&pending.dir)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with(".partial") || name.ends_with(".tmp") {
                let _ = std::fs::remove_file(entry.path());
            }
        }
        let mut meta = Meta {
            version: STORE_FORMAT_VERSION,
            id: pending.id.clone(),
            fingerprint: pending.key.fingerprint.clone(),
            source: pending.key.source.clone(),
            created_at: now_unix(),
            bytes: 0,
            duration_secs: summary.duration_secs,
            segments: summary.segments,
            last_served_at: None,
            serve_count: 0,
            priority: extras.priority,
            plan: extras.plan,
            fmp4: summary.fmp4,
            has_thumbs: extras.has_thumbs,
            has_audio_renditions: extras.has_audio_renditions,
            file_id: extras.file_id,
            profile_key: extras.profile_key,
            encode_secs: extras.encode_secs,
        };
        // meta.json counts toward the entry's size; write it once to measure,
        // then again with the final figure (the size of the number may differ
        // by a byte or two, which the budget does not care about).
        write_meta(&pending.dir, &meta)?;
        meta.bytes = dir_bytes(&pending.dir)?;
        write_meta(&pending.dir, &meta)?;
        if meta.bytes > self.max_bytes {
            return Err(CommitError::OverBudget {
                need: meta.bytes,
                budget: self.max_bytes,
            });
        }
        fsync_dir_contents(&pending.dir)?;

        let id = pending.id.clone();
        let final_dir = self.entry_dir(&id);
        let tmp_root = self.root.join(TMP_DIR);
        let mut doomed: Vec<PathBuf> = Vec::new();
        {
            let mut index = self.lock();
            if index.get(&id).is_some_and(|s| s.leases > 0) {
                return Err(CommitError::InUse);
            }
            let need = self.shortfall(&index, &id, meta.bytes);
            let Some(victims) = Self::victims_for(&index, &id, meta.priority, need) else {
                return Err(CommitError::OverBudget {
                    need: meta.bytes,
                    budget: self.max_bytes,
                });
            };
            // Un-index and move aside under the lock (renames are instant), so
            // no lookup can lease a directory that is about to be deleted.
            for victim in victims.iter().chain(std::iter::once(&id)) {
                if index.remove(victim).is_some() || victim == &id {
                    let from = self.entry_dir(victim);
                    let to = tmp_root.join(format!("evict.{victim}.{}", self.next_seq()));
                    if std::fs::rename(&from, &to).is_ok() {
                        doomed.push(to);
                    }
                    if victim != &id {
                        tracing::info!(entry = %victim, "pre-encode store: evicted for a higher-ranked entry");
                    }
                }
            }
            std::fs::rename(&pending.dir, &final_dir)?;
            pending.done = true;
            fsync_dir(&self.root.join(ENTRIES_DIR));
            index.insert(
                id,
                Slot {
                    meta: meta.clone(),
                    leases: 0,
                },
            );
        }
        for dir in doomed {
            let _ = std::fs::remove_dir_all(dir);
        }
        Ok(meta)
    }

    /// Async wrapper over [`Store::commit_blocking`].
    pub async fn commit(
        self: &Arc<Self>,
        pending: PendingEntry,
        extras: EntryExtras,
    ) -> Result<Meta, CommitError> {
        let this = Arc::clone(self);
        tokio::task::spawn_blocking(move || this.commit_blocking(pending, extras))
            .await
            .map_err(|e| CommitError::Io(std::io::Error::other(e)))?
    }

    /// Remove unleased entries by id (un-index under the lock, delete after).
    fn evict_ids(&self, ids: &[String]) -> u32 {
        let tmp_root = self.root.join(TMP_DIR);
        let mut doomed = Vec::new();
        {
            let mut index = self.lock();
            for id in ids {
                if index.get(id).is_some_and(|s| s.leases == 0) {
                    index.remove(id);
                    let to = tmp_root.join(format!("evict.{id}.{}", self.next_seq()));
                    if std::fs::rename(self.entry_dir(id), &to).is_ok() {
                        doomed.push(to);
                    }
                }
            }
        }
        let n = doomed.len() as u32;
        for dir in doomed {
            let _ = std::fs::remove_dir_all(dir);
        }
        n
    }

    /// Delete entries whose source file still exists but is no longer the
    /// version they were encoded from (re-grabbed, re-muxed). An entry whose
    /// source is MISSING is kept: an unmounted library looks exactly like that,
    /// and it must not wipe the store. Such entries can never match a play;
    /// they fall out of the queue, drop to the lowest priority, and are the
    /// first evicted when space is needed. Returns how many were removed.
    pub fn prune_stale_blocking(&self) -> u32 {
        let sources: Vec<(String, SourceIdentity)> = self
            .lock()
            .iter()
            .map(|(id, s)| (id.clone(), s.meta.source.clone()))
            .collect();
        let stale: Vec<String> = sources
            .into_iter()
            .filter(|(_, src)| {
                SourceIdentity::of_blocking(&src.path).is_some_and(|now| now != *src)
            })
            .map(|(id, _)| id)
            .collect();
        self.evict_ids(&stale)
    }

    /// Evict lowest-ranked unleased entries until the store fits its budget
    /// (only needed when the budget was lowered). Returns how many went.
    pub fn enforce_budget_blocking(&self) -> u32 {
        let victims = {
            let index = self.lock();
            Self::cheapest(&index, self.shortfall(&index, "", 0))
        };
        self.evict_ids(&victims)
    }

    /// Take eviction priorities from the current queue: an entry the queue
    /// lists gets that priority, every other entry the lowest. Changed entries
    /// have their `meta.json` rewritten. Blocking (small writes).
    pub fn reprioritize_blocking(&self, wanted: &HashMap<String, i64>) {
        let changed: Vec<String> = {
            let mut index = self.lock();
            index
                .iter_mut()
                .filter_map(|(id, slot)| {
                    let p = wanted.get(id).copied().unwrap_or(i64::MIN);
                    (slot.meta.priority != p).then(|| {
                        slot.meta.priority = p;
                        id.clone()
                    })
                })
                .collect()
        };
        for id in changed {
            self.persist_meta_blocking(&id);
        }
    }
}

#[cfg(test)]
pub(crate) mod testutil {
    use super::*;

    /// A source file on disk plus the key of an encode of it.
    pub(crate) fn key_for(dir: &Path, name: &str, fingerprint: &str) -> EntryKey {
        let path = dir.join(name);
        if !path.exists() {
            std::fs::write(&path, b"source").unwrap();
        }
        EntryKey {
            source: SourceIdentity::of_blocking(&path.to_string_lossy()).unwrap(),
            fingerprint: fingerprint.to_string(),
        }
    }

    /// Write a complete 3-segment title of roughly `seg_bytes * 3` into `dir`.
    pub(crate) fn write_complete(dir: &Path, seg_bytes: usize) {
        let mut m3u8 = String::from(
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-PLAYLIST-TYPE:EVENT\n",
        );
        for i in 0..3 {
            std::fs::write(dir.join(format!("seg_{i:05}.ts")), vec![b'x'; seg_bytes]).unwrap();
            m3u8.push_str(&format!("#EXTINF:2.000000,\nseg_{i:05}.ts\n"));
        }
        m3u8.push_str("#EXT-X-ENDLIST\n");
        std::fs::write(dir.join("index.m3u8"), m3u8).unwrap();
    }

    /// Commit a complete entry for `key`.
    pub(crate) fn insert(
        store: &Arc<Store>,
        key: &EntryKey,
        seg_bytes: usize,
        priority: i64,
    ) -> Result<Meta, CommitError> {
        let pending = store.begin(key).unwrap();
        write_complete(pending.dir(), seg_bytes);
        store.commit_blocking(
            pending,
            EntryExtras {
                priority,
                ..EntryExtras::default()
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::testutil::*;
    use super::*;

    const BIG: u64 = 1 << 30;

    fn entry_dirs(root: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(root.join(ENTRIES_DIR))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    fn tmp_is_empty(root: &Path) -> bool {
        std::fs::read_dir(root.join(TMP_DIR))
            .unwrap()
            .next()
            .is_none()
    }

    #[test]
    fn fingerprint_ignores_paths_and_tracks_every_other_argument() {
        let argv = |out: &str, input: &str, crf: &str| -> Vec<String> {
            vec![
                "-i".into(),
                input.into(),
                "-c:v".into(),
                "libx264".into(),
                "-crf".into(),
                crf.into(),
                "-hls_segment_filename".into(),
                format!("{out}/seg_%05d.ts"),
                format!("{out}/index.m3u8"),
            ]
        };
        let a = argv_fingerprint(
            &argv("/scratch/s1", "/media/a.mkv", "23"),
            "/media/a.mkv",
            "/scratch/s1",
        );
        // Same encode written somewhere else, read from somewhere else.
        let b = argv_fingerprint(
            &argv("/pre/tmp/x", "/mnt/b.mkv", "23"),
            "/mnt/b.mkv",
            "/pre/tmp/x",
        );
        assert_eq!(a, b);
        // A changed encoder setting is a different fingerprint.
        let c = argv_fingerprint(
            &argv("/scratch/s1", "/media/a.mkv", "20"),
            "/media/a.mkv",
            "/scratch/s1",
        );
        assert_ne!(a, c);
        // So is a changed codec.
        let mut hevc = argv("/scratch/s1", "/media/a.mkv", "23");
        hevc[3] = "hevc_vaapi".into();
        assert_ne!(a, argv_fingerprint(&hevc, "/media/a.mkv", "/scratch/s1"));
        assert_eq!(a.len(), 32);
    }

    #[test]
    fn key_changes_with_fingerprint_and_with_the_source_file() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open_blocking(&tmp.path().join("pre"), BIG).unwrap();
        let key = key_for(tmp.path(), "a.mkv", "fp1");
        insert(&store, &key, 10, 0).unwrap();
        assert!(store.contains(&key));

        // Another argv (encoder setting, codec, caps) misses.
        let other_fp = EntryKey {
            fingerprint: "fp2".into(),
            ..key.clone()
        };
        assert!(!store.contains(&other_fp));
        assert!(store.lookup(&other_fp).is_none());

        // The source file changing (size here; mtime the same way) misses.
        std::fs::write(tmp.path().join("a.mkv"), b"a different, longer source").unwrap();
        let changed = key_for(tmp.path(), "a.mkv", "fp1");
        assert_ne!(changed.id(), key.id());
        assert!(store.lookup(&changed).is_none());
        // …and the entry for the old version is recognized as stale.
        assert_eq!(store.prune_stale_blocking(), 1);
        assert!(!store.contains(&key));
        assert!(entry_dirs(store.root()).is_empty());
    }

    #[test]
    fn commit_is_atomic_and_a_dropped_pending_leaves_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open_blocking(&tmp.path().join("pre"), BIG).unwrap();
        let key = key_for(tmp.path(), "a.mkv", "fp");

        // Mid-encode: files exist under tmp/, nothing under entries/, no hit.
        let pending = store.begin(&key).unwrap();
        write_complete(pending.dir(), 10);
        assert!(pending.dir().starts_with(store.root().join(TMP_DIR)));
        assert!(entry_dirs(store.root()).is_empty());
        assert!(store.lookup(&key).is_none());

        // The encode is abandoned (worker aborted / task dropped).
        drop(pending);
        assert!(tmp_is_empty(store.root()));
        assert!(store.lookup(&key).is_none());

        // A committed one appears in one step, with its metadata.
        let meta = insert(&store, &key, 10, 5).unwrap();
        assert_eq!(entry_dirs(store.root()), vec![key.id()]);
        assert!(tmp_is_empty(store.root()));
        assert_eq!(meta.segments, 3);
        assert!((meta.duration_secs - 6.0).abs() < 1e-9);
        assert_eq!(meta.priority, 5);
        assert!(meta.bytes >= 30);
        let on_disk: Meta = serde_json::from_slice(
            &std::fs::read(
                store
                    .root()
                    .join(ENTRIES_DIR)
                    .join(key.id())
                    .join(META_NAME),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(on_disk.fingerprint, "fp");
        assert_eq!(on_disk.bytes, meta.bytes);
        assert_eq!(on_disk.source, key.source);
    }

    #[test]
    fn a_partial_encode_is_never_committed_or_served() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open_blocking(&tmp.path().join("pre"), BIG).unwrap();
        let key = key_for(tmp.path(), "a.mkv", "fp");

        // No ENDLIST: ffmpeg was still running (or died) when someone tried.
        let pending = store.begin(&key).unwrap();
        write_complete(pending.dir(), 10);
        let playlist = pending.dir().join("index.m3u8");
        let text = std::fs::read_to_string(&playlist).unwrap();
        std::fs::write(&playlist, text.replace("#EXT-X-ENDLIST\n", "")).unwrap();
        let err = store
            .commit_blocking(pending, EntryExtras::default())
            .unwrap_err();
        assert!(matches!(err, CommitError::Incomplete(_)), "{err}");

        // ENDLIST present but a listed segment is missing.
        let pending = store.begin(&key).unwrap();
        write_complete(pending.dir(), 10);
        std::fs::remove_file(pending.dir().join("seg_00001.ts")).unwrap();
        let err = store
            .commit_blocking(pending, EntryExtras::default())
            .unwrap_err();
        assert!(matches!(err, CommitError::Incomplete(_)), "{err}");

        // fMP4 playlist whose init segment was never written.
        let pending = store.begin(&key).unwrap();
        write_complete(pending.dir(), 10);
        let text = std::fs::read_to_string(pending.dir().join("index.m3u8")).unwrap();
        std::fs::write(
            pending.dir().join("index.m3u8"),
            text.replace("#EXTINF", "#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF"),
        )
        .unwrap();
        let err = store
            .commit_blocking(pending, EntryExtras::default())
            .unwrap_err();
        assert!(matches!(err, CommitError::Incomplete(_)), "{err}");

        assert!(store.lookup(&key).is_none());
        assert!(entry_dirs(store.root()).is_empty());
        assert!(tmp_is_empty(store.root()));
    }

    #[test]
    fn budget_evicts_lowest_priority_then_least_recently_served() {
        let tmp = tempfile::tempdir().unwrap();
        // Each entry is 30 000 bytes of segments plus a small playlist + meta;
        // the budget holds three of them, not four.
        let store = Store::open_blocking(&tmp.path().join("pre"), 100_000).unwrap();
        let low = key_for(tmp.path(), "low.mkv", "fp");
        let old = key_for(tmp.path(), "old.mkv", "fp");
        let recent = key_for(tmp.path(), "recent.mkv", "fp");
        insert(&store, &low, 10_000, 1).unwrap();
        insert(&store, &old, 10_000, 5).unwrap();
        insert(&store, &recent, 10_000, 5).unwrap();
        // `recent` is served now; `old` was last served long ago.
        drop(store.lookup(&recent).unwrap());
        store.lock().get_mut(&old.id()).unwrap().meta.last_served_at = Some(1);

        // A 4th entry needs room: the lowest PRIORITY goes first…
        let fourth = key_for(tmp.path(), "fourth.mkv", "fp");
        insert(&store, &fourth, 10_000, 5).unwrap();
        assert!(!store.contains(&low), "lowest priority evicted first");
        assert!(store.contains(&old) && store.contains(&recent) && store.contains(&fourth));

        // …and among equals, the least recently served.
        let fifth = key_for(tmp.path(), "fifth.mkv", "fp");
        insert(&store, &fifth, 10_000, 5).unwrap();
        assert!(!store.contains(&old), "least recently served evicted next");
        assert!(store.contains(&recent));
        assert!(store.stats().bytes <= 100_000);
        assert_eq!(entry_dirs(store.root()).len(), 3);
        assert!(tmp_is_empty(store.root()));
    }

    #[test]
    fn a_newcomer_never_evicts_a_higher_priority_entry() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open_blocking(&tmp.path().join("pre"), 70_000).unwrap();
        let a = key_for(tmp.path(), "a.mkv", "fp");
        let b = key_for(tmp.path(), "b.mkv", "fp");
        insert(&store, &a, 10_000, 10).unwrap();
        insert(&store, &b, 10_000, 10).unwrap();

        let c = key_for(tmp.path(), "c.mkv", "fp");
        assert!(!store.would_admit(&c, 31_000, 1));
        let err = insert(&store, &c, 10_000, 1).unwrap_err();
        assert!(matches!(err, CommitError::OverBudget { .. }), "{err}");
        assert!(store.contains(&a) && store.contains(&b) && !store.contains(&c));
        assert!(
            tmp_is_empty(store.root()),
            "the refused encode is discarded"
        );

        // An entry bigger than the whole budget is refused outright.
        let huge = key_for(tmp.path(), "huge.mkv", "fp");
        assert!(!store.would_admit(&huge, 80_000, 99));
        assert!(matches!(
            insert(&store, &huge, 30_000, 99).unwrap_err(),
            CommitError::OverBudget { .. }
        ));
        // An equal-or-higher newcomer is admitted.
        assert!(store.would_admit(&c, 31_000, 10));
    }

    #[test]
    fn an_entry_being_served_is_never_evicted() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open_blocking(&tmp.path().join("pre"), 70_000).unwrap();
        let a = key_for(tmp.path(), "a.mkv", "fp");
        let b = key_for(tmp.path(), "b.mkv", "fp");
        insert(&store, &a, 10_000, 0).unwrap();
        insert(&store, &b, 10_000, 0).unwrap();
        let lease_a = store.lookup(&a).unwrap();
        let lease_b = store.lookup(&b).unwrap();
        assert_eq!(store.stats().leased, 2);

        // Both are playing: nothing can make room, whatever the priority.
        let c = key_for(tmp.path(), "c.mkv", "fp");
        assert!(matches!(
            insert(&store, &c, 10_000, 100).unwrap_err(),
            CommitError::OverBudget { .. }
        ));
        assert!(lease_a.dir().join("seg_00000.ts").exists());

        // One play ends: that entry (and only that one) becomes evictable.
        drop(lease_b);
        insert(&store, &c, 10_000, 100).unwrap();
        assert!(store.contains(&a), "still being served");
        assert!(!store.contains(&b));
        assert!(lease_a.dir().join("seg_00002.ts").exists());

        // Re-encoding a key that is being served is refused, not swapped under it.
        let err = insert(&store, &a, 10_000, 100).unwrap_err();
        assert!(matches!(err, CommitError::InUse), "{err}");
        assert!(lease_a.dir().join("index.m3u8").exists());
    }

    #[test]
    fn startup_scan_rebuilds_the_index_and_deletes_orphans_and_partials() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("pre");
        let good = key_for(tmp.path(), "good.mkv", "fp");
        let served = key_for(tmp.path(), "served.mkv", "fp");
        {
            let store = Store::open_blocking(&root, BIG).unwrap();
            insert(&store, &good, 10, 3).unwrap();
            insert(&store, &served, 10, 4).unwrap();
            let lease = store.lookup(&served).unwrap();
            store.persist_meta_blocking(lease.id());
            // An encode in flight when the process died.
            let dying = store
                .begin(&key_for(tmp.path(), "dying.mkv", "fp"))
                .unwrap();
            write_complete(dying.dir(), 10);
            std::mem::forget(dying);
        }
        let entries = root.join(ENTRIES_DIR);
        // A directory with segments but no meta (never committed by us).
        std::fs::create_dir_all(entries.join("orphan")).unwrap();
        write_complete(&entries.join("orphan"), 10);
        // A committed-looking entry whose playlist lost its ENDLIST.
        let torn = entries.join("0123456789abcdef0123456789abcdef");
        std::fs::create_dir_all(&torn).unwrap();
        write_complete(&torn, 10);
        std::fs::copy(
            entries.join(good.id()).join(META_NAME),
            torn.join(META_NAME),
        )
        .unwrap();
        // A committed entry with a segment deleted behind our back.
        let holed = key_for(tmp.path(), "holed.mkv", "fp");
        {
            let store = Store::open_blocking(&root, BIG).unwrap();
            assert!(tmp_is_empty(&root), "tmp/ wiped at startup");
            insert(&store, &holed, 10, 0).unwrap();
        }
        std::fs::remove_file(entries.join(holed.id()).join("seg_00001.ts")).unwrap();
        // A stray file.
        std::fs::write(entries.join("stray.txt"), b"x").unwrap();

        let store = Store::open_blocking(&root, BIG).unwrap();
        let mut expect = vec![good.id(), served.id()];
        expect.sort();
        assert_eq!(entry_dirs(&root), expect);
        assert_eq!(store.stats().entries, 2);
        assert!(store.lookup(&holed).is_none());
        // Metadata survived the restart.
        assert_eq!(store.meta(&good).unwrap().priority, 3);
        let m = store.meta(&served).unwrap();
        assert_eq!(m.serve_count, 1);
        assert!(m.last_served_at.is_some());
        assert_eq!(store.stats().leased, 0);
    }

    #[test]
    fn a_lowered_budget_is_enforced_at_startup() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("pre");
        let keep = key_for(tmp.path(), "keep.mkv", "fp");
        let drop_me = key_for(tmp.path(), "drop.mkv", "fp");
        {
            let store = Store::open_blocking(&root, BIG).unwrap();
            insert(&store, &keep, 10_000, 9).unwrap();
            insert(&store, &drop_me, 10_000, 1).unwrap();
        }
        let store = Store::open_blocking(&root, 40_000).unwrap();
        assert!(store.contains(&keep));
        assert!(!store.contains(&drop_me));
        assert_eq!(entry_dirs(&root), vec![keep.id()]);
    }

    #[test]
    fn a_missing_source_does_not_wipe_its_entry() {
        // An unmounted library must not look like "every source changed".
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("pre");
        let key = key_for(tmp.path(), "a.mkv", "fp");
        {
            let store = Store::open_blocking(&root, BIG).unwrap();
            insert(&store, &key, 10, 0).unwrap();
        }
        std::fs::remove_file(tmp.path().join("a.mkv")).unwrap();
        let store = Store::open_blocking(&root, BIG).unwrap();
        assert_eq!(store.stats().entries, 1);
    }

    #[test]
    fn reprioritize_follows_the_queue() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("pre");
        let store = Store::open_blocking(&root, BIG).unwrap();
        let wanted = key_for(tmp.path(), "wanted.mkv", "fp");
        let dropped = key_for(tmp.path(), "dropped.mkv", "fp");
        insert(&store, &wanted, 10, 1).unwrap();
        insert(&store, &dropped, 10, 50).unwrap();
        store.reprioritize_blocking(&HashMap::from([(wanted.id(), 70)]));
        assert_eq!(store.meta(&wanted).unwrap().priority, 70);
        assert_eq!(store.meta(&dropped).unwrap().priority, i64::MIN);
        // Persisted: a restart keeps the order.
        drop(store);
        let store = Store::open_blocking(&root, BIG).unwrap();
        assert_eq!(store.meta(&wanted).unwrap().priority, 70);
        assert_eq!(store.meta(&dropped).unwrap().priority, i64::MIN);
    }

    #[test]
    fn a_low_disk_refuses_new_work_and_gives_stored_titles_back() {
        const GB: u64 = 1 << 30;
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open_blocking(&tmp.path().join("pre"), 100 * GB).unwrap();
        // A 200 GB disk: 20 GB stay free, and below 10 GB titles go.
        let free = |gb: u64| -> SpaceProbe { Arc::new(move |_| Some((gb * GB, 200 * GB))) };
        store.set_space_probe(free(30));
        let kept = key_for(tmp.path(), "a.mkv", "fp");
        let pending = store.begin(&kept).unwrap();
        write_complete(pending.dir(), 10);
        store
            .commit_blocking(pending, EntryExtras::default())
            .unwrap();
        let new = key_for(tmp.path(), "b.mkv", "fp");
        assert_eq!(store.spare(), 10 * GB);
        assert!(store.would_admit(&new, 9 * GB, 5));
        assert!(!store.would_admit(&new, 11 * GB, 5));
        assert!(!store.make_room_blocking(&new, 11 * GB, 5));
        assert!(store.contains(&kept), "a refusal removes nothing");

        store.set_space_probe(free(15));
        assert_eq!(store.spare(), 0);
        assert_eq!(store.relieve_blocking(), 0, "no new work, titles stay");
        store.set_space_probe(free(9));
        // Not from under somebody watching it.
        let lease = store.lookup(&kept).unwrap();
        assert_eq!(store.relieve_blocking(), 0);
        drop(lease);
        assert_eq!(store.relieve_blocking(), 1);
        assert!(!store.contains(&kept));
        // A disk that cannot be read is not written to.
        store.set_space_probe(Arc::new(|_| None));
        assert_eq!(store.spare(), 0);
    }

    #[test]
    fn an_encode_that_stops_early_is_not_stored() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open_blocking(&tmp.path().join("pre"), BIG).unwrap();
        let key = key_for(tmp.path(), "a.mkv", "fp");
        for (source_secs, stored) in [(Some(3600.0), false), (Some(6.5), true)] {
            let pending = store.begin(&key).unwrap();
            write_complete(pending.dir(), 10);
            let extras = EntryExtras {
                source_secs,
                ..EntryExtras::default()
            };
            let done = store.commit_blocking(pending, extras);
            assert_eq!(done.is_ok(), stored, "{done:?}");
        }
    }
}
