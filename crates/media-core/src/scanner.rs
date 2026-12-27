//! Library scanner. Walks the configured roots, probes new/changed files
//! with ffprobe, classifies them via `filename::parse_filename`, and upserts
//! `media_files` + `movies`/`shows`/`episodes`.
//!
//! OWNER: agent B. Implement `scan_once`. Use `walkdir` to enumerate video
//! files (mkv, mp4, m4v, mov, avi, ts, webm). Skip files already present
//! with an unchanged `(path, size_bytes, mtime)` — reprobing is the slow
//! part. For new/changed files: probe → insert/replace `media_files` →
//! classify name → upsert into `movies` or `shows`+`episodes`. TMDB enrich
//! is best-effort and must never fail the scan. Return a [`ScanReport`].
//! Target: a 100-file fixture library scans in < 5s (§ success criteria).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Utc};
use walkdir::WalkDir;

use crate::config::{LibraryRoot, SecondReading};
use crate::db::Db;
use crate::error::AppError;
use crate::filename::{self, ParsedName};
use crate::models::FileProbe;
use crate::probe;
use crate::tmdb::{TmdbClient, TmdbEpisode, TmdbFetch, TmdbMatch};
use crate::tmdb_split::SplitChain;

mod audiobooks;
mod episode_order;
mod episode_slots;
pub(crate) mod fix_match;
mod lookup;
mod music;
mod photos;
mod prune;
pub(crate) mod refresh;
pub(crate) mod second_reading;
mod show_matches;
pub mod text_gate;
mod video_index;
mod youtube;

pub use audiobooks::*;
pub use episode_order::*;
use episode_slots::*;
use lookup::*;
pub use music::*;
pub use photos::*;
pub use show_matches::*;
pub use video_index::*;
pub use youtube::*;

#[derive(Debug, Default, Clone, serde::Serialize)]
pub struct ScanReport {
    /// TMDB HTTP requests made during the scan, and how many were searches.
    /// A steady scan of a settled library makes none; a nonzero count on an
    /// unchanged library is a regression worth chasing.
    pub tmdb_requests: usize,
    pub tmdb_searches: usize,
    pub files_seen: usize,
    pub files_added: usize,
    pub files_updated: usize,
    pub movies: usize,
    pub episodes: usize,
    pub enriched: usize,
    /// Unchanged files whose movie/episode row still lacked TMDB metadata and
    /// was successfully backfilled this pass (no reprobe).
    pub backfilled: usize,
    /// `media_files` rows removed because their file vanished from disk (the
    /// delete cascades the backing movies/episodes rows).
    pub files_removed: usize,
    /// Watch-state rows reaped because their movie/episode no longer exists.
    pub watch_orphans_removed: usize,
    /// Video files skipped because their canonical path (symlinks resolved)
    /// escapes every configured library root. `stream_file` refuses to serve
    /// such paths (path_within_roots), so indexing them would create
    /// permanently unplayable rows.
    pub files_skipped_outside_roots: usize,
    /// Video files skipped because their name/path is not valid UTF-8 (the
    /// DB stores paths as TEXT, so they cannot be indexed). Surfaced so a
    /// library gap is explainable from the scan report instead of the file
    /// just silently never appearing.
    pub files_skipped_non_utf8: usize,
    /// Library candidates whose basename is byte/char-reversed by an upstream
    /// renamer (see [`filename::is_corrupt_reversed`]). Classification refuses
    /// to guess these — correctly — but that left whole seasons permanently
    /// invisible with the only trace a WARN in ephemeral logs. Counted here so a
    /// library-health view (`GET /scan/status` → `last_report`) can flag them.
    pub files_refused_corrupt: usize,
    /// The actual paths behind `files_refused_corrupt`, capped at
    /// [`REFUSED_CORRUPT_PATHS_CAP`], so an operator can see exactly which files
    /// to rename on disk and rescan rather than diffing the whole tree.
    pub refused_corrupt_paths: Vec<String>,
    /// Files whose ffprobe failed this pass (fresh failure OR a still-cooling
    /// prior failure). Unlike `errors` — which also aggregates walk/stat/backfill
    /// failures — this isolates the probe-failure class so a library-health view
    /// can name the exact files (e.g. the 11 Mandalorian/Wednesday rips) instead
    /// of an anonymous count.
    pub probe_failures: usize,
    /// The actual paths behind `probe_failures`, capped at
    /// [`PROBE_FAILED_PATHS_CAP`], each with its `ProbeError` variant so the root
    /// cause (timeout vs non-zero exit) is diagnosable from `GET /scan/status`.
    pub probe_failed_paths: Vec<String>,
    /// Folders and files the server's user is not allowed to read (a closed NAS
    /// share), so whatever is in them is missing from the library.
    pub unreadable: usize,
    /// The first of those paths, for the message an administrator sees.
    pub unreadable_sample: Option<String>,
    pub errors: usize,
}

impl ScanReport {
    fn note_unreadable(&mut self, path: &str) {
        self.unreadable += 1;
        self.unreadable_sample.get_or_insert_with(|| path.into());
        self.errors += 1;
    }
}

