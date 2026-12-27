//! Per-source-file sidecar subtitle cache.
//!
//! The sidecar `subtitles.vtt` is extracted by a subtitle-only ffmpeg pass, but
//! Matroska interleaves subtitle packets with the video, so the pass still
//! demuxes the WHOLE file: 42 s for a 7.4 GB UHD WEB-DL on the NAS. A native
//! master may only advertise a subtitle rendition whose file already exists
//! (AVPlayer will not start an item while a selected rendition is unavailable),
//! so an uncached large title plays its first session without subtitles. This
//! cache makes every later play of that file advertise them from 0:00.
//!
//! Keyed and invalidated exactly like [`crate::keyframes`]: by source path plus
//! (mtime, size), and by the subtitle stream index, on the durable scratch disk.
//!
//! Two entry kinds share the directory. The original one holds ONE stream's
//! cues (`<hash(path, index)>.json`, [`load`] / `store`); nothing writes it
//! any more, but entries on disk stay readable so a title cached before the
//! multi-track work keeps its subtitle on the next play. The current one holds
//! the file's whole [`Manifest`] (`m<hash(path)>.json`, [`load_manifest`] /
//! [`store_manifest`] / [`merge_manifest`]): every prepared track at once.
//!
//! The directory is bounded ([`max_bytes`]): after a write the oldest entries
//! are removed until it fits. A removed entry only costs a re-extraction.

use std::path::{Path, PathBuf};

use crate::keyframes::{file_identity, write_atomic};
use crate::subs::Manifest;

/// Scratch subdirectory holding cached WebVTT sidecars. Durable: the boot sweep
/// skips it, as it does the keyframe cache.
pub(crate) const SUBCACHE_DIRNAME: &str = "subcache";

#[derive(serde::Serialize, serde::Deserialize)]
struct CacheEntry {
    /// Absolute source path, verified on read so a hash collision can never
    /// serve one file's subtitles for another.
    path: String,
    mtime_secs: u64,
    mtime_nanos: u32,
    size: u64,
    /// Absolute stream index the cues were extracted from (`-map 0:<index>`).
    source_index: i64,
    /// The complete WebVTT document.
    vtt: String,
}

/// Deterministic cache filename for one subtitle stream of one source file.
fn cache_file(cache_root: &Path, path: &Path, source_index: i64) -> PathBuf {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    path.hash(&mut h);
    source_index.hash(&mut h);
    cache_root.join(format!("{:016x}.json", h.finish()))
}

/// The cached WebVTT for this stream of `path` when present and still valid for
/// the file's current (mtime, size). `None` on any miss, mismatch or IO error.
pub(crate) async fn load(cache_root: &Path, path: &Path, source_index: i64) -> Option<String> {
    let (mtime_secs, mtime_nanos, size) = file_identity(path).await?;
    let bytes = tokio::fs::read(cache_file(cache_root, path, source_index))
        .await
        .ok()?;
    let entry: CacheEntry = serde_json::from_slice(&bytes).ok()?;
    let fresh = entry.path == path.to_string_lossy()
        && entry.mtime_secs == mtime_secs
        && entry.mtime_nanos == mtime_nanos
        && entry.size == size
        && entry.source_index == source_index;
    fresh.then_some(entry.vtt)
}

/// Write a single-stream entry, as releases before the manifest did. Kept for
/// the tests that prove such entries still load.
#[cfg(test)]
pub(crate) async fn store(cache_root: &Path, path: &Path, source_index: i64, vtt: String) {
    let Some((mtime_secs, mtime_nanos, size)) = file_identity(path).await else {
        return;
    };
    let entry = CacheEntry {
        path: path.to_string_lossy().into_owned(),
        mtime_secs,
        mtime_nanos,
        size,
        source_index,
        vtt,
    };
    if let Ok(json) = serde_json::to_vec(&entry) {
        write_atomic(
            cache_root,
            &cache_file(cache_root, path, source_index),
            &json,
        )
        .await;
    }
}

/// Default bound on the whole cache directory. Text tracks are tens of
/// kilobytes each, so this holds a large library; `TRANSCODER_SUBCACHE_MAX_MB`
/// overrides it.
const DEFAULT_MAX_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// One manifest larger than this is not cached at all (a runaway track, not
/// dialogue): the file is simply prepared again next time.
const MAX_ENTRY_BYTES: usize = 64 * 1024 * 1024;