/// Upper bound on how many refused-corrupt paths [`ScanReport`] carries. The
/// count in `files_refused_corrupt` stays exact; the sampled path list is
/// bounded so a pathological tree of reversed names can't bloat the scan-status
/// row (mirrors the "warn on the first escapee only" restraint in the walk).
const REFUSED_CORRUPT_PATHS_CAP: usize = 100;

/// Upper bound on how many probe-failed paths [`ScanReport`] carries, mirroring
/// [`REFUSED_CORRUPT_PATHS_CAP`]. The `probe_failures` count stays exact; the
/// sampled path list is bounded so a pathological tree can't bloat scan-status.
const PROBE_FAILED_PATHS_CAP: usize = 100;

/// How long a failed ffprobe is cached before the file may be re-probed. Sized
/// in days like the TMDB episode negcache: a corrupt/truncated container is
/// effectively permanent (it never self-heals), so a long cooldown eliminates
/// the per-scan re-probe storm while a rare repair still recovers on a monthly
/// cadence — and a re-encode (new size/mtime) bypasses the cooldown entirely.
const PROBE_LOOKUP_COOLDOWN_DAYS: i64 = 30;

/// After this many failed probes (each at least a cooldown apart) the file is
/// treated as permanently unprobeable and skipped, bounding the worst case to
/// ~6 monthly retries rather than forever.
const PROBE_LOOKUP_MAX_ATTEMPTS: i64 = 6;

/// One candidate video file collected by the blocking walk phase.
struct WalkedFile {
    root_kind: crate::filename::RootKind,
    path: std::path::PathBuf,
    path_str: String,
    name: String,
    size_bytes: i64,
    mtime: String,
}

/// Result of enumerating all roots: the candidate files plus the
/// `files_seen`/`errors` accounting accumulated during the walk.
struct WalkOutcome {
    files: Vec<WalkedFile>,
    files_seen: usize,
    errors: usize,
    /// Roots whose directory existed AND whose walk completed without a single
    /// I/O error. Only paths under these roots are eligible for the
    /// missing-file prune: an unmounted/failed root yields 0 files, and
    /// pruning against that view would wipe the whole catalog (cascading
    /// movies/episodes and then the watch-state GC) for a transient mount
    /// hiccup.
    prunable_roots: Vec<std::path::PathBuf>,
    /// Files whose canonical path escapes every root (see
    /// [`ScanReport::files_skipped_outside_roots`]).
    files_outside_roots: usize,
    /// Video files with a non-UTF-8 name/path (see
    /// [`ScanReport::files_skipped_non_utf8`]).
    files_non_utf8: usize,
    /// Reversed/corrupt-basename library candidates (see
    /// [`ScanReport::files_refused_corrupt`]).
    files_refused_corrupt: usize,
    /// Sampled paths behind `files_refused_corrupt`, capped at
    /// [`REFUSED_CORRUPT_PATHS_CAP`].
    refused_corrupt_paths: Vec<String>,
    /// Folders the walk was not allowed into (see [`ScanReport::unreadable`]).
    unreadable: Vec<String>,
}

/// Enumerate every video file under `roots`. Pure blocking FS work (WalkDir +
/// stat) — must run inside `spawn_blocking`, never directly on the async
/// runtime where it would starve other tasks for the duration of a large walk.
fn walk_roots(roots: &[LibraryRoot]) -> WalkOutcome {
    let mut out = WalkOutcome {
        files: Vec::new(),
        files_seen: 0,
        errors: 0,
        prunable_roots: Vec::new(),
        files_outside_roots: 0,
        files_non_utf8: 0,
        files_refused_corrupt: 0,
        refused_corrupt_paths: Vec::new(),
        unreadable: Vec::new(),
    };

    // Canonical forms of every existing root, for the symlink-containment
    // check below. Mirrors `routes::path_within_roots`: the scanner follows
    // symlinks, but `stream_file` refuses any path that canonicalizes outside
    // all roots — indexing such a file would create a permanently unplayable
    // row, so it is skipped here instead (a symlink resolving into ANOTHER
    // configured root is fine on both sides).
    let canon_roots: Vec<std::path::PathBuf> = roots
        .iter()
        .filter_map(|r| std::fs::canonicalize(&r.path).ok())
        .collect();
    // Warn loudly on the first escapee only; the rest are counted (a tree of
    // thousands of out-of-root symlinks must not flood the log every scan).
    let mut warned_outside_roots = false;

    for root in roots {
        // A configured root whose directory is missing (unmounted volume,
        // typo'd MEDIA_LIBRARY_PATHS) must NOT be treated as "everything was
        // deleted". Skip it loudly and keep it out of the prune set.
        if !root.path.is_dir() {
            tracing::error!(
                root = %root.path.display(),
                "library root missing or not a directory; skipping walk AND \
                 excluding it from the missing-file prune (its rows are kept)"
            );
            out.errors += 1;
            continue;
        }

        let root_kind = root.kind;
        // I/O errors local to THIS root; any error disqualifies the root from
        // the prune pass (an incomplete enumeration cannot prove deletion).
        let mut root_errors = 0usize;
        let first = out.files.len();
        for entry in WalkDir::new(&root.path).follow_links(true) {
            let entry = match entry {
                Ok(e) => e,
                Err(e) => {
                    tracing::warn!("walk error under {}: {e}", root.path.display());
                    let denied = e.io_error().map(std::io::Error::kind)
                        == Some(std::io::ErrorKind::PermissionDenied);
                    if denied && let Some(path) = e.path() {
                        out.unreadable.push(path.display().to_string());
                    }
                    root_errors += 1;
                    continue;
                }
            };

            if !entry.file_type().is_file() {
                continue;
            }

            // Non-UTF-8 names/paths cannot be indexed (paths are stored as
            // TEXT), but they used to vanish without a trace. Count them so a
            // missing title is explainable from the scan report. They are NOT
            // root errors: the condition is permanent (not a transient I/O
            // failure), the path can never be in the DB, and treating it as an
            // error would permanently disqualify the root from pruning.
            let name = match entry.file_name().to_str() {
                Some(n) => n.to_string(),
                None => {
                    // Only count names that LOOK like video files (judged on
                    // the lossy form) — arbitrary non-UTF-8 junk stays silent,
                    // matching the is_video_file filter for UTF-8 names.
                    let lossy = entry.file_name().to_string_lossy().into_owned();
                    if is_video_file(&lossy) {
                        tracing::warn!(
                            "non-utf8 file name skipped (cannot be indexed): {}",
                            entry.path().display()
                        );
                        out.files_non_utf8 += 1;
                    }
                    continue;
                }
            };
            if !is_video_file(&name) {
                continue;
            }

            let entry_path = entry.path();

            // Bonus-content directories (Plex local-extras conventions, plus
            // Plex's own "Plex Versions" transcode cache) never hold a movie
            // or episode of their own. Indexing them filled the catalog with
            // TMDB-matched phantoms ("Trailer.mkv" → 'Trailer Thrills' 1937)
            // and pointed real titles at Optimized-for-TV copies.
            if in_extras_dir(entry_path, &root.path) || is_sample_file(&name) {
                continue;
            }

            let path_str = match entry_path.to_str() {
                Some(p) => p.to_string(),
                None => {
                    // Valid-UTF-8 video name under a non-UTF-8 directory.
                    tracing::warn!(
                        "non-utf8 path skipped (cannot be indexed): {}",
                        entry_path.display()
                    );
                    out.files_non_utf8 += 1;
                    continue;
                }
            };

            out.files_seen += 1;

            // Containment: skip files whose canonical path (symlinks resolved)
            // escapes every configured root — stream_file would refuse them.
            match std::fs::canonicalize(entry_path) {
                Ok(canon) => {
                    if !canon_roots.iter().any(|r| canon.starts_with(r)) {
                        if !warned_outside_roots {
                            tracing::warn!(
                                path = %entry_path.display(),
                                resolves_to = %canon.display(),
                                "file resolves outside all library roots; skipping \
                                 (unservable — further escapees this scan are counted silently)"
                            );
                            warned_outside_roots = true;
                        }
                        out.files_outside_roots += 1;
                        continue;
                    }
                }
                Err(e) => {
                    tracing::warn!("canonicalize failed for {path_str}: {e}");
                    root_errors += 1;
                    continue;
                }
            }

            let (size_bytes, mtime) = match file_stat(entry_path) {
                Ok(stat) => stat,
                Err(e) => {
                    tracing::warn!("stat failed for {path_str}: {e}");
                    root_errors += 1;
                    continue;
                }
            };

            // A byte/char-reversed basename (upstream-renamer corruption) will
            // be refused by classify() and never produce a movie/episode row —
            // the file is a real library candidate that stays invisible. Count
            // it (and sample its path) so a library-health view can surface the
            // rename-and-rescan action instead of the loss being buried in logs.
            // The file is still pushed so the normal pipeline (and prune) treat
            // it exactly as before; this only ADDS the surfacing.
            if filename::is_corrupt_reversed(&name) {
                out.files_refused_corrupt += 1;
                if out.refused_corrupt_paths.len() < REFUSED_CORRUPT_PATHS_CAP {
                    out.refused_corrupt_paths.push(path_str.clone());
                }
            }

            out.files.push(WalkedFile {
                root_kind,
                path: entry_path.to_path_buf(),
                path_str,
                name,
                size_bytes,
                mtime,
            });
        }

        if root_errors == 0 {
            if prune::populated(&root.path, out.files.len() - first) {
                out.prunable_roots.push(root.path.clone());
            }
        } else {
            tracing::error!(
                root = %root.path.display(),
                errors = root_errors,
                "walk of library root hit I/O errors; excluding it from the \
                 missing-file prune this pass (its rows are kept)"
            );
        }
        out.errors += root_errors;
    }
    prune::protect_submounts(
        &mut out.prunable_roots,
        roots.iter().map(|r| r.path.as_path()),
    );
    out
}