/// Bound on the cache directory, from `TRANSCODER_SUBCACHE_MAX_MB`.
pub(crate) fn max_bytes() -> u64 {
    std::env::var("TRANSCODER_SUBCACHE_MAX_MB")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|mb| *mb > 0)
        .map_or(DEFAULT_MAX_BYTES, |mb| mb.saturating_mul(1024 * 1024))
}

#[derive(serde::Serialize, serde::Deserialize)]
struct ManifestEntry {
    path: String,
    mtime_secs: u64,
    mtime_nanos: u32,
    size: u64,
    manifest: Manifest,
}

/// Cache filename for a source file's whole manifest. The `m` prefix keeps it
/// apart from the single-stream entries, whatever the hashes are.
fn manifest_file(cache_root: &Path, path: &Path) -> PathBuf {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    path.hash(&mut h);
    cache_root.join(format!("m{:016x}.json", h.finish()))
}

/// Serializes read-modify-write on manifests, so two finishing extractions of
/// one file cannot interleave and lose a `complete` manifest.
fn write_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// The cached manifest for `path` when present and still valid for the file's
/// current (mtime, size). `None` on any miss, mismatch or IO error.
pub(crate) async fn load_manifest(cache_root: &Path, path: &Path) -> Option<Manifest> {
    read_manifest(&manifest_file(cache_root, path), path).await
}

async fn read_manifest(from: &Path, path: &Path) -> Option<Manifest> {
    let (mtime_secs, mtime_nanos, size) = file_identity(path).await?;
    let bytes = tokio::fs::read(from).await.ok()?;
    let entry: ManifestEntry = serde_json::from_slice(&bytes).ok()?;
    let fresh = entry.path == path.to_string_lossy()
        && entry.mtime_secs == mtime_secs
        && entry.mtime_nanos == mtime_nanos
        && entry.size == size;
    fresh.then_some(entry.manifest)
}

/// A source file as it was when work on it began: (mtime secs, nanos, size).
/// Read BEFORE extracting and handed back when storing, so cues made from a
/// file that was replaced meanwhile are never filed under the new one.
pub(crate) type SourceIdentity = (u64, u32, u64);

/// See [`SourceIdentity`]. `None` when the file cannot be stat'ed.
pub(crate) async fn source_identity(path: &Path) -> Option<SourceIdentity> {
    file_identity(path).await
}

/// Replace the cached manifest for `path`, whatever was there. Returns whether
/// it was written: not when the file is no longer `made_from`. Callers that
/// may race a better manifest use [`merge_manifest`] instead.
pub(crate) async fn store_manifest(
    cache_root: &Path,
    path: &Path,
    manifest: &Manifest,
    made_from: SourceIdentity,
) -> bool {
    let _guard = write_lock().lock().await;
    let dest = manifest_file(cache_root, path);
    write_manifest(cache_root, &dest, path, manifest, made_from, max_bytes()).await
}

/// Tracks an unfinished preparation already has, apart from the manifest
/// players read, so a long one that is cut off continues instead of starting
/// over.
fn progress_file(cache_root: &Path, path: &Path) -> PathBuf {
    let mut name = std::ffi::OsString::from("p");
    name.push(
        manifest_file(cache_root, path)
            .file_name()
            .unwrap_or_default(),
    );
    cache_root.join(name)
}

pub(crate) async fn store_progress(
    cache_root: &Path,
    path: &Path,
    manifest: &Manifest,
    made_from: SourceIdentity,
) {
    let dest = progress_file(cache_root, path);
    write_manifest(cache_root, &dest, path, manifest, made_from, max_bytes()).await;
}

pub(crate) async fn load_progress(cache_root: &Path, path: &Path) -> Option<Manifest> {
    read_manifest(&progress_file(cache_root, path), path).await
}

pub(crate) async fn clear_progress(cache_root: &Path, path: &Path) {
    let _ = tokio::fs::remove_file(progress_file(cache_root, path)).await;
}

/// Fold `incoming` into whatever is cached for `path` and store the result,
/// which is returned. See [`merge`] for the rules; the point is that a quick
/// first-play extraction finishing late can never replace a completed one.
pub(crate) async fn merge_manifest(
    cache_root: &Path,
    path: &Path,
    incoming: Manifest,
    made_from: SourceIdentity,
) -> Manifest {
    let _guard = write_lock().lock().await;
    let existing = load_manifest(cache_root, path).await;
    let unchanged = existing.as_ref().is_some_and(|e| e.complete) && !incoming.complete;
    let merged = merge(existing, incoming);
    if !unchanged {
        let dest = manifest_file(cache_root, path);
        write_manifest(cache_root, &dest, path, &merged, made_from, max_bytes()).await;
    }
    merged
}

/// Combine a cached manifest with a new one:
/// * a `complete` incoming manifest always wins (the nightly pass re-ran);
/// * an incomplete one never replaces a `complete` one;
/// * two incomplete ones are united by track key, the incoming track winning,
///   in key order of first appearance.
pub(crate) fn merge(existing: Option<Manifest>, incoming: Manifest) -> Manifest {
    let Some(mut existing) = existing else {
        return incoming;
    };
    if incoming.complete {
        return incoming;
    }
    if existing.complete {
        return existing;
    }
    for track in incoming.tracks {
        if let Some((full, version)) = crate::subs::offer::opening_preview_version(&track.key) {
            let older = |key: &str| {
                crate::subs::offer::opening_preview_version(key)
                    .is_some_and(|(base, saved)| base == full && saved <= version)
            };
            if existing.tracks.iter().any(|saved| {
                (saved.key == full && saved.offered())
                    || crate::subs::offer::opening_preview_version(&saved.key)
                        .is_some_and(|(base, v)| base == full && v > version)
            }) {
                continue;
            }
            existing.tracks.retain(|saved| !older(&saved.key));
        } else if track.offered() {
            existing.tracks.retain(|saved| {
                crate::subs::offer::full_key_for_opening_preview(&saved.key)
                    != Some(track.key.as_str())
            });
        }
        match existing.tracks.iter_mut().find(|t| t.key == track.key) {
            Some(slot) => *slot = track,
            None => existing.tracks.push(track),
        }
    }
    existing
}

async fn write_manifest(
    cache_root: &Path,
    dest: &Path,
    path: &Path,
    manifest: &Manifest,
    made_from: SourceIdentity,
    max_bytes: u64,
) -> bool {
    if file_identity(path).await != Some(made_from) {
        tracing::info!(path = %path.display(), "source changed while its subtitles were read; not cached");
        return false;
    }
    let (mtime_secs, mtime_nanos, size) = made_from;
    let entry = ManifestEntry {
        path: path.to_string_lossy().into_owned(),
        mtime_secs,
        mtime_nanos,
        size,
        manifest: manifest.clone(),
    };
    let Ok(json) = serde_json::to_vec(&entry) else {
        return false;
    };
    if json.len() > MAX_ENTRY_BYTES {
        tracing::warn!(bytes = json.len(), "subtitle manifest too large to cache");
        return false;
    }
    write_atomic(cache_root, dest, &json).await;
    prune(cache_root, max_bytes, dest).await;
    tokio::fs::try_exists(dest).await.unwrap_or(false)
}