/// Run one full scan pass over `roots`, mutating `db`. The current root's
/// [`RootKind`](crate::filename::RootKind) is authoritative for classification,
/// and `tmdb` is consulted best-effort for enrichment (never fails the scan).
/// Ends with a reconciliation pass: rows whose file vanished from disk are
/// removed (a rename is the old row pruned + the new path indexed) and
/// orphaned watch-state rows are reaped.
pub async fn scan_once(
    db: &Db,
    roots: &[LibraryRoot],
    tmdb: &TmdbClient,
) -> Result<ScanReport, AppError> {
    // Production probes with the installed `ffprobe`. The binary is threaded so
    // the crit-2 100-file timing harness can drive scan_once end-to-end against
    // a deterministic stub (see `scan_once_100_file_library_under_5s`).
    scan_once_with_probe_bin(db, roots, tmdb, "ffprobe").await
}

pub(crate) async fn scan_once_with_probe_bin(
    db: &Db,
    roots: &[LibraryRoot],
    tmdb: &TmdbClient,
    ffprobe_bin: &str,
) -> Result<ScanReport, AppError> {
    let mut report = ScanReport::default();
    // Show picks are memoized per scan; nothing from the last one carries over.
    tmdb.begin_scan();
    let requests_before = tmdb.request_counts();

    // The walk + per-file stat is blocking FS I/O; run it off the runtime.
    let roots_owned = roots.to_vec();
    let walk = tokio::task::spawn_blocking(move || walk_roots(&roots_owned))
        .await
        .map_err(|e| AppError::Internal(format!("walk task failed: {e}")))?;
    report.files_seen = walk.files_seen;
    report.errors = walk.errors;
    report.files_skipped_outside_roots = walk.files_outside_roots;
    report.files_skipped_non_utf8 = walk.files_non_utf8;
    report.files_refused_corrupt = walk.files_refused_corrupt;
    report.refused_corrupt_paths = walk.refused_corrupt_paths;
    report.unreadable = walk.unreadable.len();
    report.unreadable_sample = walk.unreadable.into_iter().next();
    if report.files_refused_corrupt > 0 {
        // One summary line per scan (not per-file): the actionable set also
        // rides the ScanReport into `GET /scan/status` → `last_report`.
        tracing::warn!(
            refused = report.files_refused_corrupt,
            sample = ?report.refused_corrupt_paths,
            "library-health: reversed/corrupt basenames refused classification; \
             rename them on disk and rescan to recover these titles"
        );
    }

    for file in &walk.files {
        let path_str = &file.path_str;
        // Skip reprobing unchanged files — probing is the slow path. But an
        // unchanged file whose movie/episode row was indexed before TMDB
        // enrichment existed still carries NULL metadata forever, since the
        // old skip just `continue`d. Run a probe-free backfill: classify the
        // name and, only when the row is missing metadata, hit TMDB and
        // upsert against the already-stored file. Files that are already
        // enriched do zero network work.
        match existing_stat(db, path_str).await {
            Ok(Some((prev_size, prev_mtime)))
                if prev_size == file.size_bytes && prev_mtime == file.mtime =>
            {
                let parsed = filed_reading(
                    db,
                    tmdb.second_reading(),
                    file.root_kind,
                    &file.path,
                    &file.name,
                )
                .await?;
                match backfill_metadata(db, path_str, &parsed, tmdb).await {
                    Ok(true) => report.backfilled += 1,
                    Ok(false) => {}
                    Err(e) => {
                        tracing::warn!("backfill failed for {path_str}: {e}");
                        report.errors += 1;
                    }
                }
                continue;
            }
            Ok(existing) => {
                let is_update = existing.is_some();
                // Not allowed to read it: that is no fault of the file, and it
                // ends when the permissions are fixed, which changes neither
                // size nor mtime. So it must not enter the probe negative cache.
                if std::fs::File::open(&file.path)
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied)
                {
                    report.note_unreadable(path_str);
                    continue;
                }
                // Probe negative cache: a file whose ffprobe recently failed with
                // the SAME (size, mtime) is not re-probed until the cooldown —
                // this is what stops the 11 corrupt Mandalorian/Wednesday rips
                // from costing up to 30s each on every scan forever. A re-encoded
                // file (changed stat) probes immediately. Surface it either way.
                if !probe_lookup_due(db, path_str, file.size_bytes, &file.mtime, Utc::now()).await?
                {
                    report.probe_failures += 1;
                    if report.probe_failed_paths.len() < PROBE_FAILED_PATHS_CAP {
                        report.probe_failed_paths.push(path_str.clone());
                    }
                    continue;
                }
                let probe_result = probe::ffprobe_with_bin(ffprobe_bin, &file.path).await;
                let probed = match probe_result {
                    Ok(p) => p,
                    Err(e) => {
                        // Log the ProbeError variant (Timeout vs non-zero exit +
                        // stderr) so the root cause is diagnosable, stamp the
                        // negcache to stop the per-scan re-probe, and surface the
                        // path in the library-health report.
                        tracing::warn!(
                            target: "media_core::scanner",
                            path = %path_str,
                            error = %e,
                            "ffprobe failed; caching to skip re-probe until cooldown"
                        );
                        record_probe_failure(
                            db,
                            path_str,
                            file.size_bytes,
                            &file.mtime,
                            &e.to_string(),
                            Utc::now(),
                        )
                        .await?;
                        report.probe_failures += 1;
                        if report.probe_failed_paths.len() < PROBE_FAILED_PATHS_CAP {
                            report.probe_failed_paths.push(path_str.clone());
                        }
                        report.errors += 1;
                        continue;
                    }
                };
                // Successful probe: clear any stale probe-failure negcache row.
                clear_probe_failure(db, path_str).await?;
                let parsed = filed_reading(
                    db,
                    tmdb.second_reading(),
                    file.root_kind,
                    &file.path,
                    &file.name,
                )
                .await?;
                match index_file(
                    db,
                    path_str,
                    file.size_bytes,
                    &file.mtime,
                    &probed,
                    &parsed,
                    tmdb,
                )
                .await
                {
                    Ok(enriched) => {
                        if is_update {
                            report.files_updated += 1;
                        } else {
                            report.files_added += 1;
                        }
                        if enriched {
                            report.enriched += 1;
                        }
                        match parsed {
                            ParsedName::Movie { .. } => report.movies += 1,
                            ParsedName::Episode { .. } => report.episodes += 1,
                            ParsedName::Unknown => {}
                        }
                    }
                    Err(e) => {
                        tracing::warn!("index failed for {path_str}: {e}");
                        report.errors += 1;
                    }
                }
            }
            Err(e) => {
                tracing::warn!("lookup failed for {path_str}: {e}");
                report.errors += 1;
            }
        }
    }

    // Reconciliation: prune rows whose backing file no longer exists, then
    // reap watch-state orphans (the polymorphic media_kind/media_id pair has
    // no SQL FK, so a cascade cannot do this). Skipped entirely when no roots
    // are configured (dev/tests) — an empty config must never empty the DB.
    // Pruning is further restricted to roots whose walk was HEALTHY (directory
    // existed, zero I/O errors): an unmounted MEDIA_LIBRARY_PATHS volume
    // enumerates as 0 files, and pruning against that view would delete every
    // media_files row, cascade-destroy movies/episodes, and let the
    // watch-state GC reap all progress — for a transient mount failure.
    if !walk.prunable_roots.is_empty() {
        match prune_missing_files(db, &walk.prunable_roots).await {
            Ok(removed) => report.files_removed = removed,
            Err(e) => {
                tracing::warn!("prune of deleted files failed: {e}");
                report.errors += 1;
            }
        }
        match gc_orphan_watch_state(db).await {
            Ok(reaped) => report.watch_orphans_removed = reaped as usize,
            Err(e) => {
                tracing::warn!("watch-state GC failed: {e}");
                report.errors += 1;
            }
        }
    }

    // Wrong-series matches: re-decide every show not yet checked under the
    // current rule against its folder (zero requests once all are checked),
    // then fold stale rows and files filed under the wrong show (local only).
    // Before the split pass, which re-decides the chain of a re-matched show.
    match reconcile_show_matches(db, tmdb).await {
        Ok(rematch)
            if rematch.checked
                + rematch.folded
                + rematch.strays_moved
                + rematch.strays_repointed
                + rematch.orphans_attached
                + rematch.reslotted
                + rematch.retitled
                + rematch.rekeyed
                + rematch.absolute_placed
                + rematch.title_repointed
                + rematch.emptied
                > 0 =>
        {
            tracing::info!(
                checked = rematch.checked,
                rematched = rematch.rematched,
                merged = rematch.merged,
                episodes = rematch.episodes,
                transient = rematch.transient,
                folded = rematch.folded,
                strays_moved = rematch.strays_moved,
                strays_repointed = rematch.strays_repointed,
                orphans_attached = rematch.orphans_attached,
                reslotted = rematch.reslotted,
                retitled = rematch.retitled,
                rekeyed = rematch.rekeyed,
                absolute_placed = rematch.absolute_placed,
                title_repointed = rematch.title_repointed,
                emptied = rematch.emptied,
                "show re-match pass complete"
            )
        }
        Ok(_) => {}
        Err(e) => {
            tracing::warn!("show re-match pass failed: {e}");
            report.errors += 1;
        }
    }

    // Split TMDB shows: decide stale chains and re-enrich episodes labelled
    // from the wrong entry (zero requests once every show is decided).
    // The second reading's list: drop what no longer applies, apply the
    // listed films under `on`, and say how many proposals stand.
    if let Err(e) = second_reading::settle(db, tmdb).await {
        tracing::warn!("second reading settle failed: {e}");
        report.errors += 1;
    }

    match reconcile_split_shows(db, tmdb).await {
        Ok(split) if split.checked > 0 => tracing::info!(
            checked = split.checked,
            rechained = split.rechained,
            episodes = split.episodes,
            transient = split.transient,
            "split-show pass complete"
        ),
        Ok(_) => {}
        Err(e) => {
            tracing::warn!("split-show pass failed: {e}");
            report.errors += 1;
        }
    }

    // TVDB-ordered shows: decide stale episode orders and re-enrich episodes
    // looked up at the wrong TMDB numbering (zero requests once decided).
    match reconcile_episode_groups(db, tmdb).await {
        Ok(groups) if groups.checked > 0 => tracing::info!(
            checked = groups.checked,
            regrouped = groups.regrouped,
            episodes = groups.episodes,
            transient = groups.transient,
            "episode-order pass complete"
        ),
        Ok(_) => {}
        Err(e) => {
            tracing::warn!("episode-order pass failed: {e}");
            report.errors += 1;
        }
    }

    // Rows TMDB titles "Episode 3", or not at all, take their file name's
    // title (no TMDB request).
    match title_placeholders_by_name(db).await {
        Ok(rows) if rows > 0 => tracing::info!(rows, "placeholder titles taken from file names"),
        Ok(_) => {}
        Err(e) => {
            tracing::warn!("placeholder-title pass failed: {e}");
            report.errors += 1;
        }
    }

    if report.probe_failures > 0 {
        // One summary line per scan: the actionable set (with per-file
        // ProbeError variants) also rides the ScanReport into
        // `GET /scan/status` → `last_report`.
        tracing::warn!(
            probe_failures = report.probe_failures,
            sample = ?report.probe_failed_paths,
            "library-health: files whose ffprobe failed are excluded from the \
             library; inspect/re-encode them on disk (a re-encode is re-probed \
             immediately, an unchanged file after the cooldown)"
        );
    }

    let requests_after = tmdb.request_counts();
    report.tmdb_requests = requests_after.0 - requests_before.0;
    report.tmdb_searches = requests_after.1 - requests_before.1;
    Ok(report)
}

/// Delete every `media_files` row whose path no longer exists on disk, or now
/// sits in a directory the walk skips ([`in_extras_dir`]). The
/// delete cascades the backing `movies`/`episodes` rows (file_id ON DELETE
/// CASCADE); shows left with zero episodes are swept afterwards so the
/// library never lists an empty series. Returns the number of file rows
/// removed.
///
/// Only rows under `prunable_roots` — roots whose directory existed and whose
/// walk completed without I/O errors — are candidates. Rows under a missing or
/// errored root are deliberately retained: an unmounted volume looks exactly
/// like "every file was deleted", and acting on that view destroys the catalog
/// and all watch state. With no healthy roots, nothing is pruned.
async fn prune_missing_files(
    db: &Db,
    prunable_roots: &[std::path::PathBuf],
) -> Result<usize, AppError> {
    if prunable_roots.is_empty() {
        tracing::warn!("no healthy library roots this pass; skipping missing-file prune");
        return Ok(0);
    }

    let rows: Vec<(i64, String)> = sqlx::query_as("SELECT id, path FROM media_files")
        .fetch_all(&db.pool)
        .await?;

    // Existence probes are blocking FS I/O; batch them off the runtime.
    let roots = prunable_roots.to_vec();
    let missing: Vec<i64> = tokio::task::spawn_blocking(move || {
        prune::missing(&roots, rows, |path, root| {
            in_extras_dir(path, root)
                || path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(is_sample_file)
        })
    })
    .await
    .map_err(|e| AppError::Internal(format!("prune task failed: {e}")))?;

    let gone: HashSet<i64> = missing.iter().copied().collect();
    let kept = hand_rows_to_surviving_copies(db, &gone).await?;
    if kept.episodes + kept.movies > 0 {
        tracing::info!(
            episodes = kept.episodes,
            movies = kept.movies,
            watch_rows = kept.watch_rows,
            "watch state moved to surviving twin"
        );
    }

    let mut removed = 0usize;
    for id in missing {
        removed += sqlx::query("DELETE FROM media_files WHERE id = ?")
            .bind(id)
            .execute(&db.pool)
            .await?
            .rows_affected() as usize;
    }

    if removed > 0 {
        // Shows are not file-backed, so the cascade cannot reach them; sweep
        // any series whose last episode was just pruned.
        sqlx::query("DELETE FROM shows WHERE id NOT IN (SELECT DISTINCT show_id FROM episodes)")
            .execute(&db.pool)
            .await?;
        tracing::info!(removed, "pruned media_files rows for deleted files");
    }
    Ok(removed)
}