/// Remove the oldest entries until the directory holds at most `max_bytes`,
/// never the one just written (`keep`).
async fn prune(cache_root: &Path, max_bytes: u64, keep: &Path) {
    let Ok(mut rd) = tokio::fs::read_dir(cache_root).await else {
        return;
    };
    let mut entries = Vec::new();
    let mut total = 0u64;
    while let Ok(Some(entry)) = rd.next_entry().await {
        let Ok(md) = entry.metadata().await else {
            continue;
        };
        if !md.is_file() {
            continue;
        }
        total += md.len();
        let modified = md.modified().unwrap_or(std::time::UNIX_EPOCH);
        entries.push((modified, md.len(), entry.path()));
    }
    if total <= max_bytes {
        return;
    }
    entries.sort();
    for (_, len, path) in entries {
        if total <= max_bytes {
            break;
        }
        if path != keep && tokio::fs::remove_file(&path).await.is_ok() {
            total = total.saturating_sub(len);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::subs::{PreparedTrack, SyncVerdict, TrackSource};

    fn track(index: i64, text: &str) -> PreparedTrack {
        PreparedTrack {
            key: format!("emb-{index}"),
            source: TrackSource::Embedded { index },
            language: Some("eng".into()),
            title: None,
            forced: false,
            sdh: false,
            sync: SyncVerdict::Unchecked {
                reason: "not checked yet".into(),
            },
            cues: 1,
            vtt: format!("WEBVTT\n\n00:00:01.000 --> 00:00:02.000\n{text}\n"),
        }
    }

    fn manifest(complete: bool, tracks: Vec<PreparedTrack>) -> Manifest {
        Manifest {
            tracks,
            complete,
            rule: 0,
        }
    }

    fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join(SUBCACHE_DIRNAME);
        let source = tmp.path().join("movie.mkv");
        std::fs::write(&source, b"source bytes").unwrap();
        (tmp, root, source)
    }

    async fn now(path: &Path) -> SourceIdentity {
        source_identity(path).await.unwrap()
    }

    #[tokio::test]
    async fn cues_of_a_file_replaced_meanwhile_are_not_filed_under_the_new_one() {
        let (_tmp, root, source) = fixture();
        let before = now(&source).await;
        std::fs::write(&source, b"a different film altogether").unwrap();
        let old = manifest(true, vec![track(2, "the old film")]);

        assert!(!store_manifest(&root, &source, &old, before).await);
        merge_manifest(&root, &source, old, before).await;
        assert!(load_manifest(&root, &source).await.is_none());
    }

    #[tokio::test]
    async fn progress_is_kept_apart_from_what_players_read() {
        let (_tmp, root, source) = fixture();
        let half = manifest(false, vec![track(2, "half")]);
        store_progress(&root, &source, &half, now(&source).await).await;
        assert!(load_manifest(&root, &source).await.is_none());
        assert_eq!(load_progress(&root, &source).await, Some(half));
        clear_progress(&root, &source).await;
        assert!(load_progress(&root, &source).await.is_none());
    }

    #[tokio::test]
    async fn a_whole_manifest_round_trips_and_misses_once_the_file_changes() {
        let (_tmp, root, source) = fixture();
        let stored = manifest(false, vec![track(2, "Hi"), track(3, "Hola")]);

        assert!(store_manifest(&root, &source, &stored, now(&source).await).await);
        assert_eq!(load_manifest(&root, &source).await, Some(stored));
        assert!(
            !root.join("x.json.tmp").exists()
                && std::fs::read_dir(&root).unwrap().all(|e| !e
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .ends_with(".tmp")),
            "the temporary file is renamed away"
        );

        std::fs::write(&source, b"a re-grabbed, longer source").unwrap();
        assert!(load_manifest(&root, &source).await.is_none());
    }

    #[tokio::test]
    async fn a_single_stream_entry_written_before_manifests_still_loads() {
        let (_tmp, root, source) = fixture();
        store(&root, &source, 2, "WEBVTT\n".into()).await;

        assert!(
            load_manifest(&root, &source).await.is_none(),
            "an old entry is not a manifest"
        );
        store_manifest(
            &root,
            &source,
            &manifest(false, vec![track(3, "Hola")]),
            now(&source).await,
        )
        .await;

        assert_eq!(load(&root, &source, 2).await.as_deref(), Some("WEBVTT\n"));
    }

    #[test]
    fn merge_never_downgrades_a_complete_manifest() {
        let complete = manifest(true, vec![track(2, "checked")]);
        let quick = manifest(false, vec![track(2, "quick"), track(3, "quick")]);

        assert_eq!(merge(Some(complete.clone()), quick.clone()), complete);
        assert_eq!(merge(Some(quick.clone()), complete.clone()), complete);
        assert_eq!(merge(None, quick.clone()), quick);
        let rerun = manifest(true, vec![track(3, "rerun")]);
        assert_eq!(merge(Some(complete), rerun.clone()), rerun);
    }

    #[test]
    fn merging_two_incomplete_manifests_unites_their_tracks() {
        let first = manifest(false, vec![track(2, "old"), track(3, "kept")]);
        let second = manifest(false, vec![track(4, "new"), track(2, "newer")]);

        let merged = merge(Some(first), second);

        assert!(!merged.complete);
        let keys: Vec<&str> = merged.tracks.iter().map(|t| t.key.as_str()).collect();
        assert_eq!(keys, ["emb-2", "emb-3", "emb-4"]);
        assert!(merged.tracks[0].vtt.contains("newer"));
    }

    #[test]
    fn newer_picture_preview_survives_late_updates_until_full_track_arrives() {
        let picture = |key: &str| {
            let mut prepared = track(2, key);
            prepared.source = TrackSource::Ocr { index: 2 };
            prepared.key = key.into();
            manifest(false, vec![prepared])
        };
        let old = picture("opening-ocr-2-r2000");
        let new = picture("opening-ocr-2-r5000");
        let full = picture("ocr-2");

        assert_eq!(merge(Some(old.clone()), new.clone()), new);
        assert_eq!(merge(Some(new.clone()), old), new);
        assert_eq!(merge(Some(new.clone()), full.clone()), full);
        assert_eq!(merge(Some(full.clone()), new), full);
    }

    #[tokio::test]
    async fn a_late_quick_extraction_does_not_replace_the_stored_complete_manifest() {
        let (_tmp, root, source) = fixture();
        let complete = manifest(true, vec![track(2, "checked")]);
        store_manifest(&root, &source, &complete, now(&source).await).await;

        let kept = merge_manifest(
            &root,
            &source,
            manifest(false, vec![track(2, "quick")]),
            now(&source).await,
        )
        .await;

        assert_eq!(kept, complete);
        assert_eq!(load_manifest(&root, &source).await, Some(complete));
    }

    #[tokio::test]
    async fn the_directory_is_pruned_oldest_first_and_keeps_the_new_entry() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join(SUBCACHE_DIRNAME);
        let mut sources = Vec::new();
        for n in 0..3 {
            let source = tmp.path().join(format!("movie{n}.mkv"));
            std::fs::write(&source, b"source bytes").unwrap();
            sources.push(source);
        }
        let one = manifest(false, vec![track(2, &"x".repeat(2_000))]);
        assert!(
            write_manifest(
                &root,
                &manifest_file(&root, &sources[0]),
                &sources[0],
                &one,
                now(&sources[0]).await,
                u64::MAX
            )
            .await
        );
        assert!(
            write_manifest(
                &root,
                &manifest_file(&root, &sources[1]),
                &sources[1],
                &one,
                now(&sources[1]).await,
                u64::MAX
            )
            .await
        );
        // Age the first two so the order does not depend on timestamp resolution.
        for (n, source) in sources.iter().take(2).enumerate() {
            let old = std::time::SystemTime::now() - std::time::Duration::from_secs(600 - n as u64);
            std::fs::File::options()
                .write(true)
                .open(manifest_file(&root, source))
                .unwrap()
                .set_modified(old)
                .unwrap();
        }

        // Room for two entries: writing a third evicts the oldest only.
        assert!(
            write_manifest(
                &root,
                &manifest_file(&root, &sources[2]),
                &sources[2],
                &one,
                now(&sources[2]).await,
                5_000
            )
            .await
        );

        assert!(load_manifest(&root, &sources[0]).await.is_none());
        assert!(load_manifest(&root, &sources[1]).await.is_some());
        assert!(load_manifest(&root, &sources[2]).await.is_some());
    }

    #[tokio::test]
    async fn a_missing_source_stores_no_manifest() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join(SUBCACHE_DIRNAME);
        let gone = tmp.path().join("gone.mkv");

        assert!(!store_manifest(&root, &gone, &manifest(true, vec![]), (0, 0, 0)).await);
        assert!(!root.exists());
    }

    #[tokio::test]
    async fn stored_vtt_loads_for_the_same_file_and_stream_only() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join(SUBCACHE_DIRNAME);
        let source = tmp.path().join("movie.mkv");
        std::fs::write(&source, b"source bytes").unwrap();

        store(
            &root,
            &source,
            2,
            "WEBVTT\n\n00:01.000 --> 00:02.000\nHi\n".into(),
        )
        .await;

        assert_eq!(
            load(&root, &source, 2).await.as_deref(),
            Some("WEBVTT\n\n00:01.000 --> 00:02.000\nHi\n")
        );
        assert!(
            load(&root, &source, 3).await.is_none(),
            "another stream index is a miss"
        );
    }

    #[tokio::test]
    async fn a_changed_source_file_misses() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join(SUBCACHE_DIRNAME);
        let source = tmp.path().join("movie.mkv");
        std::fs::write(&source, b"source bytes").unwrap();
        store(&root, &source, 2, "WEBVTT\n".into()).await;

        std::fs::write(&source, b"a re-grabbed, longer source").unwrap();

        assert!(
            load(&root, &source, 2).await.is_none(),
            "size changed: stale cues must not be served"
        );
    }

    #[tokio::test]
    async fn a_missing_source_neither_stores_nor_loads() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join(SUBCACHE_DIRNAME);
        let source = tmp.path().join("gone.mkv");

        store(&root, &source, 2, "WEBVTT\n".into()).await;

        assert!(load(&root, &source, 2).await.is_none());
        assert!(
            !root.exists(),
            "nothing is written for a source that cannot be stat'ed"
        );
    }
}