/// What [`hand_rows_to_surviving_copies`] kept.
#[derive(Debug, Default, PartialEq, Eq)]
struct KeptRows {
    /// Episode rows now backed by a surviving copy of their episode.
    episodes: usize,
    /// Movie rows now backed by a surviving copy of their film.
    movies: usize,
    /// Watch-state rows on those episodes and movies, kept with them.
    watch_rows: usize,
}

/// Before the prune deletes the vanished files `gone`, point each episode
/// or movie row one of them backs at a surviving copy no row holds, so the
/// row, its id and the watch state, markers and playlist entries keyed on
/// it outlive the file. Deleting the file would cascade the row away, the
/// orphan GC would reap its watch state, and a later pass would bind the
/// copy to a new row: the owner's marks on American Dad S02E03/E04 went
/// that way when the iVy copies in "Season 3" were quarantined
/// (2026-11-29; the SiQ copies in "Season 2" were unbound second copies).
/// No other row can be the same episode or film to carry the marks to:
/// `episodes` is unique per show and slot, `shows` and `movies` per TMDB
/// id. An episode's copy is a file in its show folder
/// ([`crate::show_match::show_folder`]) whose name gives the same season
/// and episode; a movie's, a file in its folder whose name gives the same
/// title and year. The highest resolution wins. Local only.
async fn hand_rows_to_surviving_copies(db: &Db, gone: &HashSet<i64>) -> Result<KeptRows, AppError> {
    let mut kept = KeptRows::default();
    for &file in gone {
        let path: Option<String> = sqlx::query_scalar("SELECT path FROM media_files WHERE id = ?")
            .bind(file)
            .fetch_optional(&db.pool)
            .await?;
        let Some(path) = path else {
            continue;
        };
        let path = Path::new(&path);
        let episodes: Vec<(i64, i64, i64)> = sqlx::query_as(
            "SELECT id, season, episode FROM episodes WHERE file_id = ? AND episode >= 1",
        )
        .bind(file)
        .fetch_all(&db.pool)
        .await?;
        for (id, season, episode) in episodes {
            let Some(folder) = crate::show_match::show_folder(path) else {
                continue;
            };
            let copy = surviving_copy(db, &folder, gone, |p, name| {
                matches!(
                    filename::classify_without_fallback(filename::RootKind::Shows, p, name),
                    ParsedName::Episode { season: s, episode: e, .. } if (s, e) == (season, episode)
                )
            })
            .await?;
            if let Some(copy) = copy {
                sqlx::query("UPDATE episodes SET file_id = ? WHERE id = ?")
                    .bind(copy)
                    .bind(id)
                    .execute(&db.pool)
                    .await?;
                kept.episodes += 1;
                kept.watch_rows += watch_rows(db, "episode", id).await?;
            }
        }
        let movies: Vec<i64> = sqlx::query_scalar("SELECT id FROM movies WHERE file_id = ?")
            .bind(file)
            .fetch_all(&db.pool)
            .await?;
        let film = match path.file_name().and_then(|n| n.to_str()) {
            Some(name) => match filename::classify(filename::RootKind::Movies, path, name) {
                ParsedName::Movie { title, year } => {
                    Some((filename::normalize_show_name(&title), year))
                }
                _ => None,
            },
            None => None,
        };
        for id in movies {
            let (Some((key, year)), Some(folder)) = (&film, path.parent()) else {
                continue;
            };
            let copy = surviving_copy(db, folder, gone, |p, name| {
                p.parent() == Some(folder)
                    && matches!(
                        filename::classify(filename::RootKind::Movies, p, name),
                        ParsedName::Movie { title, year: y }
                            if y == *year && filename::normalize_show_name(&title) == *key
                    )
            })
            .await?;
            if let Some(copy) = copy {
                sqlx::query("UPDATE movies SET file_id = ? WHERE id = ?")
                    .bind(copy)
                    .bind(id)
                    .execute(&db.pool)
                    .await?;
                kept.movies += 1;
                kept.watch_rows += watch_rows(db, "movie", id).await?;
            }
        }
    }
    Ok(kept)
}

/// The highest-resolution file under `folder` that no movie or episode row
/// holds, is not among `gone`, and that `same` accepts (by path and name).
async fn surviving_copy(
    db: &Db,
    folder: &Path,
    gone: &HashSet<i64>,
    same: impl Fn(&Path, &str) -> bool,
) -> Result<Option<i64>, AppError> {
    let Some(dir) = folder.to_str() else {
        return Ok(None);
    };
    // Every path under `dir/` sorts in `[dir/, dir0)`; see `folder_show_ids`.
    let rows: Vec<(i64, String, Option<i64>)> = sqlx::query_as(
        "SELECT f.id, f.path, f.video_height FROM media_files f \
         WHERE f.path >= ? AND f.path < ? \
         AND NOT EXISTS (SELECT 1 FROM episodes e WHERE e.file_id = f.id) \
         AND NOT EXISTS (SELECT 1 FROM movies v WHERE v.file_id = f.id) \
         ORDER BY f.id",
    )
    .bind(format!("{dir}/"))
    .bind(format!("{dir}0"))
    .fetch_all(&db.pool)
    .await?;
    let mut best: Option<(i64, i64)> = None;
    for (id, path, height) in rows {
        let p = Path::new(&path);
        let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let height = height.unwrap_or(0);
        if !gone.contains(&id) && same(p, name) && best.is_none_or(|(_, h)| height > h) {
            best = Some((id, height));
        }
    }
    Ok(best.map(|(id, _)| id))
}

/// How many watch-state rows `(kind, id)` has.
async fn watch_rows(db: &Db, kind: &str, id: i64) -> Result<usize, AppError> {
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM media_watch_state WHERE media_kind = ? AND media_id = ?",
    )
    .bind(kind)
    .bind(id)
    .fetch_one(&db.pool)
    .await?;
    Ok(n as usize)
}

/// Remove watch-state rows whose `(media_kind, media_id)` no longer resolves to
/// an existing item of that kind (orphans left by title deletion, or
/// pre-existing forged rows). Returns the number of rows removed. The
/// relationship is polymorphic (every kind the 0015 CHECK allows), so a SQL
/// foreign key cannot enforce it (§7-8); this GC — wired into the end of every
/// scan pass — is how orphans are reaped.
pub async fn gc_orphan_watch_state(db: &Db) -> Result<u64, sqlx::Error> {
    // A grant that never played has no watch row, so sweep its cursor too.
    sqlx::query(
        "DELETE FROM watch_order \
         WHERE (media_kind = 'movie' AND media_id NOT IN (SELECT id FROM movies)) \
            OR (media_kind = 'episode' AND media_id NOT IN (SELECT id FROM episodes)) \
            OR (media_kind = 'video' AND media_id NOT IN (SELECT id FROM youtube_videos))",
    )
    .execute(&db.pool)
    .await?;
    let res = sqlx::query(
        "DELETE FROM media_watch_state \
         WHERE (media_kind = 'movie'           AND media_id NOT IN (SELECT id FROM movies)) \
            OR (media_kind = 'episode'         AND media_id NOT IN (SELECT id FROM episodes)) \
            OR (media_kind = 'track'           AND media_id NOT IN (SELECT id FROM tracks)) \
            OR (media_kind = 'audiobook'       AND media_id NOT IN (SELECT id FROM audiobooks)) \
            OR (media_kind = 'podcast_episode' AND media_id NOT IN (SELECT id FROM podcast_episodes)) \
            OR (media_kind = 'video'           AND media_id NOT IN (SELECT id FROM youtube_videos))",
    )
    .execute(&db.pool)
    .await?;
    Ok(res.rows_affected())
}

/// Run [`scan_once`] on its own spawned task so a panic anywhere in the pass
/// (e.g. a pathological filename) surfaces as an `Err` instead of unwinding
/// the caller — the `scanning` guard in `run_guarded_scan`/`trigger_scan` then
/// always resets rather than wedging every future scan behind a stale flag.
pub async fn scan_once_isolated(
    db: Db,
    roots: Vec<LibraryRoot>,
    tmdb: TmdbClient,
) -> Result<ScanReport, AppError> {
    join_scan(tokio::spawn(
        async move { scan_once(&db, &roots, &tmdb).await },
    ))
    .await
}

/// Map a scan task's `JoinError` (panic or cancellation) onto the normal
/// error path so callers' cleanup always runs.
async fn join_scan(
    handle: tokio::task::JoinHandle<Result<ScanReport, AppError>>,
) -> Result<ScanReport, AppError> {
    match handle.await {
        Ok(result) => result,
        Err(e) => Err(AppError::Internal(format!("scan task panicked: {e}"))),
    }
}

/// Read `(size_bytes, mtime_rfc3339)` from the filesystem.
fn file_stat(path: &Path) -> Result<(i64, String), std::io::Error> {
    let meta = std::fs::metadata(path)?;
    let size_bytes = meta.len() as i64;
    let modified = meta.modified()?;
    Ok((size_bytes, system_time_to_rfc3339(modified)))
}

/// Format a `SystemTime` as an RFC3339 / ISO-8601 UTC timestamp.
fn system_time_to_rfc3339(t: SystemTime) -> String {
    let dt: DateTime<Utc> = match t.duration_since(UNIX_EPOCH) {
        Ok(d) => DateTime::<Utc>::from_timestamp(d.as_secs() as i64, d.subsec_nanos())
            .unwrap_or_else(Utc::now),
        Err(_) => Utc::now(),
    };
    dt.to_rfc3339()
}

fn now_rfc3339() -> String {
    Utc::now().to_rfc3339()
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod movie_rename_tests;

#[cfg(test)]
mod watch_state_gc_tests;

#[cfg(test)]
mod youtube_tests;

#[cfg(test)]
mod art_tests;

/// The split-show pass ([`reconcile_split_shows`]) over real TMDB data for
/// The Great British Bake Off (split: 34549 + 87012) and Doctor Who (the
/// non-split control), served from a local stub.
#[cfg(test)]
mod split_show_tests;

/// Wrong-series show matches ([`crate::show_match`], [`reconcile_show_matches`])
/// over real TMDB data for the four shows the 2026-11-28 audit found on the
/// wrong series (TMNT, One Piece, Avatar, Thomas), served from a local stub,
/// with show folders laid out the way they are on the household library.
#[cfg(test)]
mod show_match_tests;
