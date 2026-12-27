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

pub(crate) mod fix_match;
mod prune;
pub(crate) mod refresh;
pub(crate) mod second_reading;
pub mod text_gate;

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

/// How long a failed per-episode TMDB lookup is cached before it may be
/// re-probed. Sized in days: the mis-numbered episodes that 404 are permanent
/// (an absolute-numbered anime never renumbers), so a long cooldown all but
/// eliminates the re-probe storm while still letting a rare renumber/backfill
/// recover on a monthly cadence.
const EPISODE_LOOKUP_COOLDOWN_DAYS: i64 = 30;

/// After this many failed lookups (each at least one cooldown apart) the
/// episode is treated as permanently unresolvable and never re-probed. Bounds
/// the worst case for a genuinely dead id to ~6 monthly retries rather than
/// forever.
const EPISODE_LOOKUP_MAX_ATTEMPTS: i64 = 6;

/// Pure negative-cache decision: should a fresh TMDB episode lookup be
/// attempted for a row in this state? The historical short-circuit was only
/// `title IS NOT NULL`; this broadens it so a permanently-unresolvable episode
/// (title still NULL, prior failures recorded) is skipped until its cooldown
/// elapses, and dropped entirely past the attempt cap.
fn should_attempt_episode_lookup(
    title_present: bool,
    attempts: i64,
    failed_at: Option<&str>,
    now: DateTime<Utc>,
) -> bool {
    // Already enriched — nothing to look up (the pre-existing guard).
    if title_present {
        return false;
    }
    // Exhausted the retry budget: treat as permanently unresolvable.
    if attempts >= EPISODE_LOOKUP_MAX_ATTEMPTS {
        return false;
    }
    match failed_at {
        // Never failed yet (or column NULL): a lookup is due.
        None => true,
        Some(ts) => match DateTime::parse_from_rfc3339(ts) {
            // Due only once the cooldown since the last failure has elapsed.
            Ok(t) => {
                now.signed_duration_since(t.with_timezone(&Utc))
                    >= chrono::Duration::days(EPISODE_LOOKUP_COOLDOWN_DAYS)
            }
            // Corrupt timestamp: don't wedge the episode as un-retryable.
            Err(_) => true,
        },
    }
}

/// DB-backed wrapper over [`should_attempt_episode_lookup`]: reads the episode
/// row's title + negative-cache columns and decides whether to hit TMDB. A
/// missing row (first index of a brand-new file) is always due. Replaces the
/// old `SELECT title IS NOT NULL` short-circuit at both call sites.
async fn episode_lookup_due(
    db: &Db,
    show_id: i64,
    season: i64,
    episode: i64,
    now: DateTime<Utc>,
) -> Result<bool, AppError> {
    let row: Option<(Option<String>, i64, Option<String>)> = sqlx::query_as(
        "SELECT title, tmdb_lookup_attempts, tmdb_lookup_failed_at FROM episodes \
         WHERE show_id = ? AND season = ? AND episode = ?",
    )
    .bind(show_id)
    .bind(season)
    .bind(episode)
    .fetch_optional(&db.pool)
    .await?;
    Ok(match row {
        None => true,
        Some((title, attempts, failed_at)) => {
            should_attempt_episode_lookup(title.is_some(), attempts, failed_at.as_deref(), now)
        }
    })
}

/// Stamp a failed per-episode TMDB lookup into the negative cache: bump the
/// attempt count and record the failure time so the next scan honours the
/// cooldown instead of re-probing a permanently-404 episode every pass. The
/// episode row must already exist (both call sites upsert it first); a missing
/// row is a harmless no-op.
async fn record_episode_lookup_failure(
    db: &Db,
    show_id: i64,
    season: i64,
    episode: i64,
) -> Result<(), AppError> {
    sqlx::query(
        "UPDATE episodes \
         SET tmdb_lookup_attempts = tmdb_lookup_attempts + 1, tmdb_lookup_failed_at = ? \
         WHERE show_id = ? AND season = ? AND episode = ?",
    )
    .bind(now_rfc3339())
    .bind(show_id)
    .bind(season)
    .bind(episode)
    .execute(&db.pool)
    .await?;
    Ok(())
}

/// Should a file whose ffprobe previously failed be re-probed this pass? A file
/// with no cached failure is always due. A cached failure is bypassed (re-probed
/// now) when the on-disk `(size_bytes, mtime)` differs from what was recorded —
/// a re-encode/repair — otherwise the cooldown/attempt-cap rules apply exactly
/// like the TMDB episode negcache: skip until the cooldown elapses, and drop
/// permanently past the cap.
async fn probe_lookup_due(
    db: &Db,
    path: &str,
    size_bytes: i64,
    mtime: &str,
    now: DateTime<Utc>,
) -> Result<bool, AppError> {
    let row: Option<(i64, String, i64, String)> = sqlx::query_as(
        "SELECT size_bytes, mtime, attempts, failed_at FROM probe_failures WHERE path = ?",
    )
    .bind(path)
    .fetch_optional(&db.pool)
    .await?;
    Ok(match row {
        // Never failed, or the file changed since the failure (re-encode): probe.
        None => true,
        Some((s, m, _, _)) if s != size_bytes || m != mtime => true,
        Some((_, _, attempts, failed_at)) => {
            if attempts >= PROBE_LOOKUP_MAX_ATTEMPTS {
                false
            } else {
                match DateTime::parse_from_rfc3339(&failed_at) {
                    Ok(t) => {
                        now.signed_duration_since(t.with_timezone(&Utc))
                            >= chrono::Duration::days(PROBE_LOOKUP_COOLDOWN_DAYS)
                    }
                    // Corrupt timestamp: don't wedge the file as un-probeable.
                    Err(_) => true,
                }
            }
        }
    })
}

/// Record (or update) a probe failure in the negative cache. When the file is
/// unchanged since the last failure the attempt count bumps; when it changed
/// (re-encode) the count resets to 1 and the new stat/`error` are stored.
async fn record_probe_failure(
    db: &Db,
    path: &str,
    size_bytes: i64,
    mtime: &str,
    error: &str,
    now: DateTime<Utc>,
) -> Result<(), AppError> {
    sqlx::query(
        "INSERT INTO probe_failures (path, size_bytes, mtime, attempts, failed_at, error) \
         VALUES (?, ?, ?, 1, ?, ?) \
         ON CONFLICT(path) DO UPDATE SET \
         attempts = CASE \
             WHEN size_bytes = excluded.size_bytes AND mtime = excluded.mtime \
             THEN attempts + 1 ELSE 1 END, \
         size_bytes = excluded.size_bytes, mtime = excluded.mtime, \
         failed_at = excluded.failed_at, error = excluded.error",
    )
    .bind(path)
    .bind(size_bytes)
    .bind(mtime)
    .bind(now.to_rfc3339())
    .bind(error)
    .execute(&db.pool)
    .await?;
    Ok(())
}

/// Clear a path's cached probe failure after a successful probe.
async fn clear_probe_failure(db: &Db, path: &str) -> Result<(), AppError> {
    sqlx::query("DELETE FROM probe_failures WHERE path = ?")
        .bind(path)
        .execute(&db.pool)
        .await?;
    Ok(())
}

/// The stored show row for a display title's normalized key: `(id, tmdb_id,
/// settled)` ([`SETTLED_SHOW`]). Drives the steady-state fast path in
/// [`backfill_metadata`] that skips the per-file show re-match once a show is
/// fully enriched.
async fn stored_show_match(
    db: &Db,
    display_title: &str,
) -> Result<Option<(i64, Option<i64>, bool)>, AppError> {
    let key = filename::normalize_show_name(display_title);
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT id, tmdb_id, {SETTLED_SHOW} FROM shows WHERE norm_title = ?"
    )))
    .bind(SHOW_MATCH_RULE)
    .bind(&key)
    .fetch_optional(&db.pool)
    .await?)
}

/// A matched show the backfill has nothing left to re-match for: rated, or
/// checked under the current [`SHOW_MATCH_RULE`] (that check fetched its
/// ratings, so an unrated row there is one TMDB has no rating for: "The
/// Great British Bake Off", 164 files re-searched on every scan until
/// 2026-11-28). A row an admin bound (`match_locked`, Fix Match) is settled
/// too: its match is never re-searched. Binds the rule.
const SETTLED_SHOW: &str = "(content_rating IS NOT NULL OR COALESCE(tmdb_match_rule, 0) >= ? \
     OR match_locked = 1)";

/// `true` when show `show_id` is settled ([`SETTLED_SHOW`]).
async fn show_settled(db: &Db, show_id: i64) -> Result<bool, AppError> {
    let settled: Option<bool> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT {SETTLED_SHOW} FROM shows WHERE id = ?"
    )))
    .bind(SHOW_MATCH_RULE)
    .bind(show_id)
    .fetch_optional(&db.pool)
    .await?;
    Ok(settled.unwrap_or(false))
}

/// Shared tail of the episode backfill: bind a fetched episode, stamp the
/// negative cache ONLY on a definitive miss (404 / resolved-but-empty), and for
/// a real hit point the episode row at the best-quality file. A transient TMDB
/// failure leaves the retry budget untouched. Returns whether a row was
/// backfilled (drives `ScanReport::backfilled`).
async fn apply_episode_backfill(
    db: &Db,
    show_id: i64,
    season: i64,
    episode: i64,
    file_id: i64,
    ep: TmdbFetch<TmdbEpisode>,
) -> Result<bool, AppError> {
    let ep_meta = match &ep {
        TmdbFetch::Found(e) => Some(e),
        _ => None,
    };
    if ep_meta.is_none() {
        if matches!(ep, TmdbFetch::DefinitiveMiss) {
            record_episode_lookup_failure(db, show_id, season, episode).await?;
        }
        return Ok(false);
    }
    // The episode row already exists (unchanged file); reuse its file_id so the
    // quality-preference logic in upsert_episode is a no-op tie.
    let existing_file_id: Option<i64> = sqlx::query_scalar(
        "SELECT file_id FROM episodes WHERE show_id = ? AND season = ? AND episode = ?",
    )
    .bind(show_id)
    .bind(season)
    .bind(episode)
    .fetch_optional(&db.pool)
    .await?;
    let fid = existing_file_id.unwrap_or(file_id);
    upsert_episode(db, show_id, season, episode, fid, ep_meta).await?;
    Ok(true)
}

/// The TMDB `(tmdb_id, season, episode)` a local episode is looked up at:
/// through the show's stored split chain ([`crate::tmdb_split`]) when it has
/// one for this match, else the local numbering on `tmdb_id`.
async fn episode_target(
    db: &Db,
    show_id: i64,
    tmdb_id: i64,
    season: i64,
    episode: i64,
) -> Result<(i64, i64, i64), AppError> {
    let stored: Option<Option<String>> =
        sqlx::query_scalar("SELECT tmdb_split_chain FROM shows WHERE id = ?")
            .bind(show_id)
            .fetch_optional(&db.pool)
            .await?;
    let chain = stored
        .flatten()
        .and_then(|s| serde_json::from_str::<SplitChain>(&s).ok())
        .filter(|c| c.contains(tmdb_id));
    Ok(chain
        .and_then(|c| c.map(season, episode))
        .unwrap_or((tmdb_id, season, episode)))
}

/// [`TmdbClient::episode`] at the [`episode_target`] of a local episode.
/// A regular episode of a show looked up through its TVDB order
/// ([`show_episode_group`]) is that group's episode instead: its name and
/// air date ride in the group document, so no per-episode request. A show
/// numbered by its TV order ([`TV_ORDER`]) looks the episode up by the
/// slot's file, or `file` when no row holds the slot yet
/// ([`tv_order_lookup`]). Any other show's episode is the one its file's
/// name titles in TMDB's own season, or the gap rule's
/// ([`own_season_lookup`]), else TMDB's own episode at the slot.
async fn lookup_episode(
    db: &Db,
    tmdb: &TmdbClient,
    (show_id, tmdb_id): (i64, i64),
    season: i64,
    episode: i64,
    file: Option<&str>,
) -> Result<TmdbFetch<TmdbEpisode>, AppError> {
    if season >= 1
        && let Some(group) = show_episode_group(db, show_id, tmdb_id).await?
    {
        if let Some(tv) = group.strip_prefix(TV_ORDER) {
            return tv_order_lookup(db, tmdb, (show_id, tmdb_id, tv), (season, episode), file)
                .await;
        }
        return Ok(match tmdb.episode_group(&group).await {
            TmdbFetch::Found(episodes) => group_episode(&episodes, season, episode),
            TmdbFetch::DefinitiveMiss => TmdbFetch::DefinitiveMiss,
            TmdbFetch::Transient => TmdbFetch::Transient,
        });
    }
    if season >= 1 {
        match own_season_lookup(db, tmdb, (show_id, tmdb_id), (season, episode), file).await? {
            OwnLookup::Titled(found) => return Ok(TmdbFetch::Found(found)),
            OwnLookup::Untitled => return Ok(TmdbFetch::DefinitiveMiss),
            OwnLookup::Slot => {}
        }
    }
    let (id, s, e) = episode_target(db, show_id, tmdb_id, season, episode).await?;
    Ok(tmdb.episode(id, s, e).await)
}

/// Version of the show-match rule ([`crate::show_match`]) a show's TMDB match
/// was last checked under (`shows.tmdb_match_rule`, migration 0019). Bump it
/// when the rule changes and the next scan re-checks every matched show once.
///
/// 1: folder evidence ranks the title-tied candidates.
/// 2: a "(2018)" name suffix is a search year, an entry the search did not
///    tie must fit the folder on its own (Lost in Space stayed the 1965
///    series under 1: its "Lost in Space (2018" search found nothing), and
///    the folder may overrule a title year TMDB dates differently.
/// 3: a kept match also takes the series' TMDB name as its title. A row first
///    stored unmatched kept its filename title once matched ("Lost in Space
///    (2018", "ONE PIECE 2023"); bumping re-checks every show once, which
///    renames those rows.
pub const SHOW_MATCH_RULE: i64 = 3;

/// What one [`reconcile_show_matches`] pass did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct MatchReconcileReport {
    /// Matched shows checked against their folder this pass.
    pub checked: usize,
    /// Shows whose folder ruled out the stored series and that were moved to
    /// another one (merged rows included).
    pub rematched: usize,
    /// Of those, rows folded into the row already holding the right series.
    pub merged: usize,
    /// Episode rows whose title and air date were re-fetched.
    pub episodes: usize,
    /// Shows left for the next pass by a transient TMDB failure.
    pub transient: usize,
    /// Stale unmatched rows folded into the row their files moved to
    /// ([`fold_stale_show_rows`]).
    pub folded: usize,
    /// Episodes moved from a row filed outside its folder to the folder's row
    /// ([`fold_stray_folder_episodes`]).
    pub strays_moved: usize,
    /// Stray episodes pointed back at their own folder's file for the slot.
    pub strays_repointed: usize,
    /// Files with no episode row bound to their folder's show.
    pub orphans_attached: usize,
    /// S0E0 rows moved to the slot their file now parses to.
    pub reslotted: usize,
    /// Matched shows whose stored title was replaced by the TMDB name.
    pub retitled: usize,
    /// Shows whose lookup key (`norm_title`) was re-keyed to the one their
    /// files' names give now.
    pub rekeyed: usize,
    /// Unnumbered files placed in their season by a series-wide number, a
    /// season-digits number or a titled number ([`place_absolute_episodes`]).
    pub absolute_placed: usize,
    /// Held slots handed to the unbound file named by their title
    /// ([`repoint_mistitled_slots`]).
    pub title_repointed: usize,
    /// Show rows left without episodes, deleted.
    pub emptied: usize,
}

/// The episode file a show is searched by in the re-match pass: the first
/// regular episode (specials last) of the folder holding most of the show's
/// files. A row can hold files from two folders (a same-name revival like
/// "Scrubs (2026)" beside "Scrubs", a stray special elsewhere); the majority
/// folder is the show the row stands for.
fn representative_file(paths: &[String]) -> Option<&str> {
    let mut counts: Vec<(Option<std::path::PathBuf>, usize, &str)> = Vec::new();
    for path in paths {
        let folder = crate::show_match::show_folder(Path::new(path));
        match counts.iter_mut().find(|(f, _, _)| *f == folder) {
            Some((_, n, _)) => *n += 1,
            None => counts.push((folder, 1, path)),
        }
    }
    // Strictly more files wins, so a tie keeps the folder seen first.
    let mut best: Option<(usize, &str)> = None;
    for (_, n, first) in counts {
        if best.is_none_or(|(b, _)| n > b) {
            best = Some((n, first));
        }
    }
    best.map(|(_, p)| p)
}

/// The median probed duration (seconds) of the regular episode files in the
/// show folder holding `file` ([`crate::show_match::show_folder`]): the
/// files directly in it and in its "Season N" folders (N >= 1), so specials
/// and extras do not count. `None` until at least
/// [`crate::runtime_evidence::MIN_SHOW_FILES`] of them are indexed with a
/// duration: the first file of a new folder decides nothing by its length,
/// and the post-scan re-match ([`reconcile_show_matches`]) weighs the whole
/// folder. One indexed range read, no file I/O.
async fn folder_median_runtime(db: &Db, file: &Path) -> Result<Option<i64>, AppError> {
    use crate::show_match::{season_dir_number, show_folder};
    let Some(folder) = show_folder(file) else {
        return Ok(None);
    };
    let Some(prefix) = folder.to_str() else {
        return Ok(None);
    };
    let rows: Vec<(String, i64)> = sqlx::query_as(
        "SELECT path, duration_secs FROM media_files \
         WHERE path >= ? AND path < ? AND duration_secs IS NOT NULL",
    )
    .bind(format!("{prefix}/"))
    .bind(format!("{prefix}0"))
    .fetch_all(&db.pool)
    .await?;
    let durations: Vec<i64> = rows
        .into_iter()
        .filter(|(path, _)| {
            let Some(parent) = Path::new(path).parent() else {
                return false;
            };
            parent == folder
                || (parent.parent() == Some(folder.as_path())
                    && parent
                        .file_name()
                        .and_then(|n| n.to_str())
                        .and_then(season_dir_number)
                        .is_some_and(|n| n >= 1))
        })
        .map(|(_, secs)| secs)
        .collect();
    Ok(crate::runtime_evidence::median_secs(&durations))
}

/// Post-scan pass for wrong-series matches. Every matched show not yet
/// checked under [`SHOW_MATCH_RULE`] is re-picked with its folder's evidence
/// ([`TmdbClient::pick_show`], stored match weighed): when the folder rules
/// the stored series out, the row moves to the picked one ([`rebind_show`]),
/// its episodes are re-fetched, and the split chain is left for the split
/// pass to re-decide. A show the evidence cannot decide keeps its match. A
/// transient failure stamps nothing, so the next pass retries; after that a
/// show costs zero requests until the rule version changes.
///
/// This is what repairs an existing library on deploy without a rescan:
/// the 0019 column starts NULL for every show.
pub async fn reconcile_show_matches(
    db: &Db,
    tmdb: &TmdbClient,
) -> Result<MatchReconcileReport, AppError> {
    let mut report = MatchReconcileReport {
        folded: fold_stale_show_rows(db).await?,
        rekeyed: rekey_stale_shows(db).await?,
        ..MatchReconcileReport::default()
    };
    // Keyless: nothing can be decided, and nothing is stamped.
    'rematch: {
        if tmdb.api_key.is_none() {
            break 'rematch;
        }
        let rows: Vec<(i64, i64)> = sqlx::query_as(
            "SELECT id, tmdb_id FROM shows WHERE tmdb_id IS NOT NULL AND match_locked = 0 \
         AND (tmdb_match_rule IS NULL OR tmdb_match_rule < ?) ORDER BY id",
        )
        .bind(SHOW_MATCH_RULE)
        .fetch_all(&db.pool)
        .await?;
        for (show_id, stored) in rows {
            let paths: Vec<String> = sqlx::query_scalar(
                "SELECT m.path FROM episodes e JOIN media_files m ON m.id = e.file_id \
             WHERE e.show_id = ? ORDER BY e.season = 0, e.season, e.episode",
            )
            .bind(show_id)
            .fetch_all(&db.pool)
            .await?;
            // The title the scanner searches for this show is the one its files
            // parse to, not the stored (TMDB or first-seen) display title.
            let title = representative_file(&paths).and_then(|p| {
                let path = Path::new(p);
                let name = path.file_name()?.to_str()?;
                match filename::classify_without_fallback(filename::RootKind::Shows, path, name) {
                    ParsedName::Episode { show, .. } => Some((show, path)),
                    _ => None,
                }
            });
            let Some((title, file)) = title else {
                stamp_match_rule(db, show_id).await?;
                continue;
            };
            report.checked += 1;
            let mut ev = tmdb.evidence_for_file(file).await;
            // The folder's median runtime is weighed for a show this scan
            // first matched (its first file could not: one file is no
            // median). A show that held its match before the scan keeps
            // the pick made without it unless the second reading is `on`;
            // a dry run lists what the runtime would pick instead.
            let runtime = folder_median_runtime(db, file).await?;
            let held = tmdb.second_reading() != SecondReading::On && !tmdb.is_new_show(stored);
            ev.median_runtime_secs = runtime.filter(|_| !held);
            let mut extra = vec![stored];
            if let Some(folder) = crate::show_match::show_folder(file) {
                extra.extend(folder_show_ids(db, &folder, Some(show_id)).await?);
            }
            let outcome = tmdb.pick_show(&title, &ev, Some(stored), &extra).await;
            if let (true, SecondReading::DryRun, Some(secs)) =
                (held, tmdb.second_reading(), runtime)
            {
                let plain = match &outcome {
                    TmdbFetch::Found(m) => Some(m.tmdb_id),
                    TmdbFetch::DefinitiveMiss => Some(stored),
                    TmdbFetch::Transient => None,
                };
                // From the candidate documents the pick above fetched, or
                // `on` would have.
                let mut weighed = ev.clone();
                weighed.median_runtime_secs = Some(secs);
                if let (Some(plain), TmdbFetch::Found(m)) = (
                    plain,
                    tmdb.pick_show(&title, &weighed, Some(stored), &extra).await,
                ) {
                    second_reading::list_show_runtime(db, file, stored, plain, &m).await?;
                }
            }
            let picked = match outcome {
                TmdbFetch::Found(m) if m.tmdb_id != stored => m,
                kept @ (TmdbFetch::Found(_) | TmdbFetch::DefinitiveMiss) => {
                    let name = match kept {
                        TmdbFetch::Found(m) => TmdbFetch::Found(m.title),
                        _ => tmdb.show_name(stored).await,
                    };
                    match name {
                        TmdbFetch::Found(name) => {
                            report.retitled += retitle_show(db, show_id, &name).await? as usize;
                        }
                        TmdbFetch::DefinitiveMiss => {}
                        TmdbFetch::Transient => {
                            report.transient += 1;
                            continue;
                        }
                    }
                    stamp_match_rule(db, show_id).await?;
                    continue;
                }
                TmdbFetch::Transient => {
                    report.transient += 1;
                    continue;
                }
            };
            let picked = tmdb.enrich("tv", picked).await;
            let (episodes, merged_into) = rebind_show(db, tmdb, show_id, stored, &picked).await?;
            tracing::info!(
                target: "media_core::scanner",
                show_id,
                title = %title,
                from = stored,
                to = picked.tmdb_id,
                merged_into = ?merged_into,
                max_local_season = ?ev.max_season(),
                nfo_tvdb = ?ev.nfo_tvdb,
                episodes,
                "show re-matched: its folder rules out the stored TMDB series"
            );
            report.rematched += 1;
            report.episodes += episodes;
            match merged_into {
                Some(_) => report.merged += 1,
                None => stamp_match_rule(db, show_id).await?,
            }
        }
    }
    // With every row on its series, files filed under the wrong one go home.
    let mut strays = fold_stray_folder_episodes_under(db, tmdb.second_reading()).await?;
    report.strays_moved = strays.moved;
    report.strays_repointed = strays.repointed;
    report.orphans_attached = strays.attached;
    report.reslotted = strays.reslotted;
    if tmdb.api_key.is_some() {
        let (placed, refetch) = place_absolute_episodes(db, tmdb).await?;
        report.absolute_placed = placed;
        strays.refetch.extend(refetch);
        report.episodes += refetch_episodes(db, tmdb, &strays.refetch).await?;
    }
    report.title_repointed = repoint_mistitled_slots(db).await?;
    // Rows the folds and moves emptied (and any a match left without an
    // episode) are not shows; the file prune sweeps the same way.
    report.emptied =
        sqlx::query("DELETE FROM shows WHERE id NOT IN (SELECT DISTINCT show_id FROM episodes)")
            .execute(&db.pool)
            .await?
            .rows_affected() as usize;
    Ok(report)
}

/// Re-key every show whose `norm_title` none of its files' names give any
/// more. The key is the normalized parsed name a file is looked up by
/// ([`stored_show_match`]); a row keyed under an older normalization
/// ("steins;gate", "bob's burgers", "american dad!") is found by none of its
/// files, so its unbound second copies were searched on every scan and a new
/// episode's file missed it. The row takes the key most of its files give
/// (a tie, or a key another row holds, leaves it as it is). Local only;
/// returns rows re-keyed.
async fn rekey_stale_shows(db: &Db) -> Result<usize, AppError> {
    let rows: Vec<(i64, String, String)> = sqlx::query_as(
        "SELECT e.show_id, s.norm_title, m.path FROM episodes e \
         JOIN shows s ON s.id = e.show_id JOIN media_files m ON m.id = e.file_id",
    )
    .fetch_all(&db.pool)
    .await?;
    let mut keys: BTreeMap<i64, (String, HashMap<String, usize>)> = BTreeMap::new();
    for (show, norm, path) in rows {
        let path = Path::new(&path);
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let ParsedName::Episode { show: parsed, .. } =
            filename::classify_without_fallback(filename::RootKind::Shows, path, name)
        else {
            continue;
        };
        let key = filename::normalize_show_name(&parsed);
        if key.is_empty() {
            continue;
        }
        let entry = keys.entry(show).or_insert_with(|| (norm, HashMap::new()));
        *entry.1.entry(key).or_default() += 1;
    }
    let mut rekeyed = 0usize;
    for (show, (norm, counts)) in keys {
        if counts.contains_key(&norm) {
            continue;
        }
        let best = counts.values().copied().max().unwrap_or(0);
        let mut top = counts.iter().filter(|(_, n)| **n == best);
        let (Some((key, _)), None) = (top.next(), top.next()) else {
            continue;
        };
        let taken: Option<i64> = sqlx::query_scalar("SELECT id FROM shows WHERE norm_title = ?")
            .bind(key)
            .fetch_optional(&db.pool)
            .await?;
        if taken.is_some() {
            continue;
        }
        sqlx::query("UPDATE shows SET norm_title = ? WHERE id = ? AND norm_title = ?")
            .bind(key)
            .bind(show)
            .bind(&norm)
            .execute(&db.pool)
            .await?;
        tracing::info!(
            target: "media_core::scanner",
            show_id = show,
            from = %norm,
            to = %key,
            "show re-keyed to its files' names"
        );
        rekeyed += 1;
    }
    Ok(rekeyed)
}

/// Fold every stale unmatched show row into the row its files now belong to.
/// When an unmatched row's file is matched later, the episode is bound to the
/// matched row (found by its TMDB id) and the unmatched row keeps its own
/// episode for the same file: the library lists the show twice ("Lost in
/// Space (2018" next to "Lost in Space", same 20 files). A row qualifies when
/// it has no TMDB id and every one of its episodes shares its file with an
/// episode of another row. It folds into the partner sharing the most files,
/// matched partners first, then the oldest; repeated until nothing qualifies,
/// so a third copy of the same files folds too. Pure SQL, no TMDB requests;
/// returns rows folded.
async fn fold_stale_show_rows(db: &Db) -> Result<usize, AppError> {
    let mut folded = 0usize;
    loop {
        let next: Option<(i64, i64, i64)> = sqlx::query_as(
            "WITH stale AS ( \
               SELECT s.id FROM shows s WHERE s.tmdb_id IS NULL \
               AND EXISTS (SELECT 1 FROM episodes e WHERE e.show_id = s.id) \
               AND NOT EXISTS (SELECT 1 FROM episodes e WHERE e.show_id = s.id \
                 AND NOT EXISTS (SELECT 1 FROM episodes o \
                   WHERE o.file_id = e.file_id AND o.show_id != s.id))) \
             SELECT st.id, o.show_id, COUNT(DISTINCT e.file_id) AS shared \
             FROM stale st JOIN episodes e ON e.show_id = st.id \
             JOIN episodes o ON o.file_id = e.file_id AND o.show_id != st.id \
             JOIN shows p ON p.id = o.show_id \
             GROUP BY st.id, o.show_id \
             ORDER BY st.id DESC, (p.tmdb_id IS NULL), shared DESC, o.show_id \
             LIMIT 1",
        )
        .fetch_optional(&db.pool)
        .await?;
        let Some((show_id, into, shared)) = next else {
            return Ok(folded);
        };
        merge_show_into(db, show_id, into).await?;
        tracing::info!(
            target: "media_core::scanner",
            show_id,
            into,
            shared,
            "stale unmatched show row folded into the row holding its files"
        );
        folded += 1;
    }
}

/// The TMDB series of the matched show rows holding files under `folder`,
/// most files first, `except` aside.
async fn folder_show_ids(
    db: &Db,
    folder: &Path,
    except: Option<i64>,
) -> Result<Vec<i64>, AppError> {
    let Some(folder) = folder.to_str() else {
        return Ok(Vec::new());
    };
    // Every path under `folder/` sorts in `[folder/, folder0)` ('0' follows
    // '/'), a range the UNIQUE path index answers without a scan.
    let lo = format!("{folder}/");
    let hi = format!("{folder}0");
    let ids: Vec<i64> = sqlx::query_scalar(
        "SELECT s.tmdb_id FROM shows s JOIN episodes e ON e.show_id = s.id \
         JOIN media_files m ON m.id = e.file_id \
         WHERE m.path >= ? AND m.path < ? AND s.tmdb_id IS NOT NULL AND s.id IS NOT ? \
         GROUP BY s.id ORDER BY COUNT(*) DESC, s.id",
    )
    .bind(&lo)
    .bind(&hi)
    .bind(except)
    .fetch_all(&db.pool)
    .await?;
    Ok(ids)
}

/// [`folder_show_ids`] for a file whose show has no row yet (`stored` is
/// `None`): the series the rest of its folder is matched to. A show already
/// on a row needs none (its stored match decides ties).
async fn new_show_siblings(db: &Db, path: &str, stored: Option<i64>) -> Result<Vec<i64>, AppError> {
    if stored.is_some() {
        return Ok(Vec::new());
    }
    match crate::show_match::show_folder(Path::new(path)) {
        Some(folder) => folder_show_ids(db, &folder, None).await,
        None => Ok(Vec::new()),
    }
}

/// Set a matched show's display title to its series' TMDB name; `true` when
/// it changed. `norm_title` stays: it is the key the files' parsed names
/// look the row up by, not a display value.
async fn retitle_show(db: &Db, show_id: i64, name: &str) -> Result<bool, AppError> {
    let name = name.trim();
    if name.is_empty() {
        return Ok(false);
    }
    let changed = sqlx::query("UPDATE shows SET title = ? WHERE id = ? AND title != ?")
        .bind(name)
        .bind(show_id)
        .bind(name)
        .execute(&db.pool)
        .await?
        .rows_affected();
    if changed > 0 {
        tracing::info!(
            target: "media_core::scanner",
            show_id,
            title = %name,
            "show title set to its TMDB name"
        );
    }
    Ok(changed > 0)
}

async fn stamp_match_rule(db: &Db, show_id: i64) -> Result<(), AppError> {
    sqlx::query("UPDATE shows SET tmdb_match_rule = ? WHERE id = ?")
        .bind(SHOW_MATCH_RULE)
        .bind(show_id)
        .execute(&db.pool)
        .await?;
    Ok(())
}

/// Move show row `show_id` from TMDB series `old` to `m`. Every metadata
/// column is overwritten (the old values describe the wrong series), the
/// split chain is cleared for the split pass to re-decide, and the episodes
/// are re-fetched from `m`; a transient failure leaves the rest untitled and
/// due, so the regular backfill finishes them. When another row already holds
/// `m` (the One Piece files split across the anime and the live action rows),
/// this row is folded into that one instead ([`merge_show_into`]).
/// Returns the episodes re-fetched and the row merged into, if any.
async fn rebind_show(
    db: &Db,
    tmdb: &TmdbClient,
    show_id: i64,
    old: i64,
    m: &TmdbMatch,
) -> Result<(usize, Option<i64>), AppError> {
    // A row an admin bound keeps its series (its callers skip it too).
    if show_locked(db, show_id).await? {
        return Ok((0, None));
    }
    let holder: Option<i64> =
        sqlx::query_scalar("SELECT id FROM shows WHERE tmdb_id = ? AND id != ?")
            .bind(m.tmdb_id)
            .bind(show_id)
            .fetch_optional(&db.pool)
            .await?;
    if let Some(target) = holder {
        let moved = merge_show_into(db, show_id, target).await?;
        // A moved row's title, air date and still pin came from the old
        // series (Seven Deadly Sins showed Four Knights' titles): cleared
        // first, so a miss or an outage leaves it untitled for the backfill
        // and the file-name pass, never the old series'.
        for &(season, episode) in &moved {
            sqlx::query(
                "UPDATE episodes SET title = NULL, air_date = NULL, tmdb_episode = NULL, \
                 tmdb_lookup_attempts = 0, tmdb_lookup_failed_at = NULL \
                 WHERE show_id = ? AND season = ? AND episode = ?",
            )
            .bind(target)
            .bind(season)
            .bind(episode)
            .execute(&db.pool)
            .await?;
        }
        let mut done = 0usize;
        for (season, episode) in moved {
            match lookup_episode(db, tmdb, (target, m.tmdb_id), season, episode, None).await? {
                TmdbFetch::Found(ep) => {
                    upsert_episode_metadata(db, target, season, episode, &ep).await?;
                }
                TmdbFetch::DefinitiveMiss => {
                    record_episode_lookup_failure(db, target, season, episode).await?;
                }
                TmdbFetch::Transient => break,
            }
            done += 1;
        }
        return Ok((done, Some(target)));
    }

    // A same-name row's key carries its series ("one piece tmdb111110").
    let key: Option<String> = sqlx::query_scalar("SELECT norm_title FROM shows WHERE id = ?")
        .bind(show_id)
        .fetch_one(&db.pool)
        .await?;
    let key = key.and_then(|k| {
        let base = k.strip_suffix(&format!(" tmdb{old}"))?;
        Some(format!("{base} tmdb{}", m.tmdb_id))
    });
    let key_free = match &key {
        Some(k) => sqlx::query_scalar::<_, i64>("SELECT id FROM shows WHERE norm_title = ?")
            .bind(k)
            .fetch_optional(&db.pool)
            .await?
            .is_none(),
        None => false,
    };
    sqlx::query(
        "UPDATE shows SET tmdb_id = ?, tvdb_id = ?, imdb_id = ?, title = ?, year = ?, \
         overview = ?, poster_path = ?, content_rating = ?, tmdb_split_key = NULL, \
         tmdb_split_chain = NULL, tmdb_episode_group_key = NULL, tmdb_episode_group = NULL, \
         norm_title = CASE WHEN ? THEN ? ELSE norm_title END \
         WHERE id = ?",
    )
    .bind(m.tmdb_id)
    .bind(m.tvdb_id)
    .bind(&m.imdb_id)
    .bind(&m.title)
    .bind(m.year)
    .bind(&m.overview)
    .bind(&m.poster_path)
    .bind(&m.content_rating)
    .bind(key_free)
    .bind(&key)
    .bind(show_id)
    .execute(&db.pool)
    .await?;
    sqlx::query(
        "UPDATE episodes SET title = NULL, air_date = NULL, tmdb_lookup_attempts = 0, \
         tmdb_lookup_failed_at = NULL WHERE show_id = ?",
    )
    .bind(show_id)
    .execute(&db.pool)
    .await?;
    let done = reenrich_show_episodes(db, tmdb, show_id, m.tmdb_id, None)
        .await?
        .unwrap_or(0);
    Ok((done, None))
}

/// Overwrite one episode's title and air date and clear its negcache.
async fn upsert_episode_metadata(
    db: &Db,
    show_id: i64,
    season: i64,
    episode: i64,
    ep: &TmdbEpisode,
) -> Result<(), AppError> {
    sqlx::query(
        "UPDATE episodes SET title = ?, air_date = ?, tmdb_lookup_attempts = 0, \
         tmdb_lookup_failed_at = NULL WHERE show_id = ? AND season = ? AND episode = ?",
    )
    .bind(&ep.title)
    .bind(&ep.air_date)
    .bind(show_id)
    .bind(season)
    .bind(episode)
    .execute(&db.pool)
    .await?;
    Ok(())
}

/// Fold show row `from` into `to` and delete it, episode by episode
/// ([`move_episode`]; the moved slots are returned, for re-fetching).
/// Collection entries move too.
async fn merge_show_into(db: &Db, from: i64, to: i64) -> Result<Vec<(i64, i64)>, AppError> {
    let rows: Vec<(i64, i64, i64, i64)> =
        sqlx::query_as("SELECT id, season, episode, file_id FROM episodes WHERE show_id = ?")
            .bind(from)
            .fetch_all(&db.pool)
            .await?;
    let mut moved = Vec::new();
    for row in rows {
        moved.extend(move_episode(db, row, to).await?);
    }
    sqlx::query(
        "UPDATE OR IGNORE collection_items SET media_id = ? \
         WHERE media_kind = 'show' AND media_id = ?",
    )
    .bind(to)
    .bind(from)
    .execute(&db.pool)
    .await?;
    sqlx::query("DELETE FROM collection_items WHERE media_kind = 'show' AND media_id = ?")
        .bind(from)
        .execute(&db.pool)
        .await?;
    sqlx::query("DELETE FROM shows WHERE id = ?")
        .bind(from)
        .execute(&db.pool)
        .await?;
    Ok(moved)
}

/// Move episode row `ep_id` (backed by `file_id`) to slot `(season,
/// episode)` of show `to`: its own slot for a move between shows, a new one
/// when its file is re-numbered (a file parked at S0E0 that now parses).
/// When `to` lacks the slot the row moves over untitled and the slot is
/// returned, for re-fetching. When `to` has it (another row on the same
/// file, or the same season and episode) `to`'s row is kept, pointed at the
/// higher-resolution file ([`upsert_episode`]), the moved row's watch state,
/// markers and playlist entries move to it where it has none and are dropped
/// where it has its own, and the moved row is deleted.
async fn move_episode(
    db: &Db,
    (ep_id, season, episode, file_id): (i64, i64, i64, i64),
    to: i64,
) -> Result<Option<(i64, i64)>, AppError> {
    let same_file: Option<(i64, i64, i64)> = sqlx::query_as(
        "SELECT id, season, episode FROM episodes WHERE show_id = ? AND file_id = ? \
         AND id != ? ORDER BY id LIMIT 1",
    )
    .bind(to)
    .bind(file_id)
    .bind(ep_id)
    .fetch_optional(&db.pool)
    .await?;
    let keep: Option<(i64, i64, i64)> = match same_file {
        Some(row) => Some(row),
        None => {
            sqlx::query_as(
                "SELECT id, season, episode FROM episodes \
                 WHERE show_id = ? AND season = ? AND episode = ? AND id != ?",
            )
            .bind(to)
            .bind(season)
            .bind(episode)
            .bind(ep_id)
            .fetch_optional(&db.pool)
            .await?
        }
    };
    let Some((keep, keep_season, keep_episode)) = keep else {
        sqlx::query(
            "UPDATE episodes SET show_id = ?, season = ?, episode = ?, title = NULL, \
             air_date = NULL, tmdb_lookup_attempts = 0, tmdb_lookup_failed_at = NULL \
             WHERE id = ?",
        )
        .bind(to)
        .bind(season)
        .bind(episode)
        .bind(ep_id)
        .execute(&db.pool)
        .await?;
        return Ok(Some((season, episode)));
    };
    upsert_episode(db, to, keep_season, keep_episode, file_id, None).await?;
    for (moved, dropped) in [
        (
            "UPDATE OR IGNORE media_watch_state SET media_id = ? \
             WHERE media_kind = 'episode' AND media_id = ?",
            "DELETE FROM media_watch_state WHERE media_kind = 'episode' AND media_id = ?",
        ),
        (
            "UPDATE OR IGNORE media_markers SET media_id = ? \
             WHERE media_kind = 'episode' AND media_id = ?",
            "DELETE FROM media_markers WHERE media_kind = 'episode' AND media_id = ?",
        ),
        (
            "UPDATE OR IGNORE playlist_items SET media_id = ? \
             WHERE media_kind = 'episode' AND media_id = ?",
            "DELETE FROM playlist_items WHERE media_kind = 'episode' AND media_id = ?",
        ),
    ] {
        sqlx::query(moved)
            .bind(keep)
            .bind(ep_id)
            .execute(&db.pool)
            .await?;
        sqlx::query(dropped).bind(ep_id).execute(&db.pool).await?;
    }
    move_content_marks(db, "episode", ep_id, keep).await?;
    sqlx::query("DELETE FROM episodes WHERE id = ?")
        .bind(ep_id)
        .execute(&db.pool)
        .await?;
    Ok(None)
}

/// Carry a folded title's family-filter marks, analysis and reports to the row
/// that survives it: an admin's decisions are nowhere else, and without them
/// the film plays unfiltered. The survivor's own analysis wins.
async fn move_content_marks(db: &Db, kind: &str, from: i64, into: i64) -> Result<(), AppError> {
    for sql in [
        "UPDATE content_marks SET media_id = ?1 WHERE media_kind = ?3 AND media_id = ?2",
        "UPDATE content_reports SET media_id = ?1 WHERE media_kind = ?3 AND media_id = ?2",
        "UPDATE OR IGNORE content_analysis SET media_id = ?1 WHERE media_kind = ?3 AND media_id = ?2",
        "DELETE FROM content_analysis WHERE media_kind = ?3 AND media_id = ?2 AND ?1 <> ?2",
    ] {
        sqlx::query(sql)
            .bind(into)
            .bind(from)
            .bind(kind)
            .execute(&db.pool)
            .await?;
    }
    Ok(())
}

/// What [`fold_stray_folder_episodes`] changed.
#[derive(Debug, Default)]
struct StrayReport {
    moved: usize,
    repointed: usize,
    attached: usize,
    /// S0E0 rows whose file now parses to a numbered slot, moved onto it.
    reslotted: usize,
    /// `(show_id, season, episode)` rows left untitled, for re-fetching.
    refetch: Vec<(i64, i64, i64)>,
}

/// Put episodes filed under the wrong matched show back with their folder's.
/// A matched row's **home** is the show folder most of its files are in. An
/// episode of row R whose file is in another row Q's home (Q the only row at
/// home there, on another series) is a stray: before the folder-aware match,
/// "Scrubs.2026.S01E01" files keyed to the "scrubs" row of the 2004 series
/// and took its S01E01-E09 slots by resolution, hiding the original files;
/// 42 "Dragon Ball" files sat in "Dragon Ball Z". A stray goes back to R's
/// own file for that slot when R's home has one no row holds (the displaced
/// original, so the row keeps its watch state), else moves to Q
/// ([`move_episode`]). Then every file no row holds, in some row's home,
/// takes that row's slot for its parsed season and episode if the slot is
/// empty (a second copy of a held slot stays unbound). Local only: no TMDB
/// requests; a folder with no single home row is left alone.
#[cfg(test)]
async fn fold_stray_folder_episodes(db: &Db) -> Result<StrayReport, AppError> {
    fold_stray_folder_episodes_under(db, SecondReading::Off).await
}

/// [`fold_stray_folder_episodes`] under the scan's second reading, which
/// only [`reslot_unnumbered_episodes`] reads.
async fn fold_stray_folder_episodes_under(
    db: &Db,
    mode: SecondReading,
) -> Result<StrayReport, AppError> {
    use crate::show_match::show_folder;
    let mut report = StrayReport::default();
    reslot_unnumbered_episodes(db, &mut report, mode).await?;
    let rows: Vec<(i64, i64, i64, i64, i64, String)> = sqlx::query_as(
        "SELECT e.id, e.show_id, e.season, e.episode, e.file_id, m.path \
         FROM episodes e JOIN media_files m ON m.id = e.file_id \
         JOIN shows s ON s.id = e.show_id WHERE s.tmdb_id IS NOT NULL",
    )
    .fetch_all(&db.pool)
    .await?;
    let series: HashMap<i64, i64> =
        sqlx::query_as::<_, (i64, i64)>("SELECT id, tmdb_id FROM shows WHERE tmdb_id IS NOT NULL")
            .fetch_all(&db.pool)
            .await?
            .into_iter()
            .collect();
    let mut per_show: HashMap<i64, BTreeMap<PathBuf, usize>> = HashMap::new();
    let folder_of: Vec<Option<PathBuf>> =
        rows.iter().map(|r| show_folder(Path::new(&r.5))).collect();
    for (row, folder) in rows.iter().zip(&folder_of) {
        if let Some(folder) = folder {
            *per_show
                .entry(row.1)
                .or_default()
                .entry(folder.clone())
                .or_default() += 1;
        }
    }
    // A row's home: its single most-used folder (a tie has none).
    let mut home: HashMap<i64, PathBuf> = HashMap::new();
    for (show, folders) in &per_show {
        let best = folders.values().copied().max().unwrap_or(0);
        let mut top = folders.iter().filter(|(_, n)| **n == best);
        if let (Some((folder, _)), None) = (top.next(), top.next()) {
            home.insert(*show, folder.clone());
        }
    }
    let mut homed: HashMap<PathBuf, Vec<i64>> = HashMap::new();
    for (show, folder) in &home {
        homed.entry(folder.clone()).or_default().push(*show);
    }
    let home_row = |folder: &Path| match homed.get(folder).map(Vec::as_slice) {
        Some([only]) => Some(*only),
        _ => None,
    };

    // Files no episode row holds, by (folder, season, episode); the
    // highest-resolution file of a slot first.
    let unbound: Vec<(i64, String, Option<i64>)> = sqlx::query_as(
        "SELECT m.id, m.path, m.video_height FROM media_files m \
         WHERE NOT EXISTS (SELECT 1 FROM episodes e WHERE e.file_id = m.id) \
         AND NOT EXISTS (SELECT 1 FROM movies v WHERE v.file_id = m.id) \
         ORDER BY m.video_height DESC, m.id",
    )
    .fetch_all(&db.pool)
    .await?;
    let slot_of = |path: &str| -> Option<(PathBuf, i64, i64)> {
        let path = Path::new(path);
        let folder = show_folder(path)?;
        let name = path.file_name()?.to_str()?;
        // Only a number the name itself carries homes a file: the path
        // parser's second reading is the scan's own to apply ([`filed_reading`]).
        match filename::classify_without_fallback(filename::RootKind::Shows, path, name) {
            // Episode 0 is the parser's "no number found" ("s02e03.mkv"), not a slot.
            ParsedName::Episode {
                season, episode, ..
            } if episode > 0 => Some((folder, season, episode)),
            _ => None,
        }
    };
    let mut free: Vec<(i64, (PathBuf, i64, i64))> = unbound
        .iter()
        .filter(|(_, path, _)| {
            homed.contains_key(
                show_folder(Path::new(path))
                    .as_deref()
                    .unwrap_or(Path::new("")),
            )
        })
        .filter_map(|(id, path, _)| Some((*id, slot_of(path)?)))
        .collect();

    for (row, folder) in rows.iter().zip(&folder_of) {
        let &(ep_id, show, season, episode, file_id, _) = row;
        let (Some(folder), Some(own)) = (folder, home.get(&show)) else {
            continue;
        };
        if folder == own {
            continue;
        }
        let Some(target) = home_row(folder) else {
            continue;
        };
        if target == show || series.get(&target) == series.get(&show) {
            continue;
        }
        let original = free
            .iter()
            .position(|(_, slot)| slot.0 == *own && slot.1 == season && slot.2 == episode);
        if let Some(i) = original {
            let (original, _) = free.remove(i);
            sqlx::query("UPDATE episodes SET file_id = ? WHERE id = ?")
                .bind(original)
                .bind(ep_id)
                .execute(&db.pool)
                .await?;
            report.repointed += 1;
            let held: Option<i64> =
                sqlx::query_scalar("SELECT id FROM episodes WHERE file_id = ? LIMIT 1")
                    .bind(file_id)
                    .fetch_optional(&db.pool)
                    .await?;
            if held.is_none() {
                let path: String = sqlx::query_scalar("SELECT path FROM media_files WHERE id = ?")
                    .bind(file_id)
                    .fetch_one(&db.pool)
                    .await?;
                free.extend(slot_of(&path).map(|slot| (file_id, slot)));
            }
        } else {
            if let Some((s, e)) =
                move_episode(db, (ep_id, season, episode, file_id), target).await?
            {
                report.refetch.push((target, s, e));
            }
            report.moved += 1;
        }
    }

    for (file_id, (folder, season, episode)) in free {
        let Some(show) = home_row(&folder) else {
            continue;
        };
        let taken: Option<i64> = sqlx::query_scalar(
            "SELECT id FROM episodes WHERE show_id = ? AND season = ? AND episode = ?",
        )
        .bind(show)
        .bind(season)
        .bind(episode)
        .fetch_optional(&db.pool)
        .await?;
        if taken.is_some() {
            continue;
        }
        upsert_episode(db, show, season, episode, file_id, None).await?;
        report.attached += 1;
        report.refetch.push((show, season, episode));
    }
    if report.moved + report.repointed + report.attached + report.reslotted > 0 {
        tracing::info!(
            target: "media_core::scanner",
            moved = report.moved,
            repointed = report.repointed,
            attached = report.attached,
            reslotted = report.reslotted,
            "episodes filed outside their show's folder went home"
        );
    }
    Ok(report)
}

/// Days before a file [`place_absolute_episodes`] could not place is
/// checked again (TMDB may add a season or an episode group meanwhile).
const ABSOLUTE_RECHECK_DAYS: i64 = 30;

/// Where series-wide number `number` falls in `order` (`(season, episode
/// count)` in season order): `(season, episode)`, or `None` past its end.
fn place_in_order(order: &[(i64, i64)], number: i64) -> Option<(i64, i64)> {
    let mut before = 0;
    for &(season, count) in order {
        if number <= before + count {
            return Some((season, number - before));
        }
        before += count;
    }
    None
}

/// Place every file named by a series-wide number ("One Piece - 517") that
/// the parser left unnumbered: no row holds it, or one holds it at episode
/// 0. Only a file in a "Season N" folder of a matched show's folder, with no
/// season marker in its name. The number is counted through each season
/// ordering TMDB has for the series ([`TmdbClient::season_orders`]) that
/// fits the show's numbered rows (no row's episode past its season's count:
/// TMDB's own One Piece seasons do not fit Sonarr's, its "TVDB Order" group
/// does). The file takes the slot only when every fitting ordering gives the
/// same one, in the file's own folder season, and no row has it; anything
/// else is left unplaced rather than guessed, and checked again after
/// [`ABSOLUTE_RECHECK_DAYS`]. A slot placed by TMDB's own seasons is
/// returned for its title; one placed by a group is not, as the episode
/// lookup goes by TMDB's own seasons.
///
/// A file no series-wide number places, in the same folders, is tried by
/// the numbers standing alone in its name ([`filename::bare_numbers`]),
/// each kept only within the folder season's episode count under every
/// fitting ordering (TMDB's own seasons when none fits). A name that parses
/// to a slot is not read this way. A lone `NEE` number whose first digit is the folder's
/// season names episode EE ("Season 1/family.ties.121": S01E21), unless a
/// file in that folder is named by a number that form cannot read
/// ("Dragonball.Z.-.038.-" beside "-.104.-": that release numbers the series
/// absolutely). Otherwise one to three numbers are each looked up on TMDB,
/// and the file takes the one whose episode title stands whole in its name
/// ("Season 1/A. 1 Anthony's Friend": S01E01 "Anthony's Friend"); none or
/// several such numbers leave it unplaced. Such a slot is the folder's own,
/// so it is re-fetched for its title as any row of the show is. Returns
/// files placed and slots to re-fetch.
async fn place_absolute_episodes(
    db: &Db,
    tmdb: &TmdbClient,
) -> Result<(usize, Vec<(i64, i64, i64)>), AppError> {
    use crate::show_match::{season_dir_number, show_folder};
    let since = (Utc::now() - chrono::Duration::days(ABSOLUTE_RECHECK_DAYS)).to_rfc3339();
    let rows: Vec<(i64, String, Option<i64>, Option<i64>)> = sqlx::query_as(
        "SELECT m.id, m.path, \
         (SELECT e.id FROM episodes e WHERE e.file_id = m.id ORDER BY e.id LIMIT 1), \
         (SELECT e.show_id FROM episodes e WHERE e.file_id = m.id ORDER BY e.id LIMIT 1) \
         FROM media_files m \
         WHERE NOT EXISTS (SELECT 1 FROM episodes e WHERE e.file_id = m.id AND e.episode > 0) \
         AND NOT EXISTS (SELECT 1 FROM movies v WHERE v.file_id = m.id) \
         AND NOT EXISTS (SELECT 1 FROM absolute_episode_checks c \
                         WHERE c.file_id = m.id AND c.checked_at > ?) \
         ORDER BY m.video_height DESC, m.id",
    )
    .bind(&since)
    .fetch_all(&db.pool)
    .await?;
    // Per show: its TMDB id, the orderings that fit its rows, and whether
    // TMDB's own seasons are one of them. `None`: nothing to place by.
    type Fit = Option<(i64, Vec<Vec<(i64, i64)>>, bool, Vec<(i64, i64)>)>;
    let mut fits: HashMap<i64, Fit> = HashMap::new();
    let mut absolute_folders: HashMap<String, bool> = HashMap::new();
    let mut placed = 0usize;
    let mut refetch = Vec::new();
    for (file_id, path, held, held_show) in rows {
        let file = Path::new(&path);
        let Some(name) = file.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let number = filename::absolute_number(name);
        // A name that parses to a slot (another file holds it) is not read
        // again by its other numbers.
        // (Without the path parser's second reading: a file it numbered has
        // its row already, and this pass reads the others as it always did.)
        let parsed = matches!(
            filename::classify_without_fallback(filename::RootKind::Shows, file, name),
            ParsedName::Episode { episode, .. } if episode > 0
        );
        let bare = if parsed {
            Vec::new()
        } else {
            filename::bare_numbers(name)
        };
        if number.is_none() && bare.is_empty() {
            continue;
        }
        let Some(season) = file
            .parent()
            .and_then(|d| d.file_name()?.to_str())
            .and_then(season_dir_number)
            .filter(|s| *s > 0)
        else {
            continue;
        };
        let show = match held_show {
            Some(show) => Some(show),
            None => match show_folder(file).as_deref().and_then(Path::to_str) {
                Some(folder) => {
                    let shows: Vec<i64> = sqlx::query_scalar(
                        "SELECT DISTINCT e.show_id FROM episodes e \
                         JOIN media_files m ON m.id = e.file_id \
                         JOIN shows s ON s.id = e.show_id \
                         WHERE s.tmdb_id IS NOT NULL AND m.path >= ? AND m.path < ? LIMIT 2",
                    )
                    .bind(format!("{folder}/"))
                    .bind(format!("{folder}0"))
                    .fetch_all(&db.pool)
                    .await?;
                    match shows.as_slice() {
                        [only] => Some(*only),
                        _ => None,
                    }
                }
                None => None,
            },
        };
        let Some(show) = show else {
            continue;
        };
        if let std::collections::hash_map::Entry::Vacant(vacant) = fits.entry(show) {
            let tmdb_id: Option<i64> = sqlx::query_scalar("SELECT tmdb_id FROM shows WHERE id = ?")
                .bind(show)
                .fetch_optional(&db.pool)
                .await?
                .flatten();
            let fit = match tmdb_id {
                None => None,
                Some(tmdb_id) => match tmdb.season_orders(tmdb_id).await {
                    TmdbFetch::Transient => continue,
                    TmdbFetch::DefinitiveMiss => None,
                    TmdbFetch::Found(orders) => {
                        let numbered: Vec<(i64, i64)> = sqlx::query_as(
                            "SELECT season, MAX(episode) FROM episodes \
                             WHERE show_id = ? AND season > 0 AND episode > 0 GROUP BY season",
                        )
                        .bind(show)
                        .fetch_all(&db.pool)
                        .await?;
                        let fits_rows = |order: &Vec<(i64, i64)>| {
                            numbered.iter().all(|(s, max)| {
                                order.iter().any(|(os, count)| os == s && count >= max)
                            })
                        };
                        // A placed row is re-fetched where a lookup finds it:
                        // TMDB's own seasons fit, or its TVDB order is chosen.
                        let own = orders.first().is_some_and(fits_rows)
                            || show_episode_group(db, show, tmdb_id).await?.is_some();
                        let own_order = orders.first().cloned().unwrap_or_default();
                        Some((
                            tmdb_id,
                            orders.into_iter().filter(fits_rows).collect(),
                            own,
                            own_order,
                        ))
                    }
                },
            };
            vacant.insert(fit);
        }
        let mut slot = None;
        let mut own = false;
        let mut rule = "absolute";
        if let Some(Some((tmdb_id, orders, own_fits, own_order))) = fits.get(&show) {
            let slots: Vec<Option<(i64, i64)>> = number
                .map(|n| orders.iter().map(|o| place_in_order(o, n)).collect())
                .unwrap_or_default();
            if let Some((Some(first), rest)) = slots.split_first()
                && rest.iter().all(|s| *s == Some(*first))
                && first.0 == season
            {
                slot = Some(*first);
                own = *own_fits;
            }
            // The folder season's episode count under every fitting order, or
            // under TMDB's own seasons when none fits the whole show (Family
            // Ties: later seasons run past TMDB's, season 1 does not).
            let count_in =
                |o: &Vec<(i64, i64)>| o.iter().find(|(s, _)| *s == season).map_or(0, |(_, c)| *c);
            let count = if orders.is_empty() {
                count_in(own_order)
            } else {
                orders.iter().map(count_in).min().unwrap_or(0)
            };
            let in_season: Vec<i64> = bare
                .iter()
                .copied()
                .filter(|n| (1..=count).contains(n))
                .collect();
            if slot.is_none()
                && let Some(episode) =
                    filename::season_digits_episode(&bare, season).filter(|e| *e <= count)
            {
                let folder = file.parent().and_then(Path::to_str).unwrap_or_default();
                let absolute = match absolute_folders.get(folder) {
                    Some(absolute) => *absolute,
                    None => {
                        let absolute = folder_numbers_absolutely(db, folder, season).await?;
                        absolute_folders.insert(folder.to_string(), absolute);
                        absolute
                    }
                };
                if !absolute {
                    slot = Some((season, episode));
                    own = true;
                    rule = "season digits";
                }
            } else if slot.is_none() && (1..=3).contains(&in_season.len()) {
                match titled_number(db, tmdb, (show, *tmdb_id, season), &in_season, name).await? {
                    TmdbFetch::Transient => continue,
                    TmdbFetch::DefinitiveMiss => {}
                    TmdbFetch::Found(episode) => {
                        slot = Some((season, episode));
                        own = true;
                        rule = "titled number";
                    }
                }
            }
        }
        let free = match slot {
            Some((s, e)) => sqlx::query_scalar::<_, i64>(
                "SELECT id FROM episodes WHERE show_id = ? AND season = ? AND episode = ?",
            )
            .bind(show)
            .bind(s)
            .bind(e)
            .fetch_optional(&db.pool)
            .await?
            .is_none(),
            None => false,
        };
        let Some((s, e)) = slot.filter(|_| free) else {
            sqlx::query(
                "INSERT INTO absolute_episode_checks (file_id, checked_at) VALUES (?, ?) \
                 ON CONFLICT(file_id) DO UPDATE SET checked_at = excluded.checked_at",
            )
            .bind(file_id)
            .bind(now_rfc3339())
            .execute(&db.pool)
            .await?;
            continue;
        };
        let moved = match held {
            Some(ep_id) => move_episode(db, (ep_id, s, e, file_id), show).await?,
            None => {
                upsert_episode(db, show, s, e, file_id, None).await?;
                Some((s, e))
            }
        };
        if own && let Some((s, e)) = moved {
            refetch.push((show, s, e));
        }
        tracing::info!(
            target: "media_core::scanner",
            show_id = show,
            rule,
            season = s,
            episode = e,
            path = %path,
            "unnumbered file placed in its season"
        );
        placed += 1;
    }
    Ok((placed, refetch))
}

/// An episode row of one season with its file: id, show, episode, title,
/// file path and video height.
type SlotRow = (i64, i64, i64, Option<String>, String, Option<i64>);

/// Hand a held slot to the unbound file its title names, when the file
/// holding it is named for another episode. The Wiggles (live 2026-11-29):
/// Amazon's season 2 runs one episode behind TVDB's and TMDB's from episode
/// 4, so "S02E04.Your.Body" held S02E04 "Dressing Up" while the file named
/// "WIGGLES TV - S2 - 04 - DRESSING UP" stayed an unbound second copy. Only
/// a file no row holds, in a "Season N" folder of one show's rows, is
/// considered. Its slot is the one its name parses to in that season, or,
/// for a name that parses to none ("C. 3 Murray's Shirt"), a number standing
/// alone in it. The file takes the slot only when the slot's title (not a
/// placeholder) stands whole in its name and not in the holder's, the
/// holder's name carries the whole title of another episode of that season,
/// the file is at least the holder's resolution ([`upsert_episode`] would
/// not undo it), and exactly one slot qualifies. The row keeps its id and
/// watch state; the holder becomes the unbound copy. Local only. Returns
/// rows re-pointed.
async fn repoint_mistitled_slots(db: &Db) -> Result<usize, AppError> {
    use crate::show_match::season_dir_number;
    use crate::tmdb_split::normalized_name;
    let unbound: Vec<(i64, String, Option<i64>)> = sqlx::query_as(
        "SELECT m.id, m.path, m.video_height FROM media_files m \
         WHERE NOT EXISTS (SELECT 1 FROM episodes e WHERE e.file_id = m.id) \
         AND NOT EXISTS (SELECT 1 FROM movies v WHERE v.file_id = m.id) ORDER BY m.id",
    )
    .fetch_all(&db.pool)
    .await?;
    let words = |name: &str| format!(" {} ", normalized_name(name));
    let has = |words: &str, title: &str| words.contains(&format!(" {title} "));
    let mut repointed = 0usize;
    for (file_id, path, height) in unbound {
        let file = Path::new(&path);
        let Some(name) = file.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(folder) = file.parent().and_then(Path::to_str) else {
            continue;
        };
        let Some(season) = file
            .parent()
            .and_then(|d| d.file_name()?.to_str())
            .and_then(season_dir_number)
            .filter(|s| *s > 0)
        else {
            continue;
        };
        let candidates =
            match filename::classify_without_fallback(filename::RootKind::Shows, file, name) {
                ParsedName::Episode {
                    season: s, episode, ..
                } if episode > 0 => {
                    if s != season {
                        continue;
                    }
                    vec![episode]
                }
                _ => filename::bare_numbers(name),
            };
        if candidates.is_empty() {
            continue;
        }
        // The season's rows of the one show filed from this folder.
        let rows: Vec<SlotRow> = sqlx::query_as(
            "SELECT e.id, e.show_id, e.episode, e.title, m.path, m.video_height \
             FROM episodes e JOIN media_files m ON m.id = e.file_id \
             WHERE e.season = ? AND e.show_id IN (SELECT DISTINCT e2.show_id FROM episodes e2 \
             JOIN media_files m2 ON m2.id = e2.file_id WHERE m2.path >= ? AND m2.path < ?)",
        )
        .bind(season)
        .bind(format!("{folder}/"))
        .bind(format!("{folder}0"))
        .fetch_all(&db.pool)
        .await?;
        if rows.iter().map(|r| r.1).collect::<HashSet<_>>().len() != 1 {
            continue;
        }
        let titles: Vec<(i64, String)> = rows
            .iter()
            .filter_map(|r| Some((r.2, normalized_name(r.3.as_deref()?))))
            .filter(|(e, t)| !t.is_empty() && *t != format!("episode {e}"))
            .collect();
        let own = words(name);
        let picks: Vec<_> = rows
            .iter()
            .filter(|r| candidates.contains(&r.2))
            .filter(|r| {
                let Some((_, title)) = titles.iter().find(|(e, _)| *e == r.2) else {
                    return false;
                };
                let held = words(
                    Path::new(&r.4)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or_default(),
                );
                has(&own, title)
                    && !has(&held, title)
                    && titles
                        .iter()
                        .any(|(e, other)| *e != r.2 && has(&held, other))
                    && height.unwrap_or(0) >= r.5.unwrap_or(0)
            })
            .collect();
        let [(ep_id, show, episode, _, held_path, _)] = picks.as_slice() else {
            continue;
        };
        sqlx::query("UPDATE episodes SET file_id = ? WHERE id = ?")
            .bind(file_id)
            .bind(ep_id)
            .execute(&db.pool)
            .await?;
        tracing::info!(
            target: "media_core::scanner",
            show_id = show,
            season,
            episode,
            path = %path,
            was = %held_path,
            "held slot handed to the file its title names"
        );
        repointed += 1;
    }
    Ok(repointed)
}

/// Whether a file in `folder` (a "Season N" folder) is named by a
/// series-wide number the `NEE` form cannot read in `season`
/// ([`filename::season_digits_episode`]): "Dragonball.Z.-.038.-" in "Season
/// 1" says that release numbers the series absolutely, so its "104" is
/// episode 104, not S01E04.
async fn folder_numbers_absolutely(db: &Db, folder: &str, season: i64) -> Result<bool, AppError> {
    let paths: Vec<String> =
        sqlx::query_scalar("SELECT path FROM media_files WHERE path >= ? AND path < ?")
            .bind(format!("{folder}/"))
            .bind(format!("{folder}0"))
            .fetch_all(&db.pool)
            .await?;
    Ok(paths
        .iter()
        .filter_map(|p| Path::new(p).file_name()?.to_str())
        .filter_map(filename::absolute_number)
        .any(|n| filename::season_digits_episode(&[n], season).is_none()))
}

/// The one of `numbers` whose TMDB episode title (episode n of the folder
/// season, through [`lookup_episode`]) stands whole in the file's `name`
/// ("A. 1 Anthony's Friend": 1, S01E01 "Anthony's Friend"). A missing or
/// placeholder ("Episode 3") title matches nothing. `DefinitiveMiss` when
/// none or several match; `Transient` when a lookup failed, so the file is
/// tried again next scan.
async fn titled_number(
    db: &Db,
    tmdb: &TmdbClient,
    (show, tmdb_id, season): (i64, i64, i64),
    numbers: &[i64],
    name: &str,
) -> Result<TmdbFetch<i64>, AppError> {
    use crate::tmdb_split::normalized_name;
    let words = format!(" {} ", normalized_name(name));
    let mut matched = Vec::new();
    for &n in numbers {
        let title = match lookup_episode(db, tmdb, (show, tmdb_id), season, n, None).await? {
            TmdbFetch::Found(episode) => episode.title,
            TmdbFetch::DefinitiveMiss => None,
            TmdbFetch::Transient => return Ok(TmdbFetch::Transient),
        };
        let Some(title) = title.map(|t| normalized_name(&t)) else {
            continue;
        };
        if !title.is_empty()
            && title != format!("episode {n}")
            && words.contains(&format!(" {title} "))
        {
            matched.push(n);
        }
    }
    Ok(match matched.as_slice() {
        [only] => TmdbFetch::Found(*only),
        _ => TmdbFetch::DefinitiveMiss,
    })
}

/// Re-number every episode row the parser filed wrong before. A name it
/// could not number ("S01E02 - Title.mkv", "Show.E02", "Show - 05") was
/// filed at season 0, episode 0, so one file per show took that slot and the
/// rest of the folder stayed unbound; a resolution read as a marker filed
/// "Dora.13.Surprise.TVRip.640x480" at S40E480. Such a row moves to the slot
/// its file parses to now, on the same show, keeping its watch state
/// ([`move_episode`]); when another row already has the slot (the backfill
/// bound the file there, or a second copy holds it) the two fold the same
/// way. Local only.
///
/// Under [`SecondReading::On`] the slot may be the path parser's
/// ([`filed_reading`]), so a row the scan filed at S0E0 before the second
/// reading applied moves too. A dry run lists such a file from the scan
/// loop, not here.
async fn reslot_unnumbered_episodes(
    db: &Db,
    report: &mut StrayReport,
    mode: SecondReading,
) -> Result<(), AppError> {
    let mode = match mode {
        SecondReading::On => SecondReading::On,
        SecondReading::Off | SecondReading::DryRun => SecondReading::Off,
    };
    let rows: Vec<(i64, i64, i64, i64, i64, String)> = sqlx::query_as(
        "SELECT e.id, e.show_id, e.season, e.episode, e.file_id, m.path FROM episodes e \
         JOIN media_files m ON m.id = e.file_id \
         WHERE (e.season = 0 AND e.episode = 0) OR m.path GLOB '*[0-9][0-9][0-9]x[0-9][0-9][0-9]*'",
    )
    .fetch_all(&db.pool)
    .await?;
    for (ep_id, show, was_season, was_episode, file_id, path) in rows {
        let path = Path::new(&path);
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let unnumbered = (was_season, was_episode) == (0, 0);
        if !unnumbered && !filename::has_resolution_token(name) {
            continue;
        }
        let parsed = match filed_reading(db, mode, filename::RootKind::Shows, path, name).await? {
            ParsedName::Episode {
                season, episode, ..
            } if (season, episode) != (was_season, was_episode)
                && (unnumbered || (season, episode) == (0, 0)) =>
            {
                Some((season, episode))
            }
            _ => None,
        };
        let slot = match parsed {
            Some(slot) => Some(slot),
            None if unnumbered => year_folder_slot(db, show, path, name).await?,
            None => None,
        };
        let Some((season, episode)) = slot else {
            continue;
        };
        if let Some(slot) = move_episode(db, (ep_id, season, episode, file_id), show).await? {
            report.refetch.push((show, slot.0, slot.1));
        }
        report.reslotted += 1;
    }
    Ok(())
}

/// The slot of a file named by a year season ("Season 2006/MythBusters -
/// S2006E25 - Firearms Folklore", [`filename::year_season_marker`]): that
/// episode, in the one season every numbered row of `show` in the same
/// "Season <year>" folder has (2006's other files are S04Exx, so S04E25).
/// None when the folder is not that year's, or its rows disagree or are
/// absent: a year with no sibling to say its season is not guessed.
async fn year_folder_slot(
    db: &Db,
    show: i64,
    path: &Path,
    name: &str,
) -> Result<Option<(i64, i64)>, AppError> {
    let Some((year, episode)) = filename::year_season_marker(name) else {
        return Ok(None);
    };
    let Some(dir) = path.parent() else {
        return Ok(None);
    };
    let folder_year = dir
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(crate::show_match::season_dir_number);
    let Some(dir) = dir.to_str().filter(|_| folder_year == Some(year)) else {
        return Ok(None);
    };
    let seasons: Vec<i64> = sqlx::query_scalar(
        "SELECT DISTINCT e.season FROM episodes e JOIN media_files m ON m.id = e.file_id \
         WHERE e.show_id = ? AND e.season > 0 AND e.episode > 0 \
         AND m.path >= ? AND m.path < ? LIMIT 2",
    )
    .bind(show)
    .bind(format!("{dir}/"))
    .bind(format!("{dir}0"))
    .fetch_all(&db.pool)
    .await?;
    Ok(match seasons.as_slice() {
        [only] => Some((*only, episode)),
        _ => None,
    })
}

/// Fetch title and air date for untitled `(show_id, season, episode)` rows;
/// stops at the first transient failure (the scan's backfill retries).
async fn refetch_episodes(
    db: &Db,
    tmdb: &TmdbClient,
    rows: &[(i64, i64, i64)],
) -> Result<usize, AppError> {
    let mut done = 0usize;
    for &(show, season, episode) in rows {
        let tmdb_id: Option<i64> = sqlx::query_scalar("SELECT tmdb_id FROM shows WHERE id = ?")
            .bind(show)
            .fetch_optional(&db.pool)
            .await?
            .flatten();
        let Some(tmdb_id) = tmdb_id else {
            continue;
        };
        match lookup_episode(db, tmdb, (show, tmdb_id), season, episode, None).await? {
            TmdbFetch::Found(ep) => upsert_episode_metadata(db, show, season, episode, &ep).await?,
            TmdbFetch::DefinitiveMiss => {
                record_episode_lookup_failure(db, show, season, episode).await?;
            }
            TmdbFetch::Transient => break,
        }
        done += 1;
    }
    Ok(done)
}

/// The TVDB order group ([`crate::episode_group`]) show `show_id`'s
/// episodes are looked up through, when [`reconcile_episode_groups`] chose
/// one for its current match `tmdb_id`.
async fn show_episode_group(
    db: &Db,
    show_id: i64,
    tmdb_id: i64,
) -> Result<Option<String>, AppError> {
    let row: Option<(Option<String>, Option<String>)> =
        sqlx::query_as("SELECT tmdb_episode_group, tmdb_episode_group_key FROM shows WHERE id = ?")
            .bind(show_id)
            .fetch_optional(&db.pool)
            .await?;
    let decided_for = format!("{tmdb_id}:");
    Ok(row.and_then(|(group, key)| {
        group.filter(|_| key.is_some_and(|k| k.starts_with(&decided_for)))
    }))
}

/// Prefix of a `shows.tmdb_episode_group` naming the series' aired-on-TV
/// order ([`crate::episode_group::tv_order_id`]) rather than a TVDB or
/// air-date order. Such a show's files are numbered two ways in one folder:
/// MythBusters' scene files by the TV order (seasons 1-20; "S10E01" is
/// TMDB's 9x1, "Mission Impossible Mask"), its DVD and WEB-DL rips by TMDB's
/// own seasons with the title in the name ("S08E12.Hair.of.the.Dog"). So
/// each row is looked up by its file ([`tv_order_episode`]).
const TV_ORDER: &str = "tv:";

/// The episode of a TV order's `episodes` ([`TmdbClient::tv_order_episodes`])
/// a file at local `(season, episode)` is: the one its name titles
/// ([`crate::episode_group::titled_episode`], checked against the year of
/// its "Season YYYY" folder), else the TV order's episode at the slot. None
/// for an untitled file in a season the TV order leaves empty.
fn tv_order_episode<'a>(
    episodes: &'a [crate::episode_group::GroupEpisode],
    file: Option<&Path>,
    (season, episode): (i64, i64),
) -> Option<&'a crate::episode_group::GroupEpisode> {
    let titled = file.and_then(|f| file_titled_episode(episodes, f, season));
    titled.or_else(|| {
        episodes
            .iter()
            .find(|e| e.season > 0 && (e.season, e.episode) == (season, episode))
    })
}

/// The one episode of `episodes` whose title stands in `file`'s name
/// ([`crate::episode_group::titled_episode`], checked against the year of
/// its "Season YYYY" folder, else against local `season`).
fn file_titled_episode<'a>(
    episodes: &'a [crate::episode_group::GroupEpisode],
    file: &Path,
    season: i64,
) -> Option<&'a crate::episode_group::GroupEpisode> {
    let name = file.file_name()?.to_str()?;
    let year = file
        .parent()
        .and_then(|p| p.file_name()?.to_str())
        .and_then(crate::show_match::season_dir_number)
        .filter(|y| (1900..=2099).contains(y));
    crate::episode_group::titled_episode(episodes, name, year, season)
}

/// The path of the file the row at `(season, episode)` of `show_id` holds.
async fn slot_path(
    db: &Db,
    show_id: i64,
    (season, episode): (i64, i64),
) -> Result<Option<String>, AppError> {
    Ok(sqlx::query_scalar(
        "SELECT m.path FROM episodes e JOIN media_files m ON m.id = e.file_id \
         WHERE e.show_id = ? AND e.season = ? AND e.episode = ?",
    )
    .bind(show_id)
    .bind(season)
    .bind(episode)
    .fetch_optional(&db.pool)
    .await?)
}

/// What a row's file name titles in TMDB's own season ([`own_titled_episode`]).
#[derive(Debug, Clone, PartialEq, Eq)]
struct OwnMatch<'a> {
    /// The episode the row's air date and still come from.
    episode: &'a crate::episode_group::GroupEpisode,
    /// The second episode a file of two holds ("A.and.B").
    second: Option<&'a crate::episode_group::GroupEpisode>,
    /// The row's title when it is not the episode's own: the one segment of
    /// a segmented title the file holds, or both episodes' titles.
    title: Option<String>,
}

impl OwnMatch<'_> {
    fn title(&self) -> Option<String> {
        self.title.clone().or_else(|| self.episode.title.clone())
    }

    fn claims(&self, e: &crate::episode_group::GroupEpisode) -> bool {
        self.episode.episode == e.episode || self.second.is_some_and(|s| s.episode == e.episode)
    }
}

/// How a row on TMDB's own season is titled ([`season_titles`]).
#[derive(Debug, Clone, PartialEq, Eq)]
enum OwnTitle<'a> {
    /// Its file name titles this episode (or these two) of the season.
    Named(OwnMatch<'a>),
    /// Its name titles nothing, and no row's name claims the slot's episode
    /// or the title the row holds: the slot's episode stands.
    Slot,
    /// Its name titles nothing, and another row's name claims the slot's
    /// episode or the title the row holds: the season's one episode no row
    /// claims, when this is the season's one nameless row, else none.
    Gap(Option<&'a crate::episode_group::GroupEpisode>),
}

/// How each of a season's `rows` (episode, stored title, file) is titled
/// from TMDB's own season `listing`. Files are numbered by Sonarr (TVDB's
/// order) or a disc, and TMDB's own season can order the same episodes
/// another way: "The.Simpsons.S03E03.Bart.the.Murderer" is TMDB's 3x4, and
/// its 3x3 is "When Flanders Failed". A name that titles one episode, or
/// two, decides ([`own_titled_episode`]). A row whose name titles nothing
/// keeps its slot's episode unless another row's name claims it (or the
/// title the row holds): then two rows would show one title, so it takes
/// the one episode of the season no row claims when it is the season's
/// only nameless row, and none otherwise.
fn season_titles<'a>(
    listing: &'a [crate::episode_group::GroupEpisode],
    rows: &[(i64, Option<&str>, &Path)],
    season: i64,
) -> Vec<OwnTitle<'a>> {
    let named: Vec<_> = rows
        .iter()
        .map(|(_, _, file)| own_titled_episode(listing, file, season))
        .collect();
    let claimed =
        |e: &crate::episode_group::GroupEpisode| named.iter().flatten().any(|n| n.claims(e));
    let nameless = named.iter().filter(|n| n.is_none()).count();
    let unclaimed: Vec<_> = listing.iter().filter(|e| !claimed(e)).collect();
    let spare = match unclaimed.as_slice() {
        [only] if nameless == 1 => Some(*only),
        _ => None,
    };
    rows.iter()
        .zip(named.iter())
        .map(|((episode, title, _), name)| match name {
            Some(found) => OwnTitle::Named(found.clone()),
            None if listing.iter().any(|e| {
                claimed(e)
                    && (e.episode == *episode || (title.is_some() && e.title.as_deref() == *title))
            }) =>
            {
                OwnTitle::Gap(spare)
            }
            None => OwnTitle::Slot,
        })
        .collect()
}

/// What [`own_season_lookup`] found for a slot.
enum OwnLookup {
    /// The slot's row is titled by this episode.
    Titled(TmdbEpisode),
    /// The slot's row stays untitled ([`OwnTitle::Gap`] with no spare).
    Untitled,
    /// The slot's own TMDB episode stands.
    Slot,
}

/// The [`season_titles`] title of the row at local `(season, episode)` of a
/// show on TMDB's own seasons, or a split show's chained season
/// ([`chain_season`]), its file being the slot's row's file, or `file` for
/// a slot no row holds yet. `Slot` when there is no file or show row, or on
/// any TMDB failure.
async fn own_season_lookup(
    db: &Db,
    tmdb: &TmdbClient,
    (show_id, tmdb_id): (i64, i64),
    (season, episode): (i64, i64),
    file: Option<&str>,
) -> Result<OwnLookup, AppError> {
    let chain: Option<Option<String>> =
        sqlx::query_scalar("SELECT tmdb_split_chain FROM shows WHERE id = ?")
            .bind(show_id)
            .fetch_optional(&db.pool)
            .await?;
    let Some(chain) = chain else {
        return Ok(OwnLookup::Slot);
    };
    let (series, listed) = chain_season(chain.as_deref(), tmdb_id, season);
    let mut held: Vec<(i64, Option<String>, String)> = sqlx::query_as(
        "SELECT e.episode, e.title, m.path FROM episodes e JOIN media_files m ON m.id = e.file_id \
         WHERE e.show_id = ? AND e.season = ? AND e.episode >= 1",
    )
    .bind(show_id)
    .bind(season)
    .fetch_all(&db.pool)
    .await?;
    if !held.iter().any(|(n, _, _)| *n == episode) {
        let Some(file) = file else {
            return Ok(OwnLookup::Slot);
        };
        held.push((episode, None, file.to_string()));
    }
    let TmdbFetch::Found(listing) = tmdb.season_episodes(series, listed).await else {
        return Ok(OwnLookup::Slot);
    };
    let rows: Vec<_> = held
        .iter()
        .map(|(n, title, path)| (*n, title.as_deref(), Path::new(path.as_str())))
        .collect();
    let titles = season_titles(&listing, &rows, listed);
    let at = rows.iter().position(|(n, _, _)| *n == episode);
    Ok(match at.map(|i| &titles[i]) {
        Some(OwnTitle::Named(m)) => OwnLookup::Titled(TmdbEpisode {
            title: m.title(),
            air_date: m.episode.air_date.clone(),
        }),
        Some(OwnTitle::Gap(Some(e))) => OwnLookup::Titled(TmdbEpisode {
            title: e.title.clone(),
            air_date: e.air_date.clone(),
        }),
        Some(OwnTitle::Gap(None)) => OwnLookup::Untitled,
        Some(OwnTitle::Slot) | None => OwnLookup::Slot,
    })
}

/// The TMDB `(series, season)` that local `season` of a show matched to
/// `tmdb_id` is listed at: through its stored split chain `chain`
/// ([`crate::tmdb_split`]) when it has one for this match, else the local
/// season on `tmdb_id`. Bob the Builder's season 19 is 44396's season 1.
fn chain_season(chain: Option<&str>, tmdb_id: i64, season: i64) -> (i64, i64) {
    chain
        .and_then(|s| serde_json::from_str::<SplitChain>(s).ok())
        .filter(|c| c.contains(tmdb_id))
        .and_then(|c| c.map(season, 1))
        .map_or((tmdb_id, season), |(id, s, _)| (id, s))
}

/// What a file of TMDB's own season `season` titles in its name, read only
/// after its season marker ([`filename::after_marker`]), where a release
/// names the episode: before it stands the show's name, which can be an
/// episode's title too. In order:
/// 1. two titles joined by "and" or "&", each the whole title of another
///    episode ("The.Algaes.Always.Greener.and.Spongeguard.on.Duty"): both,
///    titled "A / B" ([`paired_episodes`]);
/// 2. a title that stands in the name ([`file_titled_episode`]);
/// 3. a title that is the whole name before the first release token,
///    however short ("S01E08 - Justice Bluray-1080p"), "&" read as "and"
///    ([`whole_name_episode`]);
/// 4. one segment of a title split on " / ", " & " or " and " that is the
///    whole name ("Shell Shocked" of "Shell Shocked / Chum Bucket Supreme";
///    [`segment_episode`]).
///
/// Each must be the only episode of the season that fits. A file of two
/// episodes by number ("Arthur.S01E09-E10.Arthurs.Pet.Business.and.D.W.the.
/// Copycat") is not read: the title it matches can be its second one.
fn own_titled_episode<'a>(
    episodes: &'a [crate::episode_group::GroupEpisode],
    file: &Path,
    season: i64,
) -> Option<OwnMatch<'a>> {
    let name = file.file_name()?.to_str()?;
    let tail = filename::after_marker(name)?;
    if numbered_range(tail) {
        return None;
    }
    let lead = lead_words(tail);
    if let Some(pair) = paired_episodes(episodes, &lead) {
        return Some(pair);
    }
    let year = file
        .parent()
        .and_then(|p| p.file_name()?.to_str())
        .and_then(crate::show_match::season_dir_number)
        .filter(|y| (1900..=2099).contains(y));
    let only = |episode| OwnMatch {
        episode,
        second: None,
        title: None,
    };
    crate::episode_group::titled_episode(episodes, tail, year, season)
        .map(only)
        .or_else(|| whole_name_episode(episodes, &lead).map(only))
        .or_else(|| segment_episode(episodes, &lead))
}

/// Whether a name's tail after its season marker opens with a second
/// episode number ("-E10", ".E10", "E06", "-02"): a file of two episodes,
/// whose title can be its second one's ("Bob.the.Builder-S21E01-02-A-mazing.
/// Maze.+.Grand.Marshal.Bob").
fn numbered_range(tail: &str) -> bool {
    past_range(tail).is_some()
}

/// A [`numbered_range`] tail past its second episode number.
pub(crate) fn past_range(tail: &str) -> Option<&str> {
    static RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^(?:(?:[ ._-]*[eE]\d+)+|-\d+)(?:[ ._-]|$)").expect("range pattern")
    });
    RE.find(tail).map(|m| &tail[m.end()..])
}

/// The words of a name's tail before its first release token
/// ([`release_token`]; " - Justice Bluray-1080p.mkv": "Justice"),
/// separators dropped.
pub(crate) fn lead_words(tail: &str) -> Vec<&str> {
    tail.split(|c: char| c.is_whitespace() || c == '.' || c == '_')
        .map(|w| w.trim_matches('-'))
        .filter(|w| !w.is_empty())
        .take_while(|w| !release_token(w))
        .collect()
}

/// A word that starts a release's quality, source, codec, audio or
/// container tags, never an episode's title: "1080p", "Bluray-1080p",
/// "WEB-DL", "AMZN", "x265", "AAC5", "REPACK", "mkv".
pub(crate) fn release_token(word: &str) -> bool {
    static RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"(?i)^(?:\d{3,4}[pi]|\d{3,4}x\d{3,4}|[xh]26[45]|hevc|avc|xvid|divx|av1|10bit",
            r"|(?:blu-?ray|bd|br|web|hdtv|sdtv|pdtv|dvd|tv)(?:-?(?:rip|dl|\d{3,4}p))+",
            r"|web|bluray|blu-ray|webdl|web-dl",
            r"|amzn|dsnp|nf|hmax|hulu|pmtp|skst|cws|atvp|pcok|repack\d?|proper|multi",
            r"|sdtv|hdtv|pdtv|dvd|dvdr|raw-hd|webrip|dsr|dsrip|tvrip|hdrip|upscaled",
            r"|ita|eng|ger|german|french|truefrench|vostfr|dual|dubbed|subbed",
            r"|(?:aac|ddp|dd\+?|e?ac-?3|dts|truehd|atmos|flac|opus)[\d+]*|remux|internal",
            r"|mkv|mp4|avi|m4v)$",
        ))
        .expect("release token pattern")
    });
    RE.is_match(word)
}

/// A title or name as one run of lowercase letters and digits, its " / "
/// and "&" read as "and": "Blood & Circulation" and "Blood.and.Circulation"
/// are both "bloodandcirculation", "Roz's" and "Rozs" both "rozs".
pub(crate) fn run_key(s: &str) -> String {
    static SEPARATOR: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"\s/\s|&").expect("separator pattern"));
    crate::tmdb_split::normalized_name(&SEPARATOR.replace_all(s, " and ")).replace(' ', "")
}

/// The one episode whose whole title ([`run_key`]) is the name's `lead`
/// words, however short: "S01E08 - Justice Bluray-1080p" for "Justice",
/// "Blood.and.Circulation" for "Blood & Circulation".
fn whole_name_episode<'a>(
    episodes: &'a [crate::episode_group::GroupEpisode],
    lead: &[&str],
) -> Option<&'a crate::episode_group::GroupEpisode> {
    let lead = run_key(&lead.join(" "));
    if lead.is_empty() {
        return None;
    }
    let mut hits = episodes
        .iter()
        .filter(|e| e.title.as_deref().map(run_key).as_deref() == Some(lead.as_str()));
    match (hits.next(), hits.next()) {
        (Some(only), None) => Some(only),
        _ => None,
    }
}

/// The one episode one of whose title segments (split on " / ", " & " or
/// " and ") is the name's whole `lead` ([`run_key`]). Split on " / ", the
/// title holds several shorts and the row is titled by the one it holds
/// ("S07E01 - Shell Shocked WEBRip": "Shell Shocked" of "Shell Shocked /
/// Chum Bucket Supreme"); split otherwise it is one episode and keeps its
/// whole title ("Octonauts.S04E02.The.Hidden.Lake": "Octonauts and the
/// Hidden Lake"). A name holding more than the segment
/// ("Oceans.3.and.a.Half") is not one segment.
fn segment_episode<'a>(
    episodes: &'a [crate::episode_group::GroupEpisode],
    lead: &[&str],
) -> Option<OwnMatch<'a>> {
    static SPLIT: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)\s+(?:&|and)\s+").expect("segment pattern")
    });
    let lead = run_key(&lead.join(" "));
    if lead.is_empty() {
        return None;
    }
    let mut hits = episodes.iter().filter_map(|e| {
        let title = e.title.as_deref()?;
        let shorts: Vec<&str> = title.split(" / ").map(str::trim).collect();
        if shorts.len() > 1
            && let Some(short) = shorts.iter().find(|s| run_key(s) == lead)
        {
            return Some((e, Some(short.to_string())));
        }
        let parts: Vec<&str> = shorts.iter().flat_map(|s| SPLIT.split(s)).collect();
        (parts.len() > 1 && parts.iter().any(|p| run_key(p) == lead)).then_some((e, None))
    });
    match (hits.next(), hits.next()) {
        (Some((episode, title)), None) => Some(OwnMatch {
            episode,
            second: None,
            title,
        }),
        _ => None,
    }
}

/// Two episodes a name's `lead` words join with "and" or "&", each part
/// the whole title of one episode of the season (spelled run together, as
/// "Spongeguard" for "SpongeGuard"), titled "A / B" in the name's order.
/// None unless exactly one split gives two such episodes.
fn paired_episodes<'a>(
    episodes: &'a [crate::episode_group::GroupEpisode],
    lead: &[&str],
) -> Option<OwnMatch<'a>> {
    let titled = |part: &[&str]| {
        let part = run_key(&part.join(" "));
        if part.is_empty() {
            return None;
        }
        let mut hits = episodes
            .iter()
            .filter(|e| e.title.as_deref().map(run_key).as_deref() == Some(part.as_str()));
        match (hits.next(), hits.next()) {
            (Some(only), None) => Some(only),
            _ => None,
        }
    };
    let mut pairs = lead
        .iter()
        .enumerate()
        .filter(|(_, w)| w.eq_ignore_ascii_case("and") || **w == "&")
        .filter_map(|(i, _)| {
            let first = titled(&lead[..i])?;
            let second = titled(&lead[i + 1..])?;
            (first.episode != second.episode).then_some((first, second))
        });
    let (first, second) = match (pairs.next(), pairs.next()) {
        (Some(only), None) => only,
        _ => return None,
    };
    Some(OwnMatch {
        episode: first,
        second: Some(second),
        title: Some(format!(
            "{} / {}",
            first.title.as_deref().unwrap_or_default(),
            second.title.as_deref().unwrap_or_default()
        )),
    })
}

/// A TMDB title that names no episode: empty, a bare number ("12", "#3",
/// "1.05"), a numbered stand-in ("Episode 3", "Ep. 4", "Week 2", "Folge
/// 12", "Épisode 5", "Chapter 7", "Part 2"), or "TBA".
pub(crate) fn placeholder_title(title: &str) -> bool {
    static RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"(?i)^(?:(?:episode|episodio|episódio|épisode|ep|folge|aflevering|afsnit",
            r"|avsnitt|jakso|odcinek|epizod[ae]?|cap[ií]tulo|chapter|week|part)\.?\s*)?",
            r"#?\s*\d+(?:[.x]\d+)?$|^(?:tba|tbd|untitled)$",
            r"|^(?:episode|part|chapter|week)\s+(?:one|two|three|four|five|six|seven|eight",
            r"|nine|ten|eleven|twelve|thirteen|fourteen|fifteen|sixteen|seventeen",
            r"|eighteen|nineteen|twenty)$",
        ))
        .expect("placeholder title pattern")
    });
    let title = title.trim();
    title.is_empty() || RE.is_match(title)
}

/// The episode title a file's name carries past its season marker, before
/// its first release token ([`release_token`]) or "[" tag: "Silo -
/// S03E01 - Who Are You WEBDL-1080p.mkv" carries "Who Are You",
/// "Dora.the.Explorer.S02E01.The.Big.Storm.576p.mkv" "The Big Storm". A
/// name with spaces keeps its punctuation ("Operation - C.A.M.P."); a
/// dotted one is read word by word, a run of single letters read back as
/// one ("Operation.A.R.C.H.I.V.E": "Operation A.R.C.H.I.V.E."). A word whose
/// part before a "-" is a release token ends the title too ("x264-GRP",
/// "1080p-AMZN"). None for a name of two episodes by number ("S01E18-E19",
/// "S08E01-02"), one with no title, or a placeholder ([`placeholder_title`]).
pub(crate) fn name_title(file: &Path) -> Option<String> {
    let name = file.file_name()?.to_str()?;
    let tail = filename::after_marker(name)?;
    let tail = match tail.rsplit_once('.') {
        Some((stem, ext)) if VIDEO_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()) => stem,
        _ => tail,
    };
    // A file of two episodes is titled by the whole name past its second
    // number: "A-mazing Maze + Grand Marshal Bob".
    let tail = past_range(tail).unwrap_or(tail);
    let spaced = tail.contains(' ');
    let words: Vec<&str> = if spaced {
        tail.split_whitespace().collect()
    } else {
        tail.split(['.', '_']).filter(|w| !w.is_empty()).collect()
    };
    let ends = |w: &str| {
        w.starts_with('[')
            || release_token(w.trim_matches('-'))
            || w.split_once('-')
                .is_some_and(|(head, _)| release_token(head))
    };
    let lead: Vec<&str> = words.into_iter().take_while(|w| !ends(w)).collect();
    let letter = |w: &str| w.len() == 1 && w.chars().all(char::is_alphabetic);
    let mut parts: Vec<String> = Vec::new();
    for (i, word) in lead.iter().enumerate() {
        let run = !spaced && letter(word);
        let joins = run && i > 0 && letter(lead[i - 1]);
        let next_letter = lead.get(i + 1).is_some_and(|w| letter(w));
        match parts.last_mut() {
            Some(last) if joins => last.push_str(&format!("{word}.")),
            _ if run && next_letter => parts.push(format!("{word}.")),
            _ => parts.push((*word).to_string()),
        }
    }
    let title = parts.join(" ");
    let title = title.trim_matches([' ', '-', '_']);
    (title.chars().any(char::is_alphabetic) && !placeholder_title(title)).then(|| title.to_string())
}

/// The title a row on `file` shows for TMDB's `title`: TMDB's, unless it
/// names no episode ([`placeholder_title`]: none, "Episode 3") and the
/// file's name carries one ([`name_title`]).
fn shown_title(title: Option<&str>, file: &Path) -> Option<String> {
    match title {
        Some(t) if !placeholder_title(t) => Some(t.to_string()),
        _ => name_title(file).or_else(|| title.map(str::to_string)),
    }
}

/// Every row whose title names no episode ([`placeholder_title`]: none,
/// "Episode 3", "Week 2") takes the title its file's name carries
/// ([`name_title`]), on any show, order or season. No TMDB request;
/// returns the rows re-titled.
pub async fn title_placeholders_by_name(db: &Db) -> Result<usize, AppError> {
    let rows: Vec<(i64, Option<String>, String)> = sqlx::query_as(
        "SELECT e.id, e.title, m.path FROM episodes e JOIN media_files m ON m.id = e.file_id",
    )
    .fetch_all(&db.pool)
    .await?;
    let mut titled = 0;
    for (id, title, path) in rows {
        if title.as_deref().is_some_and(|t| !placeholder_title(t)) {
            continue;
        }
        let Some(named) = name_title(Path::new(&path)) else {
            continue;
        };
        sqlx::query("UPDATE episodes SET title = ? WHERE id = ?")
            .bind(&named)
            .bind(id)
            .execute(&db.pool)
            .await?;
        titled += 1;
    }
    Ok(titled)
}

/// [`lookup_episode`] for a show numbered by its TV order `group`
/// ([`TV_ORDER`]): the [`tv_order_episode`] of the file the slot's row
/// holds (or `file`, for a slot no row holds yet), whose name and air date
/// ride in the group document; else TMDB's own episode at the slot.
async fn tv_order_lookup(
    db: &Db,
    tmdb: &TmdbClient,
    (show_id, tmdb_id, group): (i64, i64, &str),
    (season, episode): (i64, i64),
    file: Option<&str>,
) -> Result<TmdbFetch<TmdbEpisode>, AppError> {
    let episodes = match tmdb.tv_order_episodes(group).await {
        TmdbFetch::Found(episodes) => episodes,
        TmdbFetch::DefinitiveMiss => Vec::new(),
        TmdbFetch::Transient => return Ok(TmdbFetch::Transient),
    };
    let held = slot_path(db, show_id, (season, episode)).await?;
    let path = held.as_deref().or(file).map(Path::new);
    if let Some(found) = tv_order_episode(&episodes, path, (season, episode)) {
        return Ok(group_episode(
            std::slice::from_ref(found),
            found.season,
            found.episode,
        ));
    }
    let (id, s, e) = episode_target(db, show_id, tmdb_id, season, episode).await?;
    Ok(tmdb.episode(id, s, e).await)
}

/// Episode `(season, episode)` of a group's episodes: a definitive miss
/// when the group lacks it or knows neither its name nor its air date.
fn group_episode(
    episodes: &[crate::episode_group::GroupEpisode],
    season: i64,
    episode: i64,
) -> TmdbFetch<TmdbEpisode> {
    match episodes
        .iter()
        .find(|e| (e.season, e.episode) == (season, episode))
    {
        Some(e) if e.title.is_some() || e.air_date.is_some() => TmdbFetch::Found(TmdbEpisode {
            title: e.title.clone(),
            air_date: e.air_date.clone(),
        }),
        _ => TmdbFetch::DefinitiveMiss,
    }
}

/// Store a re-fetched episode over what the row had: a found episode clears
/// its negcache; a miss (`None`) clears the stale title and stamps it.
async fn store_reenriched_episode(
    db: &Db,
    show_id: i64,
    season: i64,
    episode: i64,
    found: Option<&TmdbEpisode>,
) -> Result<(), AppError> {
    match found {
        Some(ep) => {
            sqlx::query(
                "UPDATE episodes SET title = ?, air_date = ?, tmdb_lookup_attempts = 0, \
                 tmdb_lookup_failed_at = NULL WHERE show_id = ? AND season = ? AND episode = ?",
            )
            .bind(&ep.title)
            .bind(&ep.air_date)
            .bind(show_id)
            .bind(season)
            .bind(episode)
            .execute(&db.pool)
            .await?;
        }
        None => {
            sqlx::query(
                "UPDATE episodes SET title = NULL, air_date = NULL \
                 WHERE show_id = ? AND season = ? AND episode = ?",
            )
            .bind(show_id)
            .bind(season)
            .bind(episode)
            .execute(&db.pool)
            .await?;
            record_episode_lookup_failure(db, show_id, season, episode).await?;
        }
    }
    Ok(())
}

/// Version of the episode-order rule ([`reconcile_episode_groups`]), the
/// last part of `tmdb_episode_group_key`. Bump it when the rule changes and
/// the next scan re-decides every show once.
///
/// 1 (keys without a version): TMDB's own seasons, else the TVDB order.
/// 2: else another air-date group that only extends TMDB's own numbering.
/// 3: else the series' one TV order ([`TV_ORDER`]) when the local seasons
///    run past TMDB's own and only the TV order has them.
/// 4: on TMDB's own seasons, a row whose file name titles another episode
///    of its season takes that episode's title and air date
///    ([`retitle_by_name`]); bumping re-titles every show once.
/// 5: a nameless row holding a title another row of its season claims by
///    name takes the season's one unclaimed episode when it is the only
///    nameless row, else is left untitled ([`season_titles`]).
/// 6: such a row's TMDB episode is stored (`episodes.tmdb_episode`), so its
///    still is that episode's, not the slot's.
/// 7: a name can also title two episodes ("A.and.B"), a short title that is
///    its whole name, or one segment of a segmented title
///    ([`own_titled_episode`]).
/// 8: the key also carries the sum of the show's rows' file ids, so a
///    renamed or replaced file re-decides its show; a row its name does not
///    title and whose title names no episode ("Episode 3", none) takes its
///    slot's current TMDB title, and one whose title no TMDB episode of the
///    season has (left from another series: "The Seven Deadly Sins" kept
///    "Four Knights of the Apocalypse" titles) its name's; a TMDB title
///    that names no episode gives way to the file name's ([`shown_title`]);
///    "DVD", "SDTV", "HDTV" and language tags end a name's title
///    ([`release_token`]).
const EPISODE_ORDER_RULE: i64 = 8;

/// What one [`reconcile_episode_groups`] pass did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct GroupReconcileReport {
    /// Shows whose episode order was (re)decided this pass.
    pub checked: usize,
    /// Shows whose order changed and whose episodes were re-enriched.
    pub regrouped: usize,
    /// Episode rows re-enriched through a changed order.
    pub episodes: usize,
    /// Rows on TMDB's own seasons re-titled by their file name.
    pub named: usize,
    /// Nameless rows whose title another row claims by name, given the
    /// season's one unclaimed episode.
    pub filled: usize,
    /// Nameless rows whose title another row claims by name, left untitled.
    pub cleared: usize,
    /// Rows no name titles whose placeholder title (or none) gave way to
    /// their slot's TMDB title or their name's, and rows whose title no
    /// TMDB episode of their season has that took their name's.
    pub refreshed: usize,
    /// Shows left for the next pass by a transient TMDB failure.
    pub transient: usize,
}

/// Re-title the regular-season rows of a show on TMDB's own seasons by
/// [`season_titles`]: a row whose file name titles an episode of its
/// season other than the stored one takes that episode's title and air
/// date, keeping its slot, file and watch state; a nameless row holding a
/// title another row claims takes the season's spare episode, or is left
/// untitled (and stamped, so the backfill's slot lookup asks the same rule).
/// The TMDB episode a row's title came from goes to `episodes.tmdb_episode`
/// (NULL for the slot's own), which the gateway's stills route reads.
/// Counts go to `report`; false on a transient failure (rows done so far
/// keep their new values).
async fn retitle_by_name(
    db: &Db,
    tmdb: &TmdbClient,
    (show_id, tmdb_id): (i64, i64),
    report: &mut GroupReconcileReport,
) -> Result<bool, AppError> {
    type NamedRow = (
        i64,
        i64,
        Option<String>,
        Option<String>,
        Option<i64>,
        String,
    );
    let rows: Vec<NamedRow> = sqlx::query_as(
        "SELECT e.season, e.episode, e.title, e.air_date, e.tmdb_episode, m.path FROM episodes e \
         JOIN media_files m ON m.id = e.file_id \
         WHERE e.show_id = ? AND e.season >= 1 AND e.episode >= 1 ORDER BY e.season, e.episode",
    )
    .bind(show_id)
    .fetch_all(&db.pool)
    .await?;
    let chain: Option<String> =
        sqlx::query_scalar("SELECT tmdb_split_chain FROM shows WHERE id = ?")
            .bind(show_id)
            .fetch_optional(&db.pool)
            .await?
            .flatten();
    for chunk in rows.chunk_by(|a, b| a.0 == b.0) {
        let season = chunk[0].0;
        let (series, listed) = chain_season(chain.as_deref(), tmdb_id, season);
        let listing = match tmdb.season_episodes(series, listed).await {
            TmdbFetch::Found(episodes) => episodes,
            TmdbFetch::DefinitiveMiss => Vec::new(),
            TmdbFetch::Transient => return Ok(false),
        };
        let held: Vec<_> = chunk
            .iter()
            .map(|(_, n, title, _, _, path)| (*n, title.as_deref(), Path::new(path.as_str())))
            .collect();
        let titles = season_titles(&listing, &held, listed);
        // The gateway's stills remap reads a row's TMDB episode on the
        // show's own entry and season only, not a chained one.
        let own = (series, listed) == (tmdb_id, season);
        for ((_, episode, title, air_date, pinned, path), decided) in chunk.iter().zip(titles) {
            let (found, named_title) = match &decided {
                OwnTitle::Named(m) => (Some(m.episode), m.title()),
                OwnTitle::Gap(Some(e)) => (Some(*e), e.title.clone()),
                OwnTitle::Gap(None) | OwnTitle::Slot => (None, None),
            };
            let matched = found.map(|e| e.tmdb_episode).filter(|_| own);
            if matched != *pinned {
                sqlx::query(
                    "UPDATE episodes SET tmdb_episode = ? \
                     WHERE show_id = ? AND season = ? AND episode = ?",
                )
                .bind(matched)
                .bind(show_id)
                .bind(season)
                .bind(episode)
                .execute(&db.pool)
                .await?;
            }
            let file = Path::new(path.as_str());
            // A title none of the season's TMDB episodes has (one left from
            // another series' match) gives way to the file name's.
            let unknown = |t: &str| {
                !listing
                    .iter()
                    .any(|e| e.title.as_deref().is_some_and(|l| run_key(l) == run_key(t)))
            };
            if matches!(decided, OwnTitle::Slot)
                && let Some(stored) = title.as_deref()
                && !placeholder_title(stored)
                && unknown(stored)
            {
                if let Some(named) = name_title(file).filter(|n| n != stored) {
                    let ep = TmdbEpisode {
                        title: Some(named),
                        air_date: air_date.clone(),
                    };
                    store_reenriched_episode(db, show_id, season, *episode, Some(&ep)).await?;
                    report.refreshed += 1;
                }
                continue;
            }
            let (count, found) = match decided {
                OwnTitle::Named(_) => (&mut report.named, found),
                OwnTitle::Gap(Some(_)) => (&mut report.filled, found),
                OwnTitle::Gap(None) => (&mut report.cleared, None),
                OwnTitle::Slot if title.as_deref().is_none_or(placeholder_title) => {
                    match listing.iter().find(|e| e.episode == *episode) {
                        Some(slot) => (&mut report.refreshed, Some(slot)),
                        None => continue,
                    }
                }
                OwnTitle::Slot => continue,
            };
            let named_title = match decided {
                OwnTitle::Slot => found.and_then(|e| e.title.clone()),
                _ => named_title,
            };
            let ep = match found {
                Some(e) => Some(TmdbEpisode {
                    title: shown_title(named_title.as_deref(), file),
                    air_date: e.air_date.clone(),
                }),
                None => name_title(file).map(|t| TmdbEpisode {
                    title: Some(t),
                    air_date: None,
                }),
            };
            let now = ep.as_ref().map(|e| (&e.title, &e.air_date));
            if now.unwrap_or((&None, &None)) == (title, air_date) {
                continue;
            }
            store_reenriched_episode(db, show_id, season, *episode, ep.as_ref()).await?;
            *count += 1;
        }
    }
    Ok(true)
}

/// Post-scan pass for TVDB-ordered shows ([`crate::episode_group`]). A
/// matched show whose `tmdb_episode_group_key`
/// ("<tmdb_id>:<max season>:<regular rows>:r<rule>") is stale or unset gets its
/// order decided: TMDB's own seasons when they fit the local rows (each
/// local season's highest episode is within that TMDB season), else the
/// series' TVDB order when that fits them, else its one other air-date
/// group that fits them and agrees with TMDB's own numbering (every season
/// TMDB has is that season, and every titled row maps to its own TMDB
/// slot: Dragon Ball's "Toei's Official Divisions"), else its one TV order
/// when the local seasons run past TMDB's own last one and the TV order has
/// them all (MythBusters' scene seasons 17-20; [`TV_ORDER`]), else none.
/// On TMDB's own seasons, the rows whose file names title another episode
/// of their season are re-titled by name ([`retitle_by_name`]). A split
/// show gets no order decided and is re-titled on its chained seasons.
/// When the decision differs from the stored one, every regular-season
/// episode's title and air date is re-fetched through it (the old ones came
/// from the wrong numbering, or were misses), then key and group are stored. A transient
/// TMDB failure stores nothing, so the next pass retries. Steady state is
/// zero TMDB requests.
pub async fn reconcile_episode_groups(
    db: &Db,
    tmdb: &TmdbClient,
) -> Result<GroupReconcileReport, AppError> {
    let mut report = GroupReconcileReport::default();
    // Keyless: nothing can be decided, and nothing is stamped.
    if tmdb.api_key.is_none() {
        return Ok(report);
    }
    type GroupRow = (
        i64,
        i64,
        Option<String>,
        Option<String>,
        Option<String>,
        i64,
        i64,
        i64,
    );
    let rows: Vec<GroupRow> = sqlx::query_as(
        "SELECT s.id, s.tmdb_id, s.tmdb_episode_group_key, s.tmdb_episode_group, \
         s.tmdb_split_chain, MAX(e.season), COUNT(*), SUM(e.file_id) \
         FROM shows s JOIN episodes e ON e.show_id = s.id \
         WHERE s.tmdb_id IS NOT NULL \
         AND e.season >= 1 AND e.episode >= 1 GROUP BY s.id",
    )
    .fetch_all(&db.pool)
    .await?;
    // The series whose season listings to forget before the next show: one
    // show's at a time, not the library's (OOM-killed at 768 MiB, 2026-11-29).
    let mut done_with: Vec<i64> = Vec::new();
    for (show_id, tmdb_id, stored_key, stored_group, chain, max_season, count, files) in rows {
        for id in done_with.drain(..) {
            tmdb.forget_seasons(id);
        }
        let key = format!("{tmdb_id}:{max_season}:{count}:{files}:r{EPISODE_ORDER_RULE}");
        if stored_key.as_deref() == Some(key.as_str()) {
            continue;
        }
        // A split show's seasons are its chain's ([`chain_season`]), never
        // a group's: it is only re-titled by name.
        let chain = chain
            .as_deref()
            .and_then(|s| serde_json::from_str::<SplitChain>(s).ok())
            .filter(|c| c.contains(tmdb_id));
        done_with.push(tmdb_id);
        done_with.extend(chain.iter().flat_map(|c| c.links.iter().map(|l| l.tmdb_id)));
        let chained = chain.is_some();
        report.checked += 1;
        let numbered: Vec<(i64, i64)> = sqlx::query_as(
            "SELECT season, MAX(episode) FROM episodes \
             WHERE show_id = ? AND season > 0 AND episode > 0 GROUP BY season",
        )
        .bind(show_id)
        .fetch_all(&db.pool)
        .await?;
        let fits = |counts: &[(i64, i64)]| {
            numbered
                .iter()
                .all(|(s, max)| counts.iter().any(|(cs, count)| cs == s && count >= max))
        };
        let own = if chained {
            Vec::new()
        } else {
            match tmdb.own_seasons(tmdb_id).await {
                TmdbFetch::Found(own) => own,
                TmdbFetch::DefinitiveMiss => Vec::new(),
                TmdbFetch::Transient => {
                    report.transient += 1;
                    continue;
                }
            }
        };
        let group_fits = |episodes: &[crate::episode_group::GroupEpisode]| {
            let mut counts: Vec<(i64, i64)> = Vec::new();
            for e in episodes {
                match counts.iter_mut().find(|(s, _)| *s == e.season) {
                    Some((_, max)) => *max = (*max).max(e.episode),
                    None => counts.push((e.season, e.episode)),
                }
            }
            fits(&counts)
        };
        let group = if chained || fits(&own) {
            None
        } else {
            let tvdb = match tmdb.tvdb_order(tmdb_id).await {
                TmdbFetch::Found(Some((group, episodes))) => {
                    group_fits(&episodes).then_some((group, episodes))
                }
                TmdbFetch::Found(None) | TmdbFetch::DefinitiveMiss => None,
                TmdbFetch::Transient => {
                    report.transient += 1;
                    continue;
                }
            };
            match tvdb {
                Some(group) => Some(group),
                // No TVDB order fits: another air-date group, only where it
                // agrees with TMDB's own numbering, so it can only fill
                // slots TMDB's own seasons have none for.
                None => match tmdb.other_orders(tmdb_id).await {
                    TmdbFetch::Found(orders) => {
                        let titled: Vec<(i64, i64)> = sqlx::query_as(
                            "SELECT season, episode FROM episodes WHERE show_id = ? \
                             AND season >= 1 AND episode >= 1 AND title IS NOT NULL",
                        )
                        .bind(show_id)
                        .fetch_all(&db.pool)
                        .await?;
                        let own_seasons: Vec<i64> = own.iter().map(|(s, _)| *s).collect();
                        let mut agreeing = orders.into_iter().filter(|(_, episodes)| {
                            group_fits(episodes)
                                && crate::episode_group::keeps_own_seasons(episodes, &own_seasons)
                                && !titled.is_empty()
                                && titled.iter().all(|&(s, e)| {
                                    episodes.iter().any(|g| {
                                        (g.season, g.episode) == (s, e)
                                            && (g.tmdb_season, g.tmdb_episode) == (s, e)
                                    })
                                })
                        });
                        match (agreeing.next(), agreeing.next()) {
                            (Some(only), None) => Some(only),
                            _ => None,
                        }
                    }
                    TmdbFetch::DefinitiveMiss => None,
                    TmdbFetch::Transient => {
                        report.transient += 1;
                        continue;
                    }
                },
            }
        };
        // Nothing else fits: the TV order, when the files number seasons
        // past TMDB's own last one and only the TV order has them
        // (MythBusters: 20 against 16). A network's re-cut of the same
        // seasons does not count ("BBC Three (UK)" for Family Guy, "TBS"
        // for American Dad: as many seasons as TMDB's own, or fewer). Its
        // episodes include the specials group, for the files whose names
        // title them.
        let group = match group {
            None if !chained && !fits(&own) => match tmdb.tv_order(tmdb_id).await {
                TmdbFetch::Found(Some((id, episodes))) => {
                    let local = numbered.iter().map(|(s, _)| *s).max().unwrap_or(0);
                    let past_own = own.iter().all(|(s, _)| *s < local);
                    let tv_has = episodes.iter().any(|e| e.season >= local);
                    (past_own && tv_has).then(|| (format!("{TV_ORDER}{id}"), episodes))
                }
                TmdbFetch::Found(None) | TmdbFetch::DefinitiveMiss => None,
                TmdbFetch::Transient => {
                    report.transient += 1;
                    continue;
                }
            },
            group => group,
        };
        let group_id = group.as_ref().map(|(id, _)| id.clone());
        if group_id != stored_group {
            let done = match &group {
                Some((id, episodes)) if id.starts_with(TV_ORDER) => {
                    reenrich_tv_order(db, tmdb, (show_id, tmdb_id), episodes).await?
                }
                Some((_, episodes)) => {
                    let rows: Vec<(i64, i64)> = sqlx::query_as(
                        "SELECT season, episode FROM episodes \
                         WHERE show_id = ? AND season >= 1 AND episode >= 1",
                    )
                    .bind(show_id)
                    .fetch_all(&db.pool)
                    .await?;
                    for &(season, episode) in &rows {
                        let found = match group_episode(episodes, season, episode) {
                            TmdbFetch::Found(ep) => Some(ep),
                            _ => None,
                        };
                        store_reenriched_episode(db, show_id, season, episode, found.as_ref())
                            .await?;
                    }
                    Some(rows.len())
                }
                None => reenrich_show_episodes(db, tmdb, show_id, tmdb_id, None).await?,
            };
            let Some(n) = done else {
                report.transient += 1;
                continue;
            };
            report.regrouped += 1;
            report.episodes += n;
            tracing::info!(
                target: "media_core::scanner",
                show_id,
                tmdb_id,
                group = group_id.as_deref().unwrap_or("none"),
                episodes = n,
                "episode order: metadata re-enriched through the show's TVDB order"
            );
        }
        if group_id.is_none() && !retitle_by_name(db, tmdb, (show_id, tmdb_id), &mut report).await?
        {
            report.transient += 1;
            continue;
        }
        if group_id.is_some() {
            // A TVDB-ordered show's stills come from its group, not a row.
            sqlx::query(
                "UPDATE episodes SET tmdb_episode = NULL \
                 WHERE show_id = ? AND tmdb_episode IS NOT NULL",
            )
            .bind(show_id)
            .execute(&db.pool)
            .await?;
        }
        sqlx::query(
            "UPDATE shows SET tmdb_episode_group_key = ?, tmdb_episode_group = ? WHERE id = ?",
        )
        .bind(&key)
        .bind(&group_id)
        .bind(show_id)
        .execute(&db.pool)
        .await?;
    }
    for id in done_with {
        tmdb.forget_seasons(id);
    }
    Ok(report)
}

/// What one [`reconcile_split_shows`] pass did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SplitReconcileReport {
    /// Shows whose chain was (re)decided this pass.
    pub checked: usize,
    /// Shows whose chain changed and whose episodes were re-enriched.
    pub rechained: usize,
    /// Episode rows re-enriched through a changed chain.
    pub episodes: usize,
    /// Shows left for the next pass by a transient TMDB failure.
    pub transient: usize,
}

/// One matched show's split-pass state: `(id, tmdb_id, tvdb_id,
/// tmdb_split_key, tmdb_split_chain, max local season)`.
type SplitRow = (i64, i64, Option<i64>, Option<String>, Option<String>, i64);

/// Post-scan pass for split TMDB shows ([`crate::tmdb_split`]). A matched
/// show whose `tmdb_split_key` ("<tmdb_id>:<max local season>") is stale or
/// unset gets its chain decided; when the chain differs from the stored one,
/// every regular-season episode's title and air date is re-fetched through
/// it (the old ones came from the wrong entry), then key and chain are
/// stored. A transient TMDB failure stores nothing, so the next pass retries.
/// Steady state is zero TMDB requests; a new season costs one.
///
/// This is what repairs an existing library on deploy without a rescan: the
/// boot scan runs it, and the 0018 columns start NULL for every show.
pub async fn reconcile_split_shows(
    db: &Db,
    tmdb: &TmdbClient,
) -> Result<SplitReconcileReport, AppError> {
    let mut report = SplitReconcileReport::default();
    // Keyless: nothing can be decided, and nothing is stamped.
    if tmdb.api_key.is_none() {
        return Ok(report);
    }
    let rows: Vec<SplitRow> = sqlx::query_as(
        "SELECT s.id, s.tmdb_id, s.tvdb_id, s.tmdb_split_key, s.tmdb_split_chain, \
         MAX(e.season) FROM shows s JOIN episodes e ON e.show_id = s.id \
         WHERE s.tmdb_id IS NOT NULL GROUP BY s.id",
    )
    .fetch_all(&db.pool)
    .await?;
    for (show_id, tmdb_id, tvdb_id, stored_key, stored_chain, max_season) in rows {
        let key = format!("{tmdb_id}:{max_season}");
        if stored_key.as_deref() == Some(key.as_str()) {
            continue;
        }
        report.checked += 1;
        let chain = match tmdb.split_chain(tmdb_id, tvdb_id, max_season).await {
            TmdbFetch::Found(chain) => chain,
            TmdbFetch::DefinitiveMiss => None,
            TmdbFetch::Transient => {
                report.transient += 1;
                continue;
            }
        };
        let chain_json = chain
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(|e| AppError::Internal(format!("serialize split chain: {e}")))?;
        if chain_json != stored_chain {
            match reenrich_show_episodes(db, tmdb, show_id, tmdb_id, chain.as_ref()).await? {
                Some(n) => {
                    report.rechained += 1;
                    report.episodes += n;
                    tracing::info!(
                        target: "media_core::scanner",
                        show_id,
                        tmdb_id,
                        chain = chain_json.as_deref().unwrap_or("none"),
                        episodes = n,
                        "split show: episode metadata re-enriched through its TMDB chain"
                    );
                }
                None => {
                    report.transient += 1;
                    continue;
                }
            }
        }
        sqlx::query("UPDATE shows SET tmdb_split_key = ?, tmdb_split_chain = ? WHERE id = ?")
            .bind(&key)
            .bind(&chain_json)
            .bind(show_id)
            .execute(&db.pool)
            .await?;
    }
    Ok(report)
}

/// Re-fetch title and air date for every regular-season episode of a show
/// numbered by its TV order ([`TV_ORDER`]): each row's [`tv_order_episode`]
/// by its file, else TMDB's own episode at the slot, overwriting what is
/// stored as [`reenrich_show_episodes`] does. `None` on a transient failure.
async fn reenrich_tv_order(
    db: &Db,
    tmdb: &TmdbClient,
    (show_id, tmdb_id): (i64, i64),
    episodes: &[crate::episode_group::GroupEpisode],
) -> Result<Option<usize>, AppError> {
    let rows: Vec<(i64, i64, String)> = sqlx::query_as(
        "SELECT e.season, e.episode, m.path FROM episodes e \
         JOIN media_files m ON m.id = e.file_id \
         WHERE e.show_id = ? AND e.season >= 1 AND e.episode >= 1 ORDER BY e.season, e.episode",
    )
    .bind(show_id)
    .fetch_all(&db.pool)
    .await?;
    let mut done = 0usize;
    for (season, episode, path) in rows {
        let found = match tv_order_episode(episodes, Some(Path::new(&path)), (season, episode)) {
            Some(e) => group_episode(std::slice::from_ref(e), e.season, e.episode),
            None => {
                let (id, s, e) = episode_target(db, show_id, tmdb_id, season, episode).await?;
                tmdb.episode(id, s, e).await
            }
        };
        match found {
            TmdbFetch::Found(ep) => {
                store_reenriched_episode(db, show_id, season, episode, Some(&ep)).await?;
            }
            TmdbFetch::DefinitiveMiss => {
                store_reenriched_episode(db, show_id, season, episode, None).await?;
            }
            TmdbFetch::Transient => return Ok(None),
        }
        done += 1;
    }
    Ok(Some(done))
}

/// Re-fetch title and air date for every regular-season episode of a show
/// through `chain` (or the local numbering on `tmdb_id` without one),
/// overwriting what is stored: a found episode clears its negcache, a
/// definitive miss clears the stale title and stamps the negcache. `None`
/// when a transient failure stopped the pass (rows done so far keep their
/// new values; the caller stores no key, so the next pass redoes the show).
async fn reenrich_show_episodes(
    db: &Db,
    tmdb: &TmdbClient,
    show_id: i64,
    tmdb_id: i64,
    chain: Option<&SplitChain>,
) -> Result<Option<usize>, AppError> {
    let rows: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT season, episode FROM episodes \
         WHERE show_id = ? AND season >= 1 AND episode >= 1 ORDER BY season, episode",
    )
    .bind(show_id)
    .fetch_all(&db.pool)
    .await?;
    let mut done = 0usize;
    for (season, episode) in rows {
        let (id, s, e) = chain
            .and_then(|c| c.map(season, episode))
            .unwrap_or((tmdb_id, season, episode));
        match tmdb.episode(id, s, e).await {
            TmdbFetch::Found(ep) => {
                store_reenriched_episode(db, show_id, season, episode, Some(&ep)).await?;
            }
            TmdbFetch::DefinitiveMiss => {
                store_reenriched_episode(db, show_id, season, episode, None).await?;
            }
            TmdbFetch::Transient => return Ok(None),
        }
        done += 1;
    }
    Ok(Some(done))
}

/// The `video_height` recorded for a media file, if any. Used to pick the
/// higher-resolution file when two rips back the same episode.
async fn file_video_height(db: &Db, file_id: i64) -> Result<Option<i64>, AppError> {
    let row: Option<Option<i64>> =
        sqlx::query_scalar("SELECT video_height FROM media_files WHERE id = ?")
            .bind(file_id)
            .fetch_optional(&db.pool)
            .await?;
    Ok(row.flatten())
}

/// Current `(size_bytes, mtime)` stored for `path`, if any.
async fn existing_stat(db: &Db, path: &str) -> Result<Option<(i64, String)>, AppError> {
    let row: Option<(i64, String)> =
        sqlx::query_as("SELECT size_bytes, mtime FROM media_files WHERE path = ?")
            .bind(path)
            .fetch_optional(&db.pool)
            .await?;
    Ok(row)
}

/// Upsert one media file plus its `movies`/`shows`/`episodes` rows. Returns
/// `true` when TMDB enrichment found a match for this file.
///
/// `media_files` is keyed on the UNIQUE `path`; the upsert MUST be
/// `ON CONFLICT(path) DO UPDATE` and never `INSERT OR REPLACE` — REPLACE
/// deletes the conflicting row first, which cascades through
/// `movies.file_id`/`episodes.file_id` (ON DELETE CASCADE), reissues new
/// autoincrement movie/episode ids, and silently orphans every
/// `media_watch_state` row keyed on the old ids. The stable file id then
/// drives the movie/episode upserts.
/// Upsert one `media_files` row from a probe, keyed on the UNIQUE `path`
/// (`ON CONFLICT(path) DO UPDATE`, never REPLACE — see the [`index_file`] note
/// on why REPLACE would orphan watch state). Returns the stable `(file_id,
/// scanned_at)`. Shared by the video ([`index_file`]) and audio
/// ([`index_music_file`]) paths so both persist the exact same columns.
async fn upsert_media_file(
    db: &Db,
    path: &str,
    size_bytes: i64,
    mtime: &str,
    probe: &FileProbe,
) -> Result<(i64, String), AppError> {
    let audio_json = serde_json::to_string(&probe.audio_tracks)
        .map_err(|e| AppError::Internal(format!("serialize audio tracks: {e}")))?;
    let subtitle_json = serde_json::to_string(&probe.subtitle_tracks)
        .map_err(|e| AppError::Internal(format!("serialize subtitle tracks: {e}")))?;
    let scanned_at = now_rfc3339();

    sqlx::query(
        "INSERT INTO media_files \
         (path, size_bytes, mtime, container, duration_secs, video_codec, \
          video_height, video_profile, video_codec_tag, hdr_format, audio_tracks_json, \
          subtitle_tracks_json, scanned_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
         ON CONFLICT(path) DO UPDATE SET \
         size_bytes = excluded.size_bytes, mtime = excluded.mtime, \
         container = excluded.container, duration_secs = excluded.duration_secs, \
         video_codec = excluded.video_codec, video_height = excluded.video_height, \
         video_profile = excluded.video_profile, \
         video_codec_tag = excluded.video_codec_tag, hdr_format = excluded.hdr_format, \
         audio_tracks_json = excluded.audio_tracks_json, \
         subtitle_tracks_json = excluded.subtitle_tracks_json, \
         scanned_at = excluded.scanned_at",
    )
    .bind(path)
    .bind(size_bytes)
    .bind(mtime)
    .bind(&probe.container)
    .bind(probe.duration_secs)
    .bind(&probe.video_codec)
    .bind(probe.video_height)
    .bind(&probe.video_profile)
    .bind(&probe.video_codec_tag)
    .bind(&probe.hdr_format)
    .bind(&audio_json)
    .bind(&subtitle_json)
    .bind(&scanned_at)
    .execute(&db.pool)
    .await?;

    let file_id: i64 = sqlx::query_scalar("SELECT id FROM media_files WHERE path = ?")
        .bind(path)
        .fetch_one(&db.pool)
        .await?;
    Ok((file_id, scanned_at))
}

async fn index_file(
    db: &Db,
    path: &str,
    size_bytes: i64,
    mtime: &str,
    probe: &FileProbe,
    parsed: &ParsedName,
    tmdb: &TmdbClient,
) -> Result<bool, AppError> {
    let (file_id, scanned_at) = upsert_media_file(db, path, size_bytes, mtime, probe).await?;

    let enriched = match parsed {
        ParsedName::Movie { title, year } => {
            // A file an admin bound by its path (Fix Match) is that film,
            // whatever row holds it now or none: never searched.
            if let Some(to) = fix_match::override_for(db, "movie", path).await? {
                let bound = fix_match::bind_movie_override(
                    db,
                    tmdb,
                    to,
                    file_id,
                    (title, *year),
                    &scanned_at,
                )
                .await?;
                return Ok(bound.is_some());
            }
            // Best-effort TMDB enrichment: errors/None leave the
            // filename-derived row intact and never fail the scan.
            // A film an admin bound is not searched: its match stands.
            let locked = locked_movie_for(db, file_id).await?.is_some();
            let m = match locked {
                true => None,
                false => match second_reading::match_film(
                    db,
                    tmdb,
                    path,
                    (title, *year),
                    probe.duration_secs,
                )
                .await?
                {
                    TmdbFetch::Found(m) => Some(m),
                    TmdbFetch::DefinitiveMiss | TmdbFetch::Transient => None,
                },
            };
            upsert_movie(db, title, *year, file_id, &scanned_at, m.as_ref()).await?;
            locked || m.is_some()
        }
        ParsedName::Episode {
            show,
            season,
            episode,
        } => {
            // A file an admin bound by its path (Fix Match), or a file of a
            // show an admin bound, is that show's, on its bound series:
            // nothing is searched. Else the show folder decides between
            // same-name series; the row's current match stays unless the
            // folder rules it out.
            let over = fix_match::override_for(db, "show", path).await?;
            let bound =
                match bound_show(db, tmdb, over, file_id, (show, *season, *episode), path).await? {
                    Some(bound) => bound,
                    // TMDB could not name the bound series: the file waits
                    // unbound for the next scan rather than being searched.
                    None => return Ok(false),
                };
            let (show_id, matched) = match bound {
                Some((show_id, tmdb_id)) => (show_id, Some(tmdb_id)),
                None => {
                    let stored = stored_show_match(db, show).await?.and_then(|(_, t, _)| t);
                    let siblings = new_show_siblings(db, path, stored).await?;
                    let runtime = folder_median_runtime(db, Path::new(path)).await?;
                    let m = second_reading::match_show(
                        db,
                        tmdb,
                        (show, Path::new(path)),
                        stored,
                        &siblings,
                        runtime,
                    )
                    .await?;
                    let show_id = upsert_show(db, show, &scanned_at, m.as_ref()).await?;
                    (show_id, m.map(|m| m.tmdb_id))
                }
            };
            // Best-effort per-episode enrichment: only when the show resolved to
            // a TMDB id AND the lookup is DUE. "Due" is the negative-cache-aware
            // short-circuit (title still NULL, not in cooldown, under the
            // attempt cap) — gating on `title IS NOT NULL` alone re-issued a live
            // TMDB call every ~hourly scan for every permanently-404 episode.
            // Errors/None leave title/air_date NULL and never fail the scan.
            let due = episode_lookup_due(db, show_id, *season, *episode, Utc::now()).await?;
            let ep = match (matched, due) {
                (Some(tmdb_id), true) => {
                    lookup_episode(db, tmdb, (show_id, tmdb_id), *season, *episode, Some(path))
                        .await?
                }
                // Show unresolved, or already-titled / cached-negative: skip the
                // per-episode round-trip, just keep the file pointer.
                _ => TmdbFetch::Transient,
            };
            let ep_meta = match &ep {
                TmdbFetch::Found(e) => Some(e),
                _ => None,
            };
            upsert_episode(db, show_id, *season, *episode, file_id, ep_meta).await?;
            // Only a DEFINITIVE miss (404 / empty body for a resolved, due
            // episode) stamps the negcache; a transient TMDB/network failure
            // leaves the retry budget so the next scan retries instead of
            // suppressing a matchable title for 30 days.
            if matches!(ep, TmdbFetch::DefinitiveMiss) {
                record_episode_lookup_failure(db, show_id, *season, *episode).await?;
            }
            matched.is_some()
        }
        ParsedName::Unknown => false,
    };

    Ok(enriched)
}

/// The reading the scan files `path` by under second reading `mode`.
/// `Off`: the older readings' ([`filename::classify_without_fallback`]),
/// and nothing else is looked at. `On`: the second reading's where it may
/// act ([`second_reading_for`]). `DryRun`: the older readings', and the
/// second reading's is listed ([`second_reading::record_episode`]).
async fn filed_reading(
    db: &Db,
    mode: SecondReading,
    kind: filename::RootKind,
    path: &Path,
    name: &str,
) -> Result<ParsedName, AppError> {
    if mode == SecondReading::Off {
        return Ok(filename::classify_without_fallback(kind, path, name));
    }
    match (mode, second_reading_for(db, kind, path, name).await?) {
        (SecondReading::On, Ok(read)) => Ok(read),
        (_, Ok(read)) => {
            let plain = filename::classify_without_fallback(kind, path, name);
            if let Some(path) = path.to_str() {
                second_reading::record_episode(db, path, &plain, &read).await?;
            }
            Ok(plain)
        }
        (_, Err(plain)) => Ok(plain),
    }
}

/// The path parser's reading of the episode file at `path`
/// ([`filename::classify`]) where it differs from the older readings' and
/// may act; else `Err` with the older readings'
/// ([`filename::classify_without_fallback`]). The second reading only
/// fills a gap. It may not act when:
///
/// - the older readings number the file (it is never asked then);
/// - an episode row with a number (episode above 0) already holds the file:
///   a later pass placed it (by TMDB's season orders, an episode title, its
///   subtitles), and a slot that exists is never changed or doubled;
/// - an admin bound the file by its path (a `show` row in
///   `match_overrides`), or its show is one an admin bound
///   ([`locked_show_for`]): a bound show's files stay as they are.
async fn second_reading_for(
    db: &Db,
    kind: filename::RootKind,
    path: &Path,
    name: &str,
) -> Result<Result<ParsedName, ParsedName>, AppError> {
    let plain = filename::classify_without_fallback(kind, path, name);
    let numbered = matches!(&plain, ParsedName::Episode { episode, .. } if *episode > 0);
    if kind != filename::RootKind::Shows || numbered {
        return Ok(Err(plain));
    }
    let read = filename::classify(kind, path, name);
    let (ParsedName::Episode { show, .. }, false, Some(path)) =
        (&read, read == plain, path.to_str())
    else {
        return Ok(Err(plain));
    };
    if fix_match::override_for(db, "show", path).await?.is_some() {
        return Ok(Err(plain));
    }
    let file_id: Option<i64> = sqlx::query_scalar("SELECT id FROM media_files WHERE path = ?")
        .bind(path)
        .fetch_optional(&db.pool)
        .await?;
    if let Some(file_id) = file_id {
        let placed: Option<i64> =
            sqlx::query_scalar("SELECT id FROM episodes WHERE file_id = ? AND episode > 0 LIMIT 1")
                .bind(file_id)
                .fetch_optional(&db.pool)
                .await?;
        if placed.is_some() {
            return Ok(Err(plain));
        }
    }
    // A file not indexed yet has no row; its folder can still be a bound
    // show's (no file has id 0).
    if locked_show_for(db, file_id.unwrap_or(0), show, path)
        .await?
        .is_some()
    {
        return Ok(Err(plain));
    }
    Ok(Ok(read))
}

/// The episode row holding `file_id`, if any: `(episode id, show id, show
/// tmdb id)`, the oldest first.
async fn episode_holder(
    db: &Db,
    file_id: i64,
) -> Result<Option<(i64, i64, Option<i64>)>, AppError> {
    Ok(sqlx::query_as(
        "SELECT e.id, e.show_id, s.tmdb_id FROM episodes e JOIN shows s ON s.id = e.show_id \
         WHERE e.file_id = ? ORDER BY e.id LIMIT 1",
    )
    .bind(file_id)
    .fetch_optional(&db.pool)
    .await?)
}

/// `true` when show `show_id` has an episode file in the show folder of
/// `file` ([`crate::show_match::show_folder`]).
async fn row_holds_folder(db: &Db, show_id: i64, file: &Path) -> Result<bool, AppError> {
    let Some(folder) = holding_folder(file) else {
        return Ok(true);
    };
    let Some(folder) = folder.to_str() else {
        return Ok(true);
    };
    // The same `[folder/, folder0)` range as [`folder_show_ids`].
    let held: Option<i64> = sqlx::query_scalar(
        "SELECT e.id FROM episodes e JOIN media_files m ON m.id = e.file_id \
         WHERE e.show_id = ? AND m.path >= ? AND m.path < ? LIMIT 1",
    )
    .bind(show_id)
    .bind(format!("{folder}/"))
    .bind(format!("{folder}0"))
    .fetch_optional(&db.pool)
    .await?;
    Ok(held.is_some())
}

/// The show folder a row holding `file` holds it by
/// ([`crate::show_match::show_folder`]). A season pack unpacked in the show
/// folder is that show's: a row with files beside the pack holds it
/// ("Brooklyn Nine-Nine/Brooklyn.Nine-Nine.S06.Bluray.x265-SiQ/"), so its
/// second copies cost no search per scan.
fn holding_folder(file: &Path) -> Option<PathBuf> {
    let mut folder = crate::show_match::show_folder(file)?;
    if folder
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(filename::is_season_pack_folder)
        && let Some(parent) = folder.parent()
    {
        folder = parent.to_path_buf();
    }
    Some(folder)
}

/// `true` when an admin bound show `show_id`'s match (`match_locked`,
/// migration 0027, Fix Match).
async fn show_locked(db: &Db, show_id: i64) -> Result<bool, AppError> {
    let locked: Option<bool> =
        sqlx::query_scalar("SELECT match_locked = 1 FROM shows WHERE id = ?")
            .bind(show_id)
            .fetch_optional(&db.pool)
            .await?;
    Ok(locked.unwrap_or(false))
}

/// The show an admin bound episode file `file_id` at `path` (slot `season`,
/// `episode` of show `show` by its name) to, unsearched: the series `over`,
/// its path's override, names ([`fix_match::bind_show_override`]), else
/// [`locked_show_for`]. `Some(None)` when neither binds it; `None` when the
/// override's series could not be named (TMDB down): nothing was written.
async fn bound_show(
    db: &Db,
    tmdb: &TmdbClient,
    over: Option<i64>,
    file_id: i64,
    (show, season, episode): (&str, i64, i64),
    path: &str,
) -> Result<Option<Option<(i64, i64)>>, AppError> {
    let added_at = now_rfc3339();
    Ok(match over {
        Some(to) => {
            fix_match::bind_show_override(db, tmdb, to, file_id, (show, season, episode), &added_at)
                .await?
                .map(Some)
        }
        None => Some(locked_show_for(db, file_id, show, path).await?),
    })
}

/// The show an admin bound (Fix Match) that episode file `file_id` at
/// `path`, whose name gives show `show`, belongs to: `(show id, bound TMDB
/// id)`. A locked row holding the file; else, for a file no row holds, the
/// locked row holding the most files in its show folder ([`holding_folder`])
/// whose names give the same show (a new episode of the bound show, or one
/// of a row folded into it when it was bound). Such a file is never
/// searched: its episode is looked up on the bound series.
async fn locked_show_for(
    db: &Db,
    file_id: i64,
    show: &str,
    path: &str,
) -> Result<Option<(i64, i64)>, AppError> {
    let holders: Vec<(i64, Option<i64>, bool)> = sqlx::query_as(
        "SELECT s.id, s.tmdb_id, s.match_locked = 1 FROM episodes e \
         JOIN shows s ON s.id = e.show_id WHERE e.file_id = ? ORDER BY e.id",
    )
    .bind(file_id)
    .fetch_all(&db.pool)
    .await?;
    if let Some((id, Some(tmdb_id), _)) = holders.iter().find(|h| h.2) {
        return Ok(Some((*id, *tmdb_id)));
    }
    if !holders.is_empty() {
        return Ok(None);
    }
    let Some(folder) = holding_folder(Path::new(path)) else {
        return Ok(None);
    };
    let Some(folder) = folder.to_str() else {
        return Ok(None);
    };
    let key = filename::normalize_show_name(show);
    if key.is_empty() {
        return Ok(None);
    }
    // The same `[folder/, folder0)` range as [`folder_show_ids`].
    let rows: Vec<(i64, i64, String)> = sqlx::query_as(
        "SELECT s.id, s.tmdb_id, m.path FROM shows s JOIN episodes e ON e.show_id = s.id \
         JOIN media_files m ON m.id = e.file_id \
         WHERE s.match_locked = 1 AND s.tmdb_id IS NOT NULL AND m.path >= ? AND m.path < ? \
         ORDER BY s.id",
    )
    .bind(format!("{folder}/"))
    .bind(format!("{folder}0"))
    .fetch_all(&db.pool)
    .await?;
    let mut counts: BTreeMap<(i64, i64), usize> = BTreeMap::new();
    for (id, tmdb_id, held) in rows {
        let held = Path::new(&held);
        let Some(name) = held.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if let ParsedName::Episode { show: s, .. } =
            filename::classify_without_fallback(filename::RootKind::Shows, held, name)
            && filename::normalize_show_name(&s) == key
        {
            *counts.entry((id, tmdb_id)).or_default() += 1;
        }
    }
    // Most files first; a tie keeps the oldest row.
    let mut best: Option<((i64, i64), usize)> = None;
    for (row, n) in counts {
        if best.is_none_or(|(_, b)| n > b) {
            best = Some((row, n));
        }
    }
    Ok(best.map(|(row, _)| row))
}

/// The normalized title and year a movie file's name gives.
pub(crate) fn movie_key(path: &Path) -> Option<(String, Option<i64>)> {
    let name = path.file_name()?.to_str()?;
    match filename::classify(filename::RootKind::Movies, path, name) {
        ParsedName::Movie { title, year } => Some((filename::normalize_show_name(&title), year)),
        _ => None,
    }
}

/// The film an admin bound (Fix Match) that movie file `file_id` is:
/// `(movie id, bound TMDB id)`. The locked row holding it; else, for a file
/// no row holds, the one locked row whose file sits in the same folder under
/// a name giving the same title and year (a second rip or an upgrade of
/// the bound file, which a search by name would match to the film the
/// admin moved it off).
async fn locked_movie_for(db: &Db, file_id: i64) -> Result<Option<(i64, i64)>, AppError> {
    let held: Option<(i64, Option<i64>, bool)> = sqlx::query_as(
        "SELECT id, tmdb_id, match_locked = 1 FROM movies WHERE file_id = ? \
         ORDER BY match_locked DESC, id LIMIT 1",
    )
    .bind(file_id)
    .fetch_optional(&db.pool)
    .await?;
    match held {
        Some((id, Some(tmdb_id), true)) => return Ok(Some((id, tmdb_id))),
        Some(_) => return Ok(None),
        None => {}
    }
    let path: Option<String> = sqlx::query_scalar("SELECT path FROM media_files WHERE id = ?")
        .bind(file_id)
        .fetch_optional(&db.pool)
        .await?;
    let Some(path) = path else {
        return Ok(None);
    };
    let path = Path::new(&path);
    let (Some(key), Some(folder)) = (movie_key(path), path.parent()) else {
        return Ok(None);
    };
    let Some(dir) = folder.to_str() else {
        return Ok(None);
    };
    // Every path under `dir/` sorts in `[dir/, dir0)`; see `folder_show_ids`.
    let rows: Vec<(i64, i64, String)> = sqlx::query_as(
        "SELECT v.id, v.tmdb_id, f.path FROM movies v JOIN media_files f ON f.id = v.file_id \
         WHERE v.match_locked = 1 AND v.tmdb_id IS NOT NULL AND f.path >= ? AND f.path < ?",
    )
    .bind(format!("{dir}/"))
    .bind(format!("{dir}0"))
    .fetch_all(&db.pool)
    .await?;
    let mut same = rows.into_iter().filter(|(_, _, p)| {
        let p = Path::new(p);
        p.parent() == Some(folder) && movie_key(p).as_ref() == Some(&key)
    });
    Ok(match (same.next(), same.next()) {
        (Some((id, tmdb_id, _)), None) => Some((id, tmdb_id)),
        _ => None,
    })
}

/// Probe-free metadata backfill for an UNCHANGED file. Looks up the already
/// stored `media_files` id, and only when the corresponding movie/episode row
/// is still missing TMDB metadata does it consult TMDB and upsert. Returns
/// `true` when a row was actually backfilled (drives `ScanReport::backfilled`).
///
/// This is the path that repairs a library indexed before per-title/per-episode
/// enrichment existed: the unchanged-file skip used to `continue` outright, so
/// those rows would stay NULL forever. An already-enriched row short-circuits
/// before any network call, so a steady-state rescan does no TMDB work.
/// One movie row's backfill state: `(tmdb_id, content_rating,
/// rating_lookup_attempts, rating_lookup_failed_at, match_lookup_attempts,
/// match_lookup_failed_at)`. The rating columns (0011) gate the rating backfill
/// of a matched row; the match columns (0012) gate the re-search of an
/// UNMATCHED (NULL tmdb_id) row.
type MovieBackfillRow = (
    Option<i64>,
    Option<String>,
    i64,
    Option<String>,
    i64,
    Option<String>,
);

async fn backfill_metadata(
    db: &Db,
    path: &str,
    parsed: &ParsedName,
    tmdb: &TmdbClient,
) -> Result<bool, AppError> {
    let file_id: Option<i64> = sqlx::query_scalar("SELECT id FROM media_files WHERE path = ?")
        .bind(path)
        .fetch_optional(&db.pool)
        .await?;
    let file_id = match file_id {
        Some(id) => id,
        // No stored row to attach to (shouldn't happen for an unchanged file);
        // nothing to backfill.
        None => return Ok(false),
    };
    let scanned_at = now_rfc3339();

    match parsed {
        ParsedName::Movie { title, year } => {
            // Four states for an unchanged file's movie row:
            //   matched + rated      → fully enriched, zero network work,
            //   matched + UNRATED    → rating-only backfill. Rows matched before
            //     migration 0010 never carried content_rating, and the old
            //     `tmdb_id IS NOT NULL` short-circuit left them NULL forever.
            //     Gated by the 0011 negcache (same cooldown/cap as the 0009
            //     episode negcache) so titles with no US certification aren't
            //     re-probed every ~hourly scan.
            //   UNMATCHED, due       → full TMDB match; a definitive no-results
            //     stamps the 0012 match negcache.
            //   UNMATCHED, cooled    → skip the doomed re-search until cooldown.
            let row: Option<MovieBackfillRow> = sqlx::query_as(
                "SELECT tmdb_id, content_rating, rating_lookup_attempts, rating_lookup_failed_at, \
                 match_lookup_attempts, match_lookup_failed_at FROM movies WHERE file_id = ?",
            )
            .bind(file_id)
            .fetch_optional(&db.pool)
            .await?;
            // A file an admin bound by its path (Fix Match) is that film,
            // whatever row holds it now or none: never searched. Its row on
            // that film is locked there.
            if let Some(to) = fix_match::override_for(db, "movie", path).await? {
                if row.as_ref().is_none_or(|r| r.0 != Some(to)) {
                    let bound = fix_match::bind_movie_override(
                        db,
                        tmdb,
                        to,
                        file_id,
                        (title, *year),
                        &scanned_at,
                    )
                    .await?;
                    return Ok(bound == Some(true));
                }
                sqlx::query(
                    "UPDATE movies SET match_locked = 1 WHERE file_id = ? AND match_locked = 0",
                )
                .bind(file_id)
                .execute(&db.pool)
                .await?;
            }
            // A copy beside a film an admin bound is that film's: never
            // searched, so it cannot come back as the old match's row.
            if row.is_none() && locked_movie_for(db, file_id).await?.is_some() {
                return Ok(false);
            }
            if let Some((Some(tmdb_id), rating, attempts, failed_at, _, _)) = &row {
                if rating.is_some() {
                    return Ok(false);
                }
                if !should_attempt_episode_lookup(
                    false,
                    *attempts,
                    failed_at.as_deref(),
                    Utc::now(),
                ) {
                    return Ok(false);
                }
                return match tmdb.movie_content_rating(*tmdb_id).await {
                    TmdbFetch::Found(r) => {
                        sqlx::query("UPDATE movies SET content_rating = ? WHERE file_id = ?")
                            .bind(&r)
                            .bind(file_id)
                            .execute(&db.pool)
                            .await?;
                        Ok(true)
                    }
                    // The movie genuinely carries no US certification: stamp so
                    // it re-probes on the cooldown schedule, not every scan.
                    TmdbFetch::DefinitiveMiss => {
                        sqlx::query(
                            "UPDATE movies SET rating_lookup_attempts = rating_lookup_attempts + 1, \
                             rating_lookup_failed_at = ? WHERE file_id = ?",
                        )
                        .bind(now_rfc3339())
                        .bind(file_id)
                        .execute(&db.pool)
                        .await?;
                        Ok(false)
                    }
                    // Transient outage / rate-limit / keyless window: leave the
                    // retry budget untouched so the next scan retries instead of
                    // caching a false "unrated" for 30 days.
                    TmdbFetch::Transient => Ok(false),
                };
            }
            // Unmatched (NULL tmdb_id) row: gate the re-search on the 0012 match
            // negcache so an unmatchable title (home video, obscure/foreign rip)
            // stops issuing a live /search/movie on every scan — the query
            // cannot start succeeding without a file change.
            let (match_attempts, match_failed_at) = row
                .map(|(_, _, _, _, ma, mf)| (ma, mf))
                .unwrap_or((0, None));
            if !should_attempt_episode_lookup(
                false,
                match_attempts,
                match_failed_at.as_deref(),
                Utc::now(),
            ) {
                return Ok(false);
            }
            let duration: Option<i64> =
                sqlx::query_scalar("SELECT duration_secs FROM media_files WHERE id = ?")
                    .bind(file_id)
                    .fetch_optional(&db.pool)
                    .await?
                    .flatten();
            match second_reading::match_film(db, tmdb, path, (title, *year), duration).await? {
                TmdbFetch::Found(m) => {
                    upsert_movie(db, title, *year, file_id, &scanned_at, Some(&m)).await?;
                    Ok(true)
                }
                // Searched OK with no acceptable candidate: stamp so the same
                // doomed query isn't re-issued every scan.
                TmdbFetch::DefinitiveMiss => {
                    sqlx::query(
                        "UPDATE movies SET match_lookup_attempts = match_lookup_attempts + 1, \
                         match_lookup_failed_at = ? WHERE file_id = ?",
                    )
                    .bind(now_rfc3339())
                    .bind(file_id)
                    .execute(&db.pool)
                    .await?;
                    Ok(false)
                }
                // Transient outage: leave the retry budget so the next scan
                // retries instead of caching a false "unmatchable".
                TmdbFetch::Transient => Ok(false),
            }
        }
        ParsedName::Episode {
            show,
            season,
            episode,
        } => {
            // Steady-state fast path: a show that is ALREADY matched AND rated
            // needs no re-search — issuing match_show (a live TMDB search +
            // external_ids + content_ratings, ~3 requests) for every unchanged
            // episode file on every hourly scan was the self-inflicted request
            // storm that fed the 429/negcache poisoning. When the per-episode
            // lookup is not due either, do ZERO network work; when it is due,
            // reuse the STORED tmdb_id instead of re-searching.
            let stored = stored_show_match(db, show).await?;
            // A file a settled matched row already holds is that row's
            // episode, whatever its name keys to: the fast path looks it up
            // there. Looked up by name, a "Bobs Burgers" file missed the
            // "bob's burgers" row and "Andor" the "star wars andor" one, and each
            // such name was searched on every scan (3,931 files, 78 searches,
            // 2026-11-28). A file an unmatched row holds takes the
            // folder-aware match, which moves it (a stale "[Yameii] Attack on
            // Titan" row beside the matched one).
            // A file no row holds uses the row its name keys to, when that
            // row has files in its folder: "ONE PIECE (2023)" keys to the
            // anime's "one piece" row, whose slots its files cannot take, so
            // they take the folder-aware match.
            // A file an admin bound by its path (Fix Match) takes the fast
            // path only on the series it was bound to.
            let over = fix_match::override_for(db, "show", path).await?;
            let agrees = |tmdb_id: i64| over.is_none_or(|to| to == tmdb_id);
            let fast = match episode_holder(db, file_id).await? {
                Some((_, holder, Some(holder_tmdb))) if agrees(holder_tmdb) => {
                    show_settled(db, holder)
                        .await?
                        .then_some((holder, holder_tmdb))
                }
                Some(_) => None,
                None => match stored {
                    Some((show_id, Some(tmdb_id), true)) if agrees(tmdb_id) => {
                        row_holds_folder(db, show_id, Path::new(path))
                            .await?
                            .then_some((show_id, tmdb_id))
                    }
                    _ => None,
                },
            };
            if let Some((show_id, tmdb_id)) = fast {
                if over.is_some() {
                    sqlx::query(
                        "UPDATE shows SET match_locked = 1 WHERE id = ? AND match_locked = 0",
                    )
                    .bind(show_id)
                    .execute(&db.pool)
                    .await?;
                }
                if !episode_lookup_due(db, show_id, *season, *episode, Utc::now()).await? {
                    return Ok(false);
                }
                let ep =
                    lookup_episode(db, tmdb, (show_id, tmdb_id), *season, *episode, Some(path))
                        .await?;
                return apply_episode_backfill(db, show_id, *season, *episode, file_id, ep).await;
            }

            // Unmatched show, or a matched-but-unrated pre-0010 row: re-match to
            // resolve the show / backfill its own metadata (the show upsert is
            // idempotent). Shows are far fewer than episode files, so this
            // residual per-file match only applies until the show is enriched.
            // A file an admin bound by its path, or a file of a show an admin
            // bound, takes that show and its bound series, unsearched.
            let bound =
                match bound_show(db, tmdb, over, file_id, (show, *season, *episode), path).await? {
                    Some(bound) => bound,
                    None => return Ok(false),
                };
            let (show_id, matched) = match bound {
                Some((show_id, tmdb_id)) => (show_id, Some(tmdb_id)),
                None => {
                    let stored = stored.and_then(|(_, t, _)| t);
                    let siblings = new_show_siblings(db, path, stored).await?;
                    let runtime = folder_median_runtime(db, Path::new(path)).await?;
                    let m = second_reading::match_show(
                        db,
                        tmdb,
                        (show, Path::new(path)),
                        stored,
                        &siblings,
                        runtime,
                    )
                    .await?;
                    let show_id = upsert_show(db, show, &scanned_at, m.as_ref()).await?;
                    (show_id, m.map(|m| m.tmdb_id))
                }
            };
            // The file's episode on an unmatched row moves to the matched one
            // now, whether or not TMDB has the episode: else the new row
            // stays empty and the unmatched one keeps the file ("[Sokudo]
            // Land of the Lustrous" beside an empty "Land of the Lustrous").
            // It lands on the slot the file parses to now, unless that has no
            // number and the old one had ("Doctor Who 2005 S09" held its file
            // at S0E0; the pack folder now says season 9).
            if matched.is_some() {
                let holder: Option<(i64, i64, i64)> = sqlx::query_as(
                    "SELECT e.id, e.season, e.episode FROM episodes e \
                     JOIN shows s ON s.id = e.show_id \
                     WHERE e.file_id = ? AND e.show_id != ? AND s.tmdb_id IS NULL \
                     ORDER BY e.id LIMIT 1",
                )
                .bind(file_id)
                .bind(show_id)
                .fetch_optional(&db.pool)
                .await?;
                if let Some((ep_id, s, e)) = holder {
                    let slot = if *episode == 0 && e > 0 {
                        (s, e)
                    } else {
                        (*season, *episode)
                    };
                    move_episode(db, (ep_id, slot.0, slot.1, file_id), show_id).await?;
                }
            }
            // Skip the per-episode round-trip unless the lookup is DUE. "Due"
            // folds in the old `title IS NOT NULL` guard AND the negative cache:
            // a permanently-404 episode (mis-numbered anime/alt-cut) is skipped
            // until its cooldown elapses instead of being re-probed every scan.
            if !episode_lookup_due(db, show_id, *season, *episode, Utc::now()).await? {
                return Ok(false);
            }
            let ep = match matched {
                Some(tmdb_id) => {
                    lookup_episode(db, tmdb, (show_id, tmdb_id), *season, *episode, Some(path))
                        .await?
                }
                None => TmdbFetch::Transient,
            };
            let missed = matches!(ep, TmdbFetch::DefinitiveMiss);
            let backfilled =
                apply_episode_backfill(db, show_id, *season, *episode, file_id, ep).await?;
            // A file no row holds takes its free slot on the matched row even
            // when TMDB has no such episode, as a newly indexed file does
            // (`index_file` binds it either way); else the row this match
            // just made stays empty and is swept with its file unbound.
            if matched.is_some() && *episode > 0 && episode_holder(db, file_id).await?.is_none() {
                let taken: Option<i64> = sqlx::query_scalar(
                    "SELECT id FROM episodes WHERE show_id = ? AND season = ? AND episode = ?",
                )
                .bind(show_id)
                .bind(*season)
                .bind(*episode)
                .fetch_optional(&db.pool)
                .await?;
                if taken.is_none() {
                    upsert_episode(db, show_id, *season, *episode, file_id, None).await?;
                    // The miss was stamped before the row existed.
                    if missed {
                        record_episode_lookup_failure(db, show_id, *season, *episode).await?;
                    }
                    return Ok(true);
                }
            }
            Ok(backfilled)
        }
        ParsedName::Unknown => Ok(false),
    }
}

/// Upsert a movie keyed on its backing `file_id` (one movie per media file).
/// When a TMDB match is present, the canonical title/year are preferred and the
/// metadata columns are populated.
async fn upsert_movie(
    db: &Db,
    title: &str,
    year: Option<i64>,
    file_id: i64,
    added_at: &str,
    tmdb: Option<&TmdbMatch>,
) -> Result<(), AppError> {
    // A film an admin bound (Fix Match) keeps its match: a file it holds, or
    // a copy beside it, updates that row, and another film's match for the
    // file is dropped rather than written over the admin's choice.
    let locked = locked_movie_for(db, file_id).await?;
    let tmdb = match locked {
        Some((_, bound)) if tmdb.is_some_and(|m| m.tmdb_id != bound) => None,
        _ => tmdb,
    };
    let final_title = tmdb.map(|m| m.title.as_str()).unwrap_or(title);
    let final_year = tmdb.and_then(|m| m.year).or(year);
    let tmdb_id = tmdb.map(|m| m.tmdb_id);
    let imdb_id = tmdb.and_then(|m| m.imdb_id.clone());
    let overview = tmdb.and_then(|m| m.overview.clone());
    let poster_path = tmdb.and_then(|m| m.poster_path.clone());
    let content_rating = tmdb.and_then(|m| m.content_rating.clone());

    // Resolve the existing row to update. A movie is identified first by its
    // TMDB id (so multiple files for one film — a 1080p and a 4K rip — collapse
    // onto a single row instead of colliding on the UNIQUE tmdb_id), then by
    // file_id (a re-scan of the same file, or a movie with no TMDB match where
    // tmdb_id is NULL and so cannot dedup by id). Mirrors `upsert_show`'s
    // norm_title dedup.
    let existing: Option<i64> = match (locked, tmdb_id) {
        (Some((id, _)), _) => Some(id),
        (None, Some(tid)) => {
            match sqlx::query_scalar::<_, i64>("SELECT id FROM movies WHERE tmdb_id = ?")
                .bind(tid)
                .fetch_optional(&db.pool)
                .await?
            {
                Some(id) => Some(id),
                None => {
                    sqlx::query_scalar("SELECT id FROM movies WHERE file_id = ?")
                        .bind(file_id)
                        .fetch_optional(&db.pool)
                        .await?
                }
            }
        }
        (None, None) => {
            sqlx::query_scalar("SELECT id FROM movies WHERE file_id = ?")
                .bind(file_id)
                .fetch_optional(&db.pool)
                .await?
        }
    };
    // Without a TMDB id to find it by (keyless, a failed lookup, an unmatched
    // film), a replacement file would get a row of its own, and the prune of
    // the vanished file would cascade-delete the old row and its watch state.
    let existing = match existing {
        Some(id) => Some(id),
        None => replaced_movie(db, title, year, file_id).await?,
    };

    match existing {
        Some(id) => {
            // A renamed file arrives as a new media_files row; follow it once the
            // old path is gone, or pruning that path cascade-deletes the movie.
            // A second rip of a film whose first file is still there leaves it be.
            let current: Option<String> = sqlx::query_scalar(
                "SELECT f.path FROM movies m JOIN media_files f ON f.id = m.file_id WHERE m.id = ?",
            )
            .bind(id)
            .fetch_optional(&db.pool)
            .await?;
            let follow = match current {
                Some(path) => !tokio::fs::try_exists(&path).await.unwrap_or(true),
                None => true,
            };
            sqlx::query(
                "UPDATE movies SET \
                 title = CASE WHEN ? IS NULL AND tmdb_id IS NOT NULL THEN title ELSE ? END, \
                 year = CASE WHEN ? IS NULL AND tmdb_id IS NOT NULL THEN year ELSE ? END, \
                 tmdb_id = COALESCE(?, tmdb_id), \
                 imdb_id = COALESCE(?, imdb_id), overview = COALESCE(?, overview), \
                 poster_path = COALESCE(?, poster_path), \
                 content_rating = COALESCE(?, content_rating), \
                 file_id = CASE WHEN ? THEN ? ELSE file_id END WHERE id = ?",
            )
            // A scan without TMDB keeps a matched row's TMDB title and year
            // rather than the ones read from the file name.
            .bind(tmdb_id)
            .bind(final_title)
            .bind(tmdb_id)
            .bind(final_year)
            .bind(tmdb_id)
            .bind(&imdb_id)
            .bind(&overview)
            .bind(&poster_path)
            .bind(&content_rating)
            .bind(follow)
            .bind(file_id)
            .bind(id)
            .execute(&db.pool)
            .await?;
        }
        None => {
            sqlx::query(
                "INSERT INTO movies \
                 (tmdb_id, imdb_id, title, year, overview, poster_path, content_rating, \
                  added_at, file_id) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(tmdb_id)
            .bind(&imdb_id)
            .bind(final_title)
            .bind(final_year)
            .bind(&overview)
            .bind(&poster_path)
            .bind(&content_rating)
            .bind(added_at)
            .bind(file_id)
            .execute(&db.pool)
            .await?;
        }
    }
    Ok(())
}

/// The movie row `incoming` replaces on disk: a row whose file sat in the
/// same folder, is gone, and whose name read as the same title and year
/// (a Radarr upgrade or rename). `None` unless exactly one row qualifies.
async fn replaced_movie(
    db: &Db,
    title: &str,
    year: Option<i64>,
    incoming: i64,
) -> Result<Option<i64>, AppError> {
    let path: Option<String> = sqlx::query_scalar("SELECT path FROM media_files WHERE id = ?")
        .bind(incoming)
        .fetch_optional(&db.pool)
        .await?;
    let Some(folder) = path.as_deref().and_then(|p| Path::new(p).parent()) else {
        return Ok(None);
    };
    let Some(dir) = folder.to_str() else {
        return Ok(None);
    };
    // Every path under `dir/` sorts in `[dir/, dir0)`; see `folder_show_ids`.
    let rows: Vec<(i64, i64, String)> = sqlx::query_as(
        "SELECT v.id, f.id, f.path FROM movies v JOIN media_files f ON f.id = v.file_id \
         WHERE f.path >= ? AND f.path < ? AND f.id != ?",
    )
    .bind(format!("{dir}/"))
    .bind(format!("{dir}0"))
    .bind(incoming)
    .fetch_all(&db.pool)
    .await?;
    let key = filename::normalize_show_name(title);
    let mut found = None;
    for (movie, file, old) in rows {
        let old = Path::new(&old);
        let Some(name) = old.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let same = old.parent() == Some(folder)
            && matches!(
                filename::classify(filename::RootKind::Movies, old, name),
                filename::ParsedName::Movie { title: t, year: y }
                    if y == year && filename::normalize_show_name(&t) == key
            );
        if same && replaces_vanished_file(db, file, incoming).await? {
            if found.is_some() {
                return Ok(None);
            }
            found = Some(movie);
        }
    }
    Ok(found)
}

/// Get-or-create a show, returning its id. A show is identified first by its
/// TMDB id (so two differently-spelled filename variants that resolve to the
/// same series — e.g. `Adventure Time` vs `Adventure Time With Finn And Jake` —
/// collapse onto a single row instead of colliding on the UNIQUE `tmdb_id`),
/// then by its NORMALIZED title (so `Adventure Time` / `Adventure Time 2008`
/// collapse even with no TMDB match). Mirrors `upsert_movie`'s tmdb_id-first
/// dedup. When a TMDB match is present, the metadata columns are populated.
async fn upsert_show(
    db: &Db,
    display_title: &str,
    added_at: &str,
    tmdb: Option<&TmdbMatch>,
) -> Result<i64, AppError> {
    let mut key = filename::normalize_show_name(display_title);
    let final_title = tmdb.map(|m| m.title.as_str()).unwrap_or(display_title);
    let final_year = tmdb.and_then(|m| m.year);
    let tmdb_id = tmdb.map(|m| m.tmdb_id);
    let imdb_id = tmdb.and_then(|m| m.imdb_id.clone());
    let tvdb_id = tmdb.and_then(|m| m.tvdb_id);
    let overview = tmdb.and_then(|m| m.overview.clone());
    let poster_path = tmdb.and_then(|m| m.poster_path.clone());
    let content_rating = tmdb.and_then(|m| m.content_rating.clone());

    // Resolve the existing row to update: prefer the TMDB id (collapses
    // descriptive-suffix aliases onto one row and avoids the UNIQUE tmdb_id
    // collision that would otherwise surface as a scan error and silently drop
    // the show), falling back to the norm_title dedup key.
    let existing: Option<i64> = match tmdb_id {
        Some(tid) => {
            match sqlx::query_scalar::<_, i64>("SELECT id FROM shows WHERE tmdb_id = ?")
                .bind(tid)
                .fetch_optional(&db.pool)
                .await?
            {
                Some(id) => Some(id),
                None => {
                    // The year-stripped key collides for same-name series
                    // (Doctor Who 1963 / 2005): only an unmatched row is the
                    // same show. A row matched to another series stays put, and
                    // this one gets a key of its own (norm_title is UNIQUE).
                    let row: Option<(i64, Option<i64>)> =
                        sqlx::query_as("SELECT id, tmdb_id FROM shows WHERE norm_title = ?")
                            .bind(&key)
                            .fetch_optional(&db.pool)
                            .await?;
                    match row {
                        Some((id, None)) => Some(id),
                        Some(_) => {
                            key = format!("{key} tmdb{tid}");
                            None
                        }
                        None => None,
                    }
                }
            }
        }
        None => {
            sqlx::query_scalar("SELECT id FROM shows WHERE norm_title = ?")
                .bind(&key)
                .fetch_optional(&db.pool)
                .await?
        }
    };

    if let Some(id) = existing {
        // Backfill metadata onto the existing row when TMDB provided it.
        // The title too: a row first stored unmatched carries its filename
        // title ("Lost in Space (2018", "ONE PIECE 2023") until a match names
        // it. `norm_title` stays the parsed-name key.
        if tmdb.is_some() {
            sqlx::query(
                "UPDATE shows SET tmdb_id = COALESCE(?, tmdb_id), title = ?, \
                 imdb_id = COALESCE(?, imdb_id), tvdb_id = COALESCE(?, tvdb_id), \
                 year = COALESCE(?, year), overview = COALESCE(?, overview), \
                 poster_path = COALESCE(?, poster_path), \
                 content_rating = COALESCE(?, content_rating) \
                 WHERE id = ? AND (match_locked = 0 OR tmdb_id IS ?)",
            )
            .bind(tmdb_id)
            .bind(final_title)
            .bind(&imdb_id)
            .bind(tvdb_id)
            .bind(final_year)
            .bind(&overview)
            .bind(&poster_path)
            .bind(&content_rating)
            .bind(id)
            .bind(tmdb_id)
            .execute(&db.pool)
            .await?;
        }
        return Ok(id);
    }

    sqlx::query(
        "INSERT INTO shows \
         (tmdb_id, imdb_id, tvdb_id, title, norm_title, year, overview, poster_path, \
          content_rating, added_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(tmdb_id)
    .bind(&imdb_id)
    .bind(tvdb_id)
    .bind(final_title)
    .bind(&key)
    .bind(final_year)
    .bind(&overview)
    .bind(&poster_path)
    .bind(&content_rating)
    .bind(added_at)
    .execute(&db.pool)
    .await?;

    let id: i64 = sqlx::query_scalar("SELECT id FROM shows WHERE norm_title = ?")
        .bind(&key)
        .fetch_one(&db.pool)
        .await?;
    Ok(id)
}

/// Upsert an episode keyed on the UNIQUE `(show_id, season, episode)`. When
/// TMDB episode metadata is present, `title`/`air_date` are populated; missing
/// fields are left untouched (COALESCE) so a later enriched scan can backfill.
///
/// Dual-version handling: when an episode already has a backing file and a
/// second file for the same `(show, season, episode)` arrives (e.g. a 1080p and
/// a 2160p rip), the higher-resolution file wins deterministically — the
/// incoming `file_id` only replaces the existing one when its `video_height` is
/// strictly greater. Mirrors the quality preference movies get via tmdb_id
/// dedup; without it, scan order alone (last-wins) decided which file streamed.
async fn upsert_episode(
    db: &Db,
    show_id: i64,
    season: i64,
    episode: i64,
    file_id: i64,
    tmdb: Option<&TmdbEpisode>,
) -> Result<(), AppError> {
    let title = tmdb.and_then(|e| e.title.clone());
    let air_date = tmdb.and_then(|e| e.air_date.clone());

    let existing: Option<(i64, i64)> = sqlx::query_as(
        "SELECT id, file_id FROM episodes WHERE show_id = ? AND season = ? AND episode = ?",
    )
    .bind(show_id)
    .bind(season)
    .bind(episode)
    .fetch_optional(&db.pool)
    .await?;

    match existing {
        Some((id, existing_file_id)) => {
            // Decide whether the incoming file should back this episode. Keep
            // the existing file unless the incoming one is higher-resolution
            // (or the incoming row IS the existing one — a plain re-scan). A
            // NULL height sorts below any known height so a probed file beats
            // an unprobed one, and ties keep the incumbent (no churn).
            let keep_incoming = if file_id == existing_file_id {
                true
            } else if replaces_vanished_file(db, existing_file_id, file_id).await? {
                // A replacement (Sonarr upgrade, rename) is indexed before the
                // prune drops the vanished file's row, and that row's cascade
                // would take this episode and its watch state with it.
                true
            } else {
                let incoming_h: Option<i64> = file_video_height(db, file_id).await?;
                let existing_h: Option<i64> = file_video_height(db, existing_file_id).await?;
                incoming_h.unwrap_or(0) > existing_h.unwrap_or(0)
            };
            let new_file_id = if keep_incoming {
                file_id
            } else {
                existing_file_id
            };
            sqlx::query(
                "UPDATE episodes SET file_id = ?, title = COALESCE(?, title), \
                 air_date = COALESCE(?, air_date) WHERE id = ?",
            )
            .bind(new_file_id)
            .bind(&title)
            .bind(&air_date)
            .bind(id)
            .execute(&db.pool)
            .await?;
        }
        None => {
            sqlx::query(
                "INSERT INTO episodes (show_id, season, episode, title, air_date, file_id) \
                 VALUES (?, ?, ?, ?, ?, ?)",
            )
            .bind(show_id)
            .bind(season)
            .bind(episode)
            .bind(&title)
            .bind(&air_date)
            .bind(file_id)
            .execute(&db.pool)
            .await?;
        }
    }
    Ok(())
}

/// Whether `incoming` replaces `existing` on disk: the existing file is gone
/// and the incoming one is there. Paths only; a row without a path is never
/// replaced this way.
async fn replaces_vanished_file(db: &Db, existing: i64, incoming: i64) -> Result<bool, AppError> {
    let path = |id: i64| async move {
        sqlx::query_scalar::<_, String>("SELECT path FROM media_files WHERE id = ?")
            .bind(id)
            .fetch_optional(&db.pool)
            .await
    };
    let (Some(old), Some(new)) = (path(existing).await?, path(incoming).await?) else {
        return Ok(false);
    };
    let there = |p: String| async move { tokio::fs::try_exists(p).await.unwrap_or(true) };
    Ok(!there(old).await && there(new).await)
}

/// Video extensions the scanner considers. Shared so tests and the walker
/// agree. A `.m2ts` is a whole film copied off a Blu-ray as one file; the
/// numbered clips of a full disc copy sit under `BDMV` ([`EXTRAS_DIRS`]).
pub const VIDEO_EXTENSIONS: &[&str] = &["mkv", "mp4", "m4v", "mov", "avi", "ts", "m2ts", "webm"];

pub fn is_video_file(name: &str) -> bool {
    name.rsplit_once('.')
        .map(|(_, ext)| VIDEO_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

/// Bonus-content directory names (matched case-insensitively as whole path
/// components below the library root). The list is Plex's local-extras
/// folder convention plus "Plex Versions" (Plex's optimized-transcode cache)
/// and "BDMV", a full Blu-ray disc copy: menus, trailers and film pieces under
/// numbers ("00001.m2ts"), none of them a title of its own.
/// "Specials" is deliberately absent — it is the season-0 convention for TV.
const EXTRAS_DIRS: &[&str] = &[
    "featurettes",
    "behind the scenes",
    "deleted scenes",
    "interviews",
    "scenes",
    "shorts",
    "trailers",
    "extras",
    "other",
    "sample",
    "samples",
    "plex versions",
    "bdmv",
];

/// `true` for a release's sample clip ("show.s08.special.sample.mkv",
/// "Sample.mkv"): a minute of an episode the release also carries whole. Read
/// as an episode it took a slot of its own, and its folder became a show.
pub fn is_sample_file(name: &str) -> bool {
    let stem = name
        .rsplit_once('.')
        .map_or(name, |(stem, _)| stem)
        .to_ascii_lowercase();
    stem == "sample"
        || ['.', '-', '_', ' ']
            .iter()
            .any(|sep| stem.ends_with(&format!("{sep}sample")))
}

/// `true` when any directory component of `path` below `root` is a known
/// bonus-content folder or a hidden (dot-prefixed) folder. Plex and Sonarr
/// both ignore hidden folders, so they are where files get parked out of the
/// library (`.pokemon_foreign_quarantine`, `.Trash-*`); indexing them served
/// quarantined foreign-dub episodes as the only copy. The filename itself is
/// not checked.
pub fn in_extras_dir(path: &Path, root: &Path) -> bool {
    let rel = path.strip_prefix(root).unwrap_or(path);
    let Some(dir) = rel.parent() else {
        return false;
    };
    dir.components().any(|c| match c {
        std::path::Component::Normal(os) => os.to_str().is_some_and(|s| {
            s.starts_with('.') || EXTRAS_DIRS.contains(&s.to_lowercase().as_str())
        }),
        _ => false,
    })
}

// ── Music library ─────────────────────────────────────────────────────────
//
// Audio reuses every existing mechanism: the same `media_files` rows (probed by
// the same ffprobe path, served by the same range-capable `stream_file`), plus
// three thin catalog tables (artists/albums/tracks). Classification is pure
// tag-reading — no TMDB, no filename regex — so a music scan is far simpler than
// the video pass and stays wholly independent of its prune/GC logic.

/// Audio extensions the music scanner considers. Shared so tests and the walker
/// agree.
pub const AUDIO_EXTENSIONS: &[&str] = &["mp3", "m4a", "aac", "flac", "ogg", "opus", "wav"];

pub fn is_audio_file(name: &str) -> bool {
    name.rsplit_once('.')
        .map(|(_, ext)| AUDIO_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

#[derive(Debug, Default, Clone, serde::Serialize)]
pub struct MusicScanReport {
    pub files_seen: usize,
    pub files_added: usize,
    pub files_updated: usize,
    pub tracks: usize,
    /// `media_files` rows removed because their audio file vanished from disk
    /// (the delete cascades the backing tracks; empty albums/artists are swept).
    pub files_removed: usize,
    pub errors: usize,
}

/// Classified music metadata for one file: artist (album_artist ?? artist ??
/// "Unknown Artist"), album ?? "Unknown Album", title ?? filename stem, plus an
/// optional track number and release year parsed from the tags.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MusicMeta {
    pub artist: String,
    pub album: String,
    pub title: String,
    pub track_no: Option<i64>,
    pub year: Option<i64>,
}

/// The leading integer of a tag like `"1/12"` or `" 03 "` → `1` / `3`.
pub(crate) fn parse_leading_int(s: &str) -> Option<i64> {
    let digits: String = s.trim().chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

/// A 4-digit 1900–2099 year prefixing a `date`/`year` tag (`"1959-08-17"` →
/// `1959`). Anything shorter or out of range yields `None`.
pub(crate) fn parse_leading_year(s: &str) -> Option<i64> {
    let digits: String = s.trim().chars().take_while(char::is_ascii_digit).collect();
    if digits.len() >= 4
        && let Ok(y) = digits[..4].parse::<i64>()
        && (1900..=2099).contains(&y)
    {
        return Some(y);
    }
    None
}

/// Classify a track from its container-level tags plus the filename stem.
/// Pure and exhaustively unit-testable (mirrors [`filename::parse_filename`]).
pub fn classify_music(tags: &std::collections::BTreeMap<String, String>, stem: &str) -> MusicMeta {
    let get = |k: &str| tags.get(k).map(|s| s.trim()).filter(|s| !s.is_empty());
    let artist = get("album_artist")
        .or_else(|| get("albumartist"))
        .or_else(|| get("artist"))
        .unwrap_or("Unknown Artist")
        .to_string();
    let album = get("album").unwrap_or("Unknown Album").to_string();
    let title = match get("title") {
        Some(t) => t.to_string(),
        None => {
            let s = stem.trim();
            if s.is_empty() {
                "Unknown Track".to_string()
            } else {
                s.to_string()
            }
        }
    };
    let track_no = get("track")
        .or_else(|| get("tracknumber"))
        .and_then(parse_leading_int);
    let year = get("date")
        .or_else(|| get("year"))
        .or_else(|| get("originaldate"))
        .and_then(parse_leading_year);
    MusicMeta {
        artist,
        album,
        title,
        track_no,
        year,
    }
}

/// One audio file collected by the blocking walk phase.
struct WalkedAudio {
    path: std::path::PathBuf,
    path_str: String,
    stem: String,
    size_bytes: i64,
    mtime: String,
}

/// Enumerating outcome for the music roots: candidate files, error tally, and
/// the roots healthy enough to prune against (same guard as the video walk — a
/// missing/errored root must never look like "every track was deleted").
struct AudioWalkOutcome {
    files: Vec<WalkedAudio>,
    errors: usize,
    prunable_roots: Vec<std::path::PathBuf>,
}

/// Walk every audio file under `roots`. Pure blocking FS work — run inside
/// `spawn_blocking`, never directly on the async runtime.
fn walk_audio_roots(roots: &[std::path::PathBuf]) -> AudioWalkOutcome {
    walk_matching_roots(roots, is_audio_file, "music")
}

/// Walk every file matching `matches` under `roots` (shared by the music,
/// audiobook, and photo scans). Pure blocking FS work — run inside
/// `spawn_blocking`, never directly on the async runtime.
fn walk_matching_roots(
    roots: &[std::path::PathBuf],
    matches: fn(&str) -> bool,
    label: &str,
) -> AudioWalkOutcome {
    let mut out = AudioWalkOutcome {
        files: Vec::new(),
        errors: 0,
        prunable_roots: Vec::new(),
    };
    for root in roots {
        if !root.is_dir() {
            tracing::error!(
                root = %root.display(),
                "{label} root missing or not a directory; skipping walk AND excluding \
                 it from the missing-file prune (its rows are kept)"
            );
            out.errors += 1;
            continue;
        }
        let mut root_errors = 0usize;
        let first = out.files.len();
        for entry in WalkDir::new(root).follow_links(true) {
            let entry = match entry {
                Ok(e) => e,
                Err(e) => {
                    tracing::warn!("{label} walk error under {}: {e}", root.display());
                    root_errors += 1;
                    continue;
                }
            };
            if !entry.file_type().is_file() {
                continue;
            }
            let Some(name) = entry.file_name().to_str() else {
                continue;
            };
            if !matches(name) {
                continue;
            }
            let path = entry.path();
            let Some(path_str) = path.to_str().map(str::to_string) else {
                continue;
            };
            let (size_bytes, mtime) = match file_stat(path) {
                Ok(s) => s,
                Err(e) => {
                    tracing::warn!("stat failed for {path_str}: {e}");
                    root_errors += 1;
                    continue;
                }
            };
            let stem = name
                .rsplit_once('.')
                .map(|(s, _)| s)
                .unwrap_or(name)
                .to_string();
            out.files.push(WalkedAudio {
                path: path.to_path_buf(),
                path_str,
                stem,
                size_bytes,
                mtime,
            });
        }
        if root_errors == 0 && prune::populated(root, out.files.len() - first) {
            out.prunable_roots.push(root.clone());
        }
        out.errors += root_errors;
    }
    prune::protect_submounts(&mut out.prunable_roots, roots.iter().map(PathBuf::as_path));
    out
}

/// Run one music scan pass over `roots`. Probes new/changed audio files (skips
/// files whose `(path, size, mtime)` are unchanged, exactly like the video
/// pass), upserts artists/albums/tracks, then prunes vanished tracks under
/// healthy roots. Empty `roots` is a no-op (the M3-only posture).
pub async fn scan_music_once(
    db: &Db,
    roots: &[std::path::PathBuf],
    art_dir: &std::path::Path,
    images: &crate::artwork::Store,
) -> Result<MusicScanReport, AppError> {
    scan_music_once_with_probe_bin(db, roots, art_dir, images, "ffprobe").await
}

async fn scan_music_once_with_probe_bin(
    db: &Db,
    roots: &[std::path::PathBuf],
    art_dir: &std::path::Path,
    images: &crate::artwork::Store,
    ffprobe_bin: &str,
) -> Result<MusicScanReport, AppError> {
    let mut report = MusicScanReport::default();
    if roots.is_empty() {
        return Ok(report);
    }

    let roots_owned = roots.to_vec();
    let walk = tokio::task::spawn_blocking(move || walk_audio_roots(&roots_owned))
        .await
        .map_err(|e| AppError::Internal(format!("music walk task failed: {e}")))?;
    report.files_seen = walk.files.len();
    report.errors = walk.errors;

    for file in &walk.files {
        let path_str = &file.path_str;
        match existing_stat(db, path_str).await {
            // Unchanged since last scan → already indexed; skip the reprobe.
            Ok(Some((prev_size, prev_mtime)))
                if prev_size == file.size_bytes && prev_mtime == file.mtime =>
            {
                continue;
            }
            Ok(existing) => {
                let is_update = existing.is_some();
                let probed = match probe::ffprobe_with_bin(ffprobe_bin, &file.path).await {
                    Ok(p) => p,
                    Err(e) => {
                        tracing::warn!("ffprobe failed for {path_str}: {e}");
                        report.errors += 1;
                        continue;
                    }
                };
                match index_music_file(
                    db,
                    path_str,
                    file.size_bytes,
                    &file.mtime,
                    &probed,
                    &file.stem,
                    Some((art_dir, images)),
                )
                .await
                {
                    Ok(()) => {
                        if is_update {
                            report.files_updated += 1;
                        } else {
                            report.files_added += 1;
                        }
                        report.tracks += 1;
                    }
                    Err(e) => {
                        tracing::warn!("music index failed for {path_str}: {e}");
                        report.errors += 1;
                    }
                }
            }
            Err(e) => {
                tracing::warn!("music lookup failed for {path_str}: {e}");
                report.errors += 1;
            }
        }
    }

    match prune_missing_music(db, &walk.prunable_roots, art_dir, images).await {
        Ok(removed) => report.files_removed = removed,
        Err(e) => {
            tracing::warn!("music prune failed: {e}");
            report.errors += 1;
        }
    }

    Ok(report)
}

/// [`scan_music_once`] on its own spawned task so a panic surfaces as `Err`
/// rather than unwinding the caller (mirrors [`scan_once_isolated`]).
pub async fn scan_music_isolated(
    db: Db,
    roots: Vec<std::path::PathBuf>,
    art_dir: std::path::PathBuf,
    images: std::sync::Arc<crate::artwork::Store>,
) -> Result<MusicScanReport, AppError> {
    match tokio::spawn(async move { scan_music_once(&db, &roots, &art_dir, &images).await }).await {
        Ok(result) => result,
        Err(e) => Err(AppError::Internal(format!("music scan task panicked: {e}"))),
    }
}

/// Upsert one audio file into `media_files` + artists/albums/tracks. The track
/// is keyed on its backing `media_file_id`, so a rescan of the same file never
/// duplicates it; the artist/album upserts dedup on name / (artist, title).
/// With `art` (the artwork dir and image store), albums without art get it
/// resolved (folder image first, the tag picture second, see
/// [`resolve_art`]); `None` skips art (tests).
#[allow(clippy::too_many_arguments)]
async fn index_music_file(
    db: &Db,
    path: &str,
    size_bytes: i64,
    mtime: &str,
    probe: &FileProbe,
    stem: &str,
    art: Option<(&std::path::Path, &crate::artwork::Store)>,
) -> Result<(), AppError> {
    let (file_id, _scanned_at) = upsert_media_file(db, path, size_bytes, mtime, probe).await?;
    let meta = classify_music(&probe.format_tags, stem);
    let artist_id = upsert_artist(db, &meta.artist).await?;
    let album_id = upsert_album(db, artist_id, &meta.album, meta.year).await?;
    upsert_track(
        db,
        album_id,
        file_id,
        &meta.title,
        meta.track_no,
        probe.duration_secs,
    )
    .await?;
    if let Some((art_dir, images)) = art {
        resolve_art(db, "album", album_id, path, art_dir, images).await?;
    }
    Ok(())
}

/// Fill `{kind}s.art_path` for row `id` if it is still NULL (`kind` is
/// `album` or `audiobook`): a folder image beside `media_path` wins
/// (referenced in place, no copy); otherwise the tag picture is written once
/// to `art_dir/{kind}_{id}.{jpg|png}`. Best-effort: a file with no readable
/// picture just leaves the row artless. Setting art drops any stale `images`
/// row and variants for the id.
async fn resolve_art(
    db: &Db,
    kind: &'static str,
    id: i64,
    media_path: &str,
    art_dir: &Path,
    images: &crate::artwork::Store,
) -> Result<(), AppError> {
    let (select, update) = match kind {
        "album" => (
            "SELECT art_path FROM albums WHERE id = ?",
            "UPDATE albums SET art_path = ? WHERE id = ? AND art_path IS NULL",
        ),
        _ => (
            "SELECT art_path FROM audiobooks WHERE id = ?",
            "UPDATE audiobooks SET art_path = ? WHERE id = ? AND art_path IS NULL",
        ),
    };
    let current: Option<Option<String>> = sqlx::query_scalar(select)
        .bind(id)
        .fetch_optional(&db.pool)
        .await?;
    if !matches!(current, Some(None)) {
        return Ok(()); // already has art (or the row vanished)
    }

    let media = std::path::PathBuf::from(media_path);
    let art_dir = art_dir.to_path_buf();
    let art = tokio::task::spawn_blocking(move || {
        media.parent().and_then(find_folder_art).or_else(|| {
            let (bytes, ext) = read_embedded_art(&media)?;
            let dest = art_dir.join(format!("{kind}_{id}.{ext}"));
            std::fs::create_dir_all(&art_dir).ok()?;
            std::fs::write(&dest, bytes).ok()?;
            Some(dest)
        })
    })
    .await
    .unwrap_or(None);

    if let Some(art) = art.as_deref().and_then(Path::to_str) {
        let set = sqlx::query(update)
            .bind(art)
            .bind(id)
            .execute(&db.pool)
            .await?;
        if set.rows_affected() > 0 {
            crate::artwork::invalidate(db, images, &format!("{kind}/{id}")).await?;
        }
    }
    Ok(())
}

/// A conventional album image in `dir`: {cover,folder,front,album} ×
/// {jpg,jpeg,png,webp}, case-insensitive. Blocking FS — call off-runtime.
pub fn find_folder_art(dir: &std::path::Path) -> Option<std::path::PathBuf> {
    const STEMS: &[&str] = &["cover", "folder", "front", "album"];
    const EXTS: &[&str] = &["jpg", "jpeg", "png", "webp"];
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_ascii_lowercase) else {
            continue;
        };
        if let Some((stem, ext)) = name.rsplit_once('.')
            && STEMS.contains(&stem)
            && EXTS.contains(&ext)
            && entry.file_type().map(|t| t.is_file()).unwrap_or(false)
        {
            return Some(entry.path());
        }
    }
    None
}

/// The cover picture in `path`'s tags (CoverFront first, else the first
/// picture of any tag) as raw bytes plus the extension its MIME type maps to:
/// `png` for PNG, `jpg` otherwise (the image route sniffs content, not the
/// extension). `None` when lofty cannot read the file or it has no picture.
/// Blocking file I/O; audio properties are not parsed.
pub fn read_embedded_art(path: &Path) -> Option<(Vec<u8>, &'static str)> {
    use lofty::config::ParseOptions;
    use lofty::file::TaggedFileExt;
    use lofty::picture::{MimeType, PictureType};
    let tagged = lofty::probe::Probe::open(path)
        .ok()?
        .options(ParseOptions::new().read_properties(false))
        .guess_file_type()
        .ok()?
        .read()
        .ok()?;
    let pictures = || tagged.tags().iter().flat_map(|t| t.pictures());
    let pic = pictures()
        .find(|p| p.pic_type() == PictureType::CoverFront)
        .or_else(|| pictures().next())?;
    let ext = if pic.mime_type() == Some(&MimeType::Png) {
        "png"
    } else {
        "jpg"
    };
    Some((pic.data().to_vec(), ext))
}

/// Remove what a pruned album/audiobook leaves behind: its extracted cover
/// in `art_dir` (never folder art, which belongs to the library), its
/// `images` row and its resized variants under `cache/{kind}/{id}`. The
/// unlinks run inline (a few files).
async fn remove_art(
    db: &Db,
    art_dir: &Path,
    images: &crate::artwork::Store,
    kind: &str,
    id: i64,
) -> Result<(), AppError> {
    for ext in ["jpg", "png"] {
        let _ = std::fs::remove_file(art_dir.join(format!("{kind}_{id}.{ext}")));
    }
    crate::artwork::invalidate(db, images, &format!("{kind}/{id}")).await?;
    Ok(())
}

/// Get-or-create an artist by its UNIQUE name, returning its id.
async fn upsert_artist(db: &Db, name: &str) -> Result<i64, AppError> {
    sqlx::query("INSERT INTO artists (name) VALUES (?) ON CONFLICT(name) DO NOTHING")
        .bind(name)
        .execute(&db.pool)
        .await?;
    let id = sqlx::query_scalar("SELECT id FROM artists WHERE name = ?")
        .bind(name)
        .fetch_one(&db.pool)
        .await?;
    Ok(id)
}

/// Get-or-create an album by UNIQUE `(artist_id, title)`, backfilling `year`
/// when a later scan supplies one. Returns its id.
async fn upsert_album(
    db: &Db,
    artist_id: i64,
    title: &str,
    year: Option<i64>,
) -> Result<i64, AppError> {
    sqlx::query(
        "INSERT INTO albums (artist_id, title, year) VALUES (?, ?, ?) \
         ON CONFLICT(artist_id, title) DO UPDATE SET year = COALESCE(excluded.year, year)",
    )
    .bind(artist_id)
    .bind(title)
    .bind(year)
    .execute(&db.pool)
    .await?;
    let id = sqlx::query_scalar("SELECT id FROM albums WHERE artist_id = ? AND title = ?")
        .bind(artist_id)
        .bind(title)
        .fetch_one(&db.pool)
        .await?;
    Ok(id)
}

/// Upsert a track keyed on its backing `media_file_id` (UNIQUE), so a rescan of
/// the same file updates in place instead of inserting a duplicate.
async fn upsert_track(
    db: &Db,
    album_id: i64,
    file_id: i64,
    title: &str,
    track_no: Option<i64>,
    duration_secs: Option<i64>,
) -> Result<(), AppError> {
    sqlx::query(
        "INSERT INTO tracks (album_id, media_file_id, title, track_no, duration_secs) \
         VALUES (?, ?, ?, ?, ?) \
         ON CONFLICT(media_file_id) DO UPDATE SET \
         album_id = excluded.album_id, title = excluded.title, \
         track_no = excluded.track_no, duration_secs = excluded.duration_secs",
    )
    .bind(album_id)
    .bind(file_id)
    .bind(title)
    .bind(track_no)
    .bind(duration_secs)
    .execute(&db.pool)
    .await?;
    Ok(())
}

/// Delete `media_files` rows backing a track whose audio file vanished from
/// disk, restricted to healthy `prunable_roots` (a missing/unmounted music root
/// must never wipe the catalog). The delete cascades tracks; now-empty albums
/// then artists are swept. The `JOIN tracks` guarantees only audio rows are
/// touched — video `media_files` are never in scope. A swept album's art
/// goes with it ([`remove_art`]). Returns rows removed.
async fn prune_missing_music(
    db: &Db,
    prunable_roots: &[std::path::PathBuf],
    art_dir: &Path,
    images: &crate::artwork::Store,
) -> Result<usize, AppError> {
    if prunable_roots.is_empty() {
        tracing::warn!("no healthy music roots this pass; skipping music prune");
        return Ok(0);
    }
    let rows: Vec<(i64, String)> = sqlx::query_as(
        "SELECT mf.id, mf.path FROM media_files mf JOIN tracks t ON t.media_file_id = mf.id",
    )
    .fetch_all(&db.pool)
    .await?;

    let roots = prunable_roots.to_vec();
    let missing: Vec<i64> =
        tokio::task::spawn_blocking(move || prune::missing(&roots, rows, |_, _| false))
            .await
            .map_err(|e| AppError::Internal(format!("music prune task failed: {e}")))?;

    let mut removed = 0usize;
    for id in missing {
        removed += sqlx::query("DELETE FROM media_files WHERE id = ?")
            .bind(id)
            .execute(&db.pool)
            .await?
            .rows_affected() as usize;
    }
    if removed > 0 {
        // tracks cascade via media_file_id; sweep the now-empty catalog rows.
        let albums: Vec<i64> = sqlx::query_scalar(
            "DELETE FROM albums WHERE id NOT IN (SELECT DISTINCT album_id FROM tracks) RETURNING id",
        )
        .fetch_all(&db.pool)
        .await?;
        // ponytail: a few unlinks per swept album, inline on the runtime;
        // move into spawn_blocking if a prune ever sweeps thousands at once.
        for id in albums {
            remove_art(db, art_dir, images, "album", id).await?;
        }
        sqlx::query("DELETE FROM artists WHERE id NOT IN (SELECT DISTINCT artist_id FROM albums)")
            .execute(&db.pool)
            .await?;
        tracing::info!(removed, "pruned media_files rows for deleted audio files");
    }
    Ok(removed)
}

// ── Photo library ───────────────────────────────────────────────────────
//
// Photos never touch ffprobe or media_files: the scan stats + reads EXIF
// (kamadak-exif, pure Rust) and indexes straight into the `photos` table.
// Thumbnails are the resized WebP variants from GET /images/photo/{id}?w=
// (artwork.rs); the file endpoint serves originals.

/// Image extensions the photo scanner considers.
pub const IMAGE_EXTENSIONS: &[&str] = &[
    "jpg", "jpeg", "png", "gif", "webp", "heic", "heif", "tif", "tiff", "bmp",
];

pub fn is_image_file(name: &str) -> bool {
    name.rsplit_once('.')
        .map(|(_, ext)| IMAGE_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

#[derive(Debug, Default, Clone, serde::Serialize)]
pub struct PhotoScanReport {
    pub files_seen: usize,
    pub files_added: usize,
    pub files_updated: usize,
    pub files_removed: usize,
    pub errors: usize,
}

/// EXIF-derived photo metadata; every field best-effort.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PhotoMeta {
    pub taken_at: Option<String>,
    pub width: Option<i64>,
    pub height: Option<i64>,
}

/// EXIF datetimes are `"YYYY:MM:DD HH:MM:SS"`; swap the date colons for
/// dashes and the space for `T` so the stored string sorts chronologically
/// alongside RFC3339 mtimes. Anything that doesn't look like that shape is
/// dropped rather than stored unsortable.
pub fn exif_datetime_to_sortable(raw: &str) -> Option<String> {
    let s = raw.trim();
    // The datetime itself is ASCII; a camera that wrote anything else there
    // wrote no date (and the slices below would land inside a character).
    let s = s.get(..19).filter(|d| d.is_ascii())?;
    let bytes = s.as_bytes();
    if bytes[4] != b':' || bytes[7] != b':' || bytes[10] != b' ' {
        return None;
    }
    if !s[..4].chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    Some(format!(
        "{}-{}-{}T{}",
        &s[..4],
        &s[5..7],
        &s[8..10],
        &s[11..19]
    ))
}

/// A field's raw ASCII text, e.g. `"2023:06:14 10:20:30"` for a datetime
/// tag. Deliberately NOT `Field::display_value()`: that renders datetime
/// tags through a tag-specific formatter that swaps the spec's colon date
/// separators for dashes, a shape `exif_datetime_to_sortable` then rejected
/// — which is why `taken_at` was NULL for every photo. The reader already
/// splits on the NUL terminator, so these bytes are the bare value.
/// Non-ASCII values (the numeric dimension tags) yield `None`.
fn exif_field_ascii(field: &exif::Field) -> Option<String> {
    match &field.value {
        exif::Value::Ascii(values) => values
            .first()
            .map(|bytes| String::from_utf8_lossy(bytes).into_owned()),
        _ => None,
    }
}

/// Read EXIF taken-at + pixel dimensions. Blocking I/O — call inside
/// `spawn_blocking`. Any failure (no EXIF, unsupported container) → defaults.
pub fn read_photo_meta(path: &std::path::Path) -> PhotoMeta {
    let Ok(file) = std::fs::File::open(path) else {
        return PhotoMeta::default();
    };
    let mut reader = std::io::BufReader::new(file);
    let Ok(exif) = exif::Reader::new().read_from_container(&mut reader) else {
        return PhotoMeta::default();
    };
    let field_str = |tag: exif::Tag| {
        exif.get_field(tag, exif::In::PRIMARY)
            .and_then(exif_field_ascii)
    };
    let field_uint = |tag: exif::Tag| {
        exif.get_field(tag, exif::In::PRIMARY)
            .and_then(|f| f.value.get_uint(0))
            .map(i64::from)
    };
    PhotoMeta {
        taken_at: field_str(exif::Tag::DateTimeOriginal)
            .or_else(|| field_str(exif::Tag::DateTime))
            .and_then(|s| exif_datetime_to_sortable(&s)),
        width: field_uint(exif::Tag::PixelXDimension),
        height: field_uint(exif::Tag::PixelYDimension),
    }
}

/// One photo scan pass: stat-skip unchanged files, EXIF-index new/changed
/// ones, prune vanished rows under healthy roots. Empty `roots` is a no-op.
pub async fn scan_photos_once(
    db: &Db,
    roots: &[std::path::PathBuf],
    images: &crate::artwork::Store,
) -> Result<PhotoScanReport, AppError> {
    let mut report = PhotoScanReport::default();
    if roots.is_empty() {
        return Ok(report);
    }

    let roots_owned = roots.to_vec();
    let walk = tokio::task::spawn_blocking(move || {
        walk_matching_roots(&roots_owned, is_image_file, "photo")
    })
    .await
    .map_err(|e| AppError::Internal(format!("photo walk task failed: {e}")))?;
    report.files_seen = walk.files.len();
    report.errors = walk.errors;

    for file in &walk.files {
        let existing: Option<(i64, i64, String)> =
            sqlx::query_as("SELECT id, size_bytes, mtime FROM photos WHERE path = ?")
                .bind(&file.path_str)
                .fetch_optional(&db.pool)
                .await?;
        if let Some((_, prev_size, prev_mtime)) = &existing
            && *prev_size == file.size_bytes
            && *prev_mtime == file.mtime
        {
            continue;
        }
        let path = file.path.clone();
        let meta = tokio::task::spawn_blocking(move || read_photo_meta(&path))
            .await
            .unwrap_or_default();
        sqlx::query(
            "INSERT INTO photos (path, size_bytes, mtime, width, height, taken_at, scanned_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT(path) DO UPDATE SET size_bytes = excluded.size_bytes, \
             mtime = excluded.mtime, width = excluded.width, height = excluded.height, \
             taken_at = excluded.taken_at, scanned_at = excluded.scanned_at",
        )
        .bind(&file.path_str)
        .bind(file.size_bytes)
        .bind(&file.mtime)
        .bind(meta.width)
        .bind(meta.height)
        .bind(&meta.taken_at)
        .bind(chrono::Utc::now().to_rfc3339())
        .execute(&db.pool)
        .await?;
        if let Some((id, ..)) = existing {
            // The file changed: its placeholder and variants are stale.
            crate::artwork::invalidate(db, images, &format!("photo/{id}")).await?;
            report.files_updated += 1;
        } else {
            report.files_added += 1;
        }
    }

    // Prune vanished photos under roots that walked cleanly.
    if !walk.prunable_roots.is_empty() {
        let rows: Vec<(i64, String)> = sqlx::query_as("SELECT id, path FROM photos")
            .fetch_all(&db.pool)
            .await?;
        let roots = walk.prunable_roots.clone();
        let missing: Vec<i64> =
            tokio::task::spawn_blocking(move || prune::missing(&roots, rows, |_, _| false))
                .await
                .map_err(|e| AppError::Internal(format!("photo prune task failed: {e}")))?;
        for id in missing {
            report.files_removed += sqlx::query("DELETE FROM photos WHERE id = ?")
                .bind(id)
                .execute(&db.pool)
                .await?
                .rows_affected() as usize;
            crate::artwork::invalidate(db, images, &format!("photo/{id}")).await?;
        }
    }

    Ok(report)
}

/// [`scan_photos_once`] isolated on its own task (mirrors the other scans).
pub async fn scan_photos_isolated(
    db: Db,
    roots: Vec<std::path::PathBuf>,
    images: std::sync::Arc<crate::artwork::Store>,
) -> Result<PhotoScanReport, AppError> {
    match tokio::spawn(async move { scan_photos_once(&db, &roots, &images).await }).await {
        Ok(result) => result,
        Err(e) => Err(AppError::Internal(format!("photo scan task panicked: {e}"))),
    }
}

// ── Audiobooks ──────────────────────────────────────────────────────────
//
// Audiobooks ride the music machinery: the same media_files upsert (probed by
// the same ffprobe call, which now also captures container chapters), plus a
// thin `audiobooks` catalog row per file. m4b is the canonical container but
// any audio extension under an AUDIOBOOK_LIBRARY_PATHS root counts.

pub fn is_audiobook_file(name: &str) -> bool {
    is_audio_file(name)
        || name
            .rsplit_once('.')
            .map(|(_, ext)| ext.eq_ignore_ascii_case("m4b"))
            .unwrap_or(false)
}

#[derive(Debug, Default, Clone, serde::Serialize)]
pub struct AudiobookScanReport {
    pub files_seen: usize,
    pub files_added: usize,
    pub files_updated: usize,
    pub files_removed: usize,
    pub errors: usize,
}

/// Author/title classification for an audiobook file. Tags first (author →
/// album_artist → artist), then the parent directory name, then fallbacks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudiobookMeta {
    pub author: String,
    pub title: String,
}

pub fn classify_audiobook(
    tags: &std::collections::BTreeMap<String, String>,
    stem: &str,
    parent_dir: Option<&str>,
) -> AudiobookMeta {
    let get = |k: &str| tags.get(k).map(|s| s.trim()).filter(|s| !s.is_empty());
    let author = get("author")
        .or_else(|| get("album_artist"))
        .or_else(|| get("albumartist"))
        .or_else(|| get("artist"))
        .map(str::to_string)
        .or_else(|| {
            parent_dir
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .unwrap_or_else(|| "Unknown Author".to_string());
    let title = get("album")
        .or_else(|| get("title"))
        .map(str::to_string)
        .unwrap_or_else(|| {
            let s = stem.trim();
            if s.is_empty() {
                "Unknown Audiobook".to_string()
            } else {
                s.to_string()
            }
        });
    AudiobookMeta { author, title }
}

/// One audiobook scan pass over `roots` (mirrors [`scan_music_once`]),
/// including the cover ([`resolve_art`]) and its removal on prune.
pub async fn scan_audiobooks_once(
    db: &Db,
    roots: &[std::path::PathBuf],
    art_dir: &Path,
    images: &crate::artwork::Store,
) -> Result<AudiobookScanReport, AppError> {
    scan_audiobooks_once_with_probe_bin(db, roots, art_dir, images, "ffprobe").await
}

async fn scan_audiobooks_once_with_probe_bin(
    db: &Db,
    roots: &[std::path::PathBuf],
    art_dir: &Path,
    images: &crate::artwork::Store,
    ffprobe_bin: &str,
) -> Result<AudiobookScanReport, AppError> {
    let mut report = AudiobookScanReport::default();
    if roots.is_empty() {
        return Ok(report);
    }

    let roots_owned = roots.to_vec();
    let walk = tokio::task::spawn_blocking(move || {
        walk_matching_roots(&roots_owned, is_audiobook_file, "audiobook")
    })
    .await
    .map_err(|e| AppError::Internal(format!("audiobook walk task failed: {e}")))?;
    report.files_seen = walk.files.len();
    report.errors = walk.errors;

    for file in &walk.files {
        let path_str = &file.path_str;
        match existing_stat(db, path_str).await {
            Ok(Some((prev_size, prev_mtime)))
                if prev_size == file.size_bytes && prev_mtime == file.mtime =>
            {
                continue;
            }
            Ok(existing) => {
                let is_update = existing.is_some();
                let probed = match probe::ffprobe_with_bin(ffprobe_bin, &file.path).await {
                    Ok(p) => p,
                    Err(e) => {
                        tracing::warn!("ffprobe failed for {path_str}: {e}");
                        report.errors += 1;
                        continue;
                    }
                };
                let parent_dir = file
                    .path
                    .parent()
                    .and_then(|p| p.file_name())
                    .and_then(|s| s.to_str());
                let meta = classify_audiobook(&probed.format_tags, &file.stem, parent_dir);
                let index = async {
                    let (file_id, _) =
                        upsert_media_file(db, path_str, file.size_bytes, &file.mtime, &probed)
                            .await?;
                    let chapters_json = serde_json::to_string(&probed.chapters)
                        .unwrap_or_else(|_| "[]".to_string());
                    let book_id: i64 = sqlx::query_scalar(
                        "INSERT INTO audiobooks (media_file_id, author, title, duration_secs, chapters_json) \
                         VALUES (?, ?, ?, ?, ?) \
                         ON CONFLICT(media_file_id) DO UPDATE SET author = excluded.author, \
                         title = excluded.title, duration_secs = excluded.duration_secs, \
                         chapters_json = excluded.chapters_json \
                         RETURNING id",
                    )
                    .bind(file_id)
                    .bind(&meta.author)
                    .bind(&meta.title)
                    .bind(probed.duration_secs)
                    .bind(&chapters_json)
                    .fetch_one(&db.pool)
                    .await?;
                    resolve_art(db, "audiobook", book_id, path_str, art_dir, images).await?;
                    Ok::<(), AppError>(())
                };
                match index.await {
                    Ok(()) => {
                        if is_update {
                            report.files_updated += 1;
                        } else {
                            report.files_added += 1;
                        }
                    }
                    Err(e) => {
                        tracing::warn!("audiobook index failed for {path_str}: {e}");
                        report.errors += 1;
                    }
                }
            }
            Err(e) => {
                tracing::warn!("audiobook lookup failed for {path_str}: {e}");
                report.errors += 1;
            }
        }
    }

    // Prune media_files rows backing audiobooks whose file vanished (cascades
    // the audiobooks row, then its art), restricted to healthy roots — same
    // guard as music.
    if !walk.prunable_roots.is_empty() {
        let rows: Vec<(i64, String, i64)> = sqlx::query_as(
            "SELECT mf.id, mf.path, a.id FROM media_files mf JOIN audiobooks a ON a.media_file_id = mf.id",
        )
        .fetch_all(&db.pool)
        .await?;
        let roots = walk.prunable_roots.clone();
        let missing: Vec<(i64, i64)> = tokio::task::spawn_blocking(move || {
            prune::missing(
                &roots,
                rows.into_iter()
                    .map(|(file_id, path, book_id)| ((file_id, book_id), path)),
                |_, _| false,
            )
        })
        .await
        .map_err(|e| AppError::Internal(format!("audiobook prune task failed: {e}")))?;
        for (file_id, book_id) in missing {
            let removed = sqlx::query("DELETE FROM media_files WHERE id = ?")
                .bind(file_id)
                .execute(&db.pool)
                .await?
                .rows_affected() as usize;
            if removed > 0 {
                remove_art(db, art_dir, images, "audiobook", book_id).await?;
            }
            report.files_removed += removed;
        }
    }

    Ok(report)
}

/// [`scan_audiobooks_once`] isolated on its own task.
pub async fn scan_audiobooks_isolated(
    db: Db,
    roots: Vec<std::path::PathBuf>,
    art_dir: std::path::PathBuf,
    images: std::sync::Arc<crate::artwork::Store>,
) -> Result<AudiobookScanReport, AppError> {
    match tokio::spawn(async move { scan_audiobooks_once(&db, &roots, &art_dir, &images).await })
        .await
    {
        Ok(result) => result,
        Err(e) => Err(AppError::Internal(format!(
            "audiobook scan task panicked: {e}"
        ))),
    }
}

// ── YouTube (ytdl-sub) ──────────────────────────────────────────────────

#[derive(Debug, Default, Clone, serde::Serialize)]
pub struct YoutubeScanReport {
    pub files_seen: usize,
    pub files_added: usize,
    pub files_updated: usize,
    pub files_removed: usize,
    pub errors: usize,
}

/// What the library shows for one video: yt-dlp's `.info.json` beside the
/// file first, then ytdl-sub's file name (`sYYYY.eMMDDNN - Title`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct YoutubeMeta {
    pub title: String,
    pub upload_date: Option<String>,
    pub description: Option<String>,
    pub duration_secs: Option<i64>,
}

pub fn classify_youtube(info: Option<&serde_json::Value>, stem: &str) -> YoutubeMeta {
    let text = |k: &str| {
        info.and_then(|v| v.get(k))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let (code, name_title) = match stem.split_once(" - ") {
        Some((c, t)) => (c.trim(), t.trim()),
        None => ("", stem.trim()),
    };
    let upload_date = text("upload_date")
        .filter(|d| d.len() == 8 && d.bytes().all(|b| b.is_ascii_digit()))
        .map(|d| format!("{}-{}-{}", &d[0..4], &d[4..6], &d[6..8]))
        .or_else(|| ytdl_sub_date(code));
    let duration_secs = info
        .and_then(|v| v.get("duration"))
        .and_then(|v| v.as_f64())
        .filter(|d| d.is_finite() && *d >= 0.0)
        .map(|d| d.round() as i64);
    let title = text("title").unwrap_or_else(|| {
        if name_title.is_empty() {
            stem.trim().to_string()
        } else {
            name_title.to_string()
        }
    });
    YoutubeMeta {
        title,
        upload_date,
        description: text("description"),
        duration_secs,
    }
}

/// `s2018.e022201` → `2018-02-22`: ytdl-sub's season is the year and its
/// episode is MMDD plus a per-day index.
fn ytdl_sub_date(code: &str) -> Option<String> {
    let rest = code.strip_prefix(['s', 'S'])?;
    let (year, ep) = rest.split_once('.')?;
    let ep = ep.strip_prefix(['e', 'E'])?;
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if year.len() != 4 || ep.len() < 4 || !digits(year) || !digits(ep) {
        return None;
    }
    let (mm, dd) = (&ep[0..2], &ep[2..4]);
    let (m, d): (u32, u32) = (mm.parse().ok()?, dd.parse().ok()?);
    ((1..=12).contains(&m) && (1..=31).contains(&d)).then(|| format!("{year}-{mm}-{dd}"))
}

/// The channel a video belongs to: the first folder under its root. A file
/// sitting directly in a root has no channel and is skipped.
pub(crate) fn youtube_channel(
    roots: &[std::path::PathBuf],
    path: &std::path::Path,
) -> Option<(String, std::path::PathBuf)> {
    let root = roots.iter().find(|r| path.starts_with(r))?;
    let mut parts = path.strip_prefix(root).ok()?.components();
    let channel = parts.next()?.as_os_str().to_str()?.to_string();
    parts.next()?; // the file itself (or a season folder) must follow
    Some((channel.clone(), root.join(channel)))
}

/// One YouTube scan pass over `roots` (mirrors [`scan_audiobooks_once`]).
pub async fn scan_youtube_once(
    db: &Db,
    roots: &[std::path::PathBuf],
) -> Result<YoutubeScanReport, AppError> {
    scan_youtube_once_with_probe_bin(db, roots, "ffprobe").await
}

async fn scan_youtube_once_with_probe_bin(
    db: &Db,
    roots: &[std::path::PathBuf],
    ffprobe_bin: &str,
) -> Result<YoutubeScanReport, AppError> {
    let mut report = YoutubeScanReport::default();
    if roots.is_empty() {
        return Ok(report);
    }

    let roots_owned = roots.to_vec();
    let walk = tokio::task::spawn_blocking(move || {
        walk_matching_roots(&roots_owned, is_video_file, "youtube")
    })
    .await
    .map_err(|e| AppError::Internal(format!("youtube walk task failed: {e}")))?;
    report.files_seen = walk.files.len();
    report.errors = walk.errors;

    for file in &walk.files {
        let path_str = &file.path_str;
        let Some((channel, channel_dir)) = youtube_channel(roots, &file.path) else {
            continue;
        };
        match existing_stat(db, path_str).await {
            Ok(Some((prev_size, prev_mtime)))
                if prev_size == file.size_bytes && prev_mtime == file.mtime =>
            {
                continue;
            }
            Ok(existing) => {
                let is_update = existing.is_some();
                let probed = match probe::ffprobe_with_bin(ffprobe_bin, &file.path).await {
                    Ok(p) => p,
                    Err(e) => {
                        tracing::warn!("ffprobe failed for {path_str}: {e}");
                        report.errors += 1;
                        continue;
                    }
                };
                let sidecar =
                    |suffix: &str| file.path.with_file_name(format!("{}{suffix}", file.stem));
                let info: Option<serde_json::Value> = tokio::fs::read(sidecar(".info.json"))
                    .await
                    .ok()
                    .and_then(|b| serde_json::from_slice(&b).ok());
                let meta = classify_youtube(info.as_ref(), &file.stem);
                let mut thumb_path = None;
                for suffix in ["-thumb.jpg", ".jpg", "-thumb.webp", ".webp"] {
                    let candidate = sidecar(suffix);
                    if tokio::fs::try_exists(&candidate).await.unwrap_or(false) {
                        thumb_path = candidate.to_str().map(str::to_string);
                        break;
                    }
                }
                let index = async {
                    let (file_id, _) =
                        upsert_media_file(db, path_str, file.size_bytes, &file.mtime, &probed)
                            .await?;
                    sqlx::query(
                        "INSERT INTO youtube_videos (media_file_id, channel, channel_dir, title, \
                         upload_date, description, duration_secs, thumb_path) \
                         VALUES (?, ?, ?, ?, ?, ?, ?, ?) \
                         ON CONFLICT(media_file_id) DO UPDATE SET channel = excluded.channel, \
                         channel_dir = excluded.channel_dir, title = excluded.title, \
                         upload_date = excluded.upload_date, description = excluded.description, \
                         duration_secs = excluded.duration_secs, thumb_path = excluded.thumb_path",
                    )
                    .bind(file_id)
                    .bind(&channel)
                    .bind(channel_dir.to_str())
                    .bind(&meta.title)
                    .bind(&meta.upload_date)
                    .bind(&meta.description)
                    .bind(meta.duration_secs.or(probed.duration_secs))
                    .bind(&thumb_path)
                    .execute(&db.pool)
                    .await?;
                    Ok::<(), AppError>(())
                };
                match index.await {
                    Ok(()) => {
                        if is_update {
                            report.files_updated += 1;
                        } else {
                            report.files_added += 1;
                        }
                    }
                    Err(e) => {
                        tracing::warn!("youtube index failed for {path_str}: {e}");
                        report.errors += 1;
                    }
                }
            }
            Err(e) => {
                tracing::warn!("youtube lookup failed for {path_str}: {e}");
                report.errors += 1;
            }
        }
    }

    // Prune vanished videos (cascades youtube_videos), healthy roots only —
    // the same guard as audiobooks.
    if !walk.prunable_roots.is_empty() {
        let rows: Vec<(i64, String)> = sqlx::query_as(
            "SELECT mf.id, mf.path FROM media_files mf JOIN youtube_videos y ON y.media_file_id = mf.id",
        )
        .fetch_all(&db.pool)
        .await?;
        let roots = walk.prunable_roots.clone();
        let missing: Vec<i64> =
            tokio::task::spawn_blocking(move || prune::missing(&roots, rows, |_, _| false))
                .await
                .map_err(|e| AppError::Internal(format!("youtube prune task failed: {e}")))?;
        for id in missing {
            report.files_removed += sqlx::query("DELETE FROM media_files WHERE id = ?")
                .bind(id)
                .execute(&db.pool)
                .await?
                .rows_affected() as usize;
        }
    }

    Ok(report)
}

/// [`scan_youtube_once`] isolated on its own task.
pub async fn scan_youtube_isolated(
    db: Db,
    roots: Vec<std::path::PathBuf>,
) -> Result<YoutubeScanReport, AppError> {
    match tokio::spawn(async move { scan_youtube_once(&db, &roots).await }).await {
        Ok(result) => result,
        Err(e) => Err(AppError::Internal(format!(
            "youtube scan task panicked: {e}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{AudioTrack, SubtitleTrack};

    /// A TMDB client with no key never matches — exercises the
    /// best-effort/no-enrichment path without network access.
    fn no_tmdb() -> TmdbClient {
        TmdbClient::new(None)
    }

    fn sample_probe() -> FileProbe {
        FileProbe {
            container: Some("matroska".into()),
            duration_secs: Some(7200),
            video_codec: Some("hevc".into()),
            video_height: Some(1080),
            video_profile: Some("Main 10".into()),
            video_codec_tag: None,
            hdr_format: Some("hdr10".into()),
            audio_tracks: vec![AudioTrack {
                index: 1,
                codec: Some("eac3".into()),
                channels: Some(6),
                language: Some("eng".into()),
                title: None,
            }],
            subtitle_tracks: vec![SubtitleTrack {
                index: 2,
                codec: Some("subrip".into()),
                language: Some("eng".into()),
                title: None,
                forced: false,
            }],
            format_tags: Default::default(),
            chapters: Vec::new(),
        }
    }

    async fn count(db: &Db, table: &str) -> i64 {
        // Test-only helper; `table` is a hardcoded test literal. sqlx 0.9
        // requires an explicit safety assertion for non-'static SQL.
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {table}")))
            .fetch_one(&db.pool)
            .await
            .unwrap()
    }

    /// Insert a minimal `media_files` row and return its id. `episodes.file_id`
    /// is a foreign key into `media_files`, so episode upserts need a real id.
    async fn seed_media_file(db: &Db, path: &str) -> i64 {
        seed_media_file_h(db, path, 1080).await
    }

    /// Like [`seed_media_file`] but with an explicit `video_height`, for the
    /// dual-version quality-preference tests.
    async fn seed_media_file_h(db: &Db, path: &str, height: i64) -> i64 {
        sqlx::query(
            "INSERT INTO media_files \
             (path, size_bytes, mtime, container, duration_secs, video_codec, \
              video_height, video_profile, hdr_format, audio_tracks_json, \
              subtitle_tracks_json, scanned_at) \
             VALUES (?, 1, 't', 'mkv', 1, 'h264', ?, NULL, NULL, '[]', '[]', 't')",
        )
        .bind(path)
        .bind(height)
        .execute(&db.pool)
        .await
        .unwrap();
        sqlx::query_scalar("SELECT id FROM media_files WHERE path = ?")
            .bind(path)
            .fetch_one(&db.pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn movie_indexes_media_file_and_movie_row() {
        let db = Db::connect_memory().await.unwrap();
        let parsed = ParsedName::Movie {
            title: "Blade Runner".into(),
            year: Some(1982),
        };
        index_file(
            &db,
            "/lib/Blade Runner (1982).mkv",
            1234,
            "2024-01-01T00:00:00+00:00",
            &sample_probe(),
            &parsed,
            &no_tmdb(),
        )
        .await
        .unwrap();

        assert_eq!(count(&db, "media_files").await, 1);
        assert_eq!(count(&db, "movies").await, 1);
        assert_eq!(count(&db, "shows").await, 0);
        assert_eq!(count(&db, "episodes").await, 0);

        let (title, year): (String, Option<i64>) =
            sqlx::query_as("SELECT title, year FROM movies LIMIT 1")
                .fetch_one(&db.pool)
                .await
                .unwrap();
        assert_eq!(title, "Blade Runner");
        assert_eq!(year, Some(1982));

        // Probe fields persisted, tracks round-trip through JSON.
        let (container, codec, audio_json): (Option<String>, Option<String>, String) =
            sqlx::query_as(
                "SELECT container, video_codec, audio_tracks_json FROM media_files LIMIT 1",
            )
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(container.as_deref(), Some("matroska"));
        assert_eq!(codec.as_deref(), Some("hevc"));
        let audio: Vec<AudioTrack> = serde_json::from_str(&audio_json).unwrap();
        assert_eq!(audio.len(), 1);
        assert_eq!(audio[0].language.as_deref(), Some("eng"));
    }

    #[tokio::test]
    async fn episode_indexes_media_file_show_and_episode() {
        let db = Db::connect_memory().await.unwrap();
        let parsed = ParsedName::Episode {
            show: "The Wire".into(),
            season: 2,
            episode: 5,
        };
        index_file(
            &db,
            "/lib/The Wire - S02E05.mkv",
            42,
            "2024-02-02T00:00:00+00:00",
            &sample_probe(),
            &parsed,
            &no_tmdb(),
        )
        .await
        .unwrap();

        assert_eq!(count(&db, "media_files").await, 1);
        assert_eq!(count(&db, "shows").await, 1);
        assert_eq!(count(&db, "episodes").await, 1);
        assert_eq!(count(&db, "movies").await, 0);

        let (season, episode): (i64, i64) =
            sqlx::query_as("SELECT season, episode FROM episodes LIMIT 1")
                .fetch_one(&db.pool)
                .await
                .unwrap();
        assert_eq!((season, episode), (2, 5));
    }

    #[tokio::test]
    async fn reindexing_same_path_is_idempotent() {
        let db = Db::connect_memory().await.unwrap();
        let parsed = ParsedName::Movie {
            title: "Heat".into(),
            year: Some(1995),
        };
        let path = "/lib/Heat (1995).mkv";
        for _ in 0..3 {
            index_file(
                &db,
                path,
                999,
                "2024-03-03T00:00:00+00:00",
                &sample_probe(),
                &parsed,
                &no_tmdb(),
            )
            .await
            .unwrap();
        }
        assert_eq!(count(&db, "media_files").await, 1);
        assert_eq!(count(&db, "movies").await, 1);
    }

    #[tokio::test]
    async fn rescan_of_changed_file_preserves_ids_and_watch_state() {
        // Regression: index_file used INSERT OR REPLACE, which DELETEs the
        // conflicting media_files row, cascades movies/episodes (file_id ON
        // DELETE CASCADE), reissues new autoincrement ids, and orphans every
        // media_watch_state row keyed on the old ids. A size/mtime change on
        // rescan must keep the same file AND movie ids so watch state resolves.
        let db = Db::connect_memory().await.unwrap();
        let parsed = ParsedName::Movie {
            title: "Heat".into(),
            year: Some(1995),
        };
        let path = "/lib/Heat (1995).mkv";
        index_file(&db, path, 100, "t1", &sample_probe(), &parsed, &no_tmdb())
            .await
            .unwrap();
        let (file_id, movie_id): (i64, i64) =
            sqlx::query_as("SELECT file_id, id FROM movies LIMIT 1")
                .fetch_one(&db.pool)
                .await
                .unwrap();

        // Record progress against the movie, as POST /watch does.
        sqlx::query(
            "INSERT INTO media_watch_state \
             (sub, media_kind, media_id, position_secs, watched_at, completed) \
             VALUES ('plex:1', 'movie', ?, 1200, 't1', 0)",
        )
        .bind(movie_id)
        .execute(&db.pool)
        .await
        .unwrap();

        // The file changed on disk (new size + mtime) and is reindexed.
        index_file(&db, path, 200, "t2", &sample_probe(), &parsed, &no_tmdb())
            .await
            .unwrap();

        let (new_file_id, new_movie_id, size): (i64, i64, i64) = sqlx::query_as(
            "SELECT m.file_id, m.id, f.size_bytes FROM movies m \
             JOIN media_files f ON f.id = m.file_id LIMIT 1",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(new_file_id, file_id, "media_files id must be stable");
        assert_eq!(new_movie_id, movie_id, "movie id must be stable");
        assert_eq!(size, 200, "the changed stat must still be persisted");

        // The watch row still resolves to the (same) movie.
        let resumable: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM media_watch_state w \
             JOIN movies m ON m.id = w.media_id WHERE w.media_kind = 'movie'",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(resumable, 1, "watch state must survive a rescan");
    }

    #[tokio::test]
    async fn two_episodes_share_one_show_row() {
        let db = Db::connect_memory().await.unwrap();
        let ep1 = ParsedName::Episode {
            show: "Fargo".into(),
            season: 1,
            episode: 1,
        };
        let ep2 = ParsedName::Episode {
            show: "Fargo".into(),
            season: 1,
            episode: 2,
        };
        index_file(
            &db,
            "/lib/Fargo S01E01.mkv",
            1,
            "t1",
            &sample_probe(),
            &ep1,
            &no_tmdb(),
        )
        .await
        .unwrap();
        index_file(
            &db,
            "/lib/Fargo S01E02.mkv",
            2,
            "t2",
            &sample_probe(),
            &ep2,
            &no_tmdb(),
        )
        .await
        .unwrap();

        assert_eq!(count(&db, "shows").await, 1);
        assert_eq!(count(&db, "episodes").await, 2);
        assert_eq!(count(&db, "media_files").await, 2);
    }

    #[tokio::test]
    async fn show_year_variants_collapse_to_one_row() {
        let db = Db::connect_memory().await.unwrap();
        let ep1 = ParsedName::Episode {
            show: "Adventure Time".into(),
            season: 1,
            episode: 1,
        };
        let ep2 = ParsedName::Episode {
            show: "Adventure Time 2008".into(),
            season: 2,
            episode: 3,
        };
        index_file(
            &db,
            "/lib/at_a.mkv",
            1,
            "t1",
            &sample_probe(),
            &ep1,
            &no_tmdb(),
        )
        .await
        .unwrap();
        index_file(
            &db,
            "/lib/at_b.mkv",
            2,
            "t2",
            &sample_probe(),
            &ep2,
            &no_tmdb(),
        )
        .await
        .unwrap();

        // Both variants normalize to one show; both episodes repointed to it.
        assert_eq!(count(&db, "shows").await, 1);
        assert_eq!(count(&db, "episodes").await, 2);
        let norm: String = sqlx::query_scalar("SELECT norm_title FROM shows LIMIT 1")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(norm, "adventure time");
    }

    #[tokio::test]
    async fn failing_tmdb_leaves_metadata_null_without_erroring() {
        let db = Db::connect_memory().await.unwrap();
        let parsed = ParsedName::Movie {
            title: "Heat".into(),
            year: Some(1995),
        };
        // No key → no match; the row still inserts with NULL tmdb_id.
        let enriched = index_file(
            &db,
            "/lib/Heat (1995).mkv",
            1,
            "t1",
            &sample_probe(),
            &parsed,
            &no_tmdb(),
        )
        .await
        .unwrap();
        assert!(!enriched);
        let tmdb_id: Option<i64> = sqlx::query_scalar("SELECT tmdb_id FROM movies LIMIT 1")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(tmdb_id, None);
    }

    #[tokio::test]
    async fn two_files_same_tmdb_id_collapse_to_one_movie() {
        // A library with two files for one film (e.g. a 1080p and a 4K rip)
        // resolves both to the same TMDB id. They must collapse onto a single
        // movies row rather than collide on the UNIQUE tmdb_id constraint.
        let db = Db::connect_memory().await.unwrap();

        async fn seed_file(db: &Db, path: &str) -> i64 {
            sqlx::query(
                "INSERT INTO media_files \
                 (path, size_bytes, mtime, container, duration_secs, video_codec, \
                  video_height, video_profile, hdr_format, audio_tracks_json, \
                  subtitle_tracks_json, scanned_at) \
                 VALUES (?, 1, 't', 'mkv', 1, 'h264', 1080, NULL, NULL, '[]', '[]', 't')",
            )
            .bind(path)
            .execute(&db.pool)
            .await
            .unwrap();
            sqlx::query_scalar("SELECT id FROM media_files WHERE path = ?")
                .bind(path)
                .fetch_one(&db.pool)
                .await
                .unwrap()
        }

        let m = TmdbMatch {
            tmdb_id: 812,
            title: "Aladdin".into(),
            year: Some(2019),
            imdb_id: Some("tt6139732".into()),
            tvdb_id: None,
            overview: Some("A kindhearted street urchin...".into()),
            poster_path: Some("/poster.jpg".into()),
            content_rating: Some("PG".into()),
        };

        let f1 = seed_file(&db, "/media/Movies/Aladdin (2019)/Aladdin.1080p.mkv").await;
        let f2 = seed_file(&db, "/media/Movies/Aladdin (2019)/Aladdin.2160p.4K.mkv").await;

        // Both files enrich to the same tmdb_id; the second must not error.
        upsert_movie(&db, "Aladdin", Some(2019), f1, "t", Some(&m))
            .await
            .unwrap();
        upsert_movie(&db, "Aladdin", Some(2019), f2, "t", Some(&m))
            .await
            .unwrap();

        // One logical movie, not two; no UNIQUE collision.
        assert_eq!(count(&db, "movies").await, 1);
        let (tmdb_id, title): (Option<i64>, String) =
            sqlx::query_as("SELECT tmdb_id, title FROM movies LIMIT 1")
                .fetch_one(&db.pool)
                .await
                .unwrap();
        assert_eq!(tmdb_id, Some(812));
        assert_eq!(title, "Aladdin");
        // The US certification from the TMDB match must be persisted so the
        // parental gate has a rating to filter the downloaded library on.
        let content_rating: Option<String> =
            sqlx::query_scalar("SELECT content_rating FROM movies LIMIT 1")
                .fetch_one(&db.pool)
                .await
                .unwrap();
        assert_eq!(content_rating.as_deref(), Some("PG"));
    }

    #[tokio::test]
    async fn shows_root_unparseable_basename_yields_no_movie_row() {
        // Invariant: no media file under a Shows root ever creates a movies row.
        use crate::filename::{RootKind, classify};
        use std::path::Path;
        let db = Db::connect_memory().await.unwrap();
        let path = Path::new("/media/tv_shows/Foo/random clip.mkv");
        let parsed = classify(RootKind::Shows, path, "random clip.mkv");
        assert!(!matches!(parsed, ParsedName::Movie { .. }));
        index_file(
            &db,
            "/media/tv_shows/Foo/random clip.mkv",
            1,
            "t1",
            &sample_probe(),
            &parsed,
            &no_tmdb(),
        )
        .await
        .unwrap();
        assert_eq!(count(&db, "movies").await, 0);
    }

    #[tokio::test]
    async fn upsert_episode_binds_title_and_air_date() {
        // M8: episode title/air_date must be written when TMDB episode metadata
        // is available, not left perpetually NULL.
        let db = Db::connect_memory().await.unwrap();
        let show_id = upsert_show(&db, "Breaking Bad", "t", None).await.unwrap();
        let file_id = seed_media_file(&db, "/lib/Breaking Bad - S01E01.mkv").await;
        let ep = TmdbEpisode {
            title: Some("Pilot".into()),
            air_date: Some("2008-01-20".into()),
        };
        upsert_episode(&db, show_id, 1, 1, file_id, Some(&ep))
            .await
            .unwrap();

        let (title, air_date): (Option<String>, Option<String>) =
            sqlx::query_as("SELECT title, air_date FROM episodes LIMIT 1")
                .fetch_one(&db.pool)
                .await
                .unwrap();
        assert_eq!(title.as_deref(), Some("Pilot"));
        assert_eq!(air_date.as_deref(), Some("2008-01-20"));
    }

    #[tokio::test]
    async fn upsert_episode_backfills_metadata_on_reindex() {
        // A first pass with no episode metadata leaves title/air_date NULL; a
        // later enriched pass must backfill them without clobbering on missing.
        let db = Db::connect_memory().await.unwrap();
        let show_id = upsert_show(&db, "Severance", "t", None).await.unwrap();
        let file_id = seed_media_file(&db, "/lib/Severance - S01E01.mkv").await;

        upsert_episode(&db, show_id, 1, 1, file_id, None)
            .await
            .unwrap();
        let title: Option<String> = sqlx::query_scalar("SELECT title FROM episodes LIMIT 1")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(title, None);

        let ep = TmdbEpisode {
            title: Some("Good News About Hell".into()),
            air_date: None,
        };
        upsert_episode(&db, show_id, 1, 1, file_id, Some(&ep))
            .await
            .unwrap();
        // Still exactly one row (UNIQUE upsert), now with a title backfilled.
        assert_eq!(count(&db, "episodes").await, 1);
        let title: Option<String> = sqlx::query_scalar("SELECT title FROM episodes LIMIT 1")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(title.as_deref(), Some("Good News About Hell"));
    }

    // ── TMDB episode negative-result cache (S0 item 4) ────────────────────
    //
    // A permanently-unresolvable episode (file S/E doesn't line up with TMDB's
    // numbering — absolute-numbered anime, alternate-cut sitcoms) 404s forever.
    // The historical short-circuit was ONLY `title IS NOT NULL`, so every
    // ~hourly scan re-probed it, burning tens of thousands of TMDB calls. These
    // tests lock the broadened negative-cache short-circuit.

    #[test]
    fn should_attempt_episode_lookup_negative_cache_rules() {
        let now = Utc::now();
        let recent = (now - chrono::Duration::days(1)).to_rfc3339();
        let stale = (now - chrono::Duration::days(EPISODE_LOOKUP_COOLDOWN_DAYS + 1)).to_rfc3339();

        // Already titled: never re-probe (the pre-existing guard).
        assert!(!should_attempt_episode_lookup(true, 0, None, now));
        // Never attempted, still NULL: due.
        assert!(should_attempt_episode_lookup(false, 0, None, now));
        // Failed recently: suppressed for the whole cooldown — this is the
        // storm the fix stops (no re-probe on the very next scan).
        assert!(!should_attempt_episode_lookup(false, 1, Some(&recent), now));
        // Failed long ago: the cooldown elapsed → due again (a renumber can
        // still recover on a monthly cadence).
        assert!(should_attempt_episode_lookup(false, 1, Some(&stale), now));
        // Past the attempt cap: permanently skipped even after the cooldown.
        assert!(!should_attempt_episode_lookup(
            false,
            EPISODE_LOOKUP_MAX_ATTEMPTS,
            Some(&stale),
            now
        ));
        // A corrupt timestamp must not wedge the episode as un-retryable.
        assert!(should_attempt_episode_lookup(
            false,
            1,
            Some("not-a-date"),
            now
        ));
    }

    #[tokio::test]
    async fn episode_lookup_due_reads_negative_cache_state() {
        let db = Db::connect_memory().await.unwrap();
        let show_id = upsert_show(&db, "Bleach", "t", None).await.unwrap();
        let file_id = seed_media_file(&db, "/lib/Bleach - S01E020.mkv").await;

        // No row yet → a first-index lookup is due.
        assert!(
            episode_lookup_due(&db, show_id, 1, 20, Utc::now())
                .await
                .unwrap()
        );

        // Insert the episode with a NULL title (an unresolved mis-numbered ep).
        upsert_episode(&db, show_id, 1, 20, file_id, None)
            .await
            .unwrap();
        // NULL title, no failure recorded → still due.
        assert!(
            episode_lookup_due(&db, show_id, 1, 20, Utc::now())
                .await
                .unwrap()
        );

        // Record a failure → now inside the cooldown → NOT due (the second
        // consecutive scan no longer re-probes it — the gate's core behavior).
        record_episode_lookup_failure(&db, show_id, 1, 20)
            .await
            .unwrap();
        assert!(
            !episode_lookup_due(&db, show_id, 1, 20, Utc::now())
                .await
                .unwrap()
        );

        // ...but due again once the cooldown has elapsed (simulate a future now).
        let later = Utc::now() + chrono::Duration::days(EPISODE_LOOKUP_COOLDOWN_DAYS + 1);
        assert!(
            episode_lookup_due(&db, show_id, 1, 20, later)
                .await
                .unwrap()
        );

        // A resolved title short-circuits regardless of the cache columns.
        let ep = TmdbEpisode {
            title: Some("The Death Trilogy Overture".into()),
            air_date: None,
        };
        upsert_episode(&db, show_id, 1, 20, file_id, Some(&ep))
            .await
            .unwrap();
        assert!(
            !episode_lookup_due(&db, show_id, 1, 20, Utc::now())
                .await
                .unwrap()
        );
        assert!(
            !episode_lookup_due(&db, show_id, 1, 20, later)
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn record_episode_lookup_failure_bumps_attempts_and_stamps_time() {
        let db = Db::connect_memory().await.unwrap();
        let show_id = upsert_show(&db, "One Piece", "t", None).await.unwrap();
        let file_id = seed_media_file(&db, "/lib/One Piece - S01E500.mkv").await;
        upsert_episode(&db, show_id, 1, 500, file_id, None)
            .await
            .unwrap();

        // Fresh row: attempts default 0, no failure stamp.
        let (attempts, failed_at): (i64, Option<String>) = sqlx::query_as(
            "SELECT tmdb_lookup_attempts, tmdb_lookup_failed_at FROM episodes LIMIT 1",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(attempts, 0);
        assert_eq!(failed_at, None);

        record_episode_lookup_failure(&db, show_id, 1, 500)
            .await
            .unwrap();
        record_episode_lookup_failure(&db, show_id, 1, 500)
            .await
            .unwrap();
        let (attempts, failed_at): (i64, Option<String>) = sqlx::query_as(
            "SELECT tmdb_lookup_attempts, tmdb_lookup_failed_at FROM episodes LIMIT 1",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(attempts, 2, "each failure bumps the attempt count");
        assert!(failed_at.is_some(), "the failure time is stamped");
    }

    #[tokio::test]
    async fn upsert_show_binds_tvdb_id() {
        // M8: shows.tvdb_id must be written when the TMDB external_ids response
        // carries one, instead of being discarded.
        let db = Db::connect_memory().await.unwrap();
        let m = TmdbMatch {
            tmdb_id: 1396,
            title: "Breaking Bad".into(),
            year: Some(2008),
            imdb_id: Some("tt0903747".into()),
            tvdb_id: Some(81189),
            overview: Some("A chemistry teacher...".into()),
            poster_path: Some("/bb.jpg".into()),
            content_rating: Some("TV-MA".into()),
        };
        upsert_show(&db, "Breaking Bad", "t", Some(&m))
            .await
            .unwrap();

        let (tvdb_id, content_rating): (Option<i64>, Option<String>) =
            sqlx::query_as("SELECT tvdb_id, content_rating FROM shows LIMIT 1")
                .fetch_one(&db.pool)
                .await
                .unwrap();
        assert_eq!(tvdb_id, Some(81189));
        assert_eq!(content_rating.as_deref(), Some("TV-MA"));
    }

    #[tokio::test]
    async fn two_shows_same_tmdb_id_collapse_to_one_row() {
        // Two filename variants that normalize differently ("Adventure Time" vs
        // "Adventure Time With Finn And Jake") but resolve to the SAME TMDB id
        // must collapse onto one shows row, not collide on the UNIQUE tmdb_id
        // (which previously surfaced as a scan error and dropped the show).
        let db = Db::connect_memory().await.unwrap();
        let m = TmdbMatch {
            tmdb_id: 15260,
            title: "Adventure Time".into(),
            year: Some(2010),
            imdb_id: Some("tt1305826".into()),
            tvdb_id: Some(152831),
            overview: Some("Finn and Jake...".into()),
            poster_path: Some("/at.jpg".into()),
            content_rating: None,
        };

        let id1 = upsert_show(&db, "Adventure Time", "t", Some(&m))
            .await
            .unwrap();
        // Different norm_title, same TMDB id — must reuse the first row.
        let id2 = upsert_show(&db, "Adventure Time With Finn And Jake", "t", Some(&m))
            .await
            .unwrap();

        assert_eq!(id1, id2, "same tmdb_id must collapse to one show id");
        assert_eq!(count(&db, "shows").await, 1);
    }

    // 2026-10-16 review item 26: a second same-name series matched to another
    // TMDB id merged into the first and overwrote its tmdb_id.
    #[tokio::test]
    async fn same_name_series_with_different_tmdb_ids_stay_apart() {
        let db = Db::connect_memory().await.unwrap();
        let classic = TmdbMatch {
            tmdb_id: 121,
            title: "Doctor Who".into(),
            year: Some(1963),
            imdb_id: None,
            tvdb_id: None,
            overview: None,
            poster_path: None,
            content_rating: None,
        };
        let revival = TmdbMatch {
            tmdb_id: 57243,
            year: Some(2005),
            ..classic.clone()
        };
        let id1 = upsert_show(&db, "Doctor Who 1963", "t", Some(&classic))
            .await
            .unwrap();
        let id2 = upsert_show(&db, "Doctor Who 2005", "t", Some(&revival))
            .await
            .unwrap();
        assert_ne!(id1, id2);
        let tmdb: i64 = sqlx::query_scalar("SELECT tmdb_id FROM shows WHERE id = ?")
            .bind(id1)
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(tmdb, 121);
        assert_eq!(
            upsert_show(&db, "Doctor Who 2005", "t", Some(&revival))
                .await
                .unwrap(),
            id2
        );
    }

    #[tokio::test]
    async fn episodes_for_aliased_show_share_one_row_no_errors() {
        // End-to-end of the alias collapse via index_file with a fake match is
        // not possible without network, so exercise the upsert path directly:
        // two episodes whose show resolves to the same tmdb_id land under one
        // show with no UNIQUE collision.
        let db = Db::connect_memory().await.unwrap();
        let m = TmdbMatch {
            tmdb_id: 15260,
            title: "Adventure Time".into(),
            year: Some(2010),
            imdb_id: None,
            tvdb_id: None,
            overview: None,
            poster_path: None,
            content_rating: None,
        };
        let s1 = upsert_show(&db, "Adventure Time", "t", Some(&m))
            .await
            .unwrap();
        let s2 = upsert_show(&db, "Adventure Time With Finn And Jake", "t", Some(&m))
            .await
            .unwrap();
        assert_eq!(s1, s2);
        let f1 = seed_media_file(&db, "/lib/at_s01e01.mkv").await;
        let f2 = seed_media_file(&db, "/lib/at_s01e02.mkv").await;
        upsert_episode(&db, s1, 1, 1, f1, None).await.unwrap();
        upsert_episode(&db, s2, 1, 2, f2, None).await.unwrap();
        assert_eq!(count(&db, "shows").await, 1);
        assert_eq!(count(&db, "episodes").await, 2);
    }

    #[tokio::test]
    async fn upsert_episode_keeps_higher_resolution_file() {
        // Dual-version: a 1080p and a 2160p rip back the same episode. The
        // higher-resolution file must win deterministically regardless of which
        // arrives second, instead of plain last-wins.
        let db = Db::connect_memory().await.unwrap();
        let show_id = upsert_show(&db, "Dune", "t", None).await.unwrap();
        let hd = seed_media_file_h(&db, "/lib/Dune S01E01 1080p.mkv", 1080).await;
        let uhd = seed_media_file_h(&db, "/lib/Dune S01E01 2160p.mkv", 2160).await;

        // 1080p first, then 2160p arrives → 2160p wins.
        upsert_episode(&db, show_id, 1, 1, hd, None).await.unwrap();
        upsert_episode(&db, show_id, 1, 1, uhd, None).await.unwrap();
        let fid: i64 = sqlx::query_scalar("SELECT file_id FROM episodes LIMIT 1")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(fid, uhd, "higher-res file should back the episode");

        // 1080p arrives again afterward → must NOT downgrade.
        upsert_episode(&db, show_id, 1, 1, hd, None).await.unwrap();
        let fid: i64 = sqlx::query_scalar("SELECT file_id FROM episodes LIMIT 1")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(fid, uhd, "a lower-res rescan must not downgrade the file");
        assert_eq!(count(&db, "episodes").await, 1);
    }

    #[tokio::test]
    async fn backfill_metadata_no_key_is_noop_without_error() {
        // The backfill path for an unchanged file with no TMDB key must be a
        // safe no-op: it never errors and reports nothing backfilled.
        let db = Db::connect_memory().await.unwrap();
        // Seed an unenriched movie (mirrors a pre-enrichment indexed row).
        let file_id = seed_media_file(&db, "/lib/Heat (1995).mkv").await;
        upsert_movie(&db, "Heat", Some(1995), file_id, "t", None)
            .await
            .unwrap();
        let parsed = ParsedName::Movie {
            title: "Heat".into(),
            year: Some(1995),
        };
        let did = backfill_metadata(&db, "/lib/Heat (1995).mkv", &parsed, &no_tmdb())
            .await
            .unwrap();
        assert!(!did, "no key → nothing backfilled");
        // Row untouched.
        assert_eq!(count(&db, "movies").await, 1);
    }

    /// Seed a matched-but-unrated movie (a pre-0010 row) backed by `file_id`,
    /// the fixture the rating-backfill negcache tests share.
    async fn seed_matched_unrated_movie(db: &Db, path: &str, tmdb_id: i64) -> i64 {
        let file_id = seed_media_file(db, path).await;
        let matched = TmdbMatch {
            tmdb_id,
            title: "Heat".into(),
            year: Some(1995),
            overview: None,
            poster_path: None,
            imdb_id: None,
            tvdb_id: None,
            content_rating: None,
        };
        upsert_movie(db, "Heat", Some(1995), file_id, "t", Some(&matched))
            .await
            .unwrap();
        file_id
    }

    #[tokio::test]
    async fn backfill_rating_keyless_does_not_stamp_negcache() {
        // Finding #1 (tri-state): a keyless deploy window is a TRANSIENT failure,
        // not a definitive "no rating" — it must NOT stamp the 0011 negcache and
        // burn the retry budget (the old code stamped attempts=1; this asserts
        // the inverted, correct behavior of leaving it at 0).
        let db = Db::connect_memory().await.unwrap();
        let file_id = seed_matched_unrated_movie(&db, "/lib/Heat (1995).mkv", 949).await;
        let parsed = ParsedName::Movie {
            title: "Heat".into(),
            year: Some(1995),
        };
        let did = backfill_metadata(&db, "/lib/Heat (1995).mkv", &parsed, &no_tmdb())
            .await
            .unwrap();
        assert!(!did, "keyless rating fetch backfills nothing");
        let (attempts, failed_at): (i64, Option<String>) = sqlx::query_as(
            "SELECT rating_lookup_attempts, rating_lookup_failed_at FROM movies WHERE file_id = ?",
        )
        .bind(file_id)
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(
            attempts, 0,
            "keyless (transient) must NOT stamp the negcache"
        );
        assert!(failed_at.is_none());
    }

    #[tokio::test]
    async fn backfill_rating_transient_outage_does_not_stamp() {
        // A 5xx gateway blip (the NAS cloudflared netns outage class) is
        // transient: the rating column stays NULL but the retry budget is
        // untouched so the next scan retries.
        let db = Db::connect_memory().await.unwrap();
        let file_id = seed_matched_unrated_movie(&db, "/lib/Heat (1995).mkv", 949).await;
        let stub = crate::tmdb::stub::StubServer::start(|_| (502, "{}".to_string()));
        let tmdb = TmdbClient::with_base(Some("k".into()), stub.base.clone());
        let parsed = ParsedName::Movie {
            title: "Heat".into(),
            year: Some(1995),
        };
        let did = backfill_metadata(&db, "/lib/Heat (1995).mkv", &parsed, &tmdb)
            .await
            .unwrap();
        assert!(!did);
        let attempts: i64 =
            sqlx::query_scalar("SELECT rating_lookup_attempts FROM movies WHERE file_id = ?")
                .bind(file_id)
                .fetch_one(&db.pool)
                .await
                .unwrap();
        assert_eq!(attempts, 0, "transient 5xx must NOT burn the retry budget");
        assert!(stub.hit_count_containing("/release_dates") >= 1);
    }

    #[tokio::test]
    async fn backfill_rating_definitive_miss_stamps_and_cools_down() {
        // A 200 with no US certification is a DEFINITIVE miss: stamp the negcache
        // so the title re-probes on the cooldown schedule, and the very next scan
        // inside the cooldown must not re-attempt (attempts stays at 1).
        let db = Db::connect_memory().await.unwrap();
        let file_id = seed_matched_unrated_movie(&db, "/lib/Heat (1995).mkv", 949).await;
        // Empty results = the movie carries no US certification.
        let stub = crate::tmdb::stub::StubServer::start(|_| (200, r#"{"results":[]}"#.to_string()));
        let tmdb = TmdbClient::with_base(Some("k".into()), stub.base.clone());
        let parsed = ParsedName::Movie {
            title: "Heat".into(),
            year: Some(1995),
        };
        let did = backfill_metadata(&db, "/lib/Heat (1995).mkv", &parsed, &tmdb)
            .await
            .unwrap();
        assert!(!did, "definitive miss backfills no rating");
        let (attempts, failed_at): (i64, Option<String>) = sqlx::query_as(
            "SELECT rating_lookup_attempts, rating_lookup_failed_at FROM movies WHERE file_id = ?",
        )
        .bind(file_id)
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(attempts, 1, "definitive miss stamps the negcache");
        assert!(failed_at.is_some());

        // Second pass inside the cooldown: skipped, attempts unchanged, and NO
        // further TMDB request is issued.
        let hits_before = stub.total_hits();
        let did2 = backfill_metadata(&db, "/lib/Heat (1995).mkv", &parsed, &tmdb)
            .await
            .unwrap();
        assert!(!did2);
        let attempts2: i64 =
            sqlx::query_scalar("SELECT rating_lookup_attempts FROM movies WHERE file_id = ?")
                .bind(file_id)
                .fetch_one(&db.pool)
                .await
                .unwrap();
        assert_eq!(attempts2, 1, "cooldown must suppress the re-probe");
        assert_eq!(
            stub.total_hits(),
            hits_before,
            "cooldown must issue zero further TMDB requests"
        );
    }

    // ── The path parser's second reading (films, episode numbers) ─────────

    /// A TMDB stub whose `/search/movie` knows one film, "Tallow Street"
    /// (2011, id 5150); every other search completes with no results.
    fn tallow_stub() -> crate::tmdb::stub::StubServer {
        crate::tmdb::stub::StubServer::start(|raw| {
            let known = raw.starts_with("/3/search/movie")
                && (raw.contains("query=Tallow+Street&")
                    || raw.contains("query=Tallow%20Street&")
                    || raw.ends_with("query=Tallow+Street")
                    || raw.ends_with("query=Tallow%20Street"));
            if known {
                let doc = r#"{"results":[{"id":5150,"title":"Tallow Street","release_date":"2011-04-01"}]}"#;
                (200, doc.to_string())
            } else if raw.starts_with("/3/search/") {
                (200, r#"{"results":[]}"#.to_string())
            } else {
                (404, "{}".to_string())
            }
        })
    }

    const TALLOW: &str = "/lib/Tallow Street (2011)/Tallow.Street.TRUEFRENCH.DVDRip.XviD-GRP.avi";

    fn tallow_parsed() -> ParsedName {
        let path = Path::new(TALLOW);
        let name = path.file_name().unwrap().to_str().unwrap();
        let parsed = filename::classify(filename::RootKind::Movies, path, name);
        // What the scan has always read here, and still does.
        assert_eq!(
            parsed,
            ParsedName::Movie {
                title: "Tallow Street TRUEFRENCH".into(),
                year: None
            }
        );
        parsed
    }

    #[tokio::test]
    async fn an_unmatched_film_matches_under_the_reparsed_title() {
        let db = Db::connect_memory().await.unwrap();
        let file_id = seed_media_file(&db, TALLOW).await;
        upsert_movie(&db, "Tallow Street TRUEFRENCH", None, file_id, "t", None)
            .await
            .unwrap();
        let stub = tallow_stub();
        let tmdb = TmdbClient::with_base(Some("k".into()), stub.base.clone())
            .with_second_reading(SecondReading::On);
        let did = backfill_metadata(&db, TALLOW, &tallow_parsed(), &tmdb)
            .await
            .unwrap();
        assert!(did);
        let row: (String, Option<i64>, Option<i64>) =
            sqlx::query_as("SELECT title, year, tmdb_id FROM movies WHERE file_id = ?")
                .bind(file_id)
                .fetch_one(&db.pool)
                .await
                .unwrap();
        assert_eq!(row, ("Tallow Street".into(), Some(2011), Some(5150)));
        // The old title's search, then the reparsed one's.
        assert_eq!(stub.hit_count_containing("/search/movie"), 2);
    }

    #[tokio::test]
    async fn a_film_neither_title_matches_is_stamped_once_and_cools_down() {
        let db = Db::connect_memory().await.unwrap();
        let path = "/lib/Marrow Lane (2011)/Marrow.Lane.TRUEFRENCH.DVDRip.XviD-GRP.avi";
        let file_id = seed_media_file(&db, path).await;
        upsert_movie(&db, "Marrow Lane TRUEFRENCH", None, file_id, "t", None)
            .await
            .unwrap();
        let stub = tallow_stub();
        let tmdb = TmdbClient::with_base(Some("k".into()), stub.base.clone())
            .with_second_reading(SecondReading::On);
        let parsed = ParsedName::Movie {
            title: "Marrow Lane TRUEFRENCH".into(),
            year: None,
        };
        assert!(!backfill_metadata(&db, path, &parsed, &tmdb).await.unwrap());
        let searched = stub.hit_count_containing("/search/movie");
        assert!(searched >= 2, "both titles were searched");
        // Within the cooldown neither title is searched again.
        assert!(!backfill_metadata(&db, path, &parsed, &tmdb).await.unwrap());
        assert_eq!(stub.hit_count_containing("/search/movie"), searched);
        let row: (String, Option<i64>, i64) = sqlx::query_as(
            "SELECT title, tmdb_id, match_lookup_attempts FROM movies WHERE file_id = ?",
        )
        .bind(file_id)
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(row, ("Marrow Lane TRUEFRENCH".into(), None, 1));
    }

    #[tokio::test]
    async fn a_bound_film_is_never_searched_under_any_title() {
        let db = Db::connect_memory().await.unwrap();
        // Locked on another film than the one its name reparses to.
        let file_id = seed_matched_unrated_movie(&db, TALLOW, 949).await;
        sqlx::query("UPDATE movies SET match_locked = 1, content_rating = 'R' WHERE file_id = ?")
            .bind(file_id)
            .execute(&db.pool)
            .await
            .unwrap();
        let stub = tallow_stub();
        let tmdb = TmdbClient::with_base(Some("k".into()), stub.base.clone())
            .with_second_reading(SecondReading::On);
        assert!(
            !backfill_metadata(&db, TALLOW, &tallow_parsed(), &tmdb)
                .await
                .unwrap()
        );
        // A second rip beside it is the bound film's too.
        let copy = "/lib/Tallow Street (2011)/Tallow.Street.TRUEFRENCH.BDRip.x264-GRP.mkv";
        seed_media_file(&db, copy).await;
        let parsed = ParsedName::Movie {
            title: "Tallow Street TRUEFRENCH".into(),
            year: None,
        };
        assert!(!backfill_metadata(&db, copy, &parsed, &tmdb).await.unwrap());
        assert_eq!(stub.total_hits(), 0);
        let rows: Vec<(String, Option<i64>)> =
            sqlx::query_as("SELECT title, tmdb_id FROM movies ORDER BY id")
                .fetch_all(&db.pool)
                .await
                .unwrap();
        assert_eq!(rows, vec![("Heat".to_string(), Some(949))]);
    }

    #[tokio::test]
    async fn an_overridden_film_is_bound_not_searched() {
        let db = Db::connect_memory().await.unwrap();
        let file_id = seed_matched_unrated_movie(&db, TALLOW, 949).await;
        sqlx::query("UPDATE movies SET content_rating = 'R' WHERE file_id = ?")
            .bind(file_id)
            .execute(&db.pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO match_overrides (path, kind, tmdb_id, set_at) VALUES (?, 'movie', 949, 't')",
        )
        .bind(TALLOW)
        .execute(&db.pool)
        .await
        .unwrap();
        let stub = tallow_stub();
        let tmdb = TmdbClient::with_base(Some("k".into()), stub.base.clone())
            .with_second_reading(SecondReading::On);
        backfill_metadata(&db, TALLOW, &tallow_parsed(), &tmdb)
            .await
            .unwrap();
        assert_eq!(stub.hit_count_containing("/search/"), 0);
        let row: (String, Option<i64>, bool) =
            sqlx::query_as("SELECT title, tmdb_id, match_locked = 1 FROM movies WHERE file_id = ?")
                .bind(file_id)
                .fetch_one(&db.pool)
                .await
                .unwrap();
        assert_eq!(row, ("Heat".into(), Some(949), true));
    }

    /// An unnumbered file's S0E0 row on a new unmatched show: `(show id,
    /// file id)`. Only the path parser reads this name's number.
    const UNNUMBERED: &str = "/tv/Glass Harbor/Season 2/Glass Harbor 07.mkv";

    async fn seed_unnumbered(db: &Db) -> (i64, i64) {
        let show = upsert_show(db, "Glass Harbor", "t", None).await.unwrap();
        let file_id = seed_media_file(db, UNNUMBERED).await;
        upsert_episode(db, show, 0, 0, file_id, None).await.unwrap();
        (show, file_id)
    }

    async fn slots(db: &Db) -> Vec<(i64, i64, i64)> {
        sqlx::query_as("SELECT show_id, season, episode FROM episodes ORDER BY id")
            .fetch_all(&db.pool)
            .await
            .unwrap()
    }

    fn glass_harbor(season: i64, episode: i64) -> ParsedName {
        ParsedName::Episode {
            show: "Glass Harbor".into(),
            season,
            episode,
        }
    }

    async fn filed(db: &Db, path: &str) -> ParsedName {
        let path = Path::new(path);
        let name = path.file_name().unwrap().to_str().unwrap();
        filed_reading(db, SecondReading::On, filename::RootKind::Shows, path, name)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn an_unnumbered_file_is_filed_by_the_second_reading() {
        let db = Db::connect_memory().await.unwrap();
        // Not indexed yet, then held at S0E0: read S02E07 both times.
        assert_eq!(filed(&db, UNNUMBERED).await, glass_harbor(2, 7));
        let (show, _) = seed_unnumbered(&db).await;
        assert_eq!(filed(&db, UNNUMBERED).await, glass_harbor(2, 7));
        // The S0E0 row moves to the slot; nothing is added.
        let mut report = StrayReport::default();
        reslot_unnumbered_episodes(&db, &mut report, SecondReading::On)
            .await
            .unwrap();
        assert_eq!(report.reslotted, 1);
        assert_eq!(slots(&db).await, vec![(show, 2, 7)]);
        // A name the older readings number is read by them alone.
        let numbered = "/tv/Glass Harbor/Season 2/Glass.Harbor.S02E08.mkv";
        assert_eq!(filed(&db, numbered).await, glass_harbor(2, 8));
    }

    #[tokio::test]
    async fn a_slot_a_file_already_holds_is_never_replaced() {
        let db = Db::connect_memory().await.unwrap();
        let (show, file_id) = seed_unnumbered(&db).await;
        // A later pass placed the file elsewhere than the name reads.
        sqlx::query("UPDATE episodes SET season = 2, episode = 9 WHERE file_id = ?")
            .bind(file_id)
            .execute(&db.pool)
            .await
            .unwrap();
        assert_eq!(filed(&db, UNNUMBERED).await, glass_harbor(0, 0));
        let mut report = StrayReport::default();
        reslot_unnumbered_episodes(&db, &mut report, SecondReading::On)
            .await
            .unwrap();
        assert_eq!(report.reslotted, 0);
        assert_eq!(slots(&db).await, vec![(show, 2, 9)]);
    }

    #[tokio::test]
    async fn a_bound_shows_files_keep_their_old_reading() {
        // The show an admin bound (Fix Match).
        let db = Db::connect_memory().await.unwrap();
        let (show, _) = seed_unnumbered(&db).await;
        sqlx::query("UPDATE shows SET tmdb_id = 4242, match_locked = 1 WHERE id = ?")
            .bind(show)
            .execute(&db.pool)
            .await
            .unwrap();
        assert_eq!(filed(&db, UNNUMBERED).await, glass_harbor(0, 0));
        // A new file in its folder, which no row holds yet.
        let new = "/tv/Glass Harbor/Season 2/Glass Harbor 08.mkv";
        assert_eq!(filed(&db, new).await, glass_harbor(0, 0));
        let mut report = StrayReport::default();
        reslot_unnumbered_episodes(&db, &mut report, SecondReading::On)
            .await
            .unwrap();
        assert_eq!(report.reslotted, 0);
        assert_eq!(slots(&db).await, vec![(show, 0, 0)]);
        let title: String = sqlx::query_scalar("SELECT title FROM shows WHERE id = ?")
            .bind(show)
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(title, "Glass Harbor");

        // A file an admin bound by its path.
        let db = Db::connect_memory().await.unwrap();
        let (show, _) = seed_unnumbered(&db).await;
        sqlx::query(
            "INSERT INTO match_overrides (path, kind, tmdb_id, set_at) VALUES (?, 'show', 4242, 't')",
        )
        .bind(UNNUMBERED)
        .execute(&db.pool)
        .await
        .unwrap();
        assert_eq!(filed(&db, UNNUMBERED).await, glass_harbor(0, 0));
        let mut report = StrayReport::default();
        reslot_unnumbered_episodes(&db, &mut report, SecondReading::On)
            .await
            .unwrap();
        assert_eq!(slots(&db).await, vec![(show, 0, 0)]);
    }

    // ── MEDIA_SECOND_READING: off, dry-run, on ────────────────────────────

    /// [`tallow_stub`], plus `/movie/5150` (the film a dry run lists) and a
    /// `/search/tv` that knows one series, "Glass Harbor" (4242).
    fn modes_stub() -> crate::tmdb::stub::StubServer {
        crate::tmdb::stub::StubServer::start(|raw| {
            let (path, query) = raw.split_once('?').unwrap_or((raw, ""));
            let q = query
                .split('&')
                .find_map(|kv| kv.strip_prefix("query="))
                .unwrap_or("")
                .replace('+', " ")
                .replace("%20", " ");
            let film = r#"{"id":5150,"title":"Tallow Street","release_date":"2011-04-01"}"#;
            match (path, q.as_str()) {
                ("/3/search/movie", "Tallow Street") => (200, format!(r#"{{"results":[{film}]}}"#)),
                ("/3/search/tv", "Glass Harbor") => (
                    200,
                    r#"{"results":[{"id":4242,"name":"Glass Harbor","first_air_date":"2019-03-01"}]}"#
                        .to_string(),
                ),
                ("/3/search/movie" | "/3/search/tv", _) => (200, r#"{"results":[]}"#.to_string()),
                ("/3/movie/5150", _) => (200, film.to_string()),
                _ => (404, "{}".to_string()),
            }
        })
    }

    fn client(stub: &crate::tmdb::stub::StubServer, mode: SecondReading) -> TmdbClient {
        TmdbClient::with_base(Some("k".into()), stub.base.clone()).with_second_reading(mode)
    }

    /// `(path, kind, proposed season, episode, TMDB id, first_seen, last_seen)`.
    type Listed = (
        String,
        String,
        Option<i64>,
        Option<i64>,
        Option<i64>,
        String,
        String,
    );

    async fn listed(db: &Db) -> Vec<Listed> {
        sqlx::query_as(
            "SELECT path, kind, proposed_season, proposed_episode, proposed_tmdb_id, \
             first_seen, last_seen FROM second_reading_proposals ORDER BY path",
        )
        .fetch_all(&db.pool)
        .await
        .unwrap()
    }

    async fn filed_under(db: &Db, mode: SecondReading, path: &str) -> ParsedName {
        let path = Path::new(path);
        let name = path.file_name().unwrap().to_str().unwrap();
        filed_reading(db, mode, filename::RootKind::Shows, path, name)
            .await
            .unwrap()
    }

    async fn seed_unmatched_tallow(db: &Db) -> i64 {
        let file_id = seed_media_file(db, TALLOW).await;
        upsert_movie(db, "Tallow Street TRUEFRENCH", None, file_id, "t", None)
            .await
            .unwrap();
        file_id
    }

    async fn film_row(db: &Db, file_id: i64) -> (String, Option<i64>, i64) {
        sqlx::query_as("SELECT title, tmdb_id, match_lookup_attempts FROM movies WHERE file_id = ?")
            .bind(file_id)
            .fetch_one(&db.pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn off_files_and_searches_as_before_the_second_reading() {
        let db = Db::connect_memory().await.unwrap();
        let stub = modes_stub();
        let tmdb = client(&stub, SecondReading::Off);
        // The episode stays where the older readings put it.
        let (show, _) = seed_unnumbered(&db).await;
        assert_eq!(
            filed_under(&db, SecondReading::Off, UNNUMBERED).await,
            glass_harbor(0, 0)
        );
        let mut report = StrayReport::default();
        reslot_unnumbered_episodes(&db, &mut report, SecondReading::Off)
            .await
            .unwrap();
        assert_eq!(report.reslotted, 0);
        assert_eq!(fold_stray_folder_episodes(&db).await.unwrap().reslotted, 0);
        assert_eq!(slots(&db).await, vec![(show, 0, 0)]);
        // The film is searched once, under the scanner's own title.
        let file_id = seed_unmatched_tallow(&db).await;
        assert!(
            !backfill_metadata(&db, TALLOW, &tallow_parsed(), &tmdb)
                .await
                .unwrap()
        );
        assert_eq!(stub.total_hits(), 1);
        assert_eq!(
            film_row(&db, file_id).await,
            ("Tallow Street TRUEFRENCH".into(), None, 1)
        );
        second_reading::settle(&db, &tmdb).await.unwrap();
        assert_eq!(stub.total_hits(), 1);
        assert_eq!(listed(&db).await, vec![]);
    }

    #[tokio::test]
    async fn a_dry_run_lists_an_episode_slot_and_fills_none() {
        let db = Db::connect_memory().await.unwrap();
        let (show, _) = seed_unnumbered(&db).await;
        let stub = modes_stub();
        let tmdb = client(&stub, SecondReading::DryRun);
        assert_eq!(
            filed_under(&db, SecondReading::DryRun, UNNUMBERED).await,
            glass_harbor(0, 0)
        );
        let first = listed(&db).await;
        assert_eq!(first.len(), 1);
        assert_eq!(
            (
                first[0].0.as_str(),
                first[0].1.as_str(),
                first[0].2,
                first[0].3
            ),
            (UNNUMBERED, "episode", Some(2), Some(7))
        );
        let standing: (Option<String>, Option<i64>, Option<i64>) = sqlx::query_as(
            "SELECT standing_title, standing_season, standing_episode FROM second_reading_proposals",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(standing, (Some("Glass Harbor".into()), Some(0), Some(0)));
        // The rest of a scan: nothing moves, the row stays.
        let mut report = StrayReport::default();
        reslot_unnumbered_episodes(&db, &mut report, SecondReading::DryRun)
            .await
            .unwrap();
        let left = second_reading::settle(&db, &tmdb).await.unwrap();
        assert_eq!((left.episode, left.film, left.show), (1, 0, 0));
        assert_eq!(slots(&db).await, vec![(show, 0, 0)]);
        // A second scan refreshes the one row.
        assert_eq!(
            filed_under(&db, SecondReading::DryRun, UNNUMBERED).await,
            glass_harbor(0, 0)
        );
        second_reading::settle(&db, &tmdb).await.unwrap();
        let second = listed(&db).await;
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].5, first[0].5, "first_seen is kept");
        assert!(second[0].6 >= first[0].6);
        assert_eq!(stub.total_hits(), 0, "episode proposals ask TMDB nothing");
        // The file leaves the library: so does its row.
        sqlx::query("DELETE FROM media_files WHERE path = ?")
            .bind(UNNUMBERED)
            .execute(&db.pool)
            .await
            .unwrap();
        second_reading::settle(&db, &tmdb).await.unwrap();
        assert_eq!(listed(&db).await, vec![]);
    }

    #[tokio::test]
    async fn a_dry_run_lists_a_film_match_and_stores_none() {
        let db = Db::connect_memory().await.unwrap();
        let file_id = seed_unmatched_tallow(&db).await;
        let stub = modes_stub();
        let tmdb = client(&stub, SecondReading::DryRun);
        assert!(
            !backfill_metadata(&db, TALLOW, &tallow_parsed(), &tmdb)
                .await
                .unwrap()
        );
        // Unmatched as before, and stamped like any miss.
        assert_eq!(
            film_row(&db, file_id).await,
            ("Tallow Street TRUEFRENCH".into(), None, 1)
        );
        let searches = stub.hit_count_containing("/search/movie");
        assert_eq!(searches, 2, "the dry run's whole cost: one more search");
        let first = listed(&db).await;
        assert_eq!(first.len(), 1);
        assert_eq!(
            (first[0].0.as_str(), first[0].1.as_str(), first[0].4),
            (TALLOW, "film", Some(5150))
        );
        let row: (Option<String>, Option<String>, Option<i64>, Option<String>) = sqlx::query_as(
            "SELECT standing_title, proposed_title, proposed_year, proposed_tmdb_title \
             FROM second_reading_proposals",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(
            row,
            (
                Some("Tallow Street TRUEFRENCH".into()),
                Some("Tallow Street".into()),
                Some(2011),
                Some("Tallow Street".into())
            )
        );
        // The next scan is inside the cooldown: no search, no details read,
        // and the row is still the one row.
        let before = stub.total_hits();
        assert!(
            !backfill_metadata(&db, TALLOW, &tallow_parsed(), &tmdb)
                .await
                .unwrap()
        );
        let left = second_reading::settle(&db, &tmdb).await.unwrap();
        assert_eq!((left.episode, left.film, left.show), (0, 1, 0));
        assert_eq!(stub.total_hits(), before);
        assert_eq!(listed(&db).await, first);
        assert_eq!(film_row(&db, file_id).await.1, None);
    }

    #[tokio::test]
    async fn on_applies_what_a_dry_run_listed_and_leaves_no_row() {
        let db = Db::connect_memory().await.unwrap();
        let (show, _) = seed_unnumbered(&db).await;
        let file_id = seed_unmatched_tallow(&db).await;
        let stub = modes_stub();
        let dry = client(&stub, SecondReading::DryRun);
        filed_under(&db, SecondReading::DryRun, UNNUMBERED).await;
        backfill_metadata(&db, TALLOW, &tallow_parsed(), &dry)
            .await
            .unwrap();
        second_reading::settle(&db, &dry).await.unwrap();
        assert_eq!(listed(&db).await.len(), 2);

        // The mode is set to `on`: the next scan.
        let on = client(&stub, SecondReading::On);
        assert_eq!(
            filed_under(&db, SecondReading::On, UNNUMBERED).await,
            glass_harbor(2, 7)
        );
        let mut report = StrayReport::default();
        reslot_unnumbered_episodes(&db, &mut report, SecondReading::On)
            .await
            .unwrap();
        assert_eq!(slots(&db).await, vec![(show, 2, 7)]);
        // The film's search is cooling down after the dry run's miss; the
        // listed match is applied by its id, with no search.
        let searches = stub.hit_count_containing("/search/");
        backfill_metadata(&db, TALLOW, &tallow_parsed(), &on)
            .await
            .unwrap();
        let left = second_reading::settle(&db, &on).await.unwrap();
        assert_eq!(stub.hit_count_containing("/search/"), searches);
        assert_eq!(
            film_row(&db, file_id).await,
            ("Tallow Street".into(), Some(5150), 1)
        );
        assert_eq!((left.episode, left.film, left.show), (0, 0, 0));
        assert_eq!(listed(&db).await, vec![]);
    }

    #[tokio::test]
    async fn on_from_the_start_lists_nothing() {
        let db = Db::connect_memory().await.unwrap();
        seed_unnumbered(&db).await;
        let file_id = seed_unmatched_tallow(&db).await;
        let stub = modes_stub();
        let on = client(&stub, SecondReading::On);
        assert_eq!(
            filed_under(&db, SecondReading::On, UNNUMBERED).await,
            glass_harbor(2, 7)
        );
        assert!(
            backfill_metadata(&db, TALLOW, &tallow_parsed(), &on)
                .await
                .unwrap()
        );
        assert_eq!(film_row(&db, file_id).await.1, Some(5150));
        assert_eq!(listed(&db).await, vec![]);
    }

    #[tokio::test]
    async fn a_dry_run_lists_a_show_once_under_its_folder() {
        let db = Db::connect_memory().await.unwrap();
        let folder = "/nowhere/tv/GH";
        let show = upsert_show(&db, "GH", "t", None).await.unwrap();
        let mut files = Vec::new();
        for e in [2, 3] {
            let path = format!("{folder}/Season 1/Glass.Harbor.S01E0{e}.1080p.WEB.x264-GRP.mkv");
            let file_id = seed_media_file(&db, &path).await;
            upsert_episode(&db, show, 1, e, file_id, None)
                .await
                .unwrap();
            files.push((path, e));
        }
        let parsed = |e: i64| ParsedName::Episode {
            show: "GH".into(),
            season: 1,
            episode: e,
        };
        let stub = modes_stub();
        let dry = client(&stub, SecondReading::DryRun);
        for (path, e) in &files {
            backfill_metadata(&db, path, &parsed(*e), &dry)
                .await
                .unwrap();
        }
        let left = second_reading::settle(&db, &dry).await.unwrap();
        assert_eq!((left.episode, left.film, left.show), (0, 0, 1));
        let rows = listed(&db).await;
        assert_eq!(
            (rows[0].0.as_str(), rows[0].1.as_str(), rows[0].4),
            (folder, "show", Some(4242))
        );
        let matched: Option<i64> = sqlx::query_scalar("SELECT tmdb_id FROM shows WHERE id = ?")
            .bind(show)
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(matched, None, "the show stays unmatched");
        assert_eq!(stub.hit_count_containing("/search/tv"), 2);

        // `on`: the show takes the match and its row goes.
        let on = client(&stub, SecondReading::On);
        backfill_metadata(&db, &files[0].0, &parsed(2), &on)
            .await
            .unwrap();
        second_reading::settle(&db, &on).await.unwrap();
        let matched: Vec<Option<i64>> = sqlx::query_scalar("SELECT tmdb_id FROM shows")
            .fetch_all(&db.pool)
            .await
            .unwrap();
        assert_eq!(matched, vec![Some(4242)]);
        assert_eq!(listed(&db).await, vec![]);
    }

    #[tokio::test]
    async fn bound_titles_are_never_listed() {
        // A show an admin bound, and a new file in its folder.
        let db = Db::connect_memory().await.unwrap();
        let (show, _) = seed_unnumbered(&db).await;
        let stub = modes_stub();
        let dry = client(&stub, SecondReading::DryRun);
        filed_under(&db, SecondReading::DryRun, UNNUMBERED).await;
        assert_eq!(listed(&db).await.len(), 1);
        // Bound after it was listed: the row goes at the next scan's end.
        sqlx::query("UPDATE shows SET tmdb_id = 4242, match_locked = 1 WHERE id = ?")
            .bind(show)
            .execute(&db.pool)
            .await
            .unwrap();
        second_reading::settle(&db, &dry).await.unwrap();
        assert_eq!(listed(&db).await, vec![]);
        for path in [UNNUMBERED, "/tv/Glass Harbor/Season 2/Glass Harbor 08.mkv"] {
            assert_eq!(
                filed_under(&db, SecondReading::DryRun, path).await,
                glass_harbor(0, 0)
            );
        }
        assert_eq!(listed(&db).await, vec![]);

        // An episode file and a film bound by their paths.
        let db = Db::connect_memory().await.unwrap();
        seed_unnumbered(&db).await;
        let file_id = seed_unmatched_tallow(&db).await;
        for (path, kind) in [(UNNUMBERED, "show"), (TALLOW, "movie")] {
            sqlx::query(
                "INSERT INTO match_overrides (path, kind, tmdb_id, set_at) VALUES (?, ?, 949, 't')",
            )
            .bind(path)
            .bind(kind)
            .execute(&db.pool)
            .await
            .unwrap();
        }
        filed_under(&db, SecondReading::DryRun, UNNUMBERED).await;
        let got =
            second_reading::match_film(&db, &dry, TALLOW, ("Tallow Street TRUEFRENCH", None), None)
                .await
                .unwrap();
        assert_eq!(got, TmdbFetch::DefinitiveMiss);
        assert_eq!(listed(&db).await, vec![]);

        // A film whose row an admin locked: not searched by the scan at all.
        sqlx::query("DELETE FROM match_overrides")
            .execute(&db.pool)
            .await
            .unwrap();
        sqlx::query(
            "UPDATE movies SET tmdb_id = 949, match_locked = 1, content_rating = 'R' \
             WHERE file_id = ?",
        )
        .bind(file_id)
        .execute(&db.pool)
        .await
        .unwrap();
        let before = stub.total_hits();
        backfill_metadata(&db, TALLOW, &tallow_parsed(), &dry)
            .await
            .unwrap();
        second_reading::settle(&db, &dry).await.unwrap();
        assert_eq!(stub.total_hits(), before);
        assert_eq!(listed(&db).await, vec![]);
    }

    // ── Runtime evidence on a title that already has a match ──────────────

    /// A TMDB stub for same-name titles told apart by length: films from
    /// `tests/fixtures/tmdb-film-runtime.json` (two "Aladdin": 812 at 90
    /// minutes, 420817 at 128), and two series named "Glass Harbor" (4242
    /// at 22 minutes an episode, 4343 at 58).
    fn runtime_stub() -> crate::tmdb::stub::StubServer {
        let fx: serde_json::Value =
            serde_json::from_str(include_str!("../tests/fixtures/tmdb-film-runtime.json"))
                .expect("film runtime fixture parses");
        let series = |id: i64, year: i64, minutes: i64| {
            serde_json::json!({
                "id": id, "name": "Glass Harbor", "first_air_date": format!("{year}-03-01"),
                "episode_run_time": [minutes],
                "seasons": [{ "season_number": 1, "episode_count": 10 }],
            })
        };
        crate::tmdb::stub::StubServer::start(move |raw| {
            let (path, query) = raw.split_once('?').unwrap_or((raw, ""));
            let q = query
                .split('&')
                .find_map(|kv| kv.strip_prefix("query="))
                .unwrap_or("")
                .replace('+', " ")
                .replace("%20", " ");
            let hit = match path {
                "/3/search/movie" => fx["search"].get(&q).cloned(),
                "/3/search/tv" if q == "Glass Harbor" => Some(serde_json::json!({
                    "results": [series(4242, 2019, 22), series(4343, 2005, 58)],
                })),
                "/3/tv/4242" => Some(series(4242, 2019, 22)),
                "/3/tv/4343" => Some(series(4343, 2005, 58)),
                _ => path
                    .strip_prefix("/3/movie/")
                    .and_then(|id| fx["movie"].get(id).cloned()),
            };
            match hit {
                Some(doc) => (200, doc.to_string()),
                None => (404, "{}".to_string()),
            }
        })
    }

    const ALADDIN: &str = "/lib/Aladdin/Aladdin.mkv";

    fn aladdin() -> ParsedName {
        ParsedName::Movie {
            title: "Aladdin".into(),
            year: None,
        }
    }

    /// A probe of the 2019 film's length (2 h 8 min).
    fn long_probe() -> FileProbe {
        FileProbe {
            duration_secs: Some(128 * 60 + 12),
            ..sample_probe()
        }
    }

    /// The Aladdin file on a row matched to the 1992 film (812).
    async fn seed_aladdin_1992(db: &Db) -> i64 {
        let file_id = seed_media_file(db, ALADDIN).await;
        let matched = TmdbMatch {
            tmdb_id: 812,
            title: "Aladdin".into(),
            year: Some(1992),
            overview: None,
            poster_path: None,
            imdb_id: None,
            tvdb_id: None,
            content_rating: None,
        };
        upsert_movie(db, "Aladdin", None, file_id, "t", Some(&matched))
            .await
            .unwrap();
        file_id
    }

    /// The file changed on disk: the scan indexes it again.
    async fn reindex_aladdin(db: &Db, tmdb: &TmdbClient, mtime: &str) {
        index_file(db, ALADDIN, 100, mtime, &long_probe(), &aladdin(), tmdb)
            .await
            .unwrap();
    }

    async fn film_ids(db: &Db) -> Vec<Option<i64>> {
        sqlx::query_scalar("SELECT tmdb_id FROM movies ORDER BY id")
            .fetch_all(&db.pool)
            .await
            .unwrap()
    }

    /// `(path, kind, standing id, proposed id, first_seen)` of every row.
    async fn moves(db: &Db) -> Vec<(String, String, Option<i64>, Option<i64>, String)> {
        sqlx::query_as(
            "SELECT path, kind, standing_tmdb_id, proposed_tmdb_id, first_seen \
             FROM second_reading_proposals ORDER BY path",
        )
        .fetch_all(&db.pool)
        .await
        .unwrap()
    }

    fn details_read(stub: &crate::tmdb::stub::StubServer) -> usize {
        stub.hits()
            .iter()
            .filter(|p| {
                let path = p.split('?').next().unwrap_or_default();
                path.strip_prefix("/3/movie/")
                    .or(path.strip_prefix("/3/tv/"))
                    .is_some_and(|id| !id.contains('/'))
            })
            .count()
    }

    #[tokio::test]
    async fn a_matched_film_keeps_its_match_in_a_dry_run_and_the_runtime_pick_is_listed() {
        let db = Db::connect_memory().await.unwrap();
        seed_aladdin_1992(&db).await;
        let stub = runtime_stub();
        let dry = client(&stub, SecondReading::DryRun);
        reindex_aladdin(&db, &dry, "t2").await;
        assert_eq!(film_ids(&db).await, vec![Some(812)]);
        let first = moves(&db).await;
        assert_eq!(first.len(), 1);
        assert_eq!(
            (
                first[0].0.as_str(),
                first[0].1.as_str(),
                first[0].2,
                first[0].3
            ),
            (ALADDIN, "film", Some(812), Some(420817))
        );
        // No more requests than `on` spends: the two films' details.
        assert_eq!(details_read(&stub), 2);
        assert_eq!(stub.hit_count_containing("/search/movie"), 1);
        // The end of the scan keeps the row; the file changing again, and a
        // scan that does not touch it, leave the one row.
        second_reading::settle(&db, &dry).await.unwrap();
        reindex_aladdin(&db, &dry, "t3").await;
        let left = second_reading::settle(&db, &dry).await.unwrap();
        assert_eq!((left.episode, left.film, left.show), (0, 1, 0));
        let second = moves(&db).await;
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].4, first[0].4, "first_seen is kept");
        assert_eq!(film_ids(&db).await, vec![Some(812)]);

        // `on`: the listed pick is applied at the end of the next scan,
        // though the file is unchanged and nothing searches it again.
        let on = client(&stub, SecondReading::On);
        let searches = stub.hit_count_containing("/search/");
        let left = second_reading::settle(&db, &on).await.unwrap();
        assert_eq!(stub.hit_count_containing("/search/"), searches);
        assert_eq!(film_ids(&db).await, vec![Some(420817)]);
        assert_eq!((left.episode, left.film, left.show), (0, 0, 0));
        assert_eq!(moves(&db).await, vec![]);
    }

    #[tokio::test]
    async fn off_reads_no_runtime_for_a_matched_film_and_on_applies_it() {
        let db = Db::connect_memory().await.unwrap();
        seed_aladdin_1992(&db).await;
        let stub = runtime_stub();
        let off = client(&stub, SecondReading::Off);
        reindex_aladdin(&db, &off, "t2").await;
        second_reading::settle(&db, &off).await.unwrap();
        assert_eq!(film_ids(&db).await, vec![Some(812)]);
        assert_eq!(moves(&db).await, vec![]);
        assert_eq!(details_read(&stub), 0, "as before runtimes were read");
        // `on`, with nothing listed first: the file's length decides.
        let on = client(&stub, SecondReading::On);
        reindex_aladdin(&db, &on, "t3").await;
        second_reading::settle(&db, &on).await.unwrap();
        assert_eq!(film_ids(&db).await, vec![Some(420817)]);
        assert_eq!(moves(&db).await, vec![]);
    }

    #[tokio::test]
    async fn a_new_film_is_picked_by_its_runtime_in_every_mode() {
        for mode in [SecondReading::Off, SecondReading::DryRun, SecondReading::On] {
            let db = Db::connect_memory().await.unwrap();
            let stub = runtime_stub();
            let tmdb = client(&stub, mode);
            reindex_aladdin(&db, &tmdb, "t1").await;
            second_reading::settle(&db, &tmdb).await.unwrap();
            assert_eq!(film_ids(&db).await, vec![Some(420817)], "{mode:?}");
            assert_eq!(moves(&db).await, vec![], "{mode:?}");
        }
    }

    #[tokio::test]
    async fn a_matched_film_moved_to_another_folder_keeps_its_row() {
        for mode in [SecondReading::Off, SecondReading::DryRun] {
            let db = Db::connect_memory().await.unwrap();
            seed_aladdin_1992(&db).await;
            let row: i64 = sqlx::query_scalar("SELECT id FROM movies")
                .fetch_one(&db.pool)
                .await
                .unwrap();
            // The old path is gone; the file is on disk in a new folder.
            let dir = tempfile::tempdir().unwrap();
            let moved = dir.path().join("Aladdin.mkv");
            std::fs::write(&moved, "x").unwrap();
            let moved = moved.to_str().unwrap();
            let stub = runtime_stub();
            let tmdb = client(&stub, mode);
            index_file(&db, moved, 100, "t2", &long_probe(), &aladdin(), &tmdb)
                .await
                .unwrap();
            let films: Vec<(i64, Option<i64>, String)> = sqlx::query_as(
                "SELECT v.id, v.tmdb_id, f.path FROM movies v \
                 JOIN media_files f ON f.id = v.file_id",
            )
            .fetch_all(&db.pool)
            .await
            .unwrap();
            assert_eq!(films, vec![(row, Some(812), moved.to_string())], "{mode:?}");
            let listed: Vec<_> = moves(&db).await.into_iter().map(|m| (m.2, m.3)).collect();
            let want = match mode {
                SecondReading::DryRun => vec![(Some(812), Some(420817))],
                _ => vec![],
            };
            assert_eq!(listed, want, "{mode:?}");
        }
    }

    #[tokio::test]
    async fn a_bound_film_is_not_weighed_or_listed() {
        let db = Db::connect_memory().await.unwrap();
        let file_id = seed_aladdin_1992(&db).await;
        let stub = runtime_stub();
        let dry = client(&stub, SecondReading::DryRun);
        // Listed, then bound by an admin: the row goes at the scan's end.
        reindex_aladdin(&db, &dry, "t2").await;
        assert_eq!(moves(&db).await.len(), 1);
        sqlx::query("UPDATE movies SET match_locked = 1 WHERE file_id = ?")
            .bind(file_id)
            .execute(&db.pool)
            .await
            .unwrap();
        second_reading::settle(&db, &dry).await.unwrap();
        assert_eq!(moves(&db).await, vec![]);
        // And a bound film's changed file is not searched at all.
        let before = stub.total_hits();
        reindex_aladdin(&db, &dry, "t3").await;
        second_reading::settle(&db, &client(&stub, SecondReading::On))
            .await
            .unwrap();
        assert_eq!(stub.total_hits(), before);
        assert_eq!(film_ids(&db).await, vec![Some(812)]);
        assert_eq!(moves(&db).await, vec![]);
    }

    const HARBOR: &str = "/nowhere/tv/Glass Harbor";

    fn harbor_file(episode: i64) -> String {
        format!("{HARBOR}/Season 1/Glass.Harbor.S01E0{episode}.1080p.WEB.x264-GRP.mkv")
    }

    /// A show matched to the 22-minute series (4242), not yet checked under
    /// the current rule, whose three files run 58 minutes.
    async fn seed_harbor_on_the_short_series(db: &Db) -> i64 {
        let matched = TmdbMatch {
            tmdb_id: 4242,
            title: "Glass Harbor".into(),
            year: Some(2019),
            overview: None,
            poster_path: None,
            imdb_id: None,
            tvdb_id: None,
            content_rating: None,
        };
        let show = upsert_show(db, "Glass Harbor", "t", Some(&matched))
            .await
            .unwrap();
        for e in 1..=3 {
            let file_id = seed_media_file(db, &harbor_file(e)).await;
            sqlx::query("UPDATE media_files SET duration_secs = ? WHERE id = ?")
                .bind(58 * 60 + e)
                .bind(file_id)
                .execute(&db.pool)
                .await
                .unwrap();
            upsert_episode(db, show, 1, e, file_id, None).await.unwrap();
        }
        show
    }

    async fn show_ids(db: &Db) -> Vec<Option<i64>> {
        sqlx::query_scalar("SELECT tmdb_id FROM shows ORDER BY id")
            .fetch_all(&db.pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_matched_series_keeps_its_match_in_a_dry_run_and_the_runtime_pick_is_listed() {
        let db = Db::connect_memory().await.unwrap();
        let show = seed_harbor_on_the_short_series(&db).await;
        let stub = runtime_stub();
        let dry = client(&stub, SecondReading::DryRun);
        let report = reconcile_show_matches(&db, &dry).await.unwrap();
        assert_eq!((report.checked, report.rematched), (1, 0));
        assert_eq!(show_ids(&db).await, vec![Some(4242)]);
        let first = moves(&db).await;
        assert_eq!(first.len(), 1);
        assert_eq!(
            (
                first[0].0.as_str(),
                first[0].1.as_str(),
                first[0].2,
                first[0].3
            ),
            (HARBOR, "show", Some(4242), Some(4343))
        );
        // The two candidates' details, as `on` reads them; nothing twice.
        assert_eq!(details_read(&stub), 2);
        let left = second_reading::settle(&db, &dry).await.unwrap();
        assert_eq!((left.episode, left.film, left.show), (0, 0, 1));
        // Later scans: the show is checked, a new file of it is indexed, the
        // rule is bumped and it is checked again. One row throughout.
        reconcile_show_matches(&db, &dry).await.unwrap();
        let picked = second_reading::match_show(
            &db,
            &dry,
            ("Glass Harbor", Path::new(&harbor_file(4))),
            Some(4242),
            &[],
            Some(58 * 60),
        )
        .await
        .unwrap();
        assert_eq!(picked.map(|m| m.tmdb_id), Some(4242));
        sqlx::query("UPDATE shows SET tmdb_match_rule = NULL WHERE id = ?")
            .bind(show)
            .execute(&db.pool)
            .await
            .unwrap();
        reconcile_show_matches(&db, &dry).await.unwrap();
        second_reading::settle(&db, &dry).await.unwrap();
        let second = moves(&db).await;
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].4, first[0].4, "first_seen is kept");
        assert_eq!(show_ids(&db).await, vec![Some(4242)]);

        // `on`: the listed series is applied at the end of the next scan,
        // though the show is checked and no pass would pick it again.
        let on = client(&stub, SecondReading::On);
        let left = second_reading::settle(&db, &on).await.unwrap();
        assert_eq!(show_ids(&db).await, vec![Some(4343)]);
        assert_eq!((left.episode, left.film, left.show), (0, 0, 0));
        assert_eq!(moves(&db).await, vec![]);
    }

    #[tokio::test]
    async fn off_reads_no_runtime_for_a_matched_series_and_on_applies_it() {
        let db = Db::connect_memory().await.unwrap();
        seed_harbor_on_the_short_series(&db).await;
        let stub = runtime_stub();
        let off = client(&stub, SecondReading::Off);
        let report = reconcile_show_matches(&db, &off).await.unwrap();
        assert_eq!((report.checked, report.rematched), (1, 0));
        // A new file of the show, with the folder's median to hand.
        let picked = second_reading::match_show(
            &db,
            &off,
            ("Glass Harbor", Path::new(&harbor_file(4))),
            Some(4242),
            &[],
            Some(58 * 60),
        )
        .await
        .unwrap();
        assert_eq!(picked.map(|m| m.tmdb_id), Some(4242));
        second_reading::settle(&db, &off).await.unwrap();
        assert_eq!(show_ids(&db).await, vec![Some(4242)]);
        assert_eq!(moves(&db).await, vec![]);
        assert_eq!(details_read(&stub), 0, "as before runtimes were read");

        // `on`, with nothing listed first: the folder's runtime decides.
        let db = Db::connect_memory().await.unwrap();
        seed_harbor_on_the_short_series(&db).await;
        let on = client(&stub, SecondReading::On);
        let report = reconcile_show_matches(&db, &on).await.unwrap();
        assert_eq!(report.rematched, 1);
        second_reading::settle(&db, &on).await.unwrap();
        assert_eq!(show_ids(&db).await, vec![Some(4343)]);
        assert_eq!(moves(&db).await, vec![]);
    }

    #[tokio::test]
    async fn a_bound_series_is_not_weighed_or_listed() {
        let db = Db::connect_memory().await.unwrap();
        let show = seed_harbor_on_the_short_series(&db).await;
        let stub = runtime_stub();
        let dry = client(&stub, SecondReading::DryRun);
        // Listed, then bound by an admin: the row goes at the scan's end.
        reconcile_show_matches(&db, &dry).await.unwrap();
        assert_eq!(moves(&db).await.len(), 1);
        sqlx::query("UPDATE shows SET match_locked = 1, tmdb_match_rule = NULL WHERE id = ?")
            .bind(show)
            .execute(&db.pool)
            .await
            .unwrap();
        second_reading::settle(&db, &dry).await.unwrap();
        assert_eq!(moves(&db).await, vec![]);
        // Bound from the start: never picked again, never listed, and `on`
        // has nothing to apply.
        let before = stub.total_hits();
        let report = reconcile_show_matches(&db, &dry).await.unwrap();
        assert_eq!(report.checked, 0);
        second_reading::settle(&db, &client(&stub, SecondReading::On))
            .await
            .unwrap();
        assert_eq!(stub.total_hits(), before);
        assert_eq!(show_ids(&db).await, vec![Some(4242)]);
        assert_eq!(moves(&db).await, vec![]);
    }

    #[tokio::test]
    async fn a_new_series_is_picked_by_its_runtime_in_a_dry_run() {
        let db = Db::connect_memory().await.unwrap();
        let stub = runtime_stub();
        let dry = client(&stub, SecondReading::DryRun);
        dry.begin_scan();
        // A folder of 58-minute files with no show row yet.
        let file = harbor_file(1);
        let picked = second_reading::match_show(
            &db,
            &dry,
            ("Glass Harbor", Path::new(&file)),
            None,
            &[],
            Some(58 * 60),
        )
        .await
        .unwrap();
        assert_eq!(picked.map(|m| m.tmdb_id), Some(4343));
        assert_eq!(moves(&db).await, vec![]);

        // A show the scan's first file matched before the folder had a
        // median (to the short series) is still being matched: its later
        // files and the post-scan re-match weigh the folder straight away.
        let db = Db::connect_memory().await.unwrap();
        let dry = client(&stub, SecondReading::DryRun);
        dry.begin_scan();
        let first = second_reading::match_show(
            &db,
            &dry,
            ("Glass Harbor", Path::new(&file)),
            None,
            &[],
            None,
        )
        .await
        .unwrap();
        assert_eq!(first.map(|m| m.tmdb_id), Some(4242));
        seed_harbor_on_the_short_series(&db).await;
        let report = reconcile_show_matches(&db, &dry).await.unwrap();
        assert_eq!(report.rematched, 1);
        second_reading::settle(&db, &dry).await.unwrap();
        assert_eq!(show_ids(&db).await, vec![Some(4343)]);
        assert_eq!(moves(&db).await, vec![]);
    }

    #[tokio::test]
    async fn backfill_skips_matched_and_rated_movie_entirely() {
        // Fully-enriched row (tmdb_id + content_rating): zero work, zero
        // negcache churn — the common steady-state must stay free.
        let db = Db::connect_memory().await.unwrap();
        let file_id = seed_media_file(&db, "/lib/Heat (1995).mkv").await;
        let matched = TmdbMatch {
            tmdb_id: 949,
            title: "Heat".into(),
            year: Some(1995),
            overview: None,
            poster_path: None,
            imdb_id: None,
            tvdb_id: None,
            content_rating: Some("R".into()),
        };
        upsert_movie(&db, "Heat", Some(1995), file_id, "t", Some(&matched))
            .await
            .unwrap();
        let parsed = ParsedName::Movie {
            title: "Heat".into(),
            year: Some(1995),
        };
        let did = backfill_metadata(&db, "/lib/Heat (1995).mkv", &parsed, &no_tmdb())
            .await
            .unwrap();
        assert!(!did);
        let attempts: i64 =
            sqlx::query_scalar("SELECT rating_lookup_attempts FROM movies WHERE file_id = ?")
                .bind(file_id)
                .fetch_one(&db.pool)
                .await
                .unwrap();
        assert_eq!(attempts, 0, "rated row must not touch the negcache");
    }

    /// Seed a fully-enriched show (matched + rated) with one titled episode
    /// backed by `path`, and return `(show_id, file_id)`. The shared fixture for
    /// the steady-state request-avoidance and episode-tri-state tests.
    async fn seed_enriched_show_episode(
        db: &Db,
        show: &str,
        path: &str,
        titled: bool,
    ) -> (i64, i64) {
        let file_id = seed_media_file(db, path).await;
        let matched = TmdbMatch {
            tmdb_id: 2316,
            title: show.into(),
            year: Some(2005),
            overview: None,
            poster_path: None,
            imdb_id: None,
            tvdb_id: None,
            content_rating: Some("TV-14".into()),
        };
        let show_id = upsert_show(db, show, "t", Some(&matched)).await.unwrap();
        let ep = titled.then(|| TmdbEpisode {
            title: Some("Pilot".into()),
            air_date: Some("2005-03-24".into()),
        });
        upsert_episode(db, show_id, 1, 1, file_id, ep.as_ref())
            .await
            .unwrap();
        (show_id, file_id)
    }

    #[tokio::test]
    async fn backfill_unmatched_movie_negcaches_and_stops_re_searching() {
        // Finding #86: a movie that never matches TMDB (NULL tmdb_id) used to
        // issue a live /search/movie on every scan forever. After a definitive
        // no-results it must stamp the 0012 match negcache and issue ZERO
        // further search requests inside the cooldown.
        let db = Db::connect_memory().await.unwrap();
        let path = "/lib/Home Movies/birthday.mkv";
        let file_id = seed_media_file(&db, path).await;
        // An unmatched row: upsert_movie with no TMDB match (tmdb_id NULL).
        upsert_movie(&db, "birthday", None, file_id, "t", None)
            .await
            .unwrap();
        // Empty results = TMDB has no such title (a definitive no-results).
        let stub = crate::tmdb::stub::StubServer::start(|_| (200, r#"{"results":[]}"#.to_string()));
        let tmdb = TmdbClient::with_base(Some("k".into()), stub.base.clone());
        let parsed = ParsedName::Movie {
            title: "birthday".into(),
            year: None,
        };

        let did = backfill_metadata(&db, path, &parsed, &tmdb).await.unwrap();
        assert!(!did);
        let attempts: i64 =
            sqlx::query_scalar("SELECT match_lookup_attempts FROM movies WHERE file_id = ?")
                .bind(file_id)
                .fetch_one(&db.pool)
                .await
                .unwrap();
        assert_eq!(
            attempts, 1,
            "definitive no-results must stamp the match negcache"
        );
        let searches_after_first = stub.hit_count_containing("/search/movie");
        assert!(searches_after_first >= 1, "first pass must issue a search");

        // Second pass inside the cooldown: ZERO further search requests.
        let did2 = backfill_metadata(&db, path, &parsed, &tmdb).await.unwrap();
        assert!(!did2);
        assert_eq!(
            stub.hit_count_containing("/search/movie"),
            searches_after_first,
            "cooldown must issue zero further /search/movie requests"
        );
        let attempts2: i64 =
            sqlx::query_scalar("SELECT match_lookup_attempts FROM movies WHERE file_id = ?")
                .bind(file_id)
                .fetch_one(&db.pool)
                .await
                .unwrap();
        assert_eq!(attempts2, 1, "cooled-down row must not re-attempt");
    }

    #[tokio::test]
    async fn backfill_unmatched_movie_transient_does_not_stamp() {
        // A transient outage on the match search must NOT stamp the negcache, so
        // a real title is not permanently suppressed by a passing 5xx window.
        let db = Db::connect_memory().await.unwrap();
        let path = "/lib/Movies/obscure.mkv";
        let file_id = seed_media_file(&db, path).await;
        upsert_movie(&db, "obscure", None, file_id, "t", None)
            .await
            .unwrap();
        let stub = crate::tmdb::stub::StubServer::start(|_| (503, "{}".to_string()));
        let tmdb = TmdbClient::with_base(Some("k".into()), stub.base.clone());
        let parsed = ParsedName::Movie {
            title: "obscure".into(),
            year: None,
        };
        backfill_metadata(&db, path, &parsed, &tmdb).await.unwrap();
        let attempts: i64 =
            sqlx::query_scalar("SELECT match_lookup_attempts FROM movies WHERE file_id = ?")
                .bind(file_id)
                .fetch_one(&db.pool)
                .await
                .unwrap();
        assert_eq!(
            attempts, 0,
            "transient match failure must NOT stamp the negcache"
        );
    }

    #[tokio::test]
    async fn backfill_enriched_show_episode_issues_zero_tmdb_requests() {
        // Finding #2: a fully-enriched show (matched + rated) with a titled
        // (not-due) episode must do ZERO network work on a steady-state rescan.
        // Before the fix, match_show fired ~3 requests per unchanged episode file
        // per scan — the self-inflicted storm. The stub returns 500 on any hit,
        // so a single request would also fail loudly.
        let db = Db::connect_memory().await.unwrap();
        let path = "/lib/The Office/The Office S01E01.mkv";
        seed_enriched_show_episode(&db, "The Office", path, true).await;
        let stub = crate::tmdb::stub::StubServer::start(|_| (500, "{}".to_string()));
        let tmdb = TmdbClient::with_base(Some("k".into()), stub.base.clone());
        let parsed = ParsedName::Episode {
            show: "The Office".into(),
            season: 1,
            episode: 1,
        };
        let did = backfill_metadata(&db, path, &parsed, &tmdb).await.unwrap();
        assert!(!did);
        assert_eq!(
            stub.total_hits(),
            0,
            "fully-enriched show+episode must issue zero TMDB requests, got {:?}",
            stub.hits()
        );
    }

    #[tokio::test]
    async fn backfill_episode_transient_does_not_stamp_definitive_does() {
        // Finding #1 at the episode negcache: a matched+rated show with an
        // untitled (DUE) episode. A 5xx on the per-episode fetch is transient and
        // must leave tmdb_lookup_attempts at 0; a 404 is a definitive miss and
        // stamps it to 1.
        let path = "/lib/The Office/The Office S01E01.mkv";
        let parsed = ParsedName::Episode {
            show: "The Office".into(),
            season: 1,
            episode: 1,
        };

        // Transient 502 → no stamp.
        let db = Db::connect_memory().await.unwrap();
        let (show_id, _) = seed_enriched_show_episode(&db, "The Office", path, false).await;
        let stub = crate::tmdb::stub::StubServer::start(|_| (502, "{}".to_string()));
        let tmdb = TmdbClient::with_base(Some("k".into()), stub.base.clone());
        backfill_metadata(&db, path, &parsed, &tmdb).await.unwrap();
        let attempts: i64 = sqlx::query_scalar(
            "SELECT tmdb_lookup_attempts FROM episodes WHERE show_id = ? AND season = 1 AND episode = 1",
        )
        .bind(show_id)
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(
            attempts, 0,
            "transient episode 5xx must NOT stamp the negcache"
        );
        assert!(stub.hit_count_containing("/episode/") >= 1);

        // Definitive 404 → stamp.
        let db2 = Db::connect_memory().await.unwrap();
        let (show_id2, _) = seed_enriched_show_episode(&db2, "The Office", path, false).await;
        let stub2 = crate::tmdb::stub::StubServer::start(|_| (404, "{}".to_string()));
        let tmdb2 = TmdbClient::with_base(Some("k".into()), stub2.base.clone());
        backfill_metadata(&db2, path, &parsed, &tmdb2)
            .await
            .unwrap();
        let attempts2: i64 = sqlx::query_scalar(
            "SELECT tmdb_lookup_attempts FROM episodes WHERE show_id = ? AND season = 1 AND episode = 1",
        )
        .bind(show_id2)
        .fetch_one(&db2.pool)
        .await
        .unwrap();
        assert_eq!(
            attempts2, 1,
            "definitive episode 404 must stamp the negcache"
        );
    }

    #[tokio::test]
    async fn backfill_metadata_unknown_path_is_noop() {
        // An unchanged file with no stored media_files row (shouldn't happen,
        // but must not panic or error) backfills nothing.
        let db = Db::connect_memory().await.unwrap();
        let parsed = ParsedName::Episode {
            show: "Ghost".into(),
            season: 1,
            episode: 1,
        };
        let did = backfill_metadata(&db, "/lib/missing.mkv", &parsed, &no_tmdb())
            .await
            .unwrap();
        assert!(!did);
        assert_eq!(count(&db, "episodes").await, 0);
    }

    #[tokio::test]
    async fn join_scan_contains_a_panicking_task() {
        // A panic inside the scan pass must come back as a plain Err so the
        // callers' `scanning`-flag cleanup always runs (it would otherwise
        // wedge `POST /scan` at 409 forever).
        let handle = tokio::spawn(async { panic!("synthetic scan panic") });
        let err = join_scan(handle)
            .await
            .expect_err("a panicking scan task must surface as Err");
        assert!(
            err.to_string().contains("panicked"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn extras_dirs_are_skipped_by_path_component() {
        let root = Path::new("/media/Movies");
        for p in [
            "/media/Movies/Forgetting Sarah Marshall (2008)/Featurettes/Trailer.mkv",
            "/media/Movies/Some Movie (2002)/Plex Versions/Optimized for TV/Some Movie.mp4",
            "/media/Movies/Some Movie (2002)/Behind The Scenes/clip.mkv",
            "/media/Movies/Some Movie (2002)/extras/thing.mkv",
            "/media/Movies/.quarantine/Season 2/ep.avi",
            "/media/Movies/Some Movie (2002)/.grab/thing.mkv",
            "/media/Movies/Some Movie (2002)/BDMV/STREAM/00001.m2ts",
        ] {
            assert!(in_extras_dir(Path::new(p), root), "should skip: {p}");
        }
        for p in [
            "/media/Movies/Aladdin (2019)/Aladdin.2019.2160p.mkv",
            // The filename itself is never checked — only directories.
            "/media/Movies/Trailers (2021)/Trailer.mkv",
            "/media/Movies/The Sample Movie (1999)/sample movie.mkv",
            // A dotted title or filename is not a hidden directory.
            "/media/Movies/St. Elmo's Fire (1985)/.hidden-name.mkv",
        ] {
            // "Trailers (2021)" is not an exact component match; a title dir
            // merely CONTAINING an extras word must not be skipped.
            assert!(!in_extras_dir(Path::new(p), root), "should keep: {p}");
        }
        // TV: season-0 "Specials" must never be skipped.
        let tv_root = Path::new("/media/tv_shows");
        assert!(!in_extras_dir(
            Path::new("/media/tv_shows/Doctor Who/Specials/ep.mkv"),
            tv_root
        ));
    }

    #[test]
    fn is_video_file_recognizes_extensions() {
        assert!(is_video_file("movie.mkv"));
        assert!(is_video_file("clip.mp4"));
        assert!(is_video_file("UPPER.MKV"));
        assert!(is_video_file("Trailer.MP4"));
        assert!(is_video_file("Film.2006.BluRay.1080p.DTS-MA.m2ts"));
        assert!(!is_video_file("subtitles.srt"));
        assert!(!is_video_file("notes.txt"));
        assert!(!is_video_file("metadata.nfo"));
        assert!(!is_video_file("noextension"));
    }

    // ── scan_once fixture harness ─────────────────────────────────────────
    //
    // These tests drive the real `scan_once` WalkDir walk end-to-end against a
    // synthetic on-disk library, locking in the documented success criterion at
    // the top of this file ("a 100-file fixture library scans in < 5s"). The
    // lower-level tests above call `index_file`/`backfill` directly and never
    // exercise the walk, the `is_video_file` filter, or the
    // `files_seen`/`errors` accounting.
    //
    // CRITICAL: `scan_once` calls `probe::ffprobe` on every NEW video file, and
    // ffprobe is a real external binary that may be absent in CI (and cannot
    // probe empty files anyway). On a probe failure the code does
    // `warn + errors += 1 + continue`. So these assertions target only
    // counters that are deterministic regardless of whether ffprobe exists:
    // `files_seen` (incremented before any probe, once per `is_video_file`
    // match) is the reliable target. We do NOT assert indexed movie/episode
    // counts, which depend on ffprobe succeeding.

    use crate::filename::RootKind;
    use tempfile::tempdir;

    /// Build a synthetic library under `dir`: `n_videos` empty video files with
    /// realistic movie/episode names cycling through `VIDEO_EXTENSIONS`, spread
    /// across nested subdirectories to prove recursion, plus `n_decoys`
    /// non-video files and an empty subdir to prove the `is_video_file` filter
    /// and the `is_file()` check exclude them.
    fn build_synthetic_library(dir: &std::path::Path, n_videos: usize, n_decoys: usize) {
        use std::fs::{File, create_dir_all};

        // A couple of nested subdirs so the walk has to recurse.
        let sub_a = dir.join("Movies");
        let sub_b = dir.join("Shows").join("Season 01");
        create_dir_all(&sub_a).unwrap();
        create_dir_all(&sub_b).unwrap();
        // An empty subdir that must be skipped (not a file).
        create_dir_all(dir.join("empty_dir")).unwrap();

        for i in 0..n_videos {
            let ext = VIDEO_EXTENSIONS[i % VIDEO_EXTENSIONS.len()];
            // Alternate movie-style and episode-style names, and alternate the
            // target subdirectory so recursion is exercised.
            let (name, target) = if i % 2 == 0 {
                (format!("Blade Runner {i} (1982).{ext}"), &sub_a)
            } else {
                let season = (i % 3) + 1;
                let episode = (i % 9) + 1;
                (format!("Show {i} S{season:02}E{episode:02}.{ext}"), &sub_b)
            };
            File::create(target.join(name)).unwrap();
        }

        // Decoys: non-video files plus a `.partial` (a video ext with a trailing
        // suffix, which must NOT match). Cycle through a few extensions.
        let decoy_exts = ["nfo", "srt", "txt", "jpg", "mkv.partial"];
        for i in 0..n_decoys {
            let ext = decoy_exts[i % decoy_exts.len()];
            File::create(sub_a.join(format!("decoy_{i}.{ext}"))).unwrap();
        }
    }

    #[tokio::test]
    async fn scan_once_walks_synthetic_library_and_counts_only_videos() {
        let tmp = tempdir().unwrap();
        build_synthetic_library(tmp.path(), 12, 8);
        let db = Db::connect_memory().await.unwrap();
        let roots = vec![LibraryRoot {
            path: tmp.path().to_path_buf(),
            kind: RootKind::Movies,
        }];
        let report = scan_once(&db, &roots, &no_tmdb()).await.unwrap();
        // Only the 12 video files are seen; the 8 decoys and the directories
        // (including the empty one) are filtered out before the counter. This
        // is the core, ffprobe-independent assertion.
        assert_eq!(report.files_seen, 12);
    }

    #[tokio::test]
    async fn scan_once_skips_unchanged_files_on_rescan() {
        // Proves the skip-unchanged fast path: when a media_files row already
        // matches the on-disk `(path, size_bytes, mtime)`, the scanner takes the
        // probe-FREE backfill branch and `continue`s — no ffprobe call. We
        // pre-seed rows whose path/size/mtime EXACTLY match the fixture files
        // (replicating `file_stat`'s RFC3339 mtime format), then assert the
        // first scan is all-skips: `files_seen == video count` and `errors == 0`
        // (a probe attempt on an empty file would otherwise bump `errors`).
        let tmp = tempdir().unwrap();
        build_synthetic_library(tmp.path(), 6, 3);
        let db = Db::connect_memory().await.unwrap();

        // Pre-seed a matching media_files row for every on-disk video file using
        // the SAME size + mtime the scanner will compute, so the
        // `prev_size == size_bytes && prev_mtime == mtime` skip branch fires.
        for entry in WalkDir::new(tmp.path()).follow_links(true) {
            let entry = entry.unwrap();
            if !entry.file_type().is_file() {
                continue;
            }
            let name = entry.file_name().to_str().unwrap();
            if !is_video_file(name) {
                continue;
            }
            let path = entry.path();
            let (size_bytes, mtime) = file_stat(path).unwrap();
            sqlx::query(
                "INSERT INTO media_files \
                 (path, size_bytes, mtime, container, duration_secs, video_codec, \
                  video_height, video_profile, hdr_format, audio_tracks_json, \
                  subtitle_tracks_json, scanned_at) \
                 VALUES (?, ?, ?, 'mkv', 1, 'h264', 1080, NULL, NULL, '[]', '[]', 't')",
            )
            .bind(path.to_str().unwrap())
            .bind(size_bytes)
            .bind(&mtime)
            .execute(&db.pool)
            .await
            .unwrap();
        }

        let roots = vec![LibraryRoot {
            path: tmp.path().to_path_buf(),
            kind: RootKind::Auto,
        }];
        let report = scan_once(&db, &roots, &no_tmdb()).await.unwrap();
        // Every video file matched an unchanged row, so the probe-free backfill
        // branch was taken for all of them: no ffprobe, hence no probe errors.
        assert_eq!(report.files_seen, 6);
        assert_eq!(
            report.errors, 0,
            "unchanged files must take the probe-free skip path (no ffprobe, no errors)"
        );
        // No new files were probed/indexed on this all-unchanged pass.
        assert_eq!(report.files_added, 0);
        assert_eq!(report.files_updated, 0);
    }

    /// A stub "ffprobe" that appends one line to `counter` per invocation and
    /// exits 1, modeling a persistently-failing (corrupt/truncated) file so the
    /// probe negcache can be observed by counting invocations across scans.
    #[cfg(unix)]
    fn write_counting_failing_probe_stub(
        dir: &std::path::Path,
        counter: &std::path::Path,
    ) -> std::path::PathBuf {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        let p = dir.join("ffprobe_fail_stub.sh");
        let mut f = std::fs::File::create(&p).unwrap();
        writeln!(
            f,
            "#!/bin/sh\nprintf 'x\\n' >> \"{}\"\nexit 1",
            counter.display()
        )
        .unwrap();
        f.sync_all().unwrap();
        drop(f);
        let mut perms = std::fs::metadata(&p).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&p, perms).unwrap();
        p
    }

    /// A closed share is named in the report, and the films in it come back as
    /// soon as the permissions are fixed: same size and mtime, so a cached
    /// probe failure would hide them for a month.
    #[tokio::test]
    #[cfg(unix)]
    async fn unreadable_films_are_named_and_return_once_readable() {
        use std::os::unix::fs::PermissionsExt;
        let chmod = |p: &std::path::Path, mode| {
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap()
        };
        let lib = tempdir().unwrap();
        let closed = lib.path().join("Closed");
        std::fs::create_dir(&closed).unwrap();
        let film = lib.path().join("Night Harbor (2019).mkv");
        std::fs::write(&film, b"film").unwrap();
        chmod(&film, 0o000);
        chmod(&closed, 0o000);
        if std::fs::File::open(&film).is_ok() {
            return; // root reads everything
        }
        let counter = lib.path().join("probes");
        let stub = write_counting_failing_probe_stub(lib.path(), &counter);
        let db = Db::connect_memory().await.unwrap();
        let roots = vec![LibraryRoot {
            path: lib.path().to_path_buf(),
            kind: RootKind::Movies,
        }];
        let scan = || async {
            scan_once_with_probe_bin(&db, &roots, &no_tmdb(), stub.to_str().unwrap()).await
        };
        let r = scan().await.unwrap();
        chmod(&closed, 0o755);
        assert_eq!((r.unreadable, r.probe_failures), (2, 0));
        assert_eq!(r.unreadable_sample.as_deref(), closed.to_str());
        assert!(!counter.exists());

        chmod(&film, 0o644);
        let r = scan().await.unwrap();
        assert_eq!((r.unreadable, r.probe_failures), (0, 1), "probed at once");
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn probe_failure_is_negcached_surfaced_and_reprobed_on_reencode() {
        // Finding #84: a file whose ffprobe fails must (a) be surfaced by path in
        // the ScanReport, (b) NOT be re-probed on the next unchanged scan (the
        // per-scan storm on the 11 corrupt rips), and (c) be re-probed once it is
        // re-encoded (changed size/mtime).
        let lib = tempdir().unwrap();
        let stubdir = tempdir().unwrap();
        let counter = stubdir.path().join("invocations");
        let video = lib.path().join("Corrupt Movie (2020).mkv");
        std::fs::write(&video, b"bad").unwrap();
        let stub = write_counting_failing_probe_stub(stubdir.path(), &counter);
        let stub_bin = stub.to_str().unwrap();
        let db = Db::connect_memory().await.unwrap();
        let roots = vec![LibraryRoot {
            path: lib.path().to_path_buf(),
            kind: RootKind::Movies,
        }];
        let invocations = |c: &std::path::Path| -> usize {
            std::fs::read_to_string(c)
                .map(|s| s.lines().count())
                .unwrap_or(0)
        };

        // (1) First scan: probe fails, the path is surfaced, stub invoked once.
        let r1 = scan_once_with_probe_bin(&db, &roots, &no_tmdb(), stub_bin)
            .await
            .unwrap();
        assert_eq!(r1.probe_failures, 1, "probe failure must be counted");
        assert!(
            r1.probe_failed_paths
                .iter()
                .any(|p| p.ends_with("Corrupt Movie (2020).mkv")),
            "the failing path must be surfaced, got {:?}",
            r1.probe_failed_paths
        );
        assert_eq!(invocations(&counter), 1, "first scan probes once");

        // (2) Second scan, file unchanged: NOT re-probed, but still surfaced.
        let r2 = scan_once_with_probe_bin(&db, &roots, &no_tmdb(), stub_bin)
            .await
            .unwrap();
        assert_eq!(
            invocations(&counter),
            1,
            "an unchanged failing file must NOT be re-probed within the cooldown"
        );
        assert_eq!(
            r2.probe_failures, 1,
            "the file stays surfaced from the negcache even without a re-probe"
        );

        // (3) Re-encode (size changes) → probed again immediately.
        std::fs::write(&video, b"a longer set of different bytes now").unwrap();
        scan_once_with_probe_bin(&db, &roots, &no_tmdb(), stub_bin)
            .await
            .unwrap();
        assert_eq!(
            invocations(&counter),
            2,
            "a re-encoded file (new size/mtime) must be re-probed immediately"
        );
    }

    #[tokio::test]
    async fn scan_prunes_deleted_files_and_reaps_orphan_watch_state() {
        // A row whose file vanished from disk must be removed at the end of
        // the pass (cascading its movie), and the watch state that pointed at
        // it reaped — while the surviving title's row and watch state stay.
        let tmp = tempdir().unwrap();
        let kept_path = tmp.path().join("Kept Movie (2020).mkv");
        std::fs::write(&kept_path, b"bytes").unwrap();
        let db = Db::connect_memory().await.unwrap();

        // Seed the surviving file with its EXACT on-disk stat so the scan
        // takes the probe-free skip branch (no real ffprobe needed).
        let (size, mtime) = file_stat(&kept_path).unwrap();
        sqlx::query(
            "INSERT INTO media_files \
             (path, size_bytes, mtime, container, duration_secs, video_codec, \
              video_height, video_profile, hdr_format, audio_tracks_json, \
              subtitle_tracks_json, scanned_at) \
             VALUES (?, ?, ?, 'mkv', 1, 'h264', 1080, NULL, NULL, '[]', '[]', 't')",
        )
        .bind(kept_path.to_str().unwrap())
        .bind(size)
        .bind(&mtime)
        .execute(&db.pool)
        .await
        .unwrap();
        let kept_file: i64 = sqlx::query_scalar("SELECT id FROM media_files WHERE path = ?")
            .bind(kept_path.to_str().unwrap())
            .fetch_one(&db.pool)
            .await
            .unwrap();
        upsert_movie(&db, "Kept Movie", Some(2020), kept_file, "t", None)
            .await
            .unwrap();

        // A second row whose path never existed on disk (a deleted file).
        let gone_path = tmp.path().join("Gone Movie (2019).mkv");
        let gone_file = seed_media_file(&db, gone_path.to_str().unwrap()).await;
        upsert_movie(&db, "Gone Movie", Some(2019), gone_file, "t", None)
            .await
            .unwrap();

        // A third row that still exists on disk but sits in a hidden
        // (quarantine) dir the walk now skips — indexed before the skip.
        let hidden_dir = tmp.path().join(".quarantine");
        std::fs::create_dir(&hidden_dir).unwrap();
        let hidden_path = hidden_dir.join("Hidden Movie (2018).mkv");
        std::fs::write(&hidden_path, b"bytes").unwrap();
        let hidden_file = seed_media_file(&db, hidden_path.to_str().unwrap()).await;
        upsert_movie(&db, "Hidden Movie", Some(2018), hidden_file, "t", None)
            .await
            .unwrap();

        let (kept_movie, gone_movie): (i64, i64) = {
            let k: i64 = sqlx::query_scalar("SELECT id FROM movies WHERE file_id = ?")
                .bind(kept_file)
                .fetch_one(&db.pool)
                .await
                .unwrap();
            let g: i64 = sqlx::query_scalar("SELECT id FROM movies WHERE file_id = ?")
                .bind(gone_file)
                .fetch_one(&db.pool)
                .await
                .unwrap();
            (k, g)
        };
        for movie_id in [kept_movie, gone_movie] {
            sqlx::query(
                "INSERT INTO media_watch_state \
                 (sub, media_kind, media_id, position_secs, watched_at, completed) \
                 VALUES ('plex:1', 'movie', ?, 10, 't', 0)",
            )
            .bind(movie_id)
            .execute(&db.pool)
            .await
            .unwrap();
        }

        let roots = vec![LibraryRoot {
            path: tmp.path().to_path_buf(),
            kind: RootKind::Movies,
        }];
        let report = scan_once(&db, &roots, &no_tmdb()).await.unwrap();

        assert_eq!(
            report.files_removed, 2,
            "the deleted file's and the hidden-dir file's rows are pruned"
        );
        assert_eq!(
            report.watch_orphans_removed, 1,
            "the orphaned watch row is reaped"
        );
        assert_eq!(count(&db, "media_files").await, 1);
        assert_eq!(count(&db, "movies").await, 1, "cascade removed the movie");
        let surviving_watch: i64 =
            sqlx::query_scalar("SELECT media_id FROM media_watch_state WHERE media_kind='movie'")
                .fetch_one(&db.pool)
                .await
                .unwrap();
        assert_eq!(
            surviving_watch, kept_movie,
            "the surviving title's watch state stays"
        );
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn scan_counts_non_utf8_video_names_without_failing_prune() {
        // A video file with a non-UTF-8 name cannot be indexed (paths are
        // stored as TEXT) but used to vanish silently. It must be counted in
        // files_skipped_non_utf8, must NOT bump errors, and must NOT
        // disqualify the root from the missing-file prune (the condition is
        // permanent, not a transient I/O failure).
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let tmp = tempdir().unwrap();
        // Invalid UTF-8 byte in the stem; extension still reads ".mkv".
        // APFS/HFS+ (macOS) reject non-UTF-8 names outright (EILSEQ), so the
        // full scenario is only constructible on Linux filesystems — exactly
        // where prod (NAS, ext4/xfs in Docker) runs and where CI executes.
        // On a UTF-8-enforcing FS, degrade to proving the healthy-prune half.
        let bad_name = OsStr::from_bytes(b"caf\xff (2020).mkv");
        let non_utf8_supported = std::fs::write(tmp.path().join(bad_name), b"bytes").is_ok();
        if non_utf8_supported {
            // Non-video non-UTF-8 junk stays silent (no count).
            let bad_junk = OsStr::from_bytes(b"junk\xff.nfo");
            std::fs::write(tmp.path().join(bad_junk), b"x").unwrap();
        }

        let db = Db::connect_memory().await.unwrap();
        // Explicitly empty on filesystems which cannot create the invalid name.
        std::fs::write(tmp.path().join(prune::CONFIRM), "").unwrap();
        // A vanished row under the same root: prune must still fire.
        let gone = tmp.path().join("Gone (2019).mkv");
        let gone_file = seed_media_file(&db, gone.to_str().unwrap()).await;
        upsert_movie(&db, "Gone", Some(2019), gone_file, "t", None)
            .await
            .unwrap();

        let roots = vec![LibraryRoot {
            path: tmp.path().to_path_buf(),
            kind: RootKind::Movies,
        }];
        let report = scan_once(&db, &roots, &no_tmdb()).await.unwrap();

        if non_utf8_supported {
            assert_eq!(
                report.files_skipped_non_utf8, 1,
                "the non-utf8 VIDEO file is counted (junk is not)"
            );
        } else {
            eprintln!("filesystem enforces UTF-8 names; non-utf8 half skipped");
        }
        assert_eq!(report.errors, 0, "non-utf8 is a skip stat, not an error");
        assert_eq!(
            report.files_removed, 1,
            "the root stays prune-healthy despite the non-utf8 skip"
        );
    }

    #[tokio::test]
    async fn scan_surfaces_reversed_corrupt_basenames_for_library_health() {
        // S0 item 5: a byte/char-reversed basename (upstream-renamer corruption,
        // e.g. Sons of Anarchy's byte-reversed final season) is correctly
        // refused by classify() and produces no episode row — but it used to
        // vanish silently, the only trace a WARN in ephemeral container logs.
        // The scan report must now COUNT it and sample its path so a
        // library-health view (GET /scan/status → last_report) can surface the
        // rename-on-disk-and-rescan action. Counted in the walk phase, so the
        // assertion is ffprobe-independent (empty fixtures fail to probe, which
        // only bumps `errors` — deliberately not asserted here).
        let tmp = tempdir().unwrap();
        let shows = tmp.path().join("Sons of Anarchy");
        std::fs::create_dir_all(&shows).unwrap();
        // "Sons of Anarchy S07E010.mkv" with the stem byte-reversed (extension
        // left intact by the renamer): the forward name misses every episode
        // regex, but the reversed stem matches SxxExx — exactly what
        // is_corrupt_reversed detects.
        let reversed = shows.join("010E70S yhcranA fo snoS.mkv");
        std::fs::write(&reversed, b"bytes").unwrap();
        // A healthy sibling proves only the corrupt file is flagged.
        let healthy = shows.join("Sons of Anarchy S01E01.mkv");
        std::fs::write(&healthy, b"bytes").unwrap();

        let db = Db::connect_memory().await.unwrap();
        let roots = vec![LibraryRoot {
            path: tmp.path().to_path_buf(),
            kind: RootKind::Shows,
        }];
        let report = scan_once(&db, &roots, &no_tmdb()).await.unwrap();

        assert_eq!(report.files_seen, 2, "both files are walked");
        assert_eq!(
            report.files_refused_corrupt, 1,
            "exactly the reversed basename is flagged as corrupt"
        );
        assert_eq!(report.refused_corrupt_paths.len(), 1);
        assert!(
            report.refused_corrupt_paths[0].contains("010E70S yhcranA fo snoS"),
            "the offending path is surfaced for the operator: {:?}",
            report.refused_corrupt_paths
        );
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn scan_skips_symlinks_escaping_all_roots() {
        // Consistency with stream_file: a symlinked file whose canonical path
        // escapes every library root would be indexed by the scanner but
        // refused by path_within_roots at stream time — a permanently
        // unplayable row. The scanner must skip (and count) it, while a
        // symlink resolving WITHIN a root stays indexable.
        let root = tempdir().unwrap();
        let outside = tempdir().unwrap();

        // A real, in-root file (seeded as unchanged so no ffprobe is needed).
        let real = root.path().join("Inside (2020).mkv");
        std::fs::write(&real, b"bytes").unwrap();
        // An in-root symlink to an in-root target: allowed.
        let in_link = root.path().join("Also Inside (2021).mkv");
        std::os::unix::fs::symlink(&real, &in_link).unwrap();
        // An in-root symlink escaping to a file outside every root: skipped.
        let escapee_target = outside.path().join("Escapee (2022).mkv");
        std::fs::write(&escapee_target, b"bytes").unwrap();
        let escapee = root.path().join("Escapee (2022).mkv");
        std::os::unix::fs::symlink(&escapee_target, &escapee).unwrap();

        let db = Db::connect_memory().await.unwrap();
        for p in [&real, &in_link] {
            let (size, mtime) = file_stat(p).unwrap();
            sqlx::query(
                "INSERT INTO media_files \
                 (path, size_bytes, mtime, container, duration_secs, video_codec, \
                  video_height, video_profile, hdr_format, audio_tracks_json, \
                  subtitle_tracks_json, scanned_at) \
                 VALUES (?, ?, ?, 'mkv', 1, 'h264', 1080, NULL, NULL, '[]', '[]', 't')",
            )
            .bind(p.to_str().unwrap())
            .bind(size)
            .bind(&mtime)
            .execute(&db.pool)
            .await
            .unwrap();
        }

        let roots = vec![LibraryRoot {
            path: root.path().to_path_buf(),
            kind: RootKind::Movies,
        }];
        let report = scan_once(&db, &roots, &no_tmdb()).await.unwrap();

        assert_eq!(report.files_seen, 3, "all three candidates are walked");
        assert_eq!(
            report.files_skipped_outside_roots, 1,
            "exactly the escaping symlink is skipped"
        );
        let escapee_rows: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM media_files WHERE path LIKE '%Escapee%'")
                .fetch_one(&db.pool)
                .await
                .unwrap();
        assert_eq!(escapee_rows, 0, "the escapee must not be indexed");
        // The in-root rows survive (the escapee skip must not poison prune).
        assert_eq!(count(&db, "media_files").await, 2);
    }

    #[tokio::test]
    async fn scan_with_missing_root_never_prunes() {
        // REGRESSION: an unmounted/missing MEDIA_LIBRARY_PATHS volume must not
        // be read as "every file was deleted". A configured root whose
        // directory does not exist enumerates 0 files; pruning against that
        // view used to delete EVERY media_files row, cascade movies/episodes,
        // and let the watch-state GC reap all progress.
        let db = Db::connect_memory().await.unwrap();
        let gone_root = std::path::PathBuf::from("/definitely-not-mounted-eex-test");
        let file_id =
            seed_media_file(&db, "/definitely-not-mounted-eex-test/Movie (2020).mkv").await;
        upsert_movie(&db, "Movie", Some(2020), file_id, "t", None)
            .await
            .unwrap();
        let movie_id: i64 = sqlx::query_scalar("SELECT id FROM movies WHERE file_id = ?")
            .bind(file_id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO media_watch_state \
             (sub, media_kind, media_id, position_secs, watched_at, completed) \
             VALUES ('plex:1', 'movie', ?, 10, 't', 0)",
        )
        .bind(movie_id)
        .execute(&db.pool)
        .await
        .unwrap();

        let roots = vec![LibraryRoot {
            path: gone_root,
            kind: RootKind::Movies,
        }];
        let report = scan_once(&db, &roots, &no_tmdb()).await.unwrap();

        assert_eq!(report.files_removed, 0, "missing root must prune nothing");
        assert_eq!(report.watch_orphans_removed, 0, "watch state must survive");
        assert!(
            report.errors >= 1,
            "the skipped root is surfaced as an error"
        );
        assert_eq!(count(&db, "media_files").await, 1);
        assert_eq!(count(&db, "movies").await, 1);
        assert_eq!(count(&db, "media_watch_state").await, 1);
    }

    #[tokio::test]
    async fn scan_holds_empty_root_until_media_returns_or_removal_is_confirmed() {
        let db = Db::connect_memory().await.unwrap();
        let parent = tempdir().unwrap();
        let mount = parent.path().join("Movies");
        std::fs::create_dir(&mount).unwrap();
        let title = mount.join("Ocean (2018).mkv");
        let file_id = seed_media_file(&db, title.to_str().unwrap()).await;
        upsert_movie(&db, "Ocean", Some(2018), file_id, "t", None)
            .await
            .unwrap();
        sqlx::query("INSERT INTO media_watch_state(sub,media_kind,media_id,position_secs,watched_at) SELECT 'plex:1','movie',id,27,'t' FROM movies")
            .execute(&db.pool).await.unwrap();
        let roots = [LibraryRoot {
            path: mount.clone(),
            kind: RootKind::Movies,
        }];
        // A mount point may contain NAS metadata even while the share is gone.
        std::fs::write(mount.join("notes.txt"), "empty").unwrap();
        for _ in 0..2 {
            let report = scan_once(&db, &roots, &no_tmdb()).await.unwrap();
            assert_eq!((report.files_removed, report.watch_orphans_removed), (0, 0));
        }
        std::fs::write(&title, b"fixture").unwrap();
        scan_once(&db, &roots, &no_tmdb()).await.unwrap();
        let saved: (i64,i64) = sqlx::query_as(
            "SELECT file_id,position_secs FROM movies m JOIN media_watch_state w ON m.id=w.media_id"
        ).fetch_one(&db.pool).await.unwrap();
        assert_eq!(saved, (file_id, 27));
        std::fs::remove_file(title).unwrap();
        std::fs::write(mount.join(".emerald-prune-missing"), "").unwrap();
        let report = scan_once(&db, &roots, &no_tmdb()).await.unwrap();
        assert_eq!((report.files_removed, report.watch_orphans_removed), (1, 1));
    }

    #[tokio::test]
    async fn scan_prunes_only_under_healthy_roots() {
        // Mixed config: one healthy root with a genuinely deleted file, one
        // missing root with intact rows. Exactly the healthy root's vanished
        // file is pruned; the missing root's catalog is untouched.
        let tmp = tempdir().unwrap();
        let db = Db::connect_memory().await.unwrap();

        // The last file in this root was deliberately removed.
        std::fs::write(tmp.path().join(prune::CONFIRM), "").unwrap();
        let gone_path = tmp.path().join("Deleted (2019).mkv");
        let gone_file = seed_media_file(&db, gone_path.to_str().unwrap()).await;
        upsert_movie(&db, "Deleted", Some(2019), gone_file, "t", None)
            .await
            .unwrap();

        // Missing root: a row that must survive.
        let kept_file = seed_media_file(&db, "/unmounted-eex-test/Kept (2021).mkv").await;
        upsert_movie(&db, "Kept", Some(2021), kept_file, "t", None)
            .await
            .unwrap();

        let roots = vec![
            LibraryRoot {
                path: tmp.path().to_path_buf(),
                kind: RootKind::Movies,
            },
            LibraryRoot {
                path: std::path::PathBuf::from("/unmounted-eex-test"),
                kind: RootKind::Movies,
            },
        ];
        let report = scan_once(&db, &roots, &no_tmdb()).await.unwrap();

        assert_eq!(
            report.files_removed, 1,
            "exactly the healthy root's deleted file is pruned"
        );
        let remaining: Vec<String> = sqlx::query_scalar("SELECT path FROM media_files")
            .fetch_all(&db.pool)
            .await
            .unwrap();
        assert_eq!(remaining, vec!["/unmounted-eex-test/Kept (2021).mkv"]);
        assert_eq!(count(&db, "movies").await, 1);
    }

    #[tokio::test]
    async fn scan_with_no_roots_never_prunes() {
        // Empty roots (dev/tests) must never trigger the reconciliation pass —
        // otherwise a misconfigured deploy with MEDIA_LIBRARY_PATHS unset
        // would empty the entire library DB on its first scan.
        let db = Db::connect_memory().await.unwrap();
        let file_id = seed_media_file(&db, "/lib/not-on-this-machine.mkv").await;
        upsert_movie(&db, "Phantom", None, file_id, "t", None)
            .await
            .unwrap();

        let report = scan_once(&db, &[], &no_tmdb()).await.unwrap();
        assert_eq!(report.files_removed, 0);
        assert_eq!(count(&db, "media_files").await, 1);
        assert_eq!(count(&db, "movies").await, 1);
    }

    #[tokio::test]
    async fn scan_handles_rename_as_prune_plus_add() {
        // A successfully indexed replacement makes this a normal rename. A
        // failed probe must not justify deleting the last indexed file.
        let tmp = tempdir().unwrap();
        let new_path = tmp.path().join("Renamed (2021).mkv");
        std::fs::write(&new_path, b"bytes").unwrap();
        let db = Db::connect_memory().await.unwrap();

        let old_file =
            seed_media_file(&db, tmp.path().join("Old (2021).mkv").to_str().unwrap()).await;
        upsert_movie(&db, "Old", Some(2021), old_file, "t", None)
            .await
            .unwrap();

        let roots = vec![LibraryRoot {
            path: tmp.path().to_path_buf(),
            kind: RootKind::Movies,
        }];
        let failed = scan_once_with_probe_bin(&db, &roots, &no_tmdb(), "/no/such/probe")
            .await
            .unwrap();
        assert_eq!(
            failed.files_removed, 0,
            "an unverified replacement cannot evict the only movie"
        );
        let (size, mtime) = file_stat(&new_path).unwrap();
        let new_id = seed_media_file(&db, new_path.to_str().unwrap()).await;
        sqlx::query("UPDATE media_files SET size_bytes=?,mtime=? WHERE id=?")
            .bind(size)
            .bind(mtime)
            .bind(new_id)
            .execute(&db.pool)
            .await
            .unwrap();
        upsert_movie(&db, "Renamed", Some(2021), new_id, "t", None)
            .await
            .unwrap();
        let report = scan_once(&db, &roots, &no_tmdb()).await.unwrap();
        assert_eq!(report.files_seen, 1, "the renamed file is walked");
        assert_eq!(report.files_removed, 1, "the old path's row is pruned");
        let old_rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM media_files WHERE path = ?")
            .bind(tmp.path().join("Old (2021).mkv").to_str().unwrap())
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(old_rows, 0);
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn scan_once_100_file_library_within_perf_budget() {
        // Regression guard for the stated success criterion (scanner.rs line 11:
        // "a 100-file fixture library scans in < 5s"). Drives the REAL scan_once
        // orchestration end-to-end — walk + stat + skip-check + classify + the
        // movie/episode upserts + prune/GC reconciliation — over a 100-file
        // library. A deterministic ffprobe stub stands in for the binary so
        // every file actually PROBES + INDEXES (the bar then covers the DB write
        // path, not just the walk-then-error path empty files would take), and
        // the figure reflects scan_once's own overhead rather than ffprobe's
        // variable decode cost. Runs without real media files or an installed
        // ffprobe, as CI does.
        let stub_dir = tempfile::tempdir().unwrap();
        let stub = crate::probe::write_echoing_stub_path(stub_dir.path());

        let tmp = tempdir().unwrap();
        build_synthetic_library(tmp.path(), 100, 0);
        let db = Db::connect_memory().await.unwrap();
        let roots = vec![LibraryRoot {
            path: tmp.path().to_path_buf(),
            kind: RootKind::Movies,
        }];
        let start = std::time::Instant::now();
        let report = scan_once_with_probe_bin(&db, &roots, &no_tmdb(), stub.to_str().unwrap())
            .await
            .unwrap();
        let elapsed = start.elapsed();
        assert_eq!(report.files_seen, 100, "all 100 videos walked");
        assert_eq!(report.files_added, 100, "all 100 videos probed + indexed");
        assert_eq!(
            report.errors, 0,
            "no probe/index errors on the clean fixture"
        );
        // Wall-clock bound only where the run has the machine to itself: CI sets
        // EEX_PERF_ASSERT to a budget in seconds sized for its runner (the 5s
        // reference figure on the doc line above is for the NAS-class box; a
        // shared 2-4 vCPU runner needs headroom, and the guard exists to catch
        // an O(n^2) or per-file-probe regression, not a 20% drift). Locally, a
        // parallel vitest/cargo run spawning 100 ffprobe stubs under contention
        // blew a fixed bar spuriously, so an unset flag only reports.
        match std::env::var("EEX_PERF_ASSERT")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
        {
            Some(budget_secs) => assert!(
                elapsed < std::time::Duration::from_secs(budget_secs),
                "100-file scan took {elapsed:?} (budget {budget_secs}s; reference bar <5s)"
            ),
            None => {
                eprintln!("perf bound not asserted (EEX_PERF_ASSERT unset); elapsed={elapsed:?}")
            }
        }
    }

    #[test]
    fn is_video_file_filters_extensions() {
        // Pins the filter behavior the harness relies on: known video
        // extensions match (case-insensitively), everything else does not.
        assert!(is_video_file("a.mkv"));
        assert!(is_video_file("A.MP4"));
        assert!(!is_video_file("a.nfo"));
        assert!(!is_video_file("noext"));
        // A trailing `.partial` suffix means the real extension is not a video
        // extension, so it must be excluded.
        assert!(!is_video_file("a.mkv.partial"));
    }

    /// Create a synthetic FLAT library of `n` video files (plus `noise`
    /// non-video sidecar files) under `root`, returning the count of video
    /// files written. Files have real bytes so `file_stat` reports a non-zero
    /// size; the probe itself is driven by the deterministic echoing stub, not
    /// these contents. Distinct from the nested-dir `build_synthetic_library`
    /// used by the scan_once harness above — kept separate to avoid coupling
    /// the throughput benchmark to that harness's directory layout.
    #[cfg(unix)]
    fn build_flat_probe_library(root: &Path, n: usize, noise: usize) -> usize {
        use std::io::Write;
        for i in 0..n {
            let p = root.join(format!("Movie {i} (2020).mkv"));
            let mut f = std::fs::File::create(&p).unwrap();
            f.write_all(b"not real video bytes").unwrap();
        }
        for i in 0..noise {
            let p = root.join(format!("notes_{i}.txt"));
            let mut f = std::fs::File::create(&p).unwrap();
            f.write_all(b"sidecar").unwrap();
        }
        n
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn scan_probe_path_throughput_parametrized() {
        // Real benchmark for the SLOW path: empty-file scans let ffprobe fail
        // fast or be absent, so they never time the spawn+parse cost that
        // dominates a first-time production scan. This drives a SUCCESSFUL
        // ffprobe per file via a deterministic stub, plus the same file_stat +
        // is_video_file walk work production does, so it models the real scan.
        let stub_dir = tempfile::tempdir().unwrap();
        let stub = crate::probe::write_echoing_stub_path(stub_dir.path());

        for &n in &[10usize, 50, 200] {
            let tmp = tempfile::tempdir().unwrap();
            build_flat_probe_library(tmp.path(), n, n / 5);

            let mut probed = 0usize;
            let start = std::time::Instant::now();
            for entry in WalkDir::new(tmp.path()).follow_links(true) {
                let entry = entry.unwrap();
                if !entry.file_type().is_file() {
                    continue;
                }
                let name = entry.file_name().to_str().unwrap();
                if !is_video_file(name) {
                    continue;
                }
                let path = entry.path();
                let _stat = file_stat(path).unwrap();
                let p = crate::probe::ffprobe_with_bin_for_test(stub.to_str().unwrap(), path)
                    .await
                    .expect("stub probe must succeed");
                // Touch a parsed field so the parse is not optimized away.
                assert!(p.video_height.is_some());
                probed += 1;
            }
            let elapsed = start.elapsed();

            assert_eq!(probed, n, "every video file must be probed (n={n})");
            if n == 200 {
                assert!(
                    elapsed < std::time::Duration::from_secs(30),
                    "200-file probe-path scan took {elapsed:?} (regression tripwire)"
                );
            }
        }
    }

    // ── Music ─────────────────────────────────────────────────────────────

    /// A `FileProbe` for an audio file: a duration + the given container-level
    /// tags, no video stream (mirrors what ffprobe reports for a real track).
    fn music_probe(tags: &[(&str, &str)], duration: i64) -> FileProbe {
        FileProbe {
            container: Some("flac".into()),
            duration_secs: Some(duration),
            video_codec: None,
            video_height: None,
            video_profile: None,
            video_codec_tag: None,
            hdr_format: None,
            audio_tracks: vec![AudioTrack {
                index: 0,
                codec: Some("flac".into()),
                channels: Some(2),
                language: None,
                title: None,
            }],
            subtitle_tracks: vec![],
            format_tags: tags
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            chapters: Vec::new(),
        }
    }

    /// An image store for scans whose tests never look at it.
    fn test_images() -> crate::artwork::Store {
        crate::artwork::Store::open(
            std::env::temp_dir().join("media-core-test-images-unused"),
            u64::MAX,
        )
    }

    // ── Photos & audiobooks ────────────────────────────────────────────

    #[test]
    fn image_and_audiobook_extensions_recognized() {
        assert!(is_image_file("IMG_0001.JPG"));
        assert!(is_image_file("pic.heic"));
        assert!(!is_image_file("movie.mkv"));
        assert!(!is_image_file("noext"));
        // m4b is audiobook-only; plain audio counts for audiobooks too.
        assert!(is_audiobook_file("book.m4b"));
        assert!(is_audiobook_file("book.mp3"));
        assert!(!is_audio_file("book.m4b"));
    }

    #[test]
    fn exif_datetime_with_a_non_ascii_tail_is_no_date() {
        // Fuzz regression: byte 19 fell inside the character and panicked.
        for raw in [
            "2023:06:14 10:20:3\u{e9}",
            "2023:06:14 10:20\u{fffd}\u{fffd}",
            "2023:06:14 \u{1F600}\u{1F600}",
        ] {
            assert_eq!(exif_datetime_to_sortable(raw), None, "{raw}");
        }
    }

    #[test]
    fn exif_datetime_converts_to_sortable() {
        assert_eq!(
            exif_datetime_to_sortable("2023:06:14 10:20:30"),
            Some("2023-06-14T10:20:30".to_string())
        );
        assert_eq!(exif_datetime_to_sortable("garbage"), None);
        assert_eq!(exif_datetime_to_sortable("2023-06-14 10:20:30"), None);
        assert_eq!(exif_datetime_to_sortable(""), None);
    }

    /// Smallest JPEG kamadak-exif will parse: an SOI marker, an APP1 segment
    /// holding `"Exif\0\0"` and a TIFF block, then EOI. Hand-assembled so the
    /// test drives the real container/EXIF decode rather than a mocked
    /// `Field`. IFD0 carries `DateTime`, and an `ExifIFDPointer` hangs a
    /// sub-IFD carrying `DateTimeOriginal` plus the pixel dimension tags.
    fn exif_jpeg(datetime: &str, datetime_original: Option<&str>) -> Vec<u8> {
        fn entry(buf: &mut Vec<u8>, tag: u16, kind: u16, count: u32, value: u32) {
            buf.extend_from_slice(&tag.to_le_bytes());
            buf.extend_from_slice(&kind.to_le_bytes());
            buf.extend_from_slice(&count.to_le_bytes());
            buf.extend_from_slice(&value.to_le_bytes());
        }
        let dt = format!("{datetime}\0").into_bytes();
        let dto = datetime_original.map(|s| format!("{s}\0").into_bytes());
        // IFD0 spans 2 + 2*12 + 4 bytes from offset 8; the sub-IFD spans
        // 2 + n*12 + 4 from there, and out-of-line data follows it.
        let sub_ifd_off: u32 = 38;
        let sub_entries: u32 = if dto.is_some() { 3 } else { 2 };
        let data_off: u32 = sub_ifd_off + 2 + sub_entries * 12 + 4;

        let mut tiff = Vec::new();
        tiff.extend_from_slice(b"II");
        tiff.extend_from_slice(&42u16.to_le_bytes());
        tiff.extend_from_slice(&8u32.to_le_bytes());
        tiff.extend_from_slice(&2u16.to_le_bytes()); // IFD0, 2 entries
        entry(&mut tiff, 0x0132, 2, dt.len() as u32, data_off); // DateTime
        entry(&mut tiff, 0x8769, 4, 1, sub_ifd_off); // ExifIFDPointer
        tiff.extend_from_slice(&0u32.to_le_bytes()); // no IFD1
        assert_eq!(tiff.len(), sub_ifd_off as usize, "IFD0 layout drifted");
        tiff.extend_from_slice(&(sub_entries as u16).to_le_bytes());
        if let Some(dto) = &dto {
            // DateTimeOriginal, stored out of line right after DateTime.
            entry(
                &mut tiff,
                0x9003,
                2,
                dto.len() as u32,
                data_off + dt.len() as u32,
            );
        }
        entry(&mut tiff, 0xA002, 4, 1, 1920); // PixelXDimension (inline)
        entry(&mut tiff, 0xA003, 4, 1, 1080); // PixelYDimension (inline)
        tiff.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(tiff.len(), data_off as usize, "sub-IFD layout drifted");
        tiff.extend_from_slice(&dt);
        if let Some(dto) = &dto {
            tiff.extend_from_slice(dto);
        }

        let mut app1 = b"Exif\0\0".to_vec();
        app1.extend_from_slice(&tiff);
        let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xE1];
        jpeg.extend_from_slice(&((app1.len() + 2) as u16).to_be_bytes());
        jpeg.extend_from_slice(&app1);
        jpeg.extend_from_slice(&[0xFF, 0xD9]);
        jpeg
    }

    #[test]
    fn read_photo_meta_reads_taken_at_from_a_real_jpeg() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shot.jpg");
        std::fs::write(
            &path,
            exif_jpeg("2023:06:14 10:20:30", Some("2021:03:04 05:06:07")),
        )
        .unwrap();

        // DateTimeOriginal wins over DateTime, and lands in the sortable
        // shape the photo gallery's ORDER BY COALESCE(taken_at, mtime)
        // relies on. Before the fix this whole field came back None.
        assert_eq!(
            read_photo_meta(&path),
            PhotoMeta {
                taken_at: Some("2021-03-04T05:06:07".to_string()),
                width: Some(1920),
                height: Some(1080),
            }
        );

        // No DateTimeOriginal → fall back to IFD0's DateTime.
        let scan = dir.path().join("scan.jpg");
        std::fs::write(&scan, exif_jpeg("2023:06:14 10:20:30", None)).unwrap();
        assert_eq!(
            read_photo_meta(&scan).taken_at,
            Some("2023-06-14T10:20:30".to_string())
        );

        // A file with no EXIF at all still degrades to defaults, not a panic.
        let bare = dir.path().join("bare.jpg");
        std::fs::write(&bare, [0xFF, 0xD8, 0xFF, 0xD9]).unwrap();
        assert_eq!(read_photo_meta(&bare), PhotoMeta::default());
    }

    /// Pins the trap this bug came from: kamadak-exif holds the raw,
    /// spec-conformant colon-separated bytes, but `display_value()` renders
    /// datetime tags with dash separators. Reading through `display_value()`
    /// is what fed `exif_datetime_to_sortable` a shape it rejected, leaving
    /// `taken_at` NULL for every photo. If a future kamadak-exif changes
    /// either rendering, this test says so instead of the gallery silently
    /// falling back to mtime again.
    #[test]
    fn exif_display_value_reformats_datetimes_but_raw_ascii_does_not() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shot.jpg");
        std::fs::write(
            &path,
            exif_jpeg("2023:06:14 10:20:30", Some("2021:03:04 05:06:07")),
        )
        .unwrap();
        let file = std::fs::File::open(&path).unwrap();
        let mut reader = std::io::BufReader::new(file);
        let exif = exif::Reader::new()
            .read_from_container(&mut reader)
            .unwrap();
        let field = exif
            .get_field(exif::Tag::DateTimeOriginal, exif::In::PRIMARY)
            .expect("fixture carries DateTimeOriginal");

        // The rendering that broke it, and the raw bytes that fix it.
        assert_eq!(field.display_value().to_string(), "2021-03-04 05:06:07");
        assert_eq!(
            exif_field_ascii(field),
            Some("2021:03:04 05:06:07".to_string())
        );
        // Numeric values (the dimension tags) yield None, not a panic.
        let dims = exif
            .get_field(exif::Tag::PixelXDimension, exif::In::PRIMARY)
            .expect("fixture carries PixelXDimension");
        assert_eq!(exif_field_ascii(dims), None);
    }

    #[test]
    fn classify_audiobook_prefers_tags_then_parent_dir() {
        let tags = |pairs: &[(&str, &str)]| -> std::collections::BTreeMap<String, String> {
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };
        let m = classify_audiobook(
            &tags(&[
                ("artist", "Ursula K. Le Guin"),
                ("album", "The Dispossessed"),
            ]),
            "part1",
            Some("SomeDir"),
        );
        assert_eq!(m.author, "Ursula K. Le Guin");
        assert_eq!(m.title, "The Dispossessed");

        // No tags: author falls to the parent dir, title to the stem.
        let m = classify_audiobook(&tags(&[]), "The Left Hand of Darkness", Some("Le Guin"));
        assert_eq!(m.author, "Le Guin");
        assert_eq!(m.title, "The Left Hand of Darkness");

        // Nothing at all: explicit unknowns, never empty strings.
        let m = classify_audiobook(&tags(&[]), "", None);
        assert_eq!(m.author, "Unknown Author");
        assert_eq!(m.title, "Unknown Audiobook");
    }

    #[tokio::test]
    async fn photo_scan_indexes_skips_and_prunes() {
        let db = Db::connect_memory().await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        // Not a real JPEG — EXIF read fails gracefully → NULL meta columns.
        std::fs::write(root.join("a.jpg"), b"not-really-a-jpeg").unwrap();
        std::fs::write(root.join("b.png"), b"fake-png").unwrap();
        std::fs::write(root.join("notes.txt"), b"skipped").unwrap();

        let report = scan_photos_once(&db, std::slice::from_ref(&root), &test_images())
            .await
            .unwrap();
        assert_eq!(report.files_seen, 2);
        assert_eq!(report.files_added, 2);
        assert_eq!(count(&db, "photos").await, 2);

        // Unchanged rescan is a no-op.
        let report = scan_photos_once(&db, std::slice::from_ref(&root), &test_images())
            .await
            .unwrap();
        assert_eq!(report.files_added, 0);
        assert_eq!(report.files_updated, 0);

        // Deleting a file prunes its row (root still healthy).
        std::fs::remove_file(root.join("b.png")).unwrap();
        let report = scan_photos_once(&db, std::slice::from_ref(&root), &test_images())
            .await
            .unwrap();
        assert_eq!(report.files_removed, 1);
        assert_eq!(count(&db, "photos").await, 1);

        // A vanished ROOT must not wipe the catalog.
        drop(dir);
        let report = scan_photos_once(&db, &[root], &test_images())
            .await
            .unwrap();
        assert_eq!(report.files_removed, 0);
        assert_eq!(count(&db, "photos").await, 1);
    }

    #[test]
    fn folder_art_found_case_insensitively() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Cover.JPG"), b"img").unwrap();
        std::fs::write(dir.path().join("notes.txt"), b"x").unwrap();
        let found = find_folder_art(dir.path()).unwrap();
        assert_eq!(found.file_name().unwrap().to_str().unwrap(), "Cover.JPG");

        let empty = tempfile::tempdir().unwrap();
        assert!(find_folder_art(empty.path()).is_none());
    }

    #[tokio::test]
    async fn music_index_records_folder_art_once() {
        let db = Db::connect_memory().await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let art = dir.path().join("cover.jpg");
        std::fs::write(&art, b"img").unwrap();
        let track = dir.path().join("01 Song.flac");
        std::fs::write(&track, b"audio").unwrap();

        let probe = music_probe(&[("artist", "Ghost"), ("album", "Haunt")], 100);
        let art_dir = tempfile::tempdir().unwrap();
        // A stale row for the id the album will get: setting art drops it.
        sqlx::query("INSERT INTO images (key, blurhash) VALUES ('album/1', 'stale')")
            .execute(&db.pool)
            .await
            .unwrap();
        index_music_file(
            &db,
            track.to_str().unwrap(),
            5,
            "t",
            &probe,
            "01 Song",
            Some((art_dir.path(), &test_images())),
        )
        .await
        .unwrap();

        let stored: Option<String> = sqlx::query_scalar("SELECT art_path FROM albums LIMIT 1")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(stored.as_deref(), art.to_str());
        let stale: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM images")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(stale, 0);
        // No embedded art + already-set art → a rescan never overwrites.
        index_music_file(
            &db,
            track.to_str().unwrap(),
            6,
            "t2",
            &probe,
            "01 Song",
            Some((art_dir.path(), &test_images())),
        )
        .await
        .unwrap();
        let count_art: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM albums WHERE art_path IS NOT NULL")
                .fetch_one(&db.pool)
                .await
                .unwrap();
        assert_eq!(count_art, 1);
    }

    #[test]
    fn is_audio_file_recognizes_extensions() {
        assert!(is_audio_file("song.mp3"));
        assert!(is_audio_file("Track 01.FLAC"));
        assert!(is_audio_file("a.m4a"));
        assert!(is_audio_file("b.opus"));
        assert!(!is_audio_file("movie.mkv"));
        assert!(!is_audio_file("cover.jpg"));
        assert!(!is_audio_file("noext"));
        // A trailing suffix means the real extension is not audio.
        assert!(!is_audio_file("song.mp3.part"));
    }

    #[test]
    fn classify_music_prefers_album_artist_and_parses_track_and_year() {
        let tags: std::collections::BTreeMap<String, String> = [
            ("artist", "Track Artist"),
            ("album_artist", "Album Artist"),
            ("album", "Kind of Blue"),
            ("title", "So What"),
            ("track", "1/5"),
            ("date", "1959-08-17"),
        ]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        let meta = classify_music(&tags, "01 - So What");
        assert_eq!(meta.artist, "Album Artist", "album_artist wins over artist");
        assert_eq!(meta.album, "Kind of Blue");
        assert_eq!(meta.title, "So What");
        assert_eq!(meta.track_no, Some(1), "track '1/5' → 1");
        assert_eq!(meta.year, Some(1959), "date '1959-08-17' → 1959");
    }

    #[test]
    fn classify_music_falls_back_to_unknowns_and_stem() {
        // No tags at all → Unknown Artist/Album, title from the filename stem.
        let tags = std::collections::BTreeMap::new();
        let meta = classify_music(&tags, "Untitled Demo");
        assert_eq!(meta.artist, "Unknown Artist");
        assert_eq!(meta.album, "Unknown Album");
        assert_eq!(meta.title, "Untitled Demo");
        assert_eq!(meta.track_no, None);
        assert_eq!(meta.year, None);
        // artist present but blank album_artist → falls through to artist.
        let tags: std::collections::BTreeMap<String, String> =
            [("album_artist", "  "), ("artist", "Real Artist")]
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
        assert_eq!(classify_music(&tags, "x").artist, "Real Artist");
    }

    #[tokio::test]
    async fn music_index_is_idempotent_no_duplicate_artist_album_track() {
        // Rescanning the same file must not duplicate the artist, album, or
        // track — the whole point of the (name)/(artist,title)/(media_file_id)
        // uniqueness. Runs index_music_file directly (no ffprobe needed).
        let db = Db::connect_memory().await.unwrap();
        let probe = music_probe(
            &[
                ("album_artist", "Radiohead"),
                ("album", "OK Computer"),
                ("title", "Airbag"),
                ("track", "1"),
                ("date", "1997"),
            ],
            260,
        );
        for _ in 0..3 {
            index_music_file(
                &db,
                "/music/Radiohead/OK Computer/01 Airbag.flac",
                1,
                "t",
                &probe,
                "01 Airbag",
                None,
            )
            .await
            .unwrap();
        }
        assert_eq!(count(&db, "artists").await, 1);
        assert_eq!(count(&db, "albums").await, 1);
        assert_eq!(count(&db, "tracks").await, 1);
        assert_eq!(count(&db, "media_files").await, 1);

        let (title, track_no, dur): (String, Option<i64>, Option<i64>) =
            sqlx::query_as("SELECT title, track_no, duration_secs FROM tracks LIMIT 1")
                .fetch_one(&db.pool)
                .await
                .unwrap();
        assert_eq!(title, "Airbag");
        assert_eq!(track_no, Some(1));
        assert_eq!(dur, Some(260));

        // A second album by the same artist reuses the one artist row.
        let probe2 = music_probe(
            &[
                ("album_artist", "Radiohead"),
                ("album", "In Rainbows"),
                ("title", "15 Step"),
                ("track", "1"),
            ],
            238,
        );
        index_music_file(
            &db,
            "/music/Radiohead/In Rainbows/01 15 Step.flac",
            1,
            "t",
            &probe2,
            "01 15 Step",
            None,
        )
        .await
        .unwrap();
        assert_eq!(count(&db, "artists").await, 1, "same artist, one row");
        assert_eq!(count(&db, "albums").await, 2, "two albums");
        assert_eq!(count(&db, "tracks").await, 2);
    }

    /// Build a synthetic music library: `n` audio files across two artist/album
    /// dirs, cycling `AUDIO_EXTENSIONS`, plus a couple of non-audio decoys.
    fn build_music_library(dir: &std::path::Path, n: usize) {
        use std::fs::{File, create_dir_all};
        use std::io::Write;
        let a = dir.join("Artist A").join("Album One");
        let b = dir.join("Artist B").join("Album Two");
        create_dir_all(&a).unwrap();
        create_dir_all(&b).unwrap();
        for i in 0..n {
            let ext = AUDIO_EXTENSIONS[i % AUDIO_EXTENSIONS.len()];
            let target = if i % 2 == 0 { &a } else { &b };
            let mut f = File::create(target.join(format!("{:02} Track.{ext}", i + 1))).unwrap();
            f.write_all(b"audio bytes").unwrap();
        }
        // Decoys the is_audio_file filter must exclude.
        File::create(a.join("cover.jpg")).unwrap();
        File::create(a.join("notes.txt")).unwrap();
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn scan_music_once_walks_audio_and_indexes_via_stub() {
        // Drives the real scan_music_once walk end-to-end against a deterministic
        // ffprobe stub (the echoing stub reports a valid probe with no music
        // tags → classify_music falls back to Unknown Artist/Album + stem title).
        let stub_dir = tempfile::tempdir().unwrap();
        let stub = crate::probe::write_echoing_stub_path(stub_dir.path());
        let tmp = tempdir().unwrap();
        build_music_library(tmp.path(), 8);
        let db = Db::connect_memory().await.unwrap();
        let roots = vec![tmp.path().to_path_buf()];

        let report = scan_music_once_with_probe_bin(
            &db,
            &roots,
            std::env::temp_dir().as_path(),
            &test_images(),
            stub.to_str().unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(report.files_seen, 8, "only the 8 audio files are walked");
        assert_eq!(report.files_added, 8, "all 8 probed + indexed");
        assert_eq!(report.tracks, 8);
        assert_eq!(report.errors, 0);
        assert_eq!(count(&db, "tracks").await, 8);
        // No tags → one Unknown Artist / Unknown Album collecting every track.
        assert_eq!(count(&db, "artists").await, 1);
        assert_eq!(count(&db, "albums").await, 1);

        // A second scan is all-skips (unchanged): no new files, no errors.
        let again = scan_music_once_with_probe_bin(
            &db,
            &roots,
            std::env::temp_dir().as_path(),
            &test_images(),
            stub.to_str().unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(again.files_seen, 8);
        assert_eq!(again.files_added, 0, "unchanged files take the skip path");
        assert_eq!(again.tracks, 0);
        assert_eq!(count(&db, "tracks").await, 8, "no duplication on rescan");
    }

    #[tokio::test]
    async fn scan_music_empty_roots_is_noop() {
        let db = Db::connect_memory().await.unwrap();
        let report = scan_music_once(&db, &[], std::env::temp_dir().as_path(), &test_images())
            .await
            .unwrap();
        assert_eq!(report.files_seen, 0);
        assert_eq!(report.files_added, 0);
        assert_eq!(count(&db, "tracks").await, 0);
    }

    #[tokio::test]
    async fn scan_music_prunes_deleted_track_and_sweeps_empty_album_artist() {
        // A track whose file vanished is pruned (cascading the track), and the
        // now-empty album + artist are swept — while a surviving track stays.
        let tmp = tempdir().unwrap();
        let db = Db::connect_memory().await.unwrap();

        // Kept: a real on-disk file seeded with its EXACT stat so the walk takes
        // the probe-free skip path (no dependency on a real ffprobe binary).
        let kept = tmp.path().join("keep.flac");
        std::fs::write(&kept, b"bytes").unwrap();
        let (ksize, kmtime) = file_stat(&kept).unwrap();
        let kp = music_probe(&[("album_artist", "Keeper"), ("album", "Stays")], 100);
        index_music_file(
            &db,
            kept.to_str().unwrap(),
            ksize,
            &kmtime,
            &kp,
            "keep",
            None,
        )
        .await
        .unwrap();

        // Gone: a track pointing at a path that does not exist under the root.
        let gone = tmp.path().join("gone.flac");
        let gp = music_probe(&[("album_artist", "Goner"), ("album", "Vanishes")], 100);
        index_music_file(&db, gone.to_str().unwrap(), 5, "t", &gp, "gone", None)
            .await
            .unwrap();

        assert_eq!(count(&db, "tracks").await, 2);
        assert_eq!(count(&db, "artists").await, 2);

        let roots = vec![tmp.path().to_path_buf()];
        let report = scan_music_once(&db, &roots, std::env::temp_dir().as_path(), &test_images())
            .await
            .unwrap();
        assert_eq!(
            report.files_removed, 1,
            "the deleted track's file is pruned"
        );
        assert_eq!(
            count(&db, "tracks").await,
            1,
            "only the surviving track remains"
        );
        // The Goner artist/album are swept; only Keeper survives.
        assert_eq!(count(&db, "albums").await, 1);
        assert_eq!(count(&db, "artists").await, 1);
        let name: String = sqlx::query_scalar("SELECT name FROM artists LIMIT 1")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(name, "Keeper");
    }

    #[tokio::test]
    async fn scan_music_missing_root_never_prunes() {
        // An unmounted music root enumerates 0 files; it must NOT be read as
        // "every track was deleted" (same guard as the video scan).
        let db = Db::connect_memory().await.unwrap();
        let probe = music_probe(&[("album_artist", "Ghost"), ("album", "Haunt")], 100);
        index_music_file(
            &db,
            "/definitely-not-mounted-eex-music/song.flac",
            5,
            "t",
            &probe,
            "song",
            None,
        )
        .await
        .unwrap();

        let roots = vec![std::path::PathBuf::from(
            "/definitely-not-mounted-eex-music",
        )];
        let report = scan_music_once(&db, &roots, std::env::temp_dir().as_path(), &test_images())
            .await
            .unwrap();
        assert_eq!(report.files_removed, 0, "missing root prunes nothing");
        assert!(
            report.errors >= 1,
            "the skipped root is surfaced as an error"
        );
        assert_eq!(count(&db, "tracks").await, 1, "the track survives");
    }
}

#[cfg(test)]
mod movie_rename_tests {
    use super::*;

    async fn file_row(db: &Db, path: &std::path::Path) -> i64 {
        sqlx::query(
            "INSERT INTO media_files (path, size_bytes, mtime, audio_tracks_json, subtitle_tracks_json, scanned_at) \
             VALUES (?, 1, 't', '[]', '[]', 't')",
        )
        .bind(path.to_str().unwrap())
        .execute(&db.pool)
        .await
        .unwrap()
        .last_insert_rowid()
    }

    fn heat() -> TmdbMatch {
        TmdbMatch {
            tmdb_id: 949,
            title: "Heat".into(),
            year: Some(1995),
            imdb_id: None,
            tvdb_id: None,
            overview: None,
            poster_path: None,
            content_rating: None,
        }
    }

    async fn movie_file(db: &Db) -> Option<i64> {
        sqlx::query_scalar("SELECT file_id FROM movies WHERE tmdb_id = 949")
            .fetch_optional(&db.pool)
            .await
            .unwrap()
    }

    // 2026-10-16 review item 8: the matched UPDATE never moved file_id, so the
    // prune of the old path cascade-deleted the movie and its watch state.
    #[tokio::test]
    async fn renaming_a_matched_movie_keeps_it() {
        let dir = tempfile::tempdir().unwrap();
        let (old, new) = (
            dir.path().join("Heat.1995.mkv"),
            dir.path().join("Heat (1995).mkv"),
        );
        std::fs::write(&old, b"x").unwrap();
        let db = Db::connect_memory().await.unwrap();
        let f1 = file_row(&db, &old).await;
        upsert_movie(&db, "Heat", Some(1995), f1, "t", Some(&heat()))
            .await
            .unwrap();

        std::fs::rename(&old, &new).unwrap();
        let f2 = file_row(&db, &new).await;
        upsert_movie(&db, "Heat", Some(1995), f2, "t", Some(&heat()))
            .await
            .unwrap();
        prune_missing_files(&db, &[dir.path().to_path_buf()])
            .await
            .unwrap();

        assert_eq!(
            movie_file(&db).await,
            Some(f2),
            "the movie follows its file"
        );
    }

    // The bound rip of a film is deleted while a second copy no row holds
    // stays (a quarantine, or Radarr removing one of two): the cascade took
    // the movie row and the GC its watch state, and the copy came back as a
    // new row with neither.
    #[tokio::test]
    async fn a_pruned_movie_file_hands_its_row_to_the_surviving_copy() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("Heat (1995)");
        std::fs::create_dir_all(&folder).unwrap();
        let gone = folder.join("Heat.1995.2160p.UHD.BluRay.x265-GRP.mkv");
        let copy = folder.join("Heat (1995) Bluray-1080p.mkv");
        let other = folder.join("Heat.1986.1080p.mkv");
        std::fs::write(&copy, b"x").unwrap();
        std::fs::write(&other, b"x").unwrap();
        let db = Db::connect_memory().await.unwrap();
        let f1 = file_row(&db, &gone).await;
        upsert_movie(&db, "Heat", Some(1995), f1, "t", Some(&heat()))
            .await
            .unwrap();
        let f2 = file_row(&db, &copy).await;
        file_row(&db, &other).await;
        let movie: i64 = sqlx::query_scalar("SELECT id FROM movies")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO media_watch_state (sub, media_kind, media_id, watched_at, completed) \
             VALUES ('u', 'movie', ?, 't', 1)",
        )
        .bind(movie)
        .execute(&db.pool)
        .await
        .unwrap();

        let removed = prune_missing_files(&db, &[root.path().to_path_buf()])
            .await
            .unwrap();
        gc_orphan_watch_state(&db).await.unwrap();

        assert_eq!(removed, 1);
        assert_eq!(movie_file(&db).await, Some(f2), "the row follows the copy");
        let kept: Vec<i64> =
            sqlx::query_scalar("SELECT media_id FROM media_watch_state WHERE media_kind = 'movie'")
                .fetch_all(&db.pool)
                .await
                .unwrap();
        assert_eq!(kept, vec![movie], "the watch state stays on the same row");
    }

    // Radarr replaced or renamed a matched film while TMDB could not answer
    // (keyless, or a transient failure): the new file found no movie row by
    // TMDB id or file, so a second row was inserted, and the prune of the
    // vanished file cascade-deleted the old row and its watch state.
    #[tokio::test]
    #[cfg(unix)]
    async fn a_replaced_movie_file_keeps_its_row_and_watch_state_without_tmdb() {
        let stub_dir = tempfile::tempdir().unwrap();
        let stub = crate::probe::write_echoing_stub_path(stub_dir.path());
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("Heat (1995)");
        std::fs::create_dir_all(&folder).unwrap();
        let old = folder.join("Heat.1995.1080p.BluRay.x264-GRP.mkv");
        let new = folder.join("Heat (1995) Bluray-1080p.mkv");
        let db = Db::connect_memory().await.unwrap();
        // The old file is gone from disk; its rows are still there.
        let f1 = file_row(&db, &old).await;
        upsert_movie(&db, "Heat", Some(1995), f1, "t", Some(&heat()))
            .await
            .unwrap();
        let movie: i64 = sqlx::query_scalar("SELECT id FROM movies")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO media_watch_state (sub, media_kind, media_id, watched_at, completed) \
             VALUES ('u', 'movie', ?, 't', 1)",
        )
        .bind(movie)
        .execute(&db.pool)
        .await
        .unwrap();
        std::fs::write(&new, b"x").unwrap();

        let roots = vec![LibraryRoot {
            path: root.path().to_path_buf(),
            kind: crate::filename::RootKind::Movies,
        }];
        let report = scan_once_with_probe_bin(
            &db,
            &roots,
            &crate::tmdb::TmdbClient::new(None),
            stub.to_str().unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(
            (report.files_added, report.files_removed, report.errors),
            (1, 1, 0)
        );
        let rows: Vec<(i64, Option<i64>, String)> = sqlx::query_as(
            "SELECT v.id, v.tmdb_id, f.path FROM movies v JOIN media_files f ON f.id = v.file_id",
        )
        .fetch_all(&db.pool)
        .await
        .unwrap();
        assert_eq!(
            rows,
            vec![(movie, Some(949), new.to_str().unwrap().to_string())]
        );
        let watched: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM media_watch_state")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(watched, 1, "the watch state stays with the movie");
    }

    // The scan log's tmdb_requests is how a steady scan's zero is checked on
    // prod: it must count what the client actually sent.
    #[tokio::test]
    #[cfg(unix)]
    async fn the_scan_report_counts_every_tmdb_request_it_made() {
        let stub_dir = tempfile::tempdir().unwrap();
        let probe = crate::probe::write_echoing_stub_path(stub_dir.path());
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("Ronin (1998).mkv"), b"x").unwrap();
        std::fs::write(root.path().join("Heat (1995).mkv"), b"x").unwrap();
        let tmdb_stub = crate::tmdb::stub::StubServer::start(|path| {
            if path.contains("/search/movie") {
                (200, r#"{"results":[]}"#.to_string())
            } else {
                (404, "{}".to_string())
            }
        });
        let tmdb = TmdbClient::with_base(Some("k".into()), tmdb_stub.base.clone());
        let db = Db::connect_memory().await.unwrap();
        let roots = vec![LibraryRoot {
            path: root.path().to_path_buf(),
            kind: crate::filename::RootKind::Movies,
        }];
        let report = scan_once_with_probe_bin(&db, &roots, &tmdb, probe.to_str().unwrap())
            .await
            .unwrap();
        assert!(report.tmdb_searches > 0, "{report:?}");
        assert_eq!(report.tmdb_requests, tmdb_stub.total_hits());
        assert_eq!(
            report.tmdb_searches,
            tmdb_stub.hit_count_containing("/search/")
        );
        // A second scan of the unchanged library is counted on its own.
        let before = tmdb_stub.total_hits();
        let again = scan_once_with_probe_bin(&db, &roots, &tmdb, probe.to_str().unwrap())
            .await
            .unwrap();
        assert_eq!(again.tmdb_requests, tmdb_stub.total_hits() - before);
    }

    // A different film that left the same folder is not a replacement.
    #[tokio::test]
    #[cfg(unix)]
    async fn another_film_in_the_folder_does_not_take_a_vanished_movie_row() {
        let stub_dir = tempfile::tempdir().unwrap();
        let stub = crate::probe::write_echoing_stub_path(stub_dir.path());
        let root = tempfile::tempdir().unwrap();
        let old = root.path().join("Heat (1995).mkv");
        let new = root.path().join("Ronin (1998).mkv");
        let db = Db::connect_memory().await.unwrap();
        let f1 = file_row(&db, &old).await;
        upsert_movie(&db, "Heat", Some(1995), f1, "t", Some(&heat()))
            .await
            .unwrap();
        std::fs::write(&new, b"x").unwrap();

        let roots = vec![LibraryRoot {
            path: root.path().to_path_buf(),
            kind: crate::filename::RootKind::Movies,
        }];
        let tmdb = crate::tmdb::TmdbClient::new(None);
        scan_once_with_probe_bin(&db, &roots, &tmdb, stub.to_str().unwrap())
            .await
            .unwrap();
        let rows: Vec<(Option<i64>, String)> =
            sqlx::query_as("SELECT v.tmdb_id, v.title FROM movies v")
                .fetch_all(&db.pool)
                .await
                .unwrap();
        assert_eq!(rows, vec![(None, "Ronin".to_string())]);
    }

    #[tokio::test]
    async fn a_keyless_follow_keeps_the_tmdb_title() {
        let dir = tempfile::tempdir().unwrap();
        let (old, new) = (
            dir.path().join("Heat.1995.mkv"),
            dir.path().join("Heat (1995) Remux-1080p.mkv"),
        );
        let db = Db::connect_memory().await.unwrap();
        let f1 = file_row(&db, &old).await;
        upsert_movie(&db, "Heat", Some(1995), f1, "t", Some(&heat()))
            .await
            .unwrap();
        std::fs::write(&new, b"x").unwrap();
        let f2 = file_row(&db, &new).await;
        upsert_movie(&db, "heat", Some(1995), f2, "t", None)
            .await
            .unwrap();

        let row: (String, Option<i64>, Option<i64>, i64) =
            sqlx::query_as("SELECT title, year, tmdb_id, file_id FROM movies")
                .fetch_one(&db.pool)
                .await
                .unwrap();
        assert_eq!(row, ("Heat".to_string(), Some(1995), Some(949), f2));
    }

    #[tokio::test]
    async fn a_second_rip_does_not_steal_the_movie() {
        let dir = tempfile::tempdir().unwrap();
        let (hd, uhd) = (
            dir.path().join("Heat.1080p.mkv"),
            dir.path().join("Heat.2160p.mkv"),
        );
        std::fs::write(&hd, b"x").unwrap();
        std::fs::write(&uhd, b"x").unwrap();
        let db = Db::connect_memory().await.unwrap();
        let f1 = file_row(&db, &hd).await;
        let f2 = file_row(&db, &uhd).await;
        upsert_movie(&db, "Heat", Some(1995), f1, "t", Some(&heat()))
            .await
            .unwrap();
        upsert_movie(&db, "Heat", Some(1995), f2, "t", Some(&heat()))
            .await
            .unwrap();
        assert_eq!(movie_file(&db).await, Some(f1));
    }
}

#[cfg(test)]
mod watch_state_gc_tests {
    use super::*;

    // 2026-10-16 review item 7: the GC deleted every row whose kind was not
    // movie/episode, so each scan erased music, audiobook, podcast and YouTube
    // progress that migrations 0007/0015 allow.
    #[tokio::test]
    async fn gc_keeps_live_rows_of_every_kind_and_drops_orphans() {
        let db = Db::connect_memory().await.unwrap();
        for (i, path) in ["/m/a.flac", "/m/b.m4b", "/m/c.mp4"].iter().enumerate() {
            sqlx::query(
                "INSERT INTO media_files (id, path, size_bytes, mtime, audio_tracks_json, subtitle_tracks_json, scanned_at) \
                 VALUES (?, ?, 1, 't', '[]', '[]', 't')",
            )
            .bind(i as i64 + 1)
            .bind(path)
            .execute(&db.pool)
            .await
            .unwrap();
        }
        sqlx::query(
            "INSERT INTO artists (id, name) VALUES (1, 'A'); \
             INSERT INTO albums (id, artist_id, title) VALUES (1, 1, 'B'); \
             INSERT INTO tracks (id, album_id, media_file_id, title) VALUES (10, 1, 1, 'T'); \
             INSERT INTO audiobooks (id, media_file_id, author, title) VALUES (20, 2, 'X', 'Y'); \
             INSERT INTO podcasts (id, feed_url, title, added_at) VALUES (1, 'https://f', 'P', 't'); \
             INSERT INTO podcast_episodes (id, podcast_id, guid, title, audio_url) VALUES (30, 1, 'g', 'E', 'https://a'); \
             INSERT INTO youtube_videos (id, media_file_id, channel, channel_dir, title) VALUES (40, 3, 'C', 'c', 'V');",
        )
        .execute(&db.pool)
        .await
        .unwrap();
        let rows = [
            ("track", 10),
            ("audiobook", 20),
            ("podcast_episode", 30),
            ("video", 40),
            ("track", 99),
        ];
        for (kind, id) in rows {
            sqlx::query("INSERT INTO media_watch_state (sub, media_kind, media_id, position_secs, watched_at) VALUES ('plex:1', ?, ?, 5, 't')")
                .bind(kind)
                .bind(id)
                .execute(&db.pool)
                .await
                .unwrap();
        }

        assert_eq!(
            gc_orphan_watch_state(&db).await.unwrap(),
            1,
            "only the orphan track row goes"
        );
        let left: Vec<(String, i64)> =
            sqlx::query_as("SELECT media_kind, media_id FROM media_watch_state ORDER BY media_id")
                .fetch_all(&db.pool)
                .await
                .unwrap();
        assert_eq!(
            left,
            vec![
                ("track".into(), 10),
                ("audiobook".into(), 20),
                ("podcast_episode".into(), 30),
                ("video".into(), 40)
            ]
        );
    }
}

#[cfg(test)]
mod youtube_tests {
    use super::*;

    #[test]
    fn classify_youtube_prefers_info_json_then_file_name() {
        let info = serde_json::json!({
            "title": "Homeopathy Explained",
            "upload_date": "20180222",
            "description": "Gentle healing or reckless fraud?",
            "duration": 612.4
        });
        let stem = "s2018.e022201 - Homeopathy Explained – Gentle Healing";
        assert_eq!(
            classify_youtube(Some(&info), stem),
            YoutubeMeta {
                title: "Homeopathy Explained".into(),
                upload_date: Some("2018-02-22".into()),
                description: Some("Gentle healing or reckless fraud?".into()),
                duration_secs: Some(612),
            }
        );
        // No sidecar: date and title come from ytdl-sub's file name.
        let meta = classify_youtube(None, stem);
        assert_eq!(meta.title, "Homeopathy Explained – Gentle Healing");
        assert_eq!(meta.upload_date.as_deref(), Some("2018-02-22"));
        assert_eq!(meta.duration_secs, None);
        // A name without ytdl-sub's code keeps the whole stem and no date.
        let plain = classify_youtube(None, "Some Upload");
        assert_eq!(plain.title, "Some Upload");
        assert_eq!(plain.upload_date, None);
        assert_eq!(
            ytdl_sub_date("s2018.e139901"),
            None,
            "month 13 is not a date"
        );
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn youtube_scan_indexes_channels_skips_loose_files_and_prunes() {
        let stub_dir = tempfile::tempdir().unwrap();
        let stub = crate::probe::write_echoing_stub_path(stub_dir.path());
        let tmp = tempfile::tempdir().unwrap();
        let season = tmp.path().join("Kurzgesagt").join("Season 2018");
        std::fs::create_dir_all(&season).unwrap();
        let video = season.join("s2018.e022201 - Homeopathy Explained.mp4");
        std::fs::write(&video, b"video").unwrap();
        std::fs::write(
            season.join("s2018.e022201 - Homeopathy Explained-thumb.jpg"),
            b"jpg",
        )
        .unwrap();
        std::fs::write(
            season.join("s2018.e022201 - Homeopathy Explained.info.json"),
            br#"{"title":"Homeopathy Explained","upload_date":"20180222","duration":612}"#,
        )
        .unwrap();
        std::fs::write(tmp.path().join("loose.mp4"), b"no channel").unwrap();

        let db = Db::connect_memory().await.unwrap();
        let roots = vec![tmp.path().to_path_buf()];
        let first = scan_youtube_once_with_probe_bin(&db, &roots, stub.to_str().unwrap())
            .await
            .unwrap();
        assert_eq!(first.files_seen, 2, "both videos walked");
        assert_eq!(first.files_added, 1, "the loose file has no channel");
        let row: (String, String, String, Option<String>, Option<i64>, Option<String>) = sqlx::query_as(
            "SELECT channel, channel_dir, title, upload_date, duration_secs, thumb_path FROM youtube_videos",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(row.0, "Kurzgesagt");
        assert_eq!(row.1, tmp.path().join("Kurzgesagt").to_str().unwrap());
        assert_eq!(row.2, "Homeopathy Explained");
        assert_eq!(row.3.as_deref(), Some("2018-02-22"));
        assert_eq!(row.4, Some(612));
        assert!(row.5.unwrap().ends_with("Homeopathy Explained-thumb.jpg"));

        let again = scan_youtube_once_with_probe_bin(&db, &roots, stub.to_str().unwrap())
            .await
            .unwrap();
        assert_eq!(
            (again.files_added, again.files_updated),
            (0, 0),
            "unchanged files are skipped"
        );

        std::fs::remove_file(&video).unwrap();
        let held = scan_youtube_once_with_probe_bin(&db, &roots, stub.to_str().unwrap())
            .await
            .unwrap();
        assert_eq!(held.files_removed, 0);
        std::fs::write(roots[0].join(prune::CONFIRM), "").unwrap();
        let pruned = scan_youtube_once_with_probe_bin(&db, &roots, stub.to_str().unwrap())
            .await
            .unwrap();
        assert_eq!(pruned.files_removed, 1);
        let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM youtube_videos")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(left, 0, "the cascade removed the video row");
    }
}

#[cfg(test)]
mod art_tests {
    use super::*;
    use crate::artwork::Store;
    use crate::artwork::fixtures::{encode, gradient};
    use image::{DynamicImage, ImageFormat};
    use lofty::picture::{MimeType, Picture, PictureType};
    use lofty::prelude::*;
    use std::path::PathBuf;

    fn png() -> Vec<u8> {
        encode(&DynamicImage::ImageRgb8(gradient(40, 40)), ImageFormat::Png)
    }

    fn jpeg() -> Vec<u8> {
        encode(
            &DynamicImage::ImageRgb8(gradient(48, 32)),
            ImageFormat::Jpeg,
        )
    }

    /// Copy the committed untagged fixture `tiny.{ext}` to `dest`.
    fn fixture(ext: &str, dest: &Path) -> PathBuf {
        let src = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/audio")
            .join(format!("tiny.{ext}"));
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        std::fs::copy(src, dest).unwrap();
        dest.to_path_buf()
    }

    /// Write `pictures` into the file's primary tag through lofty.
    fn tag_pictures(path: &Path, pictures: &[(PictureType, MimeType, Vec<u8>)]) {
        let file = lofty::read_from_path(path).unwrap();
        let mut tag = lofty::tag::Tag::new(file.primary_tag_type());
        for (pic_type, mime, data) in pictures {
            tag.push_picture(
                Picture::unchecked(data.clone())
                    .pic_type(*pic_type)
                    .mime_type(mime.clone())
                    .build(),
            );
        }
        tag.save_to_path(path, lofty::config::WriteOptions::default())
            .unwrap();
    }

    fn cover(mime: MimeType, data: &[u8]) -> Vec<(PictureType, MimeType, Vec<u8>)> {
        vec![(PictureType::CoverFront, mime, data.to_vec())]
    }

    async fn album_art(db: &Db, album: &str) -> Option<String> {
        sqlx::query_scalar("SELECT art_path FROM albums WHERE title = ?")
            .bind(album)
            .fetch_one(&db.pool)
            .await
            .unwrap()
    }

    async fn index(db: &Db, track: &Path, album: &str, art_dir: &Path) {
        let images = Store::open(art_dir.join("images"), u64::MAX);
        let probe = FileProbe {
            format_tags: [("artist", "A"), ("album", album)]
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            ..FileProbe::default()
        };
        let size = std::fs::metadata(track).unwrap().len() as i64;
        let mtime = format!("{size}-{}", track.display());
        index_music_file(
            db,
            track.to_str().unwrap(),
            size,
            &mtime,
            &probe,
            "t",
            Some((art_dir, &images)),
        )
        .await
        .unwrap();
    }

    #[test]
    fn cover_front_is_preferred_else_the_first_picture() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (png(), jpeg());

        let mp3 = fixture("mp3", &dir.path().join("a.mp3"));
        tag_pictures(
            &mp3,
            &[
                (PictureType::Other, MimeType::Png, a.clone()),
                (PictureType::CoverFront, MimeType::Jpeg, b.clone()),
            ],
        );
        assert_eq!(read_embedded_art(&mp3), Some((b.clone(), "jpg")));

        let mp3 = fixture("mp3", &dir.path().join("b.mp3"));
        tag_pictures(
            &mp3,
            &[
                (PictureType::CoverBack, MimeType::Png, a.clone()),
                (PictureType::Artist, MimeType::Jpeg, b),
            ],
        );
        assert_eq!(read_embedded_art(&mp3), Some((a, "png")));

        // Untagged and unreadable files have none.
        assert_eq!(
            read_embedded_art(&fixture("flac", &dir.path().join("c.flac"))),
            None
        );
        std::fs::write(dir.path().join("junk.mp3"), b"not audio").unwrap();
        assert_eq!(read_embedded_art(&dir.path().join("junk.mp3")), None);
    }

    #[tokio::test]
    async fn embedded_only_mp3_m4b_and_flac_each_yield_album_art() {
        let db = Db::connect_memory().await.unwrap();
        let lib = tempfile::tempdir().unwrap();
        let art_dir = tempfile::tempdir().unwrap();
        for (ext, name, mime, data, want_ext) in [
            ("mp3", "01 a.mp3", MimeType::Jpeg, jpeg(), "jpg"),
            ("m4a", "book.m4b", MimeType::Png, png(), "png"),
            ("flac", "01 a.flac", MimeType::Png, png(), "png"),
        ] {
            let track = fixture(ext, &lib.path().join(ext).join(name));
            tag_pictures(&track, &cover(mime, &data));
            index(&db, &track, ext, art_dir.path()).await;

            let id: i64 = sqlx::query_scalar("SELECT id FROM albums WHERE title = ?")
                .bind(ext)
                .fetch_one(&db.pool)
                .await
                .unwrap();
            let want = art_dir.path().join(format!("album_{id}.{want_ext}"));
            assert_eq!(album_art(&db, ext).await.as_deref(), want.to_str(), "{ext}");
            assert_eq!(std::fs::read(&want).unwrap(), data, "{ext} bytes");
        }
    }

    #[tokio::test]
    async fn folder_art_wins_over_embedded_art() {
        let db = Db::connect_memory().await.unwrap();
        let lib = tempfile::tempdir().unwrap();
        let art_dir = tempfile::tempdir().unwrap();
        let folder = lib.path().join("Folder.PNG");
        std::fs::write(&folder, png()).unwrap();
        let track = fixture("mp3", &lib.path().join("01.mp3"));
        tag_pictures(&track, &cover(MimeType::Jpeg, &jpeg()));

        index(&db, &track, "Haunt", art_dir.path()).await;
        assert_eq!(album_art(&db, "Haunt").await.as_deref(), folder.to_str());
        assert_eq!(std::fs::read_dir(art_dir.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn no_art_stays_null_and_set_art_is_never_rewritten() {
        let db = Db::connect_memory().await.unwrap();
        let lib = tempfile::tempdir().unwrap();
        let art_dir = tempfile::tempdir().unwrap();

        let bare = fixture("flac", &lib.path().join("bare/01.flac"));
        index(&db, &bare, "Bare", art_dir.path()).await;
        index(&db, &bare, "Bare", art_dir.path()).await;
        assert_eq!(album_art(&db, "Bare").await, None);

        let track = fixture("mp3", &lib.path().join("art/01.mp3"));
        tag_pictures(&track, &cover(MimeType::Jpeg, &jpeg()));
        index(&db, &track, "Art", art_dir.path()).await;
        let art = album_art(&db, "Art").await.unwrap();
        std::fs::write(&art, b"sentinel").unwrap();
        tag_pictures(&track, &cover(MimeType::Png, &png()));
        index(&db, &track, "Art", art_dir.path()).await;
        assert_eq!(album_art(&db, "Art").await.as_deref(), Some(art.as_str()));
        assert_eq!(std::fs::read(&art).unwrap(), b"sentinel");
        assert_eq!(std::fs::read_dir(art_dir.path()).unwrap().count(), 1);
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn pruned_album_takes_its_art_and_cached_variants() {
        let stub_dir = tempfile::tempdir().unwrap();
        let stub = crate::probe::write_echoing_stub_path(stub_dir.path());
        let db = Db::connect_memory().await.unwrap();
        let lib = tempfile::tempdir().unwrap();
        let art_dir = tempfile::tempdir().unwrap();
        let images_dir = tempfile::tempdir().unwrap();
        let images = Store::open(images_dir.path().to_path_buf(), u64::MAX);
        let track = fixture("mp3", &lib.path().join("01.mp3"));
        tag_pictures(&track, &cover(MimeType::Jpeg, &jpeg()));
        let roots = vec![lib.path().to_path_buf()];
        let scan = || {
            scan_music_once_with_probe_bin(
                &db,
                &roots,
                art_dir.path(),
                &images,
                stub.to_str().unwrap(),
            )
        };

        scan().await.unwrap();
        let (id, art): (i64, String) = sqlx::query_as("SELECT id, art_path FROM albums")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert!(Path::new(&art).starts_with(art_dir.path()));
        images
            .put(&format!("album/{id}/342.webp"), b"variant")
            .unwrap();
        images.put("album/999/342.webp", b"other").unwrap();
        sqlx::query("INSERT INTO images (key, blurhash) VALUES (?, 'x'), ('album/999', 'y')")
            .bind(format!("album/{id}"))
            .execute(&db.pool)
            .await
            .unwrap();

        std::fs::remove_file(&track).unwrap();
        assert_eq!(scan().await.unwrap().files_removed, 0);
        std::fs::write(lib.path().join(prune::CONFIRM), "").unwrap();
        assert_eq!(scan().await.unwrap().files_removed, 1);
        let keys: Vec<String> = sqlx::query_scalar("SELECT key FROM images")
            .fetch_all(&db.pool)
            .await
            .unwrap();
        assert_eq!(keys, ["album/999"], "the pruned album's row goes with it");
        assert!(!Path::new(&art).exists());
        assert!(
            images
                .cache_path(&format!("album/{id}"))
                .is_some_and(|p| !p.exists())
        );
        assert!(
            images.get("album/999/342.webp").is_some(),
            "other albums keep theirs"
        );
        assert_eq!(images.used_bytes(), 5);
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn audiobook_folder_and_embedded_art_and_prune() {
        let stub_dir = tempfile::tempdir().unwrap();
        let stub = crate::probe::write_echoing_stub_path(stub_dir.path());
        let db = Db::connect_memory().await.unwrap();
        let lib = tempfile::tempdir().unwrap();
        let art_dir = tempfile::tempdir().unwrap();
        let images_dir = tempfile::tempdir().unwrap();
        let images = Store::open(images_dir.path().to_path_buf(), u64::MAX);

        let folder = lib.path().join("Le Guin/cover.jpg");
        let shelved = fixture("mp3", &lib.path().join("Le Guin/Dispossessed.mp3"));
        std::fs::write(&folder, jpeg()).unwrap();
        tag_pictures(&shelved, &cover(MimeType::Png, &png()));
        let embedded = fixture("m4a", &lib.path().join("Herbert/Dune.m4b"));
        let pic = png();
        tag_pictures(&embedded, &cover(MimeType::Png, &pic));
        let bare = fixture("flac", &lib.path().join("Nobody/Bare.flac"));

        let roots = vec![lib.path().to_path_buf()];
        let scan = || {
            scan_audiobooks_once_with_probe_bin(
                &db,
                &roots,
                art_dir.path(),
                &images,
                stub.to_str().unwrap(),
            )
        };
        let art = |title: &'static str| {
            let db = db.clone();
            async move {
                sqlx::query_as::<_, (i64, Option<String>)>(
                    "SELECT id, art_path FROM audiobooks WHERE title = ?",
                )
                .bind(title)
                .fetch_one(&db.pool)
                .await
                .unwrap()
            }
        };

        assert_eq!(scan().await.unwrap().files_added, 3);
        assert_eq!(art("Dispossessed").await.1.as_deref(), folder.to_str());
        let (dune, dune_art) = art("Dune").await;
        let want = art_dir.path().join(format!("audiobook_{dune}.png"));
        assert_eq!(dune_art.as_deref(), want.to_str());
        assert_eq!(std::fs::read(&want).unwrap(), pic);
        assert_eq!(art("Bare").await.1, None);

        // Prune: the extracted cover and the variants go; folder art stays.
        images
            .put(&format!("audiobook/{dune}/500.webp"), b"v")
            .unwrap();
        std::fs::remove_file(&embedded).unwrap();
        std::fs::remove_file(&shelved).unwrap();
        drop(bare);
        assert_eq!(scan().await.unwrap().files_removed, 2);
        assert!(!want.exists());
        assert!(images.get(&format!("audiobook/{dune}/500.webp")).is_none());
        assert_eq!(images.used_bytes(), 0);
        assert!(folder.exists(), "folder art belongs to the library");
    }
}

/// The split-show pass ([`reconcile_split_shows`]) over real TMDB data for
/// The Great British Bake Off (split: 34549 + 87012) and Doctor Who (the
/// non-split control), served from a local stub.
#[cfg(test)]
mod split_show_tests {
    use super::*;
    use crate::tmdb::stub::StubServer;

    fn fixture() -> serde_json::Value {
        serde_json::from_str(include_str!("../tests/fixtures/tmdb-split-shows.json"))
            .expect("split-show fixture parses")
    }

    /// A TMDB stub answering from the fixture: details, search, episodes; 404
    /// for anything the fixture lacks.
    fn tmdb_stub() -> StubServer {
        let fx = fixture();
        StubServer::start(move |raw| {
            let path = raw.split('?').next().unwrap_or(raw);
            let path = path.strip_prefix("/3").unwrap_or(path);
            let hit = if path == "/search/tv" {
                let name = if raw.contains("Bake") {
                    "The Great British Bake Off"
                } else {
                    "Doctor Who"
                };
                fx["search"].get(name).cloned()
            } else if let Some(rest) = path.strip_prefix("/tv/") {
                let parts: Vec<&str> = rest.split('/').collect();
                match parts.as_slice() {
                    [id] => fx["details"].get(*id).cloned(),
                    [id, "season", s, "episode", e] => {
                        fx["episodes"].get(format!("{id}/{s}/{e}")).cloned()
                    }
                    _ => None,
                }
            } else {
                None
            };
            match hit {
                Some(v) => (200, v.to_string()),
                None => (404, "{}".to_string()),
            }
        })
    }

    async fn seed_show(db: &Db, title: &str, tmdb_id: i64, tvdb_id: Option<i64>) -> i64 {
        let matched = TmdbMatch {
            tmdb_id,
            title: title.into(),
            year: None,
            overview: None,
            poster_path: None,
            imdb_id: None,
            tvdb_id,
            content_rating: None,
        };
        upsert_show(db, title, "t", Some(&matched)).await.unwrap()
    }

    async fn seed_episode(db: &Db, show_id: i64, season: i64, episode: i64, title: Option<&str>) {
        let path = format!("/lib/{show_id}/S{season:02}E{episode:02}.mkv");
        sqlx::query(
            "INSERT INTO media_files \
             (path, size_bytes, mtime, container, duration_secs, video_codec, \
              video_height, video_profile, hdr_format, audio_tracks_json, \
              subtitle_tracks_json, scanned_at) \
             VALUES (?, 1, 't', 'mkv', 1, 'h264', 1080, NULL, NULL, '[]', '[]', 't')",
        )
        .bind(&path)
        .execute(&db.pool)
        .await
        .unwrap();
        let file_id: i64 = sqlx::query_scalar("SELECT id FROM media_files WHERE path = ?")
            .bind(&path)
            .fetch_one(&db.pool)
            .await
            .unwrap();
        let ep = title.map(|t| TmdbEpisode {
            title: Some(t.into()),
            air_date: None,
        });
        upsert_episode(db, show_id, season, episode, file_id, ep.as_ref())
            .await
            .unwrap();
    }

    async fn episode_row(
        db: &Db,
        show_id: i64,
        season: i64,
        episode: i64,
    ) -> (Option<String>, Option<String>, i64) {
        sqlx::query_as(
            "SELECT title, air_date, tmdb_lookup_attempts FROM episodes \
             WHERE show_id = ? AND season = ? AND episode = ?",
        )
        .bind(show_id)
        .bind(season)
        .bind(episode)
        .fetch_one(&db.pool)
        .await
        .unwrap()
    }

    async fn split_state(db: &Db, show_id: i64) -> (Option<String>, Option<String>) {
        sqlx::query_as("SELECT tmdb_split_key, tmdb_split_chain FROM shows WHERE id = ?")
            .bind(show_id)
            .fetch_one(&db.pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn bake_off_is_re_enriched_through_the_bbc_and_channel_4_chain() {
        // Production state of show 181: matched 87012 (Channel 4), no TVDB id,
        // S1E2 titled from 87012 S1E2, S11+ untitled after 5 failed lookups.
        let db = Db::connect_memory().await.unwrap();
        let show = seed_show(&db, "The Great British Bake Off", 87012, None).await;
        seed_episode(&db, show, 1, 2, Some("Biscuit Week")).await;
        seed_episode(&db, show, 7, 10, Some("wrong")).await;
        seed_episode(&db, show, 11, 1, None).await;
        seed_episode(&db, show, 17, 9, None).await;
        sqlx::query("UPDATE episodes SET tmdb_lookup_attempts = 5 WHERE season = 11")
            .execute(&db.pool)
            .await
            .unwrap();
        let stub = tmdb_stub();
        let tmdb = TmdbClient::with_base(Some("k".into()), stub.base.clone());

        let report = reconcile_split_shows(&db, &tmdb).await.unwrap();
        assert_eq!(
            report,
            SplitReconcileReport {
                checked: 1,
                rechained: 1,
                episodes: 4,
                transient: 0
            }
        );
        // UK series 1 episode 2 is the BBC entry's, not Channel 4's.
        assert_eq!(
            episode_row(&db, show, 1, 2).await,
            (Some("Biscuits Week".into()), Some("2010-08-24".into()), 0)
        );
        assert_eq!(
            episode_row(&db, show, 7, 10).await,
            (Some("The Final".into()), Some("2016-10-26".into()), 0)
        );
        // UK series 11 = Channel 4 season 4; its negcache is cleared.
        assert_eq!(
            episode_row(&db, show, 11, 1).await,
            (Some("Cake Week".into()), Some("2020-09-22".into()), 0)
        );
        // Not in the fixture (404): stays untitled and is negcached.
        let (title, _, attempts) = episode_row(&db, show, 17, 9).await;
        assert_eq!((title, attempts), (None, 1));
        assert!(stub.hit_count_containing("/tv/87012/season/10/episode/9") == 1);
        let (key, chain) = split_state(&db, show).await;
        assert_eq!(key.as_deref(), Some("87012:17"));
        assert_eq!(
            chain.as_deref(),
            Some(
                r#"{"links":[{"tmdb_id":34549,"first_season":1},{"tmdb_id":87012,"first_season":8}]}"#
            )
        );

        // Steady state: the next pass issues zero TMDB requests.
        let before = stub.total_hits();
        let again = reconcile_split_shows(&db, &tmdb).await.unwrap();
        assert_eq!(again, SplitReconcileReport::default());
        assert_eq!(stub.total_hits(), before);

        // Per-file lookups go through the stored chain: local S8E2 is 87012
        // S1E2 and local S3E1 is 34549 S3E1.
        assert_eq!(
            episode_target(&db, show, 87012, 8, 2).await.unwrap(),
            (87012, 1, 2)
        );
        assert_eq!(
            episode_target(&db, show, 87012, 3, 1).await.unwrap(),
            (34549, 3, 1)
        );
        // Specials keep the matched entry's numbering.
        assert_eq!(
            episode_target(&db, show, 87012, 0, 1).await.unwrap(),
            (87012, 0, 1)
        );
        // A chain stored for another match is ignored.
        assert_eq!(
            episode_target(&db, show, 999, 3, 1).await.unwrap(),
            (999, 3, 1)
        );
    }

    #[tokio::test]
    async fn doctor_who_inside_its_tmdb_entry_is_left_alone() {
        // Control: seasons 1-13 fit TMDB 57243's 13. One details request, no
        // search, no episode lookups, titles untouched, decision stored.
        let db = Db::connect_memory().await.unwrap();
        let show = seed_show(&db, "Doctor Who", 57243, Some(78804)).await;
        seed_episode(&db, show, 13, 1, Some("The Halloween Apocalypse")).await;
        let stub = tmdb_stub();
        let tmdb = TmdbClient::with_base(Some("k".into()), stub.base.clone());

        let report = reconcile_split_shows(&db, &tmdb).await.unwrap();
        assert_eq!(
            report,
            SplitReconcileReport {
                checked: 1,
                ..Default::default()
            }
        );
        assert_eq!(stub.hits().len(), 1, "only /tv/57243: {:?}", stub.hits());
        assert!(stub.hits()[0].starts_with("/3/tv/57243?"));
        assert_eq!(
            episode_row(&db, show, 13, 1).await.0.as_deref(),
            Some("The Halloween Apocalypse")
        );
        assert_eq!(
            split_state(&db, show).await,
            (Some("57243:13".into()), None)
        );
        assert_eq!(
            episode_target(&db, show, 57243, 13, 1).await.unwrap(),
            (57243, 13, 1)
        );
    }

    #[tokio::test]
    async fn a_transient_failure_stores_nothing_and_retries_next_pass() {
        let db = Db::connect_memory().await.unwrap();
        let show = seed_show(&db, "The Great British Bake Off", 87012, None).await;
        seed_episode(&db, show, 11, 1, None).await;
        let stub = StubServer::start(|_| (503, "{}".to_string()));
        let tmdb = TmdbClient::with_base(Some("k".into()), stub.base.clone());

        let report = reconcile_split_shows(&db, &tmdb).await.unwrap();
        assert_eq!(report.transient, 1);
        assert_eq!(split_state(&db, show).await, (None, None));
        assert_eq!(episode_row(&db, show, 11, 1).await.2, 0);
    }

    #[tokio::test]
    async fn keyless_pass_is_a_no_op() {
        let db = Db::connect_memory().await.unwrap();
        let show = seed_show(&db, "The Great British Bake Off", 87012, None).await;
        seed_episode(&db, show, 11, 1, None).await;
        let report = reconcile_split_shows(&db, &TmdbClient::new(None))
            .await
            .unwrap();
        assert_eq!(report, SplitReconcileReport::default());
        assert_eq!(split_state(&db, show).await, (None, None));
    }
}

/// Wrong-series show matches ([`crate::show_match`], [`reconcile_show_matches`])
/// over real TMDB data for the four shows the 2026-11-28 audit found on the
/// wrong series (TMNT, One Piece, Avatar, Thomas), served from a local stub,
/// with show folders laid out the way they are on the household library.
#[cfg(test)]
mod show_match_tests {
    use super::*;
    use crate::tmdb::stub::StubServer;
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use tempfile::tempdir;

    fn fixture() -> serde_json::Value {
        serde_json::from_str(include_str!("../tests/fixtures/tmdb-show-match.json"))
            .expect("show-match fixture parses")
    }

    /// Percent-decode one query component (`+` is a space).
    fn decode(s: &str) -> String {
        let bytes = s.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            match bytes[i] {
                b'+' => out.push(b' '),
                b'%' if i + 2 < bytes.len() => {
                    let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                    match u8::from_str_radix(hex, 16) {
                        Ok(b) => {
                            out.push(b);
                            i += 2;
                        }
                        Err(_) => out.push(b'%'),
                    }
                }
                b => out.push(b),
            }
            i += 1;
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    /// A stub request as `(path without /3, decoded params without api_key)`.
    fn request(raw: &str) -> (String, BTreeMap<String, String>) {
        let (path, query) = raw.split_once('?').unwrap_or((raw, ""));
        let path = path.strip_prefix("/3").unwrap_or(path).to_string();
        let params = query
            .split('&')
            .filter(|kv| !kv.is_empty())
            .filter_map(|kv| {
                let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
                (k != "api_key").then(|| (decode(k), decode(v)))
            })
            .collect();
        (path, params)
    }

    /// Lowercase alphanumerics, "&" read as "and": how the stub finds the
    /// fixture search a query belongs to.
    fn loose(s: &str) -> String {
        s.replace('&', " and ")
            .chars()
            .filter(|c| c.is_alphanumeric())
            .flat_map(char::to_lowercase)
            .collect()
    }

    /// A TMDB stub answering from the fixture: search, details, external ids
    /// and find; 404 for anything else (episodes, content ratings).
    fn tmdb_stub() -> StubServer {
        let fx = fixture();
        StubServer::start(move |raw| {
            let (path, params) = request(raw);
            let hit = if path == "/search/tv" {
                // "Query|YYYY" answers the year-filtered search when present.
                let query = params.get("query").map_or("", String::as_str);
                let year = params.get("first_air_date_year");
                let find = |want: String| {
                    fx["search"]
                        .as_object()
                        .and_then(|m| m.iter().find(|(k, _)| loose(k) == want))
                        .map(|(_, v)| v.clone())
                };
                year.and_then(|y| find(loose(&format!("{query}|{y}"))))
                    .or_else(|| find(loose(query)))
            } else if let Some(rest) = path.strip_prefix("/tv/") {
                let parts: Vec<&str> = rest.split('/').collect();
                match parts.as_slice() {
                    [id] => fx["details"].get(*id).cloned(),
                    [id, "external_ids"] => {
                        fx["details"].get(*id).map(|d| d["external_ids"].clone())
                    }
                    _ => None,
                }
            } else if let Some(tvdb) = path.strip_prefix("/find/") {
                fx["find"].get(tvdb).cloned()
            } else {
                None
            };
            match hit {
                Some(v) => (200, v.to_string()),
                None => (404, "{}".to_string()),
            }
        })
    }

    /// Lay out a show folder: `Season N` folders holding one empty video file
    /// per listed episode, named `"{file_title} - SxxEyy - Episode.mkv"`, and
    /// an optional tvshow.nfo. Returns the folder.
    fn show_dir(
        root: &Path,
        folder: &str,
        file_title: &str,
        episodes: &[(i64, i64)],
        nfo: Option<&str>,
    ) -> PathBuf {
        let dir = root.join(folder);
        for (season, episode) in episodes {
            let season_dir = dir.join(format!("Season {season}"));
            std::fs::create_dir_all(&season_dir).unwrap();
            let name = format!("{file_title} - S{season:02}E{episode:02} - Episode.mkv");
            std::fs::write(season_dir.join(name), b"").unwrap();
        }
        if let Some(text) = nfo {
            std::fs::write(dir.join("tvshow.nfo"), text).unwrap();
        }
        dir
    }

    fn episode_file(dir: &Path, file_title: &str, season: i64, episode: i64) -> PathBuf {
        dir.join(format!("Season {season}")).join(format!(
            "{file_title} - S{season:02}E{episode:02} - Episode.mkv"
        ))
    }

    /// A show row matched to `tmdb_id` under `display`'s key (a colliding
    /// key gets the `" tmdbN"` suffix, as the scanner does).
    async fn seed_show(db: &Db, display: &str, tmdb_id: i64, tvdb_id: Option<i64>) -> i64 {
        let matched = TmdbMatch {
            tmdb_id,
            title: display.into(),
            year: None,
            overview: None,
            poster_path: None,
            imdb_id: None,
            tvdb_id,
            content_rating: Some("TV-Y7".into()),
        };
        upsert_show(db, display, "t", Some(&matched)).await.unwrap()
    }

    async fn seed_episode_at(
        db: &Db,
        show_id: i64,
        season: i64,
        episode: i64,
        path: &Path,
        height: i64,
    ) -> i64 {
        let path = path.to_str().unwrap();
        sqlx::query(
            "INSERT INTO media_files \
             (path, size_bytes, mtime, container, duration_secs, video_codec, \
              video_height, video_profile, hdr_format, audio_tracks_json, \
              subtitle_tracks_json, scanned_at) \
             VALUES (?, 1, 't', 'mkv', 1, 'h264', ?, NULL, NULL, '[]', '[]', 't')",
        )
        .bind(path)
        .bind(height)
        .execute(&db.pool)
        .await
        .unwrap();
        let file_id: i64 = sqlx::query_scalar("SELECT id FROM media_files WHERE path = ?")
            .bind(path)
            .fetch_one(&db.pool)
            .await
            .unwrap();
        let ep = TmdbEpisode {
            title: Some("from the wrong series".into()),
            air_date: Some("2024-02-22".into()),
        };
        upsert_episode(db, show_id, season, episode, file_id, Some(&ep))
            .await
            .unwrap();
        file_id
    }

    async fn show_row(db: &Db, id: i64) -> Option<(Option<i64>, Option<i64>, String, Option<i64>)> {
        sqlx::query_as("SELECT tmdb_id, tvdb_id, title, tmdb_match_rule FROM shows WHERE id = ?")
            .bind(id)
            .fetch_optional(&db.pool)
            .await
            .unwrap()
    }

    /// The 1987 TMNT folder (seasons 1-10) on the household library, as the
    /// episode counts of TMDB 160 have them.
    const TMNT_1987: &[(i64, i64)] = &[
        (1, 5),
        (2, 13),
        (3, 47),
        (4, 39),
        (5, 22),
        (6, 16),
        (7, 27),
        (8, 8),
        (9, 8),
        (10, 8),
    ];

    fn one_piece_anime() -> Vec<(i64, i64)> {
        let mut eps: Vec<(i64, i64)> = (1..=23).map(|s| (s, 1)).collect();
        eps.push((19, 29));
        eps
    }

    fn client(stub: &StubServer) -> TmdbClient {
        TmdbClient::with_base(Some("k".into()), stub.base.clone())
    }

    // TMNT: the search ties 51817 (2012, most popular), 160 (1987), 2284
    // (2003), Rise (2018) and Tales (2024) at a full title score. Only 160 has
    // a season 10; without the folder the tie went to the 2012 reboot.
    #[tokio::test]
    async fn tmnt_1987_folder_matches_160_not_the_more_popular_2012_reboot() {
        let root = tempdir().unwrap();
        let dir = show_dir(
            root.path(),
            "Teenage Mutant Ninja Turtles",
            "Teenage Mutant Ninja Turtles",
            TMNT_1987,
            None,
        );
        let stub = tmdb_stub();
        let tmdb = client(&stub);

        let blind = tmdb
            .match_show("Teenage Mutant Ninja Turtles", None)
            .await
            .unwrap();
        assert_eq!(
            blind.tmdb_id, 51817,
            "the evidence-free tie goes to TMDB's order"
        );

        let file = episode_file(&dir, "Teenage Mutant Ninja Turtles", 1, 5);
        let m = tmdb
            .match_show_at("Teenage Mutant Ninja Turtles", &file, None, &[])
            .await
            .unwrap();
        assert_eq!((m.tmdb_id, m.tvdb_id), (160, Some(74582)));
        assert_eq!(m.year, Some(1987));

        // Every later file of the show in the same scan is free.
        let before = stub.total_hits();
        let again = tmdb
            .match_show_at(
                "Teenage Mutant Ninja Turtles",
                &episode_file(&dir, "Teenage Mutant Ninja Turtles", 10, 8),
                None,
                &[],
            )
            .await
            .unwrap();
        assert_eq!(again.tmdb_id, 160);
        assert_eq!(stub.total_hits(), before);
    }

    #[tokio::test]
    async fn folder_median_runtime_counts_regular_episodes_of_the_one_folder() {
        let db = Db::connect_memory().await.unwrap();
        let add = |path: &'static str, secs: Option<i64>| {
            let db = db.clone();
            async move {
                sqlx::query(
                    "INSERT INTO media_files (path, size_bytes, mtime, duration_secs, \
                     audio_tracks_json, subtitle_tracks_json, scanned_at) \
                     VALUES (?, 1, 't', ?, '[]', '[]', 't')",
                )
                .bind(path)
                .bind(secs)
                .execute(&db.pool)
                .await
                .unwrap();
            }
        };
        add("/tv/Show/Season 1/Show - S01E01.mkv", Some(1320)).await;
        add("/tv/Show/Season 1/Show - S01E02.mkv", Some(1300)).await;
        let file = Path::new("/tv/Show/Season 1/Show - S01E01.mkv");
        // Two files are not a median yet.
        assert_eq!(folder_median_runtime(&db, file).await.unwrap(), None);
        add("/tv/Show/Season 2/Show - S02E01.mkv", Some(1310)).await;
        assert_eq!(folder_median_runtime(&db, file).await.unwrap(), Some(1310));
        // Specials, extras, unprobed files and the neighbouring "Show 2"
        // and "Show (2024)" folders do not move it.
        add("/tv/Show/Specials/Show - S00E01.mkv", Some(5400)).await;
        add("/tv/Show/Season 0/Show - S00E02.mkv", Some(5400)).await;
        add("/tv/Show/Featurettes/Making Of.mkv", Some(5400)).await;
        add("/tv/Show/Season 2/Show - S02E02.mkv", None).await;
        add("/tv/Show 2/Season 1/Show 2 - S01E01.mkv", Some(5400)).await;
        add("/tv/Show (2024)/Season 1/Show - S01E01.mkv", Some(5400)).await;
        assert_eq!(folder_median_runtime(&db, file).await.unwrap(), Some(1310));
    }

    // One Piece: the anime row (37854) and a live-action row (111110) both
    // hold files from the anime folder (seasons 1-23); the live action has 3
    // seasons. The pass folds the live-action row into the anime one.
    #[tokio::test]
    async fn one_piece_rows_split_across_anime_and_live_action_fold_into_the_anime() {
        let root = tempdir().unwrap();
        let dir = show_dir(
            root.path(),
            "One Piece",
            "One Piece",
            &one_piece_anime(),
            None,
        );
        let db = Db::connect_memory().await.unwrap();
        let anime = seed_show(&db, "One Piece", 37854, Some(81797)).await;
        let live = seed_show(&db, "One Piece", 111110, Some(392276)).await;
        assert_ne!(anime, live);
        let a1 = seed_episode_at(
            &db,
            anime,
            1,
            1,
            &episode_file(&dir, "One Piece", 1, 1),
            1080,
        )
        .await;
        seed_episode_at(
            &db,
            live,
            19,
            29,
            &episode_file(&dir, "One Piece", 19, 29),
            1080,
        )
        .await;
        // A lower-resolution second copy of S01E01 on the live-action row,
        // with watch progress the anime row's episode does not have.
        let extra = dir.join("Season 1").join("One Piece - S01E01 - 720p.mkv");
        std::fs::write(&extra, b"").unwrap();
        seed_episode_at(&db, live, 1, 1, &extra, 720).await;
        let live_s1: i64 =
            sqlx::query_scalar("SELECT id FROM episodes WHERE show_id = ? AND season = 1")
                .bind(live)
                .fetch_one(&db.pool)
                .await
                .unwrap();
        sqlx::query(
            "INSERT INTO media_watch_state (sub, media_kind, media_id, position_secs, duration_secs, watched_at, completed) \
             VALUES ('u', 'episode', ?, 600, 1400, 't', 0)",
        )
        .bind(live_s1)
        .execute(&db.pool)
        .await
        .unwrap();

        let stub = tmdb_stub();
        let tmdb = client(&stub);
        let report = reconcile_show_matches(&db, &tmdb).await.unwrap();
        assert_eq!(
            (
                report.checked,
                report.rematched,
                report.merged,
                report.transient
            ),
            (2, 1, 1, 0)
        );
        assert_eq!(
            show_row(&db, live).await,
            None,
            "the live-action row is gone"
        );
        let (tmdb_id, _, _, rule) = show_row(&db, anime).await.unwrap();
        assert_eq!((tmdb_id, rule), (Some(37854), Some(SHOW_MATCH_RULE)));
        let eps: Vec<(i64, i64, i64, Option<String>)> = sqlx::query_as(
            "SELECT season, episode, file_id, title FROM episodes WHERE show_id = ? ORDER BY season",
        )
        .bind(anime)
        .fetch_all(&db.pool)
        .await
        .unwrap();
        assert_eq!(eps.len(), 2);
        assert_eq!((eps[0].0, eps[0].2), (1, a1), "the 1080p copy keeps S01E01");
        // S19E29 moved over untitled (the stub has no episode data: 404,
        // negcached) instead of keeping the live action's title.
        assert_eq!((eps[1].0, eps[1].1, eps[1].3.clone()), (19, 29, None));
        let anime_s1: i64 =
            sqlx::query_scalar("SELECT id FROM episodes WHERE show_id = ? AND season = 1")
                .bind(anime)
                .fetch_one(&db.pool)
                .await
                .unwrap();
        let progress: Vec<i64> = sqlx::query_scalar("SELECT media_id FROM media_watch_state")
            .fetch_all(&db.pool)
            .await
            .unwrap();
        assert_eq!(
            progress,
            vec![anime_s1],
            "watch progress follows the episode"
        );

        // Steady state: nothing left to check, zero TMDB requests.
        let before = stub.total_hits();
        tmdb.begin_scan();
        assert_eq!(
            reconcile_show_matches(&db, &tmdb).await.unwrap(),
            MatchReconcileReport::default()
        );
        assert_eq!(stub.total_hits(), before);
    }

    // Avatar (matched 82452, the 2024 live action: seasons of 8 and 7) and
    // Thomas (matched 242531, a 2022 entry with one 4-episode season) move to
    // the series their folders hold: 246 and 2304.
    #[tokio::test]
    async fn avatar_and_thomas_rows_rebind_to_the_series_on_disk() {
        let root = tempdir().unwrap();
        let avatar_dir = show_dir(
            root.path(),
            "Avatar - The Last Airbender",
            "Avatar.The.Last.Airbender",
            &[(1, 1), (1, 20), (2, 20), (3, 21)],
            Some("<tvshow><tmdbid>246</tmdbid><tvdbid>74852</tvdbid></tvshow>"),
        );
        let thomas_eps: Vec<(i64, i64)> = (1..=17).map(|s| (s, 20)).collect();
        let thomas_dir = show_dir(
            root.path(),
            "Thomas the Tank Engine & Friends",
            "Thomas the Tank Engine & Friends",
            &thomas_eps,
            // Jellyfin's own (wrong) match; no TVDB id, and its TMDB id is
            // never read.
            Some("<tvshow><tmdbid>242531</tmdbid></tvshow>"),
        );
        let db = Db::connect_memory().await.unwrap();
        let avatar = seed_show(&db, "Avatar The Last Airbender", 82452, Some(385925)).await;
        let thomas = seed_show(&db, "Thomas the Tank Engine & Friends", 242531, None).await;
        for (s, e) in [(1, 1), (1, 20), (3, 21)] {
            seed_episode_at(
                &db,
                avatar,
                s,
                e,
                &episode_file(&avatar_dir, "Avatar.The.Last.Airbender", s, e),
                1080,
            )
            .await;
        }
        seed_episode_at(
            &db,
            thomas,
            1,
            20,
            &episode_file(&thomas_dir, "Thomas the Tank Engine & Friends", 1, 20),
            1080,
        )
        .await;
        sqlx::query("UPDATE shows SET tmdb_split_key = '82452:3' WHERE id = ?")
            .bind(avatar)
            .execute(&db.pool)
            .await
            .unwrap();

        let stub = tmdb_stub();
        let tmdb = client(&stub);
        let report = reconcile_show_matches(&db, &tmdb).await.unwrap();
        assert_eq!((report.checked, report.rematched, report.merged), (2, 2, 0));

        let (tmdb_id, tvdb_id, title, rule) = show_row(&db, avatar).await.unwrap();
        assert_eq!((tmdb_id, tvdb_id), (Some(246), Some(74852)));
        assert_eq!(title, "Avatar: The Last Airbender");
        assert_eq!(rule, Some(SHOW_MATCH_RULE));
        let (tmdb_id, tvdb_id, title, _) = show_row(&db, thomas).await.unwrap();
        assert_eq!((tmdb_id, tvdb_id), (Some(2304), Some(78949)));
        assert_eq!(title, "Thomas & Friends");

        // The wrong series' episode data is gone (the stub serves no episodes:
        // each lookup is a definitive miss and negcached), the split chain is
        // left for the split pass to re-decide on the new match.
        let left: Vec<(Option<String>, i64)> =
            sqlx::query_as("SELECT title, tmdb_lookup_attempts FROM episodes WHERE show_id = ?")
                .bind(avatar)
                .fetch_all(&db.pool)
                .await
                .unwrap();
        assert_eq!(left, vec![(None, 1); 3]);
        let (key, chain) = sqlx::query_as::<_, (Option<String>, Option<String>)>(
            "SELECT tmdb_split_key, tmdb_split_chain FROM shows WHERE id = ?",
        )
        .bind(avatar)
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!((key, chain), (None, None));
        assert!(stub.hit_count_containing("/tv/246/season/1/episode/20") == 1);
    }

    // Control: shows already on the right series stay, including the live
    // action One Piece in its own "(2023)" folder and both tie-breaks the
    // folder cannot decide.
    #[tokio::test]
    async fn correct_matches_do_not_change() {
        let root = tempdir().unwrap();
        let tmnt_dir = show_dir(
            root.path(),
            "Teenage Mutant Ninja Turtles",
            "Teenage Mutant Ninja Turtles",
            TMNT_1987,
            None,
        );
        let anime_dir = show_dir(
            root.path(),
            "One Piece",
            "One Piece",
            &one_piece_anime(),
            None,
        );
        let live_dir = show_dir(
            root.path(),
            "ONE PIECE (2023)",
            "ONE.PIECE.2023",
            &[(1, 8), (2, 8)],
            Some("<tvshow><tvdbid>392276</tvdbid></tvshow>"),
        );
        let avatar_dir = show_dir(
            root.path(),
            "Avatar - The Last Airbender",
            "Avatar.The.Last.Airbender",
            &[(1, 20), (3, 21)],
            None,
        );
        let db = Db::connect_memory().await.unwrap();
        let rows = [
            (
                seed_show(&db, "Teenage Mutant Ninja Turtles", 160, Some(74582)).await,
                160,
                episode_file(&tmnt_dir, "Teenage Mutant Ninja Turtles", 1, 5),
            ),
            (
                seed_show(&db, "One Piece", 37854, Some(81797)).await,
                37854,
                episode_file(&anime_dir, "One Piece", 1, 1),
            ),
            (
                seed_show(&db, "ONE PIECE 2023", 111110, Some(392276)).await,
                111110,
                episode_file(&live_dir, "ONE.PIECE.2023", 1, 8),
            ),
            (
                seed_show(&db, "Avatar The Last Airbender", 246, Some(74852)).await,
                246,
                episode_file(&avatar_dir, "Avatar.The.Last.Airbender", 1, 20),
            ),
        ];
        for (show, _, file) in &rows {
            let name = file.file_name().unwrap().to_str().unwrap();
            let ParsedName::Episode {
                season, episode, ..
            } = filename::parse_filename(name)
            else {
                panic!("{name} parses as an episode");
            };
            seed_episode_at(&db, *show, season, episode, file, 1080).await;
        }
        let stub = tmdb_stub();
        let tmdb = client(&stub);
        let report = reconcile_show_matches(&db, &tmdb).await.unwrap();
        assert_eq!(
            (report.checked, report.rematched, report.transient),
            (4, 0, 0)
        );
        for (show, tmdb_id, _) in &rows {
            let (got, _, _, rule) = show_row(&db, *show).await.unwrap();
            assert_eq!((got, rule), (Some(*tmdb_id), Some(SHOW_MATCH_RULE)));
        }
        // Checking never re-fetches episodes or enriches.
        assert_eq!(stub.hit_count_containing("/season/"), 0);
        assert_eq!(stub.hit_count_containing("/external_ids"), 0);

        // A new file in the live-action folder matches the live action.
        tmdb.begin_scan();
        let m = tmdb
            .match_show_at(
                "ONE PIECE 2023",
                &episode_file(&live_dir, "ONE.PIECE.2023", 2, 8),
                None,
                &[],
            )
            .await
            .unwrap();
        assert_eq!(m.tmdb_id, 111110);
    }

    // A tie the folder cannot decide (one season of 8 local episodes: both
    // Avatars have it) keeps the stored match whichever way TMDB's popularity
    // order swings; with nothing stored, TMDB's order decides as before.
    #[tokio::test]
    async fn an_undecidable_tie_keeps_the_stored_match() {
        let root = tempdir().unwrap();
        let eps: Vec<(i64, i64)> = (1..=8).map(|e| (1, e)).collect();
        let dir = show_dir(
            root.path(),
            "Avatar The Last Airbender",
            "Avatar The Last Airbender",
            &eps,
            None,
        );
        let file = episode_file(&dir, "Avatar The Last Airbender", 1, 1);
        let stub = tmdb_stub();
        let tmdb = client(&stub);
        let stored = tmdb
            .match_show_at("Avatar The Last Airbender", &file, Some(82452), &[])
            .await;
        assert_eq!(stored.map(|m| m.tmdb_id), Some(82452));
        let fresh = tmdb
            .match_show_at("Avatar The Last Airbender", &file, None, &[])
            .await;
        assert_eq!(fresh.map(|m| m.tmdb_id), Some(246));
    }

    /// Episodes 1..=n of each listed season.
    fn seasons_of(counts: &[i64]) -> Vec<(i64, i64)> {
        counts
            .iter()
            .zip(1..)
            .flat_map(|(n, s)| (1..=*n).map(move |e| (s, e)))
            .collect()
    }

    // Controls from the library replay, each a shape a cruder rule got wrong:
    // "Friends" ties "Among Friends" (23 seasons) by word subset; Bake Off's
    // tvshow.nfo carries An Extra Slice's TVDB id (Jellyfin's mismatch) and
    // no entry covers its 17 series; Dragon Ball Super is one 131-episode
    // TMDB season against TVDB seasons 1-5, while "Super Dragon Ball Heroes"
    // has 6. All keep their match; the Beerus row holding Dragon Ball Super
    // season 5 files folds into the Dragon Ball Super row.
    #[tokio::test]
    async fn spin_offs_wrong_nfo_and_one_season_anime_keep_their_match() {
        let root = tempdir().unwrap();
        let friends = show_dir(
            root.path(),
            "Friends",
            "Friends",
            &seasons_of(&[23, 24, 25, 24, 24, 25, 24, 24, 23, 17]),
            Some("<tvshow><tvdbid>79168</tvdbid></tvshow>"),
        );
        let bake = show_dir(
            root.path(),
            "The Great British Bake Off",
            "The Great British Bake Off",
            &seasons_of(&[
                6, 8, 10, 10, 10, 10, 10, 10, 10, 10, 10, 10, 10, 10, 10, 10, 10,
            ]),
            Some("<tvshow><tvdbid>284546</tvdbid></tvshow>"),
        );
        let dbs = show_dir(
            root.path(),
            "Dragon Ball Super",
            "Dragon Ball Super",
            &seasons_of(&[14, 13, 19, 30, 55]),
            None,
        );
        let db = Db::connect_memory().await.unwrap();
        let friends_row = seed_show(&db, "Friends", 1668, Some(79168)).await;
        let bake_row = seed_show(&db, "The Great British Bake Off", 87012, None).await;
        let dbs_row = seed_show(&db, "Dragon Ball Super", 62715, Some(295068)).await;
        let beerus_row = seed_show(&db, "Dragon Ball Super Beerus", 312359, Some(473154)).await;
        seed_episode_at(
            &db,
            friends_row,
            1,
            1,
            &episode_file(&friends, "Friends", 1, 1),
            1080,
        )
        .await;
        seed_episode_at(
            &db,
            bake_row,
            1,
            1,
            &episode_file(&bake, "The Great British Bake Off", 1, 1),
            1080,
        )
        .await;
        seed_episode_at(
            &db,
            dbs_row,
            1,
            1,
            &episode_file(&dbs, "Dragon Ball Super", 1, 1),
            1080,
        )
        .await;
        seed_episode_at(
            &db,
            beerus_row,
            5,
            1,
            &episode_file(&dbs, "Dragon Ball Super", 5, 1),
            1080,
        )
        .await;

        let stub = tmdb_stub();
        let tmdb = client(&stub);
        let report = reconcile_show_matches(&db, &tmdb).await.unwrap();
        assert_eq!(
            (report.rematched, report.merged, report.transient),
            (1, 1, 0)
        );
        assert_eq!(show_row(&db, friends_row).await.unwrap().0, Some(1668));
        assert_eq!(show_row(&db, bake_row).await.unwrap().0, Some(87012));
        assert_eq!(show_row(&db, dbs_row).await.unwrap().0, Some(62715));
        assert_eq!(show_row(&db, beerus_row).await, None);
        let s5: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM episodes WHERE show_id = ? AND season = 5")
                .bind(dbs_row)
                .fetch_one(&db.pool)
                .await
                .unwrap();
        assert_eq!(s5, 1);
    }

    // A folder is one show: 19 "Digimon Adventure S01Exx" BDRips sit in the
    // 1999 "Digimon - Digital Monsters" folder (Sonarr imported them as its
    // season 1). Their own search never ties the 1999 entry (31654); the row
    // holding the rest of the folder brings it in, and the 2020 reboot
    // (98034, 67 episodes) cannot hold the folder's 104.
    #[tokio::test]
    async fn files_of_one_folder_matched_to_a_reboot_join_the_folder_series() {
        let root = tempdir().unwrap();
        let dir = show_dir(
            root.path(),
            "Digimon - Digital Monsters",
            "Digimon - Digital Monsters",
            &seasons_of(&[54, 50]),
            None,
        );
        let bdrip = dir
            .join("Season 1")
            .join("Digimon Adventure S01E01 (BDRip 1080p Dual Audio) Eng Dub.mkv");
        std::fs::write(&bdrip, b"").unwrap();
        let db = Db::connect_memory().await.unwrap();
        let dub = seed_show(&db, "Digimon Digital Monsters", 31654, None).await;
        let reboot = seed_show(&db, "Digimon Adventure", 98034, Some(376003)).await;
        seed_episode_at(
            &db,
            dub,
            1,
            3,
            &episode_file(&dir, "Digimon - Digital Monsters", 1, 3),
            720,
        )
        .await;
        seed_episode_at(&db, reboot, 1, 1, &bdrip, 1080).await;
        // The reboot's title and still pin for the slot: the 7DS case, a
        // merged row showing the wrong series' episode.
        sqlx::query(
            "UPDATE episodes SET title = 'Reboot Title', tmdb_episode = 4 WHERE show_id = ?",
        )
        .bind(reboot)
        .execute(&db.pool)
        .await
        .unwrap();

        // A new BDRip file in the folder, before the pass runs: no row is
        // stored under its name, so the folder's series decides.
        let stub = tmdb_stub();
        let tmdb = client(&stub);
        let siblings = folder_show_ids(&db, &dir, Some(reboot)).await.unwrap();
        assert_eq!(siblings, vec![31654]);
        let m = tmdb
            .match_show_at("Digimon Adventure", &bdrip, None, &siblings)
            .await
            .unwrap();
        assert_eq!(m.tmdb_id, 31654);

        let report = reconcile_show_matches(&db, &tmdb).await.unwrap();
        assert_eq!((report.rematched, report.merged), (1, 1));
        assert_eq!(show_row(&db, reboot).await, None);
        let eps: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM episodes WHERE show_id = ?")
            .bind(dub)
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(eps, 2);
        let moved: (Option<String>, Option<i64>) = sqlx::query_as(
            "SELECT title, tmdb_episode FROM episodes WHERE show_id = ? AND season = 1 AND episode = 1",
        )
        .bind(dub)
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_ne!(
            moved.0.as_deref(),
            Some("Reboot Title"),
            "the old series' title goes"
        );
        assert_eq!(moved.1, None, "and its still pin");
    }

    /// The "Lost in Space (2018)" folder as it is on disk: Sonarr-named
    /// seasons 1-2, scene-named season 3.
    fn lost_in_space_files(root: &Path) -> Vec<(i64, i64, PathBuf)> {
        let dir = root.join("Lost in Space (2018)");
        let mut files = Vec::new();
        for season in 1..=3_i64 {
            let season_dir = dir.join(format!("Season {season}"));
            std::fs::create_dir_all(&season_dir).unwrap();
            let count = if season == 3 { 8 } else { 10 };
            for episode in 1..=count {
                let name = if season == 3 {
                    format!(
                        "Lost.In.Space.S03E{episode:02}.Title.EAC3.5.1.1080p.WEBRip.x265-iVy.mkv"
                    )
                } else {
                    format!(
                        "Lost in Space (2018) - S{season:02}E{episode:02} - Title WEBRip-2160p.mkv"
                    )
                };
                let path = season_dir.join(name);
                std::fs::write(&path, b"").unwrap();
                files.push((season, episode, path));
            }
        }
        files
    }

    async fn file_owners(db: &Db) -> Vec<(i64, i64)> {
        sqlx::query_as(
            "SELECT file_id, COUNT(*) FROM episodes GROUP BY file_id HAVING COUNT(*) > 1",
        )
        .fetch_all(&db.pool)
        .await
        .unwrap()
    }

    // Production after the 1383554 deploy: show 399 matched the 1965 series
    // (3051), checked under rule 1, holding all 28 files; show 803, the
    // unmatched "Lost in Space (2018" row, still holding seasons 1-2 for the
    // same files. The rule-2 pass folds 803 into 399 and moves 399 to the
    // 2018 series (75758), with no file listed twice.
    #[tokio::test]
    async fn lost_in_space_2018_leaves_the_1965_series_and_its_stale_copy_folds() {
        let root = tempdir().unwrap();
        let files = lost_in_space_files(root.path());
        let db = Db::connect_memory().await.unwrap();
        let matched = seed_show(&db, "Lost in Space", 3051, Some(72923)).await;
        let stale = upsert_show(&db, "Lost in Space (2018", "t", None)
            .await
            .unwrap();
        sqlx::query("UPDATE shows SET tmdb_match_rule = 1 WHERE id = ?")
            .bind(matched)
            .execute(&db.pool)
            .await
            .unwrap();
        for (season, episode, path) in &files {
            let file_id = seed_episode_at(&db, matched, *season, *episode, path, 2160).await;
            if *season < 3 {
                upsert_episode(&db, stale, *season, *episode, file_id, None)
                    .await
                    .unwrap();
            }
        }
        assert_eq!(file_owners(&db).await.len(), 20, "the production state");

        let stub = tmdb_stub();
        let tmdb = client(&stub);
        let report = reconcile_show_matches(&db, &tmdb).await.unwrap();
        assert_eq!(
            (report.folded, report.rematched, report.transient),
            (1, 1, 0)
        );
        assert_eq!(show_row(&db, stale).await, None);
        let (tmdb_id, tvdb_id, _, rule) = show_row(&db, matched).await.unwrap();
        assert_eq!(
            (tmdb_id, tvdb_id, rule),
            (Some(75758), Some(343253), Some(SHOW_MATCH_RULE))
        );
        assert_eq!(file_owners(&db).await, vec![]);
        let eps: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM episodes WHERE show_id = ?")
            .bind(matched)
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(eps, 28);
    }

    // The deploy ordering that produced that state: the scan's backfill of
    // the unchanged season 1-2 files runs before the pass. Before the fix it
    // parsed "Lost in Space (2018", found nothing, took the folder's other
    // row (the 1965 match) as the only candidate and bound the files to it,
    // so the pass then searched by those files and found nothing either.
    // Now the backfill searches "Lost in Space" for 2018 and every row ends
    // on the 2018 series.
    #[tokio::test]
    async fn lost_in_space_scan_from_the_pre_deploy_state_ends_on_the_2018_series() {
        let root = tempdir().unwrap();
        let files = lost_in_space_files(root.path());
        let db = Db::connect_memory().await.unwrap();
        let matched = seed_show(&db, "Lost in Space", 3051, Some(72923)).await;
        let stale = upsert_show(&db, "Lost in Space (2018", "t", None)
            .await
            .unwrap();
        for (season, episode, path) in &files {
            let owner = if *season == 3 { matched } else { stale };
            seed_episode_at(&db, owner, *season, *episode, path, 2160).await;
        }
        let stub = tmdb_stub();
        let tmdb = client(&stub);
        tmdb.begin_scan();
        for (_, _, path) in &files {
            let name = path.file_name().unwrap().to_str().unwrap();
            let parsed = filename::classify(filename::RootKind::Shows, path, name);
            backfill_metadata(&db, path.to_str().unwrap(), &parsed, &tmdb)
                .await
                .unwrap();
        }
        reconcile_show_matches(&db, &tmdb).await.unwrap();
        let rows: Vec<(i64, Option<i64>, i64)> = sqlx::query_as(
            "SELECT s.id, s.tmdb_id, COUNT(e.id) FROM shows s \
             LEFT JOIN episodes e ON e.show_id = s.id GROUP BY s.id",
        )
        .fetch_all(&db.pool)
        .await
        .unwrap();
        assert_eq!(rows.len(), 1, "one Lost in Space row: {rows:?}");
        assert_eq!((rows[0].1, rows[0].2), (Some(75758), 28));
        assert_eq!(file_owners(&db).await, vec![]);
    }

    // Two unmatched copies of one show (Yellowstone (2018 x2, Land of the
    // Lustrous x2 on production) fold into the older; an unmatched row that
    // shares only part of its files is left alone.
    #[tokio::test]
    async fn unmatched_copies_fold_into_the_older_and_partial_overlaps_stay() {
        let root = tempdir().unwrap();
        let dir = show_dir(root.path(), "Show", "Show", &[(1, 1), (1, 2)], None);
        let db = Db::connect_memory().await.unwrap();
        let older = upsert_show(&db, "Show A", "t", None).await.unwrap();
        let newer = upsert_show(&db, "Show B", "t", None).await.unwrap();
        let partial = upsert_show(&db, "Show C", "t", None).await.unwrap();
        let f1 = seed_episode_at(&db, older, 1, 1, &episode_file(&dir, "Show", 1, 1), 1080).await;
        upsert_episode(&db, newer, 1, 1, f1, None).await.unwrap();
        let f2 = seed_episode_at(&db, partial, 1, 2, &episode_file(&dir, "Show", 1, 2), 1080).await;
        upsert_episode(&db, older, 1, 2, f2, None).await.unwrap();
        let own = dir.join("Season 1").join("Show - S01E03 - Own.mkv");
        std::fs::write(&own, b"").unwrap();
        seed_episode_at(&db, partial, 1, 3, &own, 1080).await;

        assert_eq!(fold_stale_show_rows(&db).await.unwrap(), 1);
        assert!(show_row(&db, newer).await.is_none());
        assert!(show_row(&db, older).await.is_some());
        assert!(show_row(&db, partial).await.is_some());
        assert_eq!(fold_stale_show_rows(&db).await.unwrap(), 0);
    }

    // What kept 3051 on production: a search that finds nothing left the
    // folder's other match (the 1965 series) as the only candidate, and a lone
    // candidate won by default. An entry the search did not return must now
    // fit the folder on its own: wrong era here, so no match at all.
    #[tokio::test]
    async fn a_lone_sibling_match_the_folder_rules_out_is_not_taken() {
        let root = tempdir().unwrap();
        let files = lost_in_space_files(root.path());
        let stub = tmdb_stub();
        let tmdb = client(&stub);
        tmdb.begin_scan();
        let (_, _, file) = &files[0];
        assert!(
            tmdb.match_show_at("LIS", file, None, &[3051])
                .await
                .is_none()
        );
        // Era fits but the series is far too small for the folder's 28 files.
        let small = root.path().join("Battlestar Galactica (2004)");
        let season = small.join("Season 1");
        std::fs::create_dir_all(&season).unwrap();
        for e in 1..=10 {
            std::fs::write(season.join(format!("BSG - S01E{e:02} - x.mkv")), b"").unwrap();
        }
        let file = season.join("BSG - S01E01 - x.mkv");
        assert!(
            tmdb.match_show_at("BSG", &file, None, &[71365])
                .await
                .is_none()
        );
        assert_eq!(
            tmdb.match_show_at("BSG", &file, None, &[1972])
                .await
                .map(|m| m.tmdb_id),
            Some(1972)
        );
    }

    // "Adventure.Time.2008-S10E04" files (Season 10 of the 278-episode
    // folder) searched "Adventure Time" for 2008; TMDB dates the series 2010,
    // so the year guard left only undated spin-offs, and the ten-episode
    // "Bubblegum & Marceline" (326337) got a row of its own on production.
    // When nothing the search tied can hold the folder, the year-less search
    // and the stored match are weighed by the folder instead.
    #[tokio::test]
    async fn a_title_year_tvdb_dates_two_years_early_does_not_pick_a_spin_off() {
        let root = tempdir().unwrap();
        let mut episodes = Vec::new();
        for season in 1..=10 {
            episodes.extend((1..=26).map(|e| (season, e)));
        }
        let dir = show_dir(
            root.path(),
            "Adventure Time",
            "Adventure Time",
            &episodes,
            None,
        );
        let season = dir.join("Season 10");
        let file =
            season.join("Adventure.Time.2008-S10E04-Bonnibel.Bubblegum.1080p.BluRay.x265.ImE.mkv");
        std::fs::write(&file, b"").unwrap();
        let name = file.file_name().unwrap().to_str().unwrap();
        let ParsedName::Episode { show, .. } =
            filename::classify(filename::RootKind::Shows, &file, name)
        else {
            panic!("not an episode");
        };
        assert_eq!(show, "Adventure Time 2008");
        let stub = tmdb_stub();
        let tmdb = client(&stub);
        tmdb.begin_scan();
        for stored in [None, Some(15260)] {
            let m = tmdb.match_show_at(&show, &file, stored, &[]).await.unwrap();
            assert_eq!(m.tmdb_id, 15260, "stored {stored:?}");
        }
    }

    // "[Sokudo] Land of the Lustrous - S01E01" parsed as "Sokudo] Land of
    // the Lustrous", which nothing matches, so two unmatched rows held the
    // folder. Parsed right, the backfill matches 74091; TMDB answering no
    // episode must not leave the new row empty beside the unmatched ones.
    #[tokio::test]
    async fn a_group_tagged_unmatched_show_moves_to_its_match_in_one_scan() {
        let root = tempdir().unwrap();
        let dir = root.path().join("Land of the Lustrous").join("Season 1");
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::connect_memory().await.unwrap();
        let first = upsert_show(&db, "Sokudo] Land of the Lustrous", "t", None)
            .await
            .unwrap();
        let second = upsert_show(&db, "Sokudo Land of the Lustrous", "t", None)
            .await
            .unwrap();
        let mut files = Vec::new();
        for e in 1..=12 {
            let path = dir.join(format!(
                "[Sokudo] Land of the Lustrous - S01E{e:02} [1080p BD][AV1][dual audio].mkv"
            ));
            std::fs::write(&path, b"").unwrap();
            let file_id = seed_episode_at(&db, first, 1, e, &path, 1080).await;
            if e == 1 {
                upsert_episode(&db, second, 1, 1, file_id, None)
                    .await
                    .unwrap();
            }
            files.push(path);
        }
        let stub = tmdb_stub();
        let tmdb = client(&stub);
        tmdb.begin_scan();
        for path in &files {
            let name = path.file_name().unwrap().to_str().unwrap();
            let parsed = filename::classify(filename::RootKind::Shows, path, name);
            backfill_metadata(&db, path.to_str().unwrap(), &parsed, &tmdb)
                .await
                .unwrap();
        }
        reconcile_show_matches(&db, &tmdb).await.unwrap();
        let rows: Vec<(Option<i64>, i64)> = sqlx::query_as(
            "SELECT s.tmdb_id, COUNT(e.id) FROM shows s \
             LEFT JOIN episodes e ON e.show_id = s.id GROUP BY s.id",
        )
        .fetch_all(&db.pool)
        .await
        .unwrap();
        assert_eq!(rows, vec![(Some(74091), 12)]);
        assert_eq!(file_owners(&db).await, vec![]);
    }

    // A matched, rated row takes the backfill's fast path, which never moved
    // a file off the stale group-tagged row ("[Yameii] Attack on Titan"
    // beside "Attack on Titan", live 2026-11-28). The file moves to the slot
    // it parses to, even with TMDB answering no episode.
    #[tokio::test]
    async fn a_stale_row_gives_its_file_to_the_rated_match() {
        let root = tempdir().unwrap();
        let dir = root.path().join("Land of the Lustrous").join("Season 1");
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::connect_memory().await.unwrap();
        let matched = seed_show(&db, "Land of the Lustrous", 74091, None).await;
        let kept = dir.join("Land of the Lustrous - S01E01 - Shine.mkv");
        std::fs::write(&kept, b"").unwrap();
        seed_episode_at(&db, matched, 1, 1, &kept, 1080).await;
        let stale = upsert_show(&db, "Sokudo] Land of the Lustrous", "t", None)
            .await
            .unwrap();
        let path =
            dir.join("[Sokudo] Land of the Lustrous - S01E12 [1080p BD][AV1][dual audio].mkv");
        std::fs::write(&path, b"").unwrap();
        let file = seed_episode_at(&db, stale, 1, 12, &path, 1080).await;
        let stub = tmdb_stub();
        let tmdb = client(&stub);
        tmdb.begin_scan();
        let name = path.file_name().unwrap().to_str().unwrap();
        let parsed = filename::classify(filename::RootKind::Shows, &path, name);
        backfill_metadata(&db, path.to_str().unwrap(), &parsed, &tmdb)
            .await
            .unwrap();
        let owner: Vec<(i64, i64, i64)> =
            sqlx::query_as("SELECT show_id, season, episode FROM episodes WHERE file_id = ?")
                .bind(file)
                .fetch_all(&db.pool)
                .await
                .unwrap();
        assert_eq!(owner, vec![(matched, 1, 12)]);
        reconcile_show_matches(&db, &tmdb).await.unwrap();
        assert_eq!(
            show_row(&db, stale).await,
            None,
            "the emptied stale row is gone"
        );
    }

    // "ONE PIECE (2023)" files parse to the key "one piece", the anime's row.
    // The fast path looked them up as anime episodes, whose slots the anime
    // files hold, so all 16 stayed unbound and the live action had no row
    // (live 2026-11-28; Cowboy Bebop (2021) the same). A file no row holds,
    // in a folder the keyed row has nothing in, takes the folder-aware match.
    #[tokio::test]
    async fn a_remake_folder_keyed_to_the_original_row_gets_its_own_row() {
        let root = tempdir().unwrap();
        let anime_dir = show_dir(
            root.path(),
            "One Piece",
            "One Piece",
            &one_piece_anime(),
            None,
        );
        let live_dir = root.path().join("ONE PIECE (2023)").join("Season 1");
        std::fs::create_dir_all(&live_dir).unwrap();
        let db = Db::connect_memory().await.unwrap();
        let anime = seed_show(&db, "One Piece", 37854, Some(81797)).await;
        sqlx::query("UPDATE shows SET title = 'ONE PIECE 2023' WHERE id = ?")
            .bind(anime)
            .execute(&db.pool)
            .await
            .unwrap();
        seed_episode_at(
            &db,
            anime,
            1,
            1,
            &episode_file(&anime_dir, "One Piece", 1, 1),
            1080,
        )
        .await;
        let mut live = Vec::new();
        for (e, title) in [(1, "ROMANCE.DAWN"), (2, "The.Man.in.the.Straw.Hat")] {
            let path = live_dir.join(format!(
                "One.Piece.2023.S01E{e:02}.{title}.2160p.NF.WEB-DL.DDP5.1.Atmos.H.265-FLUX.mkv"
            ));
            std::fs::write(&path, b"").unwrap();
            live.push((seed_unbound_file(&db, &path, 2160).await, path));
        }
        let stub = tmdb_stub();
        let tmdb = client(&stub);
        tmdb.begin_scan();
        for (_, path) in &live {
            let name = path.file_name().unwrap().to_str().unwrap();
            let parsed = filename::classify(filename::RootKind::Shows, path, name);
            assert!(
                backfill_metadata(&db, path.to_str().unwrap(), &parsed, &tmdb)
                    .await
                    .unwrap()
            );
        }
        let report = reconcile_show_matches(&db, &tmdb).await.unwrap();
        let rows: Vec<(Option<i64>, String, i64)> = sqlx::query_as(
            "SELECT s.tmdb_id, s.title, COUNT(e.id) FROM shows s \
             LEFT JOIN episodes e ON e.show_id = s.id GROUP BY s.id ORDER BY s.id",
        )
        .fetch_all(&db.pool)
        .await
        .unwrap();
        assert_eq!(
            rows,
            vec![
                (Some(37854), "One Piece".to_string(), 1),
                (Some(111110), "ONE PIECE".to_string(), 2),
            ]
        );
        assert_eq!(report.retitled, 1, "the anime row takes its TMDB name");
        let norm: String = sqlx::query_scalar("SELECT norm_title FROM shows WHERE id = ?")
            .bind(anime)
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(norm, "one piece", "the lookup key stays");
        // The next scan's backfill finds the files held and takes the fast
        // path: no request.
        tmdb.begin_scan();
        let before = stub.total_hits();
        for (_, path) in &live {
            let name = path.file_name().unwrap().to_str().unwrap();
            let parsed = filename::classify(filename::RootKind::Shows, path, name);
            backfill_metadata(&db, path.to_str().unwrap(), &parsed, &tmdb)
                .await
                .unwrap();
        }
        assert_eq!(stub.total_hits(), before);
    }

    // Live 2026-11-28: 3,931 unchanged files took the slow path on every
    // scan, 78 TMDB searches. Rows keyed under an older normalization
    // ("bob's burgers"; files now key "bob s burgers") were found by none of
    // their files, names that key elsewhere ("Bobs.Burgers") missed the row
    // holding them, and rows TMDB has no rating for ("Um, Actually") were
    // re-matched for one. One pass re-keys the stale row; after it a steady
    // scan asks TMDB nothing.
    #[tokio::test]
    async fn a_steady_scan_searches_nothing_for_stale_keys_or_unrated_shows() {
        let root = tempdir().unwrap();
        let bobs = root.path().join("Bob's Burgers").join("Season 1");
        let um = root.path().join("Um, Actually").join("Season 1");
        std::fs::create_dir_all(&bobs).unwrap();
        std::fs::create_dir_all(&um).unwrap();
        let db = Db::connect_memory().await.unwrap();
        let burgers = seed_show(&db, "Bob's Burgers", 32726, None).await;
        let actually = seed_show(&db, "Um, Actually", 126565, None).await;
        sqlx::query(
            "UPDATE shows SET norm_title = 'bob''s burgers', content_rating = 'TV-14', \
             tmdb_match_rule = ? WHERE id = ?",
        )
        .bind(SHOW_MATCH_RULE)
        .bind(burgers)
        .execute(&db.pool)
        .await
        .unwrap();
        sqlx::query("UPDATE shows SET tmdb_match_rule = ? WHERE id = ?")
            .bind(SHOW_MATCH_RULE)
            .bind(actually)
            .execute(&db.pool)
            .await
            .unwrap();
        let mut files = Vec::new();
        for (dir, show, season, episode, name) in [
            (
                &bobs,
                burgers,
                1,
                1,
                "Bob's Burgers - S01E01 - Human Flesh WEBDL-1080p.mkv",
            ),
            (
                &bobs,
                burgers,
                1,
                2,
                "Bobs.Burgers.S01E02.Crawl.Space.720p.mkv",
            ),
            (
                &bobs,
                burgers,
                1,
                3,
                "Bob's Burgers - S01E03 - Sacred Cow WEBDL-1080p.mkv",
            ),
            (&um, actually, 1, 1, "Um, Actually - S01E01 - Pilot.mkv"),
        ] {
            let path = dir.join(name);
            std::fs::write(&path, b"").unwrap();
            seed_episode_at(&db, show, season, episode, &path, 1080).await;
            files.push(path);
        }
        // A second copy of a held slot: no row holds it, so only its key finds
        // the show.
        let copy = bobs.join("Bob's Burgers - S01E01 - Human Flesh DVDRip.avi");
        std::fs::write(&copy, b"").unwrap();
        seed_unbound_file(&db, &copy, 480).await;
        files.push(copy);
        let stub = tmdb_stub();
        let tmdb = client(&stub);
        tmdb.begin_scan();
        let report = reconcile_show_matches(&db, &tmdb).await.unwrap();
        assert_eq!(report.rekeyed, 1);
        let norm: String = sqlx::query_scalar("SELECT norm_title FROM shows WHERE id = ?")
            .bind(burgers)
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(norm, filename::normalize_show_name("Bob's Burgers"));
        tmdb.begin_scan();
        let before = stub.total_hits();
        for path in &files {
            let name = path.file_name().unwrap().to_str().unwrap();
            let parsed = filename::classify(filename::RootKind::Shows, path, name);
            backfill_metadata(&db, path.to_str().unwrap(), &parsed, &tmdb)
                .await
                .unwrap();
        }
        assert_eq!(stub.hits()[before..].to_vec(), Vec::<String>::new());
        let second = reconcile_show_matches(&db, &tmdb).await.unwrap();
        assert_eq!(second.rekeyed, 0, "a re-keyed row stays keyed");
    }

    // Dragon Ball (live 2026-11-29): TMDB has one season of 153 episodes,
    // the library (TVDB) six; 140 rows past season 1 were untitled and no
    // "TVDB Order" exists. "Toei's Official Divisions" keeps TMDB's season 1
    // as it is and cuts the rest the TVDB way, so it fills those rows.
    // Downton Abbey's "Chronological" fits the rows too but re-cuts series
    // TMDB has (a documentary opens series 2 here), so it is not used.
    #[tokio::test]
    async fn another_air_date_group_fills_only_what_tmdbs_own_seasons_lack() {
        let root = tempdir().unwrap();
        let db = Db::connect_memory().await.unwrap();
        let ball = seed_show(&db, "Dragon Ball", 12609, Some(76666)).await;
        let downton = seed_show(&db, "Downton Abbey", 33907, Some(193131)).await;
        for (show, season, episode) in [
            (ball, 1, 1),
            (ball, 1, 2),
            (ball, 2, 1),
            (downton, 1, 1),
            (downton, 2, 1),
            (downton, 2, 2),
            (downton, 2, 3),
        ] {
            let path = root.path().join(format!("{show}-S{season}E{episode}.mkv"));
            seed_episode_at(&db, show, season, episode, &path, 1080).await;
        }
        // Own-numbering lookups titled what TMDB has; Dragon Ball S02E01 and
        // Downton S02E03 (a Christmas special TMDB files in season 0) missed.
        sqlx::query(
            "UPDATE episodes SET title = NULL WHERE (show_id = ? AND season = 2) \
             OR (show_id = ? AND season = 2 AND episode = 3)",
        )
        .bind(ball)
        .bind(downton)
        .execute(&db.pool)
        .await
        .unwrap();
        let seasons = |sizes: &[i64]| {
            let seasons: Vec<serde_json::Value> = sizes
                .iter()
                .enumerate()
                .map(|(n, count)| serde_json::json!({"season_number": n, "episode_count": count}))
                .collect();
            serde_json::json!({ "name": "x", "seasons": seasons }).to_string()
        };
        let episode = |order: usize, season: i64, number: i64, name: &str| {
            serde_json::json!({"order": order, "season_number": season,
                               "episode_number": number, "name": name})
        };
        let listing = |id: &str, name: &str| {
            serde_json::json!({"results": [{"id": id, "type": 1, "name": name}]}).to_string()
        };
        let toei = serde_json::json!({"groups": [
            {"order": 1, "episodes": [episode(0, 1, 1, "Secret"), episode(1, 1, 2, "Oolong")]},
            {"order": 2, "episodes": [episode(0, 1, 3, "Yamcha")]},
        ]})
        .to_string();
        let chronological = serde_json::json!({"groups": [
            {"order": 1, "episodes": [episode(0, 1, 1, "Episode 1")]},
            {"order": 2, "episodes": [
                episode(0, 0, 3, "Return to Downton Abbey"), episode(1, 2, 1, "Episode 1"),
                episode(2, 2, 2, "Episode 2"),
            ]},
        ]})
        .to_string();
        let (ball_details, downton_details) = (seasons(&[0, 3]), seasons(&[3, 1, 2]));
        let (ball_groups, downton_groups) = (
            listing("toei", "Toei's Official Divisions"),
            listing("chrono", "Chronological"),
        );
        let stub = StubServer::start(move |raw| {
            let (path, _) = request(raw);
            let body = match path.as_str() {
                "/tv/12609" => ball_details.clone(),
                "/tv/12609/episode_groups" => ball_groups.clone(),
                "/tv/episode_group/toei" => toei.clone(),
                "/tv/33907" => downton_details.clone(),
                "/tv/33907/episode_groups" => downton_groups.clone(),
                "/tv/episode_group/chrono" => chronological.clone(),
                _ => return (404, "{}".into()),
            };
            (200, body)
        });
        let tmdb = client(&stub);
        tmdb.begin_scan();
        let report = reconcile_episode_groups(&db, &tmdb).await.unwrap();
        assert_eq!(
            (report.checked, report.regrouped, report.transient),
            (2, 1, 0)
        );
        let titles = |show: i64| {
            let db = &db;
            async move {
                sqlx::query_as::<_, (i64, i64, Option<String>)>(
                    "SELECT season, episode, title FROM episodes WHERE show_id = ? \
                     ORDER BY season, episode",
                )
                .bind(show)
                .fetch_all(&db.pool)
                .await
                .unwrap()
            }
        };
        let name = |s: &str| Some(s.to_string());
        assert_eq!(
            titles(ball).await,
            vec![
                (1, 1, name("Secret")),
                (1, 2, name("Oolong")),
                (2, 1, name("Yamcha"))
            ]
        );
        let wrong = name("from the wrong series");
        assert_eq!(
            titles(downton).await,
            vec![
                (1, 1, wrong.clone()),
                (2, 1, wrong.clone()),
                (2, 2, wrong),
                (2, 3, None)
            ],
            "a group that re-cuts TMDB's series 2 changes nothing"
        );
        let stored: Option<String> =
            sqlx::query_scalar("SELECT tmdb_episode_group FROM shows WHERE id = ?")
                .bind(downton)
                .fetch_one(&db.pool)
                .await
                .unwrap();
        assert_eq!(stored, None);
        // Only the season listings the by-name titles read; no episode lookups.
        assert_eq!(stub.hit_count_containing("/episode/"), 0);
    }

    // American Dad (live 2026-11-29): the iVy copies of S02E03 in "Season 3"
    // held the slot and the owner's mark; the SiQ copy in "Season 2" was an
    // unbound second copy. Quarantining the iVy file pruned it, the cascade
    // took the row and the GC the mark, and the next pass bound the SiQ copy
    // to a new row with no mark. A file of another episode is no copy, and a
    // row with no copy still goes with its file.
    #[tokio::test]
    async fn a_pruned_episode_file_hands_its_row_to_the_surviving_copy() {
        let root = tempdir().unwrap();
        let db = Db::connect_memory().await.unwrap();
        let show = seed_show(&db, "American Dad!", 1433, None).await;
        let folder = root.path().join("American Dad!");
        let (two, three) = (folder.join("Season 2"), folder.join("Season 3"));
        std::fs::create_dir_all(&two).unwrap();
        std::fs::create_dir_all(&three).unwrap();
        let ivy = three.join("American.Dad!.S02E03.All.About.Steve.1080p.WEBRip.x265-iVy.mkv");
        let lone = three.join("American.Dad!.S02E05.Lone.Wolf.1080p.WEBRip.x265-iVy.mkv");
        let siq = two.join("American.Dad!.S02E03.All.About.Steve.1080p.WEBRip.x265-SiQ.mkv");
        let next = two.join("American.Dad!.S02E04.Con.Heir.1080p.WEBRip.x265-SiQ.mkv");
        seed_episode_at(&db, show, 2, 3, &ivy, 1080).await;
        seed_episode_at(&db, show, 2, 5, &lone, 1080).await;
        let mut copies = Vec::new();
        for path in [&siq, &next] {
            std::fs::write(path, b"x").unwrap();
            let id = sqlx::query(
                "INSERT INTO media_files (path, size_bytes, mtime, video_height, \
                 audio_tracks_json, subtitle_tracks_json, scanned_at) \
                 VALUES (?, 1, 't', 1080, '[]', '[]', 't')",
            )
            .bind(path.to_str().unwrap())
            .execute(&db.pool)
            .await
            .unwrap()
            .last_insert_rowid();
            copies.push(id);
        }
        let row: i64 = sqlx::query_scalar(
            "SELECT id FROM episodes WHERE show_id = ? AND season = 2 AND episode = 3",
        )
        .bind(show)
        .fetch_one(&db.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO media_watch_state (sub, media_kind, media_id, watched_at, completed) \
             VALUES ('plex:1', 'episode', ?, 't', 1)",
        )
        .bind(row)
        .execute(&db.pool)
        .await
        .unwrap();

        let removed = prune_missing_files(&db, &[root.path().to_path_buf()])
            .await
            .unwrap();
        gc_orphan_watch_state(&db).await.unwrap();

        assert_eq!(removed, 2);
        let rows: Vec<(i64, i64, i64)> = sqlx::query_as(
            "SELECT id, episode, file_id FROM episodes WHERE show_id = ? ORDER BY episode",
        )
        .bind(show)
        .fetch_all(&db.pool)
        .await
        .unwrap();
        assert_eq!(rows, vec![(row, 3, copies[0])], "S02E05 had no copy");
        let kept: Vec<i64> = sqlx::query_scalar(
            "SELECT media_id FROM media_watch_state WHERE media_kind = 'episode'",
        )
        .fetch_all(&db.pool)
        .await
        .unwrap();
        assert_eq!(kept, vec![row]);
    }

    // MythBusters (live 2026-11-29): no order TMDB has fits its files. The
    // scene rips number the TV order's seasons 1-20 ("S10E01" is TMDB's 9x1,
    // "Mission Impossible Mask", by its subtitles), the DVD rips TMDB's own,
    // with the title in the name; 35 rows were untitled and most scene rows
    // from season 8 on titled from another episode. Reduced: TMDB's own
    // seasons hold 3 and 2 episodes; the TV order adds a season 3 and files
    // the pilot under its specials group.
    #[tokio::test]
    async fn a_tv_ordered_show_titles_each_file_by_its_name_else_its_tv_slot() {
        let root = tempdir().unwrap();
        let db = Db::connect_memory().await.unwrap();
        let show = seed_show(&db, "MythBusters", 1428, Some(73388)).await;
        for (season, episode, folder, name) in [
            (
                1,
                1,
                "Season 2003",
                "Mythbusters.S01E01.Jet.Assisted.Chevy.DVDRip.mkv",
            ),
            (
                1,
                2,
                "Season 2003",
                "Mythbusters.S01E02.1080p.WEB.h264-EDITH.mkv",
            ),
            (2, 1, "Season 2010", "Mythbusters.S02E01.Chicken.Gun.mkv"),
            (
                3,
                1,
                "Season 2004",
                "Mythbusters.S03E01.1080p.WEB.h264-EDITH.mkv",
            ),
        ] {
            let dir = root.path().join("MythBusters").join(folder);
            std::fs::create_dir_all(&dir).unwrap();
            seed_episode_at(&db, show, season, episode, &dir.join(name), 1080).await;
        }
        let details = serde_json::json!({ "name": "MythBusters", "seasons": [
            {"season_number": 0, "episode_count": 1},
            {"season_number": 1, "episode_count": 3},
            {"season_number": 2, "episode_count": 2},
        ]})
        .to_string();
        let listing = serde_json::json!({"results": [
            {"id": "dvd", "type": 3, "name": "DVD"}, {"id": "tv", "type": 7, "name": "TV"},
        ]})
        .to_string();
        let episode = |order: usize, season: i64, number: i64, name: &str, aired: &str| {
            serde_json::json!({"order": order, "season_number": season, "episode_number": number,
                               "name": name, "air_date": aired})
        };
        let tv = serde_json::json!({"groups": [
            {"order": 1, "episodes": [
                episode(0, 1, 2, "Exploding Toilet", "2003-09-23"),
                episode(1, 1, 3, "Penny Drop", "2003-10-01"),
            ]},
            {"order": 2, "episodes": [episode(0, 2, 1, "Biscuit Bazooka", "2004-01-01")]},
            {"order": 3, "episodes": [episode(0, 2, 2, "Chicken Gun", "2004-02-01")]},
            {"order": 0, "episodes": [episode(0, 1, 1, "Jet Assisted Chevy", "2003-01-23")]},
        ]})
        .to_string();
        let stub = StubServer::start(move |raw| {
            let (path, _) = request(raw);
            let body = match path.as_str() {
                "/tv/1428" => details.clone(),
                "/tv/1428/episode_groups" => listing.clone(),
                "/tv/episode_group/tv" => tv.clone(),
                _ => return (404, "{}".into()),
            };
            (200, body)
        });
        let tmdb = client(&stub);
        tmdb.begin_scan();
        let report = reconcile_episode_groups(&db, &tmdb).await.unwrap();
        assert_eq!(
            (report.checked, report.regrouped, report.transient),
            (1, 1, 0)
        );
        let titles: Vec<(i64, i64, Option<String>)> = sqlx::query_as(
            "SELECT season, episode, title FROM episodes WHERE show_id = ? ORDER BY season, episode",
        )
        .bind(show)
        .fetch_all(&db.pool)
        .await
        .unwrap();
        let name = |s: &str| Some(s.to_string());
        assert_eq!(
            titles,
            vec![
                (1, 1, name("Jet Assisted Chevy")),
                (1, 2, name("Penny Drop")),
                (2, 1, name("Biscuit Bazooka")),
                (3, 1, name("Chicken Gun")),
            ],
            "the pilot by its name, a 2004 title in a 2010 folder by its slot"
        );
        let stored: Option<String> =
            sqlx::query_scalar("SELECT tmdb_episode_group FROM shows WHERE id = ?")
                .bind(show)
                .fetch_one(&db.pool)
                .await
                .unwrap();
        assert_eq!(stored.as_deref(), Some("tv:tv"));
        // A later lookup goes the same way, and a file no row holds yet by its own name.
        let ep = |f: TmdbFetch<TmdbEpisode>| match f {
            TmdbFetch::Found(e) => e.title,
            _ => None,
        };
        let at = lookup_episode(&db, &tmdb, (show, 1428), 1, 2, None)
            .await
            .unwrap();
        assert_eq!(ep(at), name("Penny Drop"));
        let new = "MythBusters/Season 2003/Mythbusters.S01E03.Exploding.Toilet.mkv";
        let at = lookup_episode(&db, &tmdb, (show, 1428), 1, 3, Some(new))
            .await
            .unwrap();
        assert_eq!(ep(at), name("Exploding Toilet"));
        assert_eq!(stub.hit_count_containing("/season/"), 0);
        let again = reconcile_episode_groups(&db, &tmdb).await.unwrap();
        assert_eq!(again.checked, 0);
    }

    // Dora the Explorer, The Simpsons, Firefly (live 2026-11-29): rows are
    // numbered by their files (Sonarr's TVDB order, a DVD order) and were
    // titled by TMDB's own episode at that number, which is another
    // episode where the orders differ ("The.Simpsons.S03E03.Bart.the.
    // Murderer" showed "When Flanders Failed"). A row whose name titles one
    // episode of its season takes that one's title and air date; a name
    // titling none, or two, keeps what the row has.
    #[tokio::test]
    async fn a_row_takes_the_title_its_file_name_gives_in_its_season() {
        let root = tempdir().unwrap();
        let db = Db::connect_memory().await.unwrap();
        let show = seed_show(&db, "Order Show", 500, None).await;
        let dir = root.path().join("Order Show").join("Season 1");
        std::fs::create_dir_all(&dir).unwrap();
        for (episode, name) in [
            (1, "Order.Show.S01E01.Second.Title.1080p.mkv"),
            (2, "Order.Show.S01E02.First.Title.1080p.mkv"),
            (3, "Order.Show.S01E03.First.Title.and.Second.Title.mkv"),
            (4, "Fourth Title S01E04 1080p.mkv"),
            (5, "Order.Show.S01E05-E06.Third.Title.and.Fourth.Title.mkv"),
        ] {
            seed_episode_at(&db, show, 1, episode, &dir.join(name), 1080).await;
        }
        let details = serde_json::json!({ "name": "Order Show", "seasons": [
            {"season_number": 1, "episode_count": 6},
        ]})
        .to_string();
        let episode = |number: i64, name: &str, aired: &str| {
            serde_json::json!({"season_number": 1, "episode_number": number,
                               "name": name, "air_date": aired})
        };
        let season = serde_json::json!({"episodes": [
            episode(1, "First Title", "2001-01-01"),
            episode(2, "Second Title", "2001-01-08"),
            episode(3, "Third Title", "2001-01-15"),
            episode(4, "Fourth Title", "2001-01-22"),
        ]})
        .to_string();
        let stub = StubServer::start(move |raw| {
            let (path, _) = request(raw);
            let body = match path.as_str() {
                "/tv/500" => details.clone(),
                "/tv/500/season/1" => season.clone(),
                _ => return (404, "{}".into()),
            };
            (200, body)
        });
        let tmdb = client(&stub);
        tmdb.begin_scan();
        let report = reconcile_episode_groups(&db, &tmdb).await.unwrap();
        assert_eq!((report.checked, report.named, report.transient), (1, 3, 0));
        let rows: Vec<(i64, Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT episode, title, air_date FROM episodes WHERE show_id = ? ORDER BY episode",
        )
        .bind(show)
        .fetch_all(&db.pool)
        .await
        .unwrap();
        let some = |s: &str| Some(s.to_string());
        let seeded = (some("from the wrong series"), some("2024-02-22"));
        assert_eq!(
            rows,
            vec![
                (1, some("Second Title"), some("2001-01-08")),
                (2, some("First Title"), some("2001-01-01")),
                (3, some("First Title / Second Title"), some("2001-01-01")),
                (4, seeded.0.clone(), seeded.1.clone()),
                (5, some("Third Title and Fourth Title"), seeded.1.clone()),
            ],
            "two names title one episode each; one titles two (both, in its order); one only before its marker; a two-episode file matches no episode, its stale title giving way to its name"
        );
        let pinned: Vec<Option<i64>> = sqlx::query_scalar(
            "SELECT tmdb_episode FROM episodes WHERE show_id = ? ORDER BY episode",
        )
        .bind(show)
        .fetch_all(&db.pool)
        .await
        .unwrap();
        assert_eq!(
            pinned,
            vec![Some(2), Some(1), Some(1), None, None],
            "a re-titled row keeps the TMDB episode its still comes from"
        );
        // A later lookup goes the same way; a name titling nothing keeps the slot.
        let title = |f: TmdbFetch<TmdbEpisode>| match f {
            TmdbFetch::Found(e) => e.title,
            _ => None,
        };
        let at = lookup_episode(&db, &tmdb, (show, 500), 1, 1, None)
            .await
            .unwrap();
        assert_eq!(title(at), some("Second Title"));
        assert_eq!(stub.hit_count_containing("/season/1/episode/"), 0);
        let again = reconcile_episode_groups(&db, &tmdb).await.unwrap();
        assert_eq!(again.checked, 0);
    }

    // The Simpsons and Family Guy (replay 2026-11-29): a row re-titled by
    // name can take the title its neighbour held from the slot, and the
    // neighbour's name titles nothing, so two rows showed one title. Season
    // 1: the nameless row is the season's only one and one episode is
    // claimed by no row, so it takes that one. Season 2: two nameless rows,
    // so the one whose slot title is claimed is left untitled, and a later
    // slot lookup does not bring the title back.
    #[tokio::test]
    async fn a_nameless_row_gives_up_a_title_another_row_claims() {
        let root = tempdir().unwrap();
        let db = Db::connect_memory().await.unwrap();
        let show = seed_show(&db, "Gap Show", 600, None).await;
        let rows = [
            (1, 1, "Gap.Show.S01E01.Alpha.Run.1080p.mkv", "Alpha Run"),
            (1, 2, "Gap.Show.S01E02.Gamma.Run.1080p.mkv", "Beta Run"),
            (1, 3, "Gap.Show.S01E03.1080p.mkv", "Gamma Run"),
            (2, 1, "Gap.Show.S02E01.Echo.Run.1080p.mkv", "Delta Run"),
            (2, 2, "Gap.Show.S02E02.1080p.mkv", "Echo Run"),
            (2, 3, "Gap.Show.S02E03.1080p.mkv", "Foxtrot Run"),
        ];
        for (season, episode, name, slot_title) in rows {
            let dir = root
                .path()
                .join("Gap Show")
                .join(format!("Season {season}"));
            std::fs::create_dir_all(&dir).unwrap();
            seed_episode_at(&db, show, season, episode, &dir.join(name), 1080).await;
            sqlx::query(
                "UPDATE episodes SET title = ? WHERE show_id = ? AND season = ? AND episode = ?",
            )
            .bind(slot_title)
            .bind(show)
            .bind(season)
            .bind(episode)
            .execute(&db.pool)
            .await
            .unwrap();
        }
        let details = serde_json::json!({ "name": "Gap Show", "seasons": [
            {"season_number": 1, "episode_count": 3},
            {"season_number": 2, "episode_count": 3},
        ]})
        .to_string();
        let listing = |season: i64, names: [&str; 3]| {
            let episodes: Vec<_> = (1..=3)
                .zip(names)
                .map(|(n, name)| {
                    serde_json::json!({"season_number": season, "episode_number": n,
                                       "name": name, "air_date": format!("2001-0{season}-0{n}")})
                })
                .collect();
            serde_json::json!({ "episodes": episodes }).to_string()
        };
        let one = listing(1, ["Alpha Run", "Beta Run", "Gamma Run"]);
        let two = listing(2, ["Delta Run", "Echo Run", "Foxtrot Run"]);
        let stub = StubServer::start(move |raw| {
            let (path, _) = request(raw);
            let body = match path.as_str() {
                "/tv/600" => details.clone(),
                "/tv/600/season/1" => one.clone(),
                "/tv/600/season/2" => two.clone(),
                _ => return (404, "{}".into()),
            };
            (200, body)
        });
        let tmdb = client(&stub);
        tmdb.begin_scan();
        let titles = || async {
            let rows: Vec<(i64, i64, Option<String>)> = sqlx::query_as(
                "SELECT season, episode, title FROM episodes WHERE show_id = ? \
                 ORDER BY season, episode",
            )
            .bind(show)
            .fetch_all(&db.pool)
            .await
            .unwrap();
            rows
        };
        let report = reconcile_episode_groups(&db, &tmdb).await.unwrap();
        assert_eq!(
            (
                report.named,
                report.filled,
                report.cleared,
                report.transient
            ),
            (3, 1, 1, 0)
        );
        let some = |s: &str| Some(s.to_string());
        let want = vec![
            (1, 1, some("Alpha Run")),
            (1, 2, some("Gamma Run")),
            (1, 3, some("Beta Run")),
            (2, 1, some("Echo Run")),
            (2, 2, None),
            (2, 3, some("Foxtrot Run")),
        ];
        assert_eq!(
            titles().await,
            want,
            "S01E03 takes the spare; S02E02 is left untitled"
        );
        let pinned: Vec<(i64, i64, Option<i64>)> = sqlx::query_as(
            "SELECT season, episode, tmdb_episode FROM episodes WHERE show_id = ? \
             ORDER BY season, episode",
        )
        .bind(show)
        .fetch_all(&db.pool)
        .await
        .unwrap();
        assert_eq!(
            pinned,
            vec![
                (1, 1, Some(1)),
                (1, 2, Some(3)),
                (1, 3, Some(2)),
                (2, 1, Some(2)),
                (2, 2, None),
                (2, 3, None),
            ]
        );
        let at = lookup_episode(&db, &tmdb, (show, 600), 2, 2, None)
            .await
            .unwrap();
        assert!(
            matches!(at, TmdbFetch::DefinitiveMiss),
            "the slot lookup keeps S02E02 untitled"
        );
        refetch_episodes(&db, &tmdb, &[(show, 2, 2)]).await.unwrap();
        assert_eq!(titles().await, want);
        assert_eq!(stub.hit_count_containing("/episode/"), 0);
    }

    // TNG, The Office and SpongeBob (replay 2026-11-29): a name titling a
    // one-word title ("S01E08 - Justice Bluray-1080p") or one segment of a
    // TMDB title ("Shell Shocked" of "Shell Shocked / Chum Bucket Supreme")
    // titled nothing, and a name holding two titles was titled by one. Now
    // a short title that is the whole name, a segment, and both of two
    // titles ("A / B", the first for the still) title the row; a pair
    // claims both its episodes, so a nameless row holding one gives it up.
    // Octonauts (replay): "S04E02.The.Hidden.Lake" is "Octonauts and the
    // Hidden Lake", and keeps that whole title.
    #[tokio::test]
    async fn a_name_titles_a_short_title_a_segment_or_two_episodes() {
        let root = tempdir().unwrap();
        let db = Db::connect_memory().await.unwrap();
        let show = seed_show(&db, "Word Show", 700, None).await;
        let dir = root.path().join("Word Show").join("Season 1");
        std::fs::create_dir_all(&dir).unwrap();
        for (episode, name) in [
            (1, "Word Show - S01E01 - Haven Bluray-1080p.mkv"),
            (2, "Word Show - S01E02 - Justice Bluray-1080p.mkv"),
            (3, "Word.Show.S01E03.Shell.Shocked.WEBRip.1080p.mkv"),
            (
                4,
                "Word.Show.S01E04.The.Algaes.Always.Greener.and.Spongeguard.on.Duty.1080p.mkv",
            ),
            (5, "Word.Show.S01E05.Justice.League.1080p.mkv"),
            (6, "Word.Show.S01E06.The.Hidden.Lake.1080p.mkv"),
        ] {
            seed_episode_at(&db, show, 1, episode, &dir.join(name), 1080).await;
        }
        let details = serde_json::json!({ "name": "Word Show", "seasons": [
            {"season_number": 1, "episode_count": 6},
        ]})
        .to_string();
        let names = [
            "Justice",
            "Haven",
            "Shell Shocked / Chum Bucket Supreme",
            "The Algae's Always Greener",
            "SpongeGuard on Duty",
            "Word Show and the Hidden Lake",
        ];
        let episodes: Vec<_> = (1..=6)
            .zip(names)
            .map(|(n, name)| {
                serde_json::json!({"season_number": 1, "episode_number": n,
                                   "name": name, "air_date": format!("2002-01-0{n}")})
            })
            .collect();
        let season = serde_json::json!({ "episodes": episodes }).to_string();
        let stub = StubServer::start(move |raw| {
            let (path, _) = request(raw);
            let body = match path.as_str() {
                "/tv/700" => details.clone(),
                "/tv/700/season/1" => season.clone(),
                _ => return (404, "{}".into()),
            };
            (200, body)
        });
        let tmdb = client(&stub);
        tmdb.begin_scan();
        let report = reconcile_episode_groups(&db, &tmdb).await.unwrap();
        assert_eq!(
            (
                report.named,
                report.filled,
                report.cleared,
                report.transient
            ),
            (5, 0, 1, 0)
        );
        type Row = (i64, Option<String>, Option<String>, Option<i64>);
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT episode, title, air_date, tmdb_episode FROM episodes WHERE show_id = ? \
             ORDER BY episode",
        )
        .bind(show)
        .fetch_all(&db.pool)
        .await
        .unwrap();
        let some = |s: &str| Some(s.to_string());
        assert_eq!(
            rows,
            vec![
                (1, some("Haven"), some("2002-01-02"), Some(2)),
                (2, some("Justice"), some("2002-01-01"), Some(1)),
                (3, some("Shell Shocked"), some("2002-01-03"), Some(3)),
                (
                    4,
                    some("The Algae's Always Greener / SpongeGuard on Duty"),
                    some("2002-01-04"),
                    Some(4)
                ),
                (5, some("Justice League"), None, None),
                (
                    6,
                    some("Word Show and the Hidden Lake"),
                    some("2002-01-06"),
                    Some(6)
                ),
            ],
            "a short whole name, a short of a \" / \" title, a pair (claiming S01E05's slot \
             episode, so S01E05 keeps only its name's title), and a part of an \" and \" \
             title, which keeps its whole title"
        );
        let at = lookup_episode(&db, &tmdb, (show, 700), 1, 4, None)
            .await
            .unwrap();
        assert!(
            matches!(&at, TmdbFetch::Found(e)
                if e.title.as_deref() == Some("The Algae's Always Greener / SpongeGuard on Duty")),
            "{at:?}"
        );
    }

    #[test]
    fn a_placeholder_title_names_no_episode() {
        for title in [
            "",
            " ",
            "Episode 3",
            "episode 12",
            "Ep. 4",
            "Week 2",
            "Folge 12",
            "Épisode 5",
            "Chapter 7",
            "Part 2",
            "#5",
            "12",
            "Episode 1.05",
            "TBA",
            "Episode Two",
        ] {
            assert!(placeholder_title(title), "{title:?}");
        }
        for title in [
            "Who Are You",
            "Night Country: Part 1",
            "Episode Two Hundred",
            "The 4th",
        ] {
            assert!(!placeholder_title(title), "{title:?} names an episode");
        }
    }

    #[test]
    fn a_name_carries_the_title_past_its_marker() {
        for (name, want) in [
            (
                "Silo - S03E01 - Who Are You WEBDL-1080p.mkv",
                Some("Who Are You"),
            ),
            (
                "Family Ties - S06E06 - Super Mom DVD.mkv",
                Some("Super Mom"),
            ),
            (
                "The Cosby Show - S05E19 - The Boys of Winter SDTV.mp4",
                Some("The Boys of Winter"),
            ),
            (
                "Shark Tank - S15E03 - Bot-It, Wellingtons, Glove Wrap WEBDL-720p.mkv",
                Some("Bot-It, Wellingtons, Glove Wrap"),
            ),
            (
                "Show - S01E04 - Operation - C.A.M.P. HDTV-720p.mkv",
                Some("Operation - C.A.M.P."),
            ),
            (
                "Dora.the.Explorer.S02E01.The.Big.Storm.576p.mkv",
                Some("The Big Storm"),
            ),
            ("Los Simpson 33x05 En el clavo.mkv", Some("En el clavo")),
            ("Show - S01E05 - Episode 5 WEBDL-1080p.mkv", None),
            ("Show - S01E05 - TBA WEBDL-1080p.mkv", None),
            ("The Seven Deadly Sins S01E09 1080p.mkv", None),
            ("Show.S01E05.INTERNAL.1080p.WEB.X264-INFLATE.mkv", None),
            (
                "[Yameii].Attack.on.Titan-S04E29.[English.Dub].[AS.WEB-DL.1080p].mkv",
                None,
            ),
            ("Show - S01E18-E19 - A + B WEBDL-1080p.mkv", Some("A + B")),
            (
                "Daniel.Tigers.Neighborhood.S08E01-02.Grownups.Music.Shop.1080p.mkv",
                Some("Grownups Music Shop"),
            ),
            (
                "Family.Guy.S11E16.12.and.a.Half.Angry.Men.1080p.mkv",
                Some("12 and a Half Angry Men"),
            ),
            ("Show.S01E05.mkv", None),
            ("Rocket.Power.S04E07.DSR.x264-REGRET.mp4", None),
            (
                "Family.Guy.S08E21.Partial.Terms.of.Endearment.1080p-AMZN.WEB-DL.mkv",
                Some("Partial Terms of Endearment"),
            ),
            ("Mythic.Quest.2x09.TBD.ITA-ENG.1080p.WEB.mkv", None),
            (
                "Downton.Abbey.S01E04.Episode.Four.1080p.AMZN.WEB-DL.mkv",
                None,
            ),
            (
                "Codename.Kids.Next.Door.S03E06.Operation.A.R.C.H.I.V.E.1080p.mkv",
                Some("Operation A.R.C.H.I.V.E."),
            ),
        ] {
            assert_eq!(name_title(Path::new(name)).as_deref(), want, "{name}");
        }
        assert_eq!(
            shown_title(
                Some("Episode 3"),
                Path::new("S - S01E03 - Real WEBDL-1080p.mkv")
            )
            .as_deref(),
            Some("Real")
        );
        assert_eq!(
            shown_title(Some("Kept"), Path::new("S - S01E03 - Real WEBDL-1080p.mkv")).as_deref(),
            Some("Kept"),
            "a real TMDB title stands"
        );
        assert_eq!(
            shown_title(Some("Episode 3"), Path::new("S.S01E03.1080p.mkv")).as_deref(),
            Some("Episode 3"),
            "a name with no title keeps TMDB's placeholder"
        );
    }

    // Bob the Builder (live 2026-11-29): a split show (TMDB 10938, then 44396
    // from season 19) was left out of the by-name pass, so S02E11 "Wendy's
    // Tennis Court" kept its slot's title "Pilchard Goes Fishing". Its own
    // seasons are re-titled like any show's, its chained ones on the chained
    // entry's season, with no TMDB episode pinned there for the stills.
    // Bob the Builder S21E01-02 holds two episodes; its name titled it by
    // the second, the only title it spells whole.
    #[test]
    fn a_two_episode_name_titles_neither() {
        let listing: Vec<crate::episode_group::GroupEpisode> =
            ["The A-mazing Maze", "Grand Marshal Bob"]
                .into_iter()
                .zip(1..)
                .map(|(title, n)| crate::episode_group::GroupEpisode {
                    season: 3,
                    episode: n,
                    tmdb_season: 3,
                    tmdb_episode: n,
                    title: Some(title.to_string()),
                    air_date: None,
                    still_path: None,
                })
                .collect();
        for name in [
            "Bob.the.Builder-S03E01-02-A-mazing.Maze.+.Grand.Marshal.Bob.WEBRip-720p.mkv",
            "Bob.the.Builder.S03E01-E02.A-mazing.Maze.+.Grand.Marshal.Bob.WEBRip-720p.mkv",
        ] {
            assert!(
                own_titled_episode(&listing, Path::new(name), 3).is_none(),
                "{name}"
            );
        }
        let one = "Bob.the.Builder-S03E02-Grand.Marshal.Bob.WEBRip-720p.mkv";
        assert!(own_titled_episode(&listing, Path::new(one), 3).is_some());
        // Its title, where it needs one, is the whole name past the range.
        for (name, title) in [
            (
                "Bob.the.Builder-S21E01-02-A-mazing.Maze.+.Grand.Marshal.Bob.WEBRip-720p.mkv",
                Some("A-mazing Maze + Grand Marshal Bob"),
            ),
            (
                "SpongeBob SquarePants - S03E21-E22 - Club SpongeBob + My Pretty Seahorse WEBDL-1080p.mkv",
                Some("Club SpongeBob + My Pretty Seahorse"),
            ),
            (
                "TazMania.S03E05E06.Never.Cry.Taz.Bully.for.Bull.480p.TUBI.WEB-DL.mkv",
                Some("Never Cry Taz Bully for Bull"),
            ),
            ("Show.S08E01-02.1080p.WEB.x264-GRP.mkv", None),
            (
                "Dexters.Laboratory.S02E54E55E56.Dont.Be.a.Baby.Dial.M.For.Monkey.720p.mkv",
                Some("Dont Be a Baby Dial M For Monkey"),
            ),
        ] {
            assert_eq!(name_title(Path::new(name)).as_deref(), title, "{name}");
        }
    }

    #[tokio::test]
    async fn a_split_show_is_re_titled_by_name_on_its_chained_seasons() {
        let root = tempdir().unwrap();
        let db = Db::connect_memory().await.unwrap();
        let show = seed_show(&db, "Bob", 900, None).await;
        sqlx::query("UPDATE shows SET tmdb_split_chain = ? WHERE id = ?")
            .bind(
                r#"{"links":[{"tmdb_id":900,"first_season":1},{"tmdb_id":901,"first_season":3}]}"#,
            )
            .bind(show)
            .execute(&db.pool)
            .await
            .unwrap();
        for (season, episode, name, stored) in [
            (
                1,
                1,
                "Bob.S01E01.Travis.Paints.the.Town.1080p.mkv",
                "Scoop Saves the Day",
            ),
            (
                1,
                2,
                "Bob.S01E02.Scoop.Saves.the.Day.1080p.mkv",
                "Travis Paints the Town",
            ),
            (
                3,
                1,
                "Bob.S03E01.Muck.Gets.Stuck.1080p.mkv",
                "Bob's Big Surprise",
            ),
            (
                3,
                2,
                "Bob.S03E02.Bob's.Big.Surprise.1080p.mkv",
                "Muck Gets Stuck",
            ),
        ] {
            let dir = root.path().join("Bob").join(format!("Season {season}"));
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join(name);
            std::fs::write(&path, b"").unwrap();
            seed_episode_at(&db, show, season, episode, &path, 1080).await;
            sqlx::query(
                "UPDATE episodes SET title = ? WHERE show_id = ? AND season = ? AND episode = ?",
            )
            .bind(stored)
            .bind(show)
            .bind(season)
            .bind(episode)
            .execute(&db.pool)
            .await
            .unwrap();
        }
        let listing = |names: [&str; 2]| {
            let episodes: Vec<_> = (1..=2)
                .zip(names)
                .map(|(n, name)| {
                    serde_json::json!({"season_number": 1, "episode_number": n,
                                       "name": name, "air_date": format!("1999-01-0{n}")})
                })
                .collect();
            serde_json::json!({ "episodes": episodes }).to_string()
        };
        let own = listing(["Scoop Saves the Day", "Travis Paints the Town"]);
        let chained = listing(["Bob's Big Surprise", "Muck Gets Stuck"]);
        let stub = StubServer::start(move |raw| {
            let (path, _) = request(raw);
            match path.as_str() {
                "/tv/900/season/1" => (200, own.clone()),
                "/tv/901/season/1" => (200, chained.clone()),
                _ => (404, "{}".into()),
            }
        });
        let tmdb = client(&stub);
        tmdb.begin_scan();
        let report = reconcile_episode_groups(&db, &tmdb).await.unwrap();
        assert_eq!((report.checked, report.transient), (1, 0));
        let rows: Vec<(i64, i64, Option<String>, Option<i64>)> = sqlx::query_as(
            "SELECT season, episode, title, tmdb_episode FROM episodes \
             WHERE show_id = ? ORDER BY season, episode",
        )
        .bind(show)
        .fetch_all(&db.pool)
        .await
        .unwrap();
        let some = |s: &str| Some(s.to_string());
        assert_eq!(
            rows,
            vec![
                (1, 1, some("Travis Paints the Town"), Some(2)),
                (1, 2, some("Scoop Saves the Day"), Some(1)),
                (3, 1, some("Muck Gets Stuck"), None),
                (3, 2, some("Bob's Big Surprise"), None),
            ]
        );
        assert_eq!(
            stub.hit_count_containing("/season/"),
            2,
            "{:?}",
            stub.hits()
        );
        assert_eq!(
            tmdb.cached_seasons(),
            0,
            "the chained entry's listings go too"
        );
        let again = reconcile_episode_groups(&db, &tmdb).await.unwrap();
        assert_eq!(again.checked, 0);
    }

    // Shark Tank (live 2026-11-29): TMDB titles 126 of its rows "Episode N";
    // Sonarr names their files by TVDB's titles ("Bot-It, Wellingtons, ...").
    // Outer Banks S05E01 kept the "Episode 1" it was first stored with after
    // TMDB named it "The Crossing": a titled row is never looked up again.
    // And a rename (Sonarr's RenameFiles) changes no row count, so the show
    // was never re-decided and the new names were never read.
    #[tokio::test]
    async fn a_placeholder_title_gives_way_and_a_rename_re_decides() {
        let root = tempdir().unwrap();
        let db = Db::connect_memory().await.unwrap();
        let show = seed_show(&db, "Tank", 701, None).await;
        let dir = root.path().join("Tank").join("Season 1");
        std::fs::create_dir_all(&dir).unwrap();
        let mut files = Vec::new();
        for (episode, name, stored) in [
            (
                1,
                "Tank - S01E01 - Bot-It, PupBox WEBDL-720p.mkv",
                "Episode 1",
            ),
            (2, "Tank.S01E02.1080p.WEB.x264-GRP.mkv", "Episode 2"),
            (3, "Tank.S01E03.1080p.WEB.x264-GRP.mkv", "Episode 3"),
            (4, "Tank.S01E04.1080p.WEB.x264-GRP.mkv", "Kept Title"),
            (
                5,
                "Tank - S01E05 - Sin of the Forest WEBDL-720p.mkv",
                "THE BOY'S DEPARTURE",
            ),
        ] {
            let path = dir.join(name);
            std::fs::write(&path, b"").unwrap();
            files.push(seed_episode_at(&db, show, 1, episode, &path, 1080).await);
            sqlx::query("UPDATE episodes SET title = ? WHERE show_id = ? AND episode = ?")
                .bind(stored)
                .bind(show)
                .bind(episode)
                .execute(&db.pool)
                .await
                .unwrap();
        }
        let details = serde_json::json!({ "name": "Tank", "seasons": [
            {"season_number": 1, "episode_count": 5},
        ]})
        .to_string();
        let names = [
            "Episode 1",
            "The Crossing",
            "Episode 3",
            "Kept Title",
            "The Sin in the Forest",
        ];
        let episodes: Vec<_> = (1..=5)
            .zip(names)
            .map(|(n, name)| {
                serde_json::json!({"season_number": 1, "episode_number": n,
                                   "name": name, "air_date": format!("2014-10-0{n}")})
            })
            .collect();
        let season = serde_json::json!({ "episodes": episodes }).to_string();
        let stub = StubServer::start(move |raw| {
            let (path, _) = request(raw);
            let body = match path.as_str() {
                "/tv/701" => details.clone(),
                "/tv/701/season/1" => season.clone(),
                _ => return (404, "{}".into()),
            };
            (200, body)
        });
        let tmdb = client(&stub);
        tmdb.begin_scan();
        let titles = || async {
            sqlx::query_as::<_, (i64, Option<String>)>(
                "SELECT episode, title FROM episodes WHERE show_id = ? ORDER BY episode",
            )
            .bind(show)
            .fetch_all(&db.pool)
            .await
            .unwrap()
        };
        let report = reconcile_episode_groups(&db, &tmdb).await.unwrap();
        assert_eq!(
            (report.checked, report.refreshed, report.transient),
            (1, 4, 0),
            "rows 1, 2 and 5 re-titled, row 3 takes its slot's air date"
        );
        assert_eq!(
            tmdb.cached_seasons(),
            0,
            "the pass forgets a show's listings"
        );
        let some = |s: &str| Some(s.to_string());
        assert_eq!(
            titles().await,
            vec![
                (1, some("Bot-It, PupBox")),
                (2, some("The Crossing")),
                (3, some("Episode 3")),
                (4, some("Kept Title")),
                (5, some("Sin of the Forest")),
            ],
            "a placeholder gives way to the name's title, else to TMDB's current one; \
             a title of the season stands, one it lacks gives way to the name's"
        );
        // Sonarr renames S01E03: a new file at the slot, no row count change.
        let renamed = dir.join("Tank - S01E03 - Mentos and Soda WEBDL-720p.mkv");
        std::fs::write(&renamed, b"").unwrap();
        sqlx::query(
            "INSERT INTO media_files \
             (path, size_bytes, mtime, container, duration_secs, video_codec, \
              video_height, video_profile, hdr_format, audio_tracks_json, \
              subtitle_tracks_json, scanned_at) \
             VALUES (?, 1, 't', 'mkv', 1, 'h264', 1080, NULL, NULL, '[]', '[]', 't')",
        )
        .bind(renamed.to_str().unwrap())
        .execute(&db.pool)
        .await
        .unwrap();
        sqlx::query(
            "UPDATE episodes SET file_id = (SELECT id FROM media_files WHERE path = ?) \
             WHERE file_id = ?",
        )
        .bind(renamed.to_str().unwrap())
        .bind(files[2])
        .execute(&db.pool)
        .await
        .unwrap();
        assert_eq!(title_placeholders_by_name(&db).await.unwrap(), 1);
        assert_eq!(titles().await[2], (3, some("Mentos and Soda")));
        let again = reconcile_episode_groups(&db, &tmdb).await.unwrap();
        assert_eq!(again.checked, 1, "a renamed file re-decides its show");
        assert_eq!(
            titles().await[2],
            (3, some("Mentos and Soda")),
            "and the name's title stays"
        );
        let settled = reconcile_episode_groups(&db, &tmdb).await.unwrap();
        assert_eq!(settled.checked, 0);
        assert_eq!(title_placeholders_by_name(&db).await.unwrap(), 0);
    }

    // One Piece (live 2026-11-28): TMDB's own seasons (61, 16, 14, ...) are
    // not TVDB's (8, 22, 17, ...), so every row past season 2 was looked up
    // at a TMDB episode that is another one or none (untitled, negcache
    // spent). The "TVDB Order" group maps each TVDB slot onto its TMDB
    // episode and carries its name, so the show's rows take titles from it.
    // Reduced: own seasons 3, 2; TVDB order 2, 3. A show whose own seasons
    // fit (My Hero Academia) never asks for its groups.
    #[tokio::test]
    async fn a_tvdb_ordered_show_takes_its_titles_from_the_tvdb_order_group() {
        let root = tempdir().unwrap();
        let db = Db::connect_memory().await.unwrap();
        let one_piece = seed_show(&db, "One Piece", 37854, Some(81797)).await;
        let hero = seed_show(&db, "My Hero Academia", 65930, None).await;
        for (show, season, episode) in [
            (one_piece, 1, 1),
            (one_piece, 1, 2),
            (one_piece, 2, 1),
            (one_piece, 2, 2),
            (one_piece, 2, 3),
            (hero, 1, 1),
        ] {
            let path = root.path().join(format!("{show}-S{season}E{episode}.mkv"));
            seed_episode_at(&db, show, season, episode, &path, 1080).await;
        }
        // S02E03 went untitled with its retry budget spent.
        sqlx::query(
            "UPDATE episodes SET title = NULL, air_date = NULL, tmdb_lookup_attempts = ?, \
             tmdb_lookup_failed_at = 't' WHERE show_id = ? AND season = 2 AND episode = 3",
        )
        .bind(EPISODE_LOOKUP_MAX_ATTEMPTS)
        .bind(one_piece)
        .execute(&db.pool)
        .await
        .unwrap();
        let seasons = |sizes: &[i64]| {
            let seasons: Vec<serde_json::Value> = sizes
                .iter()
                .enumerate()
                .map(|(n, count)| serde_json::json!({"season_number": n, "episode_count": count}))
                .collect();
            serde_json::json!({ "name": "x", "seasons": seasons }).to_string()
        };
        let episode = |order: usize, season: i64, number: i64, name: &str| {
            serde_json::json!({"order": order, "season_number": season,
                               "episode_number": number, "name": name, "air_date": "1999-10-20"})
        };
        let (op_details, mha_details) = (seasons(&[1, 3, 2]), seasons(&[0, 13]));
        let op_groups = serde_json::json!({"results": [
            {"id": "wiki", "type": 1, "name": "Wikipedia Seasons"},
            {"id": "tvdb", "type": 1, "name": "TVDB Order"},
        ]})
        .to_string();
        let tvdb = serde_json::json!({"groups": [
            {"order": 0, "episodes": [episode(0, 0, 1, "A special")]},
            {"order": 1, "episodes": [episode(1, 1, 2, "Buggy"), episode(0, 1, 1, "Romance Dawn")]},
            {"order": 2, "episodes": [
                episode(0, 1, 3, "Syrup Village"), episode(1, 2, 1, "Baratie"),
                episode(2, 2, 2, "Zeff"),
            ]},
        ]})
        .to_string();
        let stub = StubServer::start(move |raw| {
            let (path, _) = request(raw);
            let body = match path.as_str() {
                "/tv/37854" => op_details.clone(),
                "/tv/37854/episode_groups" => op_groups.clone(),
                "/tv/episode_group/tvdb" => tvdb.clone(),
                "/tv/65930" => mha_details.clone(),
                _ => return (404, "{}".into()),
            };
            (200, body)
        });
        let tmdb = client(&stub);
        tmdb.begin_scan();
        let report = reconcile_episode_groups(&db, &tmdb).await.unwrap();
        assert_eq!(
            (
                report.checked,
                report.regrouped,
                report.episodes,
                report.transient
            ),
            (2, 1, 5, 0)
        );
        let titles: Vec<(i64, i64, Option<String>, i64)> = sqlx::query_as(
            "SELECT season, episode, title, tmdb_lookup_attempts FROM episodes \
             WHERE show_id = ? ORDER BY season, episode",
        )
        .bind(one_piece)
        .fetch_all(&db.pool)
        .await
        .unwrap();
        let name = |s: &str| Some(s.to_string());
        assert_eq!(
            titles,
            vec![
                (1, 1, name("Romance Dawn"), 0),
                (1, 2, name("Buggy"), 0),
                (2, 1, name("Syrup Village"), 0),
                (2, 2, name("Baratie"), 0),
                (2, 3, name("Zeff"), 0),
            ],
            "every row takes its TVDB-order title, the spent negcache included"
        );
        let hero_title: Option<String> = sqlx::query_scalar(
            "SELECT title FROM episodes WHERE show_id = ? AND season = 1 AND episode = 1",
        )
        .bind(hero)
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(
            hero_title,
            name("from the wrong series"),
            "own seasons fit: untouched"
        );
        assert_eq!(stub.hit_count_containing("/tv/65930/episode_groups"), 0);
        // Only the season listings the by-name titles read; no episode lookups.
        assert_eq!(stub.hit_count_containing("/episode/"), 0);

        // Settled: the next pass asks nothing.
        tmdb.begin_scan();
        let before = stub.total_hits();
        let again = reconcile_episode_groups(&db, &tmdb).await.unwrap();
        assert_eq!(again, GroupReconcileReport::default());
        assert_eq!(stub.total_hits(), before);

        // A later lookup (a row emptied, a new file) goes through the group.
        sqlx::query(
            "UPDATE episodes SET title = NULL WHERE show_id = ? AND season = 2 AND episode = 2",
        )
        .bind(one_piece)
        .execute(&db.pool)
        .await
        .unwrap();
        tmdb.begin_scan();
        assert_eq!(
            refetch_episodes(&db, &tmdb, &[(one_piece, 2, 2)])
                .await
                .unwrap(),
            1
        );
        let refetched: Option<String> = sqlx::query_scalar(
            "SELECT title FROM episodes WHERE show_id = ? AND season = 2 AND episode = 2",
        )
        .bind(one_piece)
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(refetched, name("Baratie"));
        // Only the season listings the by-name titles read; no episode lookups.
        assert_eq!(stub.hit_count_containing("/episode/"), 0);
    }

    // One Piece (live 2026-11-28): "Season 15/One Piece - 517 [1080p].mkv"
    // and 34 more were left unnumbered. Sonarr's seasons are TVDB's; TMDB's
    // own seasons do not fit them (its season 2 is shorter than the
    // library's), its "TVDB Order" group does, so the number is counted
    // through that group. Reduced here: TVDB order 2, 4, 2 episodes.
    // My Hero Academia: TMDB's own seasons fit, "- 01v2" is S01E01 and its
    // title comes from TMDB. A number landing outside its folder's season,
    // or under orderings that disagree, stays unplaced.
    #[tokio::test]
    async fn absolute_numbers_take_the_slot_every_fitting_season_order_gives() {
        let root = tempdir().unwrap();
        let op = root.path().join("One Piece");
        let mha = root.path().join("My Hero Academia");
        for dir in [&op, &mha] {
            for season in ["Season 1", "Season 2", "Season 3"] {
                std::fs::create_dir_all(dir.join(season)).unwrap();
            }
        }
        let db = Db::connect_memory().await.unwrap();
        let one_piece = seed_show(&db, "One Piece", 37854, None).await;
        let hero = seed_show(&db, "My Hero Academia", 65930, None).await;
        sqlx::query("UPDATE shows SET tmdb_match_rule = ?, content_rating = 'TV-14'")
            .bind(SHOW_MATCH_RULE)
            .execute(&db.pool)
            .await
            .unwrap();
        let file = |dir: &Path, season: &str, name: &str| {
            let path = dir.join(season).join(name);
            std::fs::write(&path, b"").unwrap();
            path
        };
        seed_episode_at(
            &db,
            one_piece,
            1,
            2,
            &file(&op, "Season 1", "One Piece - S01E02.mkv"),
            1080,
        )
        .await;
        seed_episode_at(
            &db,
            one_piece,
            2,
            4,
            &file(&op, "Season 2", "One Piece - S02E04.mkv"),
            1080,
        )
        .await;
        seed_episode_at(
            &db,
            hero,
            2,
            1,
            &file(&mha, "Season 2", "My Hero Academia - S02E01.mkv"),
            1080,
        )
        .await;
        // 7 is TVDB S03E01; 8 is S03E02 and already has a row at episode 0
        // (an index before this pass); 5 is S02E03, not in "Season 3".
        let unbound = seed_unbound_file(
            &db,
            &file(&op, "Season 3", "One Piece - 007 [1080p].mkv"),
            1080,
        )
        .await;
        let held = file(&op, "Season 3", "One Piece - 008 [1080p].mkv");
        seed_episode_at(&db, one_piece, 3, 0, &held, 1080).await;
        let held_ep: i64 =
            sqlx::query_scalar("SELECT id FROM episodes WHERE show_id = ? AND season = 3")
                .bind(one_piece)
                .fetch_one(&db.pool)
                .await
                .unwrap();
        let misfiled = seed_unbound_file(
            &db,
            &file(&op, "Season 3", "One Piece - 005 [1080p].mkv"),
            1080,
        )
        .await;
        let origin = seed_unbound_file(
            &db,
            &file(
                &mha,
                "Season 1",
                "[ZetaRebel] My Hero Academia - 01v2 - Origin (BD 1080p).mkv",
            ),
            1080,
        )
        .await;
        let groups = |sizes: &[usize]| {
            let groups: Vec<serde_json::Value> = sizes
                .iter()
                .enumerate()
                .map(|(order, n)| serde_json::json!({"order": order, "episodes": vec![serde_json::json!({}); *n]}))
                .collect();
            serde_json::json!({ "groups": groups }).to_string()
        };
        let seasons = |sizes: &[i64]| {
            let seasons: Vec<serde_json::Value> = sizes
                .iter()
                .enumerate()
                .map(|(n, count)| serde_json::json!({"season_number": n, "episode_count": count}))
                .collect();
            serde_json::json!({ "name": "x", "seasons": seasons }).to_string()
        };
        // Specials first in each: TMDB's own seasons 5, 3 (season 2 too short
        // for S02E04); "TVDB Order" 2, 4, 2; "Wikipedia" 1, 7 (season 1 too
        // short for S01E02); a story-arc group (not an air-date order).
        let (op_details, op_groups) = (
            seasons(&[3, 5, 3]),
            serde_json::json!({"results": [
                {"id": "tvdb", "type": 1}, {"id": "wiki", "type": 1}, {"id": "arcs", "type": 5},
            ]})
            .to_string(),
        );
        let (tvdb, wiki, mha_details) = (
            groups(&[9, 2, 4, 2]),
            groups(&[9, 1, 7]),
            seasons(&[2, 13, 25]),
        );
        let stub = StubServer::start(move |raw| {
            let (path, _) = request(raw);
            let body = match path.as_str() {
                "/tv/37854" => op_details.clone(),
                "/tv/37854/episode_groups" => op_groups.clone(),
                "/tv/episode_group/tvdb" => tvdb.clone(),
                "/tv/episode_group/wiki" => wiki.clone(),
                "/tv/65930" => mha_details.clone(),
                "/tv/65930/season/1/episode/1" => {
                    serde_json::json!({"name": "Izuku Midoriya: Origin", "air_date": "2016-04-03"})
                        .to_string()
                }
                _ => return (404, "{}".to_string()),
            };
            (200, body)
        });
        let tmdb = client(&stub);
        tmdb.begin_scan();
        let report = reconcile_show_matches(&db, &tmdb).await.unwrap();
        assert_eq!(report.absolute_placed, 3);
        let slot = |file: i64| {
            let db = db.clone();
            async move {
                sqlx::query_as::<_, (i64, i64, i64, i64, Option<String>)>(
                    "SELECT id, show_id, season, episode, title FROM episodes WHERE file_id = ?",
                )
                .bind(file)
                .fetch_optional(&db.pool)
                .await
                .unwrap()
            }
        };
        assert_eq!(
            slot(unbound).await.map(|r| (r.1, r.2, r.3)),
            Some((one_piece, 3, 1))
        );
        let held_id = seed_file_id(&db, &held).await;
        let moved = slot(held_id).await.unwrap();
        assert_eq!(
            (moved.0, moved.2, moved.3),
            (held_ep, 3, 2),
            "the row moves, keeping its id"
        );
        assert_eq!(
            slot(misfiled).await,
            None,
            "S02E03 is not in its Season 3 folder"
        );
        let hero_row = slot(origin).await.unwrap();
        assert_eq!(
            (hero_row.1, hero_row.2, hero_row.3, hero_row.4.as_deref()),
            (hero, 1, 1, Some("Izuku Midoriya: Origin"))
        );
        assert!(
            !stub.hits().iter().any(|h| h.contains("/tv/37854/season/")),
            "a slot placed by a group is not looked up by TMDB's own seasons"
        );
        // The unplaced file is not checked again on the next scan.
        tmdb.begin_scan();
        let before = stub.total_hits();
        let second = reconcile_show_matches(&db, &tmdb).await.unwrap();
        assert_eq!(second.absolute_placed, 0);
        assert_eq!(stub.hits()[before..].to_vec(), Vec::<String>::new());
    }

    // Live 2026-11-29: "Season 1/family.ties.121.dvdrip-dimension.avi" (Sonarr
    // S01E21) and "Season 1/A. 1 Anthony's Friend.mp4" (The Wiggles S01E01)
    // had no episode number. DBZ's "Dragonball.Z.-.104.-" in "Season 1"
    // reads as S01E04 the same way, but is absolute episode 104 (its
    // sibling "-.038.-" is S01E38), so it stays unplaced. A title TMDB does
    // not give, or a slot another file holds, places nothing.
    #[tokio::test]
    async fn in_season_numbers_place_only_what_their_folder_and_title_confirm() {
        let root = tempdir().unwrap();
        let (ties, dbz, wiggles) = (
            root.path().join("Family Ties"),
            root.path().join("Dragon Ball Z"),
            root.path().join("The Wiggles"),
        );
        for dir in [&ties, &dbz, &wiggles] {
            std::fs::create_dir_all(dir.join("Season 1")).unwrap();
        }
        // More than one season folder: a lone "Season 1" reads "- 104 -" as
        // S01E104 at parse time.
        std::fs::create_dir_all(dbz.join("Season 2")).unwrap();
        let db = Db::connect_memory().await.unwrap();
        let family = seed_show(&db, "Family Ties", 496, None).await;
        let dragon = seed_show(&db, "Dragon Ball Z", 12971, None).await;
        let band = seed_show(&db, "The Wiggles", 34921, None).await;
        sqlx::query("UPDATE shows SET tmdb_match_rule = ?, content_rating = 'TV-G'")
            .bind(SHOW_MATCH_RULE)
            .execute(&db.pool)
            .await
            .unwrap();
        let file = |dir: &Path, name: &str| {
            let path = dir.join("Season 1").join(name);
            std::fs::write(&path, b"").unwrap();
            path
        };
        seed_episode_at(
            &db,
            family,
            1,
            1,
            &file(&ties, "Family.Ties.S01E01.mkv"),
            480,
        )
        .await;
        // Past TMDB's season 2 (no ordering fits the show); season 1 counts.
        std::fs::create_dir_all(ties.join("Season 2")).unwrap();
        let late = ties.join("Season 2").join("Family.Ties.S02E30.mkv");
        std::fs::write(&late, b"").unwrap();
        seed_episode_at(&db, family, 2, 30, &late, 480).await;
        seed_episode_at(
            &db,
            dragon,
            1,
            1,
            &file(&dbz, "Dragon.Ball.Z.S01E01.mkv"),
            1080,
        )
        .await;
        seed_episode_at(
            &db,
            dragon,
            1,
            38,
            &file(&dbz, "Dragonball.Z.-.038.-.1080p.mkv"),
            1080,
        )
        .await;
        seed_episode_at(
            &db,
            band,
            1,
            3,
            &file(&wiggles, "The.Wiggles.S01E03.mkv"),
            480,
        )
        .await;
        let ep21 = seed_unbound_file(
            &db,
            &file(&ties, "family.ties.121.dvdrip-dimension.avi"),
            480,
        )
        .await;
        let held = file(&ties, "family.ties.122.dvdrip-dimension.avi");
        seed_episode_at(&db, family, 0, 0, &held, 480).await;
        let held_ep: i64 =
            sqlx::query_scalar("SELECT id FROM episodes WHERE show_id = ? AND season = 0")
                .bind(family)
                .fetch_one(&db.pool)
                .await
                .unwrap();
        let absolute =
            seed_unbound_file(&db, &file(&dbz, "Dragonball.Z.-.104.-.1080p.mkv"), 1080).await;
        let titled =
            seed_unbound_file(&db, &file(&wiggles, "A. 1 Anthony's Friend.mp4"), 480).await;
        let untitled = seed_unbound_file(&db, &file(&wiggles, "B. 2 Wrong Title.mp4"), 480).await;
        let taken = seed_unbound_file(&db, &file(&wiggles, "C. 3 Murray's Shirt.mp4"), 480).await;
        let seasons = |count: i64| {
            serde_json::json!({"name": "x", "seasons": [
                {"season_number": 0, "episode_count": 2},
                {"season_number": 1, "episode_count": count},
                {"season_number": 2, "episode_count": 22},
            ]})
            .to_string()
        };
        let named = |name: &str| serde_json::json!({"name": name}).to_string();
        let stub = StubServer::start(move |raw| {
            let (path, _) = request(raw);
            let body = match path.as_str() {
                "/tv/496" => seasons(22),
                "/tv/12971" => seasons(39),
                "/tv/34921" => seasons(13),
                "/tv/34921/season/1/episode/1" => named("Anthony's Friend"),
                "/tv/34921/season/1/episode/2" => named("Foodman"),
                "/tv/34921/season/1/episode/3" => named("Murray's Shirt"),
                "/tv/496/season/1/episode/21" => named("Stage Fright"),
                _ => return (404, "{}".to_string()),
            };
            (200, body)
        });
        let tmdb = client(&stub);
        tmdb.begin_scan();
        let report = reconcile_show_matches(&db, &tmdb).await.unwrap();
        assert_eq!(report.absolute_placed, 3);
        let slot = |file: i64| {
            let db = db.clone();
            async move {
                sqlx::query_as::<_, (i64, i64, i64, i64, Option<String>)>(
                    "SELECT id, show_id, season, episode, title FROM episodes WHERE file_id = ?",
                )
                .bind(file)
                .fetch_optional(&db.pool)
                .await
                .unwrap()
            }
        };
        let row = slot(ep21).await.unwrap();
        assert_eq!(
            (row.1, row.2, row.3, row.4.as_deref()),
            (family, 1, 21, Some("Stage Fright"))
        );
        let held_id = seed_file_id(&db, &held).await;
        let moved = slot(held_id).await.unwrap();
        assert_eq!(
            (moved.0, moved.2, moved.3),
            (held_ep, 1, 22),
            "the row keeps its id"
        );
        assert_eq!(slot(absolute).await, None, "104 is absolute in this folder");
        let row = slot(titled).await.unwrap();
        assert_eq!(
            (row.1, row.2, row.3, row.4.as_deref()),
            (band, 1, 1, Some("Anthony's Friend"))
        );
        assert_eq!(slot(untitled).await, None, "TMDB's S01E02 is Foodman");
        assert_eq!(slot(taken).await, None, "S01E03 has a row");
        assert_eq!(stub.hit_count_containing("/tv/12971/season/"), 0);
        // Unplaced files are not looked up again on the next scan.
        tmdb.begin_scan();
        let before = stub.total_hits();
        let second = reconcile_show_matches(&db, &tmdb).await.unwrap();
        assert_eq!(second.absolute_placed, 0);
        assert_eq!(stub.hits()[before..].to_vec(), Vec::<String>::new());
    }

    // The Wiggles (live 2026-11-29): Amazon's "S02E04.Your.Body" held S02E04
    // "Dressing Up" while "WIGGLES TV - S2 - 04 - DRESSING UP" stayed unbound,
    // and "S01E03.Jeff.The.Mechanic" held S01E03 "Murray's Shirt" while "C. 3
    // Murray's Shirt" did. A holder named for its own slot, or a file of lower
    // resolution than the holder, keeps the slot.
    #[tokio::test]
    async fn a_held_slot_goes_to_the_file_its_title_names() {
        let root = tempdir().unwrap();
        let show_dir = root.path().join("The Wiggles");
        for season in ["Season 1", "Season 2"] {
            std::fs::create_dir_all(show_dir.join(season)).unwrap();
        }
        let db = Db::connect_memory().await.unwrap();
        let show = seed_show(&db, "The Wiggles", 34921, None).await;
        let file = |season: &str, name: &str| {
            let path = show_dir.join(season).join(name);
            std::fs::write(&path, b"").unwrap();
            path
        };
        let held = [
            (
                1,
                3,
                "Murray's Shirt",
                "The.Wiggles.S01E03.Jeff.The.Mechanic.mkv",
                480,
            ),
            (
                1,
                5,
                "Jeff the Mechanic",
                "The.Wiggles.S01E05.Lilly.mkv",
                480,
            ),
            (2, 4, "Dressing Up", "The.Wiggles.S02E04.Your.Body.mkv", 480),
            (2, 5, "Your Body", "The.Wiggles.S02E05.Your.Body.mkv", 480),
            (2, 6, "Play", "The.Wiggles.S02E06.Dressing.Up.mkv", 1080),
        ];
        for (season, episode, title, name, height) in held {
            let path = file(&format!("Season {season}"), name);
            seed_episode_at(&db, show, season, episode, &path, height).await;
            sqlx::query(
                "UPDATE episodes SET title = ? WHERE show_id = ? AND season = ? AND episode = ?",
            )
            .bind(title)
            .bind(show)
            .bind(season)
            .bind(episode)
            .execute(&db.pool)
            .await
            .unwrap();
        }
        let murray =
            seed_unbound_file(&db, &file("Season 1", "C. 3 Murray's Shirt.mp4"), 576).await;
        let dressing = seed_unbound_file(
            &db,
            &file("Season 2", "WIGGLES TV - S2 - 04 - DRESSING UP.mp4"),
            576,
        )
        .await;
        let body = seed_unbound_file(
            &db,
            &file("Season 2", "WIGGLES TV - S2 - 05 - YOUR BODY.mp4"),
            576,
        )
        .await;
        let play = seed_unbound_file(
            &db,
            &file("Season 2", "WIGGLES TV - S2 - 06 - PLAY.mp4"),
            576,
        )
        .await;
        let ids_before: Vec<i64> = sqlx::query_scalar("SELECT id FROM episodes ORDER BY id")
            .fetch_all(&db.pool)
            .await
            .unwrap();
        assert_eq!(repoint_mistitled_slots(&db).await.unwrap(), 2);
        let slot_of = |file: i64| {
            let db = db.clone();
            async move {
                sqlx::query_as::<_, (i64, i64)>(
                    "SELECT season, episode FROM episodes WHERE file_id = ?",
                )
                .bind(file)
                .fetch_optional(&db.pool)
                .await
                .unwrap()
            }
        };
        assert_eq!(slot_of(murray).await, Some((1, 3)));
        assert_eq!(slot_of(dressing).await, Some((2, 4)));
        assert_eq!(
            slot_of(body).await,
            None,
            "the holder is named for its slot"
        );
        assert_eq!(
            slot_of(play).await,
            None,
            "the holder is 1080p, the file 576p"
        );
        let ids_after: Vec<i64> = sqlx::query_scalar("SELECT id FROM episodes ORDER BY id")
            .fetch_all(&db.pool)
            .await
            .unwrap();
        assert_eq!(ids_after, ids_before, "rows keep their ids and watch state");
        // The displaced files, now unbound, do not take the slots back.
        assert_eq!(repoint_mistitled_slots(&db).await.unwrap(), 0);
    }

    async fn seed_file_id(db: &Db, path: &Path) -> i64 {
        sqlx::query_scalar("SELECT id FROM media_files WHERE path = ?")
            .bind(path.to_str().unwrap())
            .fetch_one(&db.pool)
            .await
            .unwrap()
    }

    // Steins;Gate (live 2026-11-28): "S01E01 - Turning Point.mkv" and its 23
    // siblings parsed as S0E0. The first took that slot (and gathered watch
    // progress); the rest stayed unbound. Parsed now, the S0E0 row moves to
    // S01E01 keeping its id, and the rest attach to their slots.
    #[tokio::test]
    async fn s0e0_rows_move_to_the_slot_their_file_now_parses_to() {
        let root = tempdir().unwrap();
        let dir = root.path().join("Steins;Gate").join("Season 1");
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::connect_memory().await.unwrap();
        let show = seed_show(&db, "Steins;Gate", 42509, None).await;
        let first = dir.join("S01E01 - Turning Point.mkv");
        std::fs::write(&first, b"").unwrap();
        let f1 = seed_episode_at(&db, show, 0, 0, &first, 1080).await;
        let ep_id: i64 = sqlx::query_scalar("SELECT id FROM episodes WHERE file_id = ?")
            .bind(f1)
            .fetch_one(&db.pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO media_watch_state (sub, media_kind, media_id, position_secs, duration_secs, watched_at, completed) \
             VALUES ('u', 'episode', ?, 600, 1400, 't', 0)",
        )
        .bind(ep_id)
        .execute(&db.pool)
        .await
        .unwrap();
        let mut rest = Vec::new();
        for (e, title) in [(2, "Time Travel Paranoia"), (3, "Parallel World Paranoia")] {
            let path = dir.join(format!("S01E{e:02} - {title}.mkv"));
            std::fs::write(&path, b"").unwrap();
            rest.push(seed_unbound_file(&db, &path, 1080).await);
        }
        let report = fold_stray_folder_episodes(&db).await.unwrap();
        assert_eq!((report.reslotted, report.attached), (1, 2));
        let want: BTreeSet<_> = [
            (show, 1, 1, f1),
            (show, 1, 2, rest[0]),
            (show, 1, 3, rest[1]),
        ]
        .into();
        assert_eq!(episode_slots(&db).await, want);
        let kept: i64 = sqlx::query_scalar("SELECT id FROM episodes WHERE file_id = ?")
            .bind(f1)
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(kept, ep_id, "the row and its watch state stay");
        let again = fold_stray_folder_episodes(&db).await.unwrap();
        assert_eq!((again.reslotted, again.attached), (0, 0));
    }

    // "Dora.13.Surprise.TVRip.640x480" was filed at S40E480 (live
    // 2026-11-28): the resolution read as a marker. The row goes back to
    // the unnumbered slot its name gives it.
    #[tokio::test]
    async fn a_row_filed_by_a_resolution_loses_that_slot() {
        let root = tempdir().unwrap();
        let dir = root.path().join("Dora the Explorer").join("Season 1");
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::connect_memory().await.unwrap();
        let show = seed_show(&db, "Dora the Explorer", 79, None).await;
        let real = dir.join("Dora.the.Explorer.S01E01.The.Legend.of.the.Big.Red.Chicken.mkv");
        std::fs::write(&real, b"").unwrap();
        let f1 = seed_episode_at(&db, show, 1, 1, &real, 480).await;
        let both = dir.join("Dora.the.Explorer.S01E02.Lost.and.Found.720x480.mkv");
        std::fs::write(&both, b"").unwrap();
        let f2 = seed_episode_at(&db, show, 1, 2, &both, 480).await;
        let odd = dir.join("Dora.13.Surprise.TVRip.640x480.HebDub-Hebits.avi");
        std::fs::write(&odd, b"").unwrap();
        let f3 = seed_episode_at(&db, show, 40, 480, &odd, 480).await;
        let report = fold_stray_folder_episodes(&db).await.unwrap();
        assert_eq!(report.reslotted, 1);
        let want: BTreeSet<_> = [(show, 1, 1, f1), (show, 1, 2, f2), (show, 0, 0, f3)].into();
        assert_eq!(episode_slots(&db).await, want);
    }

    // "Season 2006/MythBusters - S2006E25 - Firearms Folklore" (live
    // 2026-11-29) sat at S0E0 beside the folder's S04E24 and S04E26: the
    // year marker names no season. The folder's rows say season 4, so the
    // row moves to S04E25, keeping its id. A folder whose rows disagree, or
    // a marker year that is not the folder's, leaves the row where it is.
    #[tokio::test]
    async fn a_year_season_file_takes_its_folder_season() {
        let root = tempdir().unwrap();
        let db = Db::connect_memory().await.unwrap();
        let show = seed_show(&db, "MythBusters", 1428, None).await;
        let folder = |show: &str, season: &str| {
            let dir = root.path().join(show).join(season);
            std::fs::create_dir_all(&dir).unwrap();
            dir
        };
        let y2006 = folder("MythBusters", "Season 2006");
        for (e, title) in [(24, "Concrete.Glider"), (26, "Anti-Gravity.Device")] {
            let path = y2006.join(format!("Mythbusters.S04E{e}.SDTV.{title}.avi"));
            std::fs::write(&path, b"").unwrap();
            seed_episode_at(&db, show, 4, e, &path, 480).await;
        }
        let odd = y2006.join("MythBusters - S2006E25 - Firearms Folklore WEBDL-720p.mkv");
        std::fs::write(&odd, b"").unwrap();
        let parked = seed_episode_at(&db, show, 0, 0, &odd, 720).await;
        let ep_id: i64 = sqlx::query_scalar("SELECT id FROM episodes WHERE file_id = ?")
            .bind(parked)
            .fetch_one(&db.pool)
            .await
            .unwrap();
        // A year folder holding two seasons' files gives no one season.
        let other = seed_show(&db, "Year Show", 4242, None).await;
        let y2015 = folder("Year Show", "Season 2015");
        for (s, e) in [(15, 1), (16, 1)] {
            let path = y2015.join(format!("Year.Show.S{s}E{e:02}.mkv"));
            std::fs::write(&path, b"").unwrap();
            seed_episode_at(&db, other, s, e, &path, 720).await;
        }
        let mixed = y2015.join("Year Show - S2015E02 - Something.mkv");
        std::fs::write(&mixed, b"").unwrap();
        let mixed = seed_episode_at(&db, other, 0, 0, &mixed, 720).await;
        let report = fold_stray_folder_episodes(&db).await.unwrap();
        assert_eq!(report.reslotted, 1);
        let slot: (i64, i64, i64) =
            sqlx::query_as("SELECT id, season, episode FROM episodes WHERE file_id = ?")
                .bind(parked)
                .fetch_one(&db.pool)
                .await
                .unwrap();
        assert_eq!(slot, (ep_id, 4, 25), "the row moves and keeps its id");
        assert!(
            report.refetch.contains(&(show, 4, 25)),
            "re-fetched for its title"
        );
        let stays: (i64, i64) =
            sqlx::query_as("SELECT season, episode FROM episodes WHERE file_id = ?")
                .bind(mixed)
                .fetch_one(&db.pool)
                .await
                .unwrap();
        assert_eq!(stays, (0, 0));
        // A 2007 marker in the 2006 folder is not that folder's year.
        let off = y2006.join("MythBusters - S2007E03 - Elsewhere.mkv");
        std::fs::write(&off, b"").unwrap();
        let off = seed_episode_at(&db, show, 0, 0, &off, 720).await;
        let again = fold_stray_folder_episodes(&db).await.unwrap();
        assert_eq!(again.reslotted, 0);
        let off_slot: (i64, i64) =
            sqlx::query_as("SELECT season, episode FROM episodes WHERE file_id = ?")
                .bind(off)
                .fetch_one(&db.pool)
                .await
                .unwrap();
        assert_eq!(off_slot, (0, 0));
    }

    // When the backfill already bound the file to its real slot, the S0E0
    // row folds into that one: its watch state moves there.
    #[tokio::test]
    async fn an_s0e0_row_whose_file_also_holds_its_slot_folds_into_it() {
        let root = tempdir().unwrap();
        let dir = root.path().join("The Mandalorian").join("Season 03");
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::connect_memory().await.unwrap();
        let show = seed_show(&db, "The Mandalorian", 82856, None).await;
        let path = dir.join("S03E02.mkv");
        std::fs::write(&path, b"").unwrap();
        let file = seed_episode_at(&db, show, 0, 0, &path, 2160).await;
        let parked: i64 = sqlx::query_scalar("SELECT id FROM episodes WHERE file_id = ?")
            .bind(file)
            .fetch_one(&db.pool)
            .await
            .unwrap();
        upsert_episode(&db, show, 3, 2, file, None).await.unwrap();
        sqlx::query(
            "INSERT INTO media_watch_state (sub, media_kind, media_id, position_secs, duration_secs, watched_at, completed) \
             VALUES ('u', 'episode', ?, 900, 2000, 't', 0)",
        )
        .bind(parked)
        .execute(&db.pool)
        .await
        .unwrap();
        fold_stray_folder_episodes(&db).await.unwrap();
        let slots: Vec<(i64, i64, i64)> =
            sqlx::query_as("SELECT id, season, episode FROM episodes WHERE file_id = ?")
                .bind(file)
                .fetch_all(&db.pool)
                .await
                .unwrap();
        assert_eq!(slots.len(), 1);
        assert_eq!((slots[0].1, slots[0].2), (3, 2));
        let watched: i64 = sqlx::query_scalar("SELECT media_id FROM media_watch_state")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(watched, slots[0].0);
    }

    // The slot's own watch state, marker and playlist entry win. The parked
    // row's copies used to stay, under the id of a row that is gone.
    #[tokio::test]
    async fn a_folded_episode_leaves_no_rows_behind_when_the_slot_has_its_own() {
        let root = tempdir().unwrap();
        let dir = root.path().join("The Mandalorian").join("Season 03");
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::connect_memory().await.unwrap();
        let show = seed_show(&db, "The Mandalorian", 82856, None).await;
        let path = dir.join("S03E02.mkv");
        std::fs::write(&path, b"").unwrap();
        let file = seed_episode_at(&db, show, 0, 0, &path, 2160).await;
        let parked: i64 = sqlx::query_scalar("SELECT id FROM episodes WHERE file_id = ?")
            .bind(file)
            .fetch_one(&db.pool)
            .await
            .unwrap();
        upsert_episode(&db, show, 3, 2, file, None).await.unwrap();
        let slot: i64 =
            sqlx::query_scalar("SELECT id FROM episodes WHERE file_id = ? AND season = 3")
                .bind(file)
                .fetch_one(&db.pool)
                .await
                .unwrap();
        for (id, n) in [(parked, 900), (slot, 1200)] {
            for sql in [
                "INSERT INTO media_watch_state (sub, media_kind, media_id, position_secs, watched_at) \
                 VALUES ('u', 'episode', ?1, ?2, 't')",
                "INSERT INTO media_markers (media_kind, media_id, marker_type, start_secs, end_secs, updated_at) \
                 VALUES ('episode', ?1, 'intro', 0, ?2, 't')",
                "INSERT INTO playlist_items (playlist_id, media_kind, media_id, position, added_at) \
                 VALUES (1, 'episode', ?1, ?2, 't')",
            ] {
                sqlx::query(sql)
                    .bind(id)
                    .bind(n)
                    .execute(&db.pool)
                    .await
                    .unwrap();
            }
        }
        fold_stray_folder_episodes(&db).await.unwrap();
        for (table, sql) in [
            (
                "media_watch_state",
                "SELECT media_id, position_secs FROM media_watch_state WHERE media_kind = 'episode'",
            ),
            (
                "media_markers",
                "SELECT media_id, end_secs FROM media_markers WHERE media_kind = 'episode'",
            ),
            (
                "playlist_items",
                "SELECT media_id, position FROM playlist_items WHERE media_kind = 'episode'",
            ),
        ] {
            let rows: Vec<(i64, i64)> = sqlx::query_as(sql).fetch_all(&db.pool).await.unwrap();
            assert_eq!(rows, vec![(slot, 1200)], "{table}");
        }
    }

    // "Doctor Who 2005 S09" (live 2026-11-28): a season-pack file with no
    // episode number made a show of its own. It joins the series at season
    // 9, episode 0, and its row goes.
    #[tokio::test]
    async fn a_season_pack_file_leaves_its_junk_row_for_the_series() {
        let root = tempdir().unwrap();
        let show_dir_path = root.path().join("Lost in Space (2018)");
        let pack = show_dir_path.join("Lost.in.Space.2018.S03.1080p.NF.WEB-DL.x264-GRP");
        std::fs::create_dir_all(&pack).unwrap();
        std::fs::create_dir_all(show_dir_path.join("Season 1")).unwrap();
        let db = Db::connect_memory().await.unwrap();
        let series = seed_show(&db, "Lost in Space (2018)", 75758, Some(343253)).await;
        let s1 = show_dir_path
            .join("Season 1")
            .join("Lost in Space (2018) - S01E01 - Impact.mkv");
        std::fs::write(&s1, b"").unwrap();
        seed_episode_at(&db, series, 1, 1, &s1, 1080).await;
        let junk = upsert_show(&db, "Lost in Space 2018 S03", "t", None)
            .await
            .unwrap();
        let path = pack.join("Lost.in.Space.2018.S03.1080p.NF.WEB-DL.x264-GRP.mkv");
        std::fs::write(&path, b"").unwrap();
        let file = seed_episode_at(&db, junk, 0, 0, &path, 1080).await;
        let stub = tmdb_stub();
        let tmdb = client(&stub);
        tmdb.begin_scan();
        let name = path.file_name().unwrap().to_str().unwrap();
        let parsed = filename::classify(filename::RootKind::Shows, &path, name);
        backfill_metadata(&db, path.to_str().unwrap(), &parsed, &tmdb)
            .await
            .unwrap();
        reconcile_show_matches(&db, &tmdb).await.unwrap();
        let owner: Vec<(i64, i64, i64)> =
            sqlx::query_as("SELECT show_id, season, episode FROM episodes WHERE file_id = ?")
                .bind(file)
                .fetch_all(&db.pool)
                .await
                .unwrap();
        assert_eq!(owner, vec![(series, 3, 0)]);
        assert_eq!(show_row(&db, junk).await, None);
    }

    #[test]
    fn sample_clips_are_not_episodes() {
        for name in [
            "doctor.who.2005.s08.live.the.next.doctor.1080p.bluray.x264-shortbrehd.sample.mkv",
            "Sample.mkv",
            "Show.S01E01-sample.mkv",
            "show_s01e01_SAMPLE.mp4",
        ] {
            assert!(is_sample_file(name), "{name}");
        }
        for name in [
            "Samples of Life S01E01.mkv",
            "The Sample Show - S01E02.mkv",
            "sampler.mkv",
        ] {
            assert!(!is_sample_file(name), "{name}");
        }
    }

    // A Sonarr folder year is TVDB's: "Battlestar Galactica (2003)" holds the
    // 2004 series (72 episodes, S1-S4). TMDB's 2003-filtered search returns
    // only the two-episode miniseries, so the year-less search's candidates
    // join the pool and the folder's size decides.
    #[tokio::test]
    async fn battlestar_galactica_2003_folder_is_the_2004_series_not_the_miniseries() {
        let root = tempdir().unwrap();
        let mut episodes = Vec::new();
        for (season, count) in [(1, 13), (2, 20), (3, 20), (4, 19)] {
            episodes.extend((1..=count).map(|e| (season, e)));
        }
        let dir = show_dir(
            root.path(),
            "Battlestar Galactica (2003)",
            "Battlestar Galactica (2003)",
            &episodes,
            None,
        );
        let stub = tmdb_stub();
        let tmdb = client(&stub);
        tmdb.begin_scan();
        let file = episode_file(&dir, "Battlestar Galactica (2003)", 1, 1);
        let name = file.file_name().unwrap().to_str().unwrap();
        let ParsedName::Episode { show, .. } =
            filename::classify(filename::RootKind::Shows, &file, name)
        else {
            panic!("not an episode");
        };
        assert_eq!(show, "Battlestar Galactica (2003)");
        let m = tmdb.match_show_at(&show, &file, None, &[]).await.unwrap();
        assert_eq!(m.tmdb_id, 1972);
    }

    /// A media file no episode row holds (a copy an episode was taken from).
    async fn seed_unbound_file(db: &Db, path: &Path, height: i64) -> i64 {
        sqlx::query(
            "INSERT INTO media_files \
             (path, size_bytes, mtime, container, duration_secs, video_codec, \
              video_height, video_profile, hdr_format, audio_tracks_json, \
              subtitle_tracks_json, scanned_at) \
             VALUES (?, 1, 't', 'mkv', 1, 'h264', ?, NULL, NULL, '[]', '[]', 't')",
        )
        .bind(path.to_str().unwrap())
        .bind(height)
        .execute(&db.pool)
        .await
        .unwrap();
        sqlx::query_scalar("SELECT id FROM media_files WHERE path = ?")
            .bind(path.to_str().unwrap())
            .fetch_one(&db.pool)
            .await
            .unwrap()
    }

    /// Every episode as (show, season, episode, file).
    async fn episode_slots(db: &Db) -> BTreeSet<(i64, i64, i64, i64)> {
        sqlx::query_as::<_, (i64, i64, i64, i64)>(
            "SELECT show_id, season, episode, file_id FROM episodes",
        )
        .fetch_all(&db.pool)
        .await
        .unwrap()
        .into_iter()
        .collect()
    }

    // Production: "Scrubs.2026.S01E01" files keyed to the "scrubs" row of the
    // 2001 series (4556) before matching read the folder, and took its
    // S01E01-E09 slots by resolution, hiding the original files; the 2026
    // row (295778) holds the same files. The original files go back to their
    // slots, which keep their watch state, and the 2026 files stay only on
    // the 2026 row.
    #[tokio::test]
    async fn revival_files_that_took_the_original_series_slots_give_them_back() {
        let root = tempdir().unwrap();
        let old = show_dir(
            root.path(),
            "Scrubs",
            "Scrubs",
            &[(1, 1), (1, 2), (1, 3), (1, 4), (1, 5)],
            None,
        );
        let new = show_dir(
            root.path(),
            "Scrubs (2026)",
            "Scrubs (2026)",
            &[(1, 1), (1, 2)],
            None,
        );
        let db = Db::connect_memory().await.unwrap();
        let original = seed_show(&db, "Scrubs", 4556, None).await;
        let revival = seed_show(&db, "Scrubs (2026)", 295778, None).await;
        let n1 = seed_episode_at(
            &db,
            original,
            1,
            1,
            &episode_file(&new, "Scrubs (2026)", 1, 1),
            1080,
        )
        .await;
        let n2 = seed_episode_at(
            &db,
            original,
            1,
            2,
            &episode_file(&new, "Scrubs (2026)", 1, 2),
            1080,
        )
        .await;
        let o3 = seed_episode_at(
            &db,
            original,
            1,
            3,
            &episode_file(&old, "Scrubs", 1, 3),
            480,
        )
        .await;
        upsert_episode(&db, revival, 1, 1, n1, None).await.unwrap();
        upsert_episode(&db, revival, 1, 2, n2, None).await.unwrap();
        let mut held = vec![(original, 1, 3, o3)];
        for e in [4, 5] {
            let f = seed_episode_at(
                &db,
                original,
                1,
                e,
                &episode_file(&old, "Scrubs", 1, e),
                480,
            )
            .await;
            held.push((original, 1, e, f));
        }
        let o1 = seed_unbound_file(&db, &episode_file(&old, "Scrubs", 1, 1), 480).await;
        let o2 = seed_unbound_file(&db, &episode_file(&old, "Scrubs", 1, 2), 480).await;
        let watched: i64 = sqlx::query_scalar(
            "SELECT id FROM episodes WHERE show_id = ? AND season = 1 AND episode = 1",
        )
        .bind(original)
        .fetch_one(&db.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO media_watch_state (sub, media_kind, media_id, watched_at, completed) \
             VALUES ('u', 'episode', ?, 't', 1)",
        )
        .bind(watched)
        .execute(&db.pool)
        .await
        .unwrap();

        let report = fold_stray_folder_episodes(&db).await.unwrap();
        assert_eq!((report.repointed, report.moved, report.attached), (2, 0, 0));
        let mut want: BTreeSet<_> = [
            (original, 1, 1, o1),
            (original, 1, 2, o2),
            (revival, 1, 1, n1),
            (revival, 1, 2, n2),
        ]
        .into();
        want.extend(held);
        assert_eq!(episode_slots(&db).await, want);
        let still: i64 = sqlx::query_scalar("SELECT media_id FROM media_watch_state")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(still, watched, "the original S01E01 keeps its watch state");
        // A second pass changes nothing.
        let again = fold_stray_folder_episodes(&db).await.unwrap();
        assert_eq!((again.repointed, again.moved, again.attached), (0, 0, 0));
    }

    // Production: 42 "Dragon Ball" files sat in the "Dragon Ball Z" row and
    // more were unbound, while the "Dragon Ball" row held 13. Strays with no
    // displaced file of their own move to the folder's row; one that took a
    // Z slot gives it back and then fills its own row's slot, like the
    // unbound Dragon Ball file. A second copy of a held slot stays unbound,
    // and a folder no row calls home is left alone.
    #[tokio::test]
    async fn files_filed_under_another_series_go_to_their_folders_row() {
        let root = tempdir().unwrap();
        let z = show_dir(
            root.path(),
            "Dragon Ball Z",
            "Dragon Ball Z",
            &[(1, 1), (1, 2), (1, 3), (1, 6), (1, 7)],
            None,
        );
        let db_dir = show_dir(
            root.path(),
            "Dragon Ball",
            "Dragon Ball",
            &[(1, 1), (1, 2), (1, 3), (1, 4), (1, 5)],
            None,
        );
        let lone = show_dir(
            root.path(),
            "Dragon Ball GT",
            "Dragon Ball GT",
            &[(1, 1)],
            None,
        );
        let db = Db::connect_memory().await.unwrap();
        let dbz = seed_show(&db, "Dragon Ball Z", 12971, None).await;
        let dragon = seed_show(&db, "Dragon Ball", 12609, None).await;
        let z1 = seed_episode_at(
            &db,
            dbz,
            1,
            1,
            &episode_file(&db_dir, "Dragon Ball", 1, 1),
            1080,
        )
        .await;
        let z2 = seed_episode_at(
            &db,
            dbz,
            1,
            2,
            &episode_file(&z, "Dragon Ball Z", 1, 2),
            1080,
        )
        .await;
        let z3 = seed_episode_at(
            &db,
            dbz,
            1,
            3,
            &episode_file(&z, "Dragon Ball Z", 1, 3),
            1080,
        )
        .await;
        let d4 = seed_episode_at(
            &db,
            dbz,
            1,
            4,
            &episode_file(&db_dir, "Dragon Ball", 1, 4),
            1080,
        )
        .await;
        let gt = seed_episode_at(
            &db,
            dbz,
            1,
            5,
            &episode_file(&lone, "Dragon Ball GT", 1, 1),
            1080,
        )
        .await;
        let d2 = seed_episode_at(
            &db,
            dragon,
            1,
            2,
            &episode_file(&db_dir, "Dragon Ball", 1, 2),
            1080,
        )
        .await;
        let d5 = seed_episode_at(
            &db,
            dragon,
            1,
            5,
            &episode_file(&db_dir, "Dragon Ball", 1, 5),
            1080,
        )
        .await;
        let mut held = vec![];
        for e in [6, 7] {
            let f = seed_episode_at(
                &db,
                dbz,
                1,
                e,
                &episode_file(&z, "Dragon Ball Z", 1, e),
                1080,
            )
            .await;
            held.push((dbz, 1, e, f));
        }
        let zo1 = seed_unbound_file(&db, &episode_file(&z, "Dragon Ball Z", 1, 1), 720).await;
        let d3 = seed_unbound_file(&db, &episode_file(&db_dir, "Dragon Ball", 1, 3), 1080).await;
        let copy = db_dir
            .join("Season 1")
            .join("Dragon Ball - S01E02 - Copy.mkv");
        std::fs::write(&copy, b"").unwrap();
        let d2_copy = seed_unbound_file(&db, &copy, 480).await;
        // An absolute number in a show with more than one season folder is
        // not placed (a lone "Season 1" would read it as S01E517).
        std::fs::create_dir_all(db_dir.join("Season 2")).unwrap();
        let bare = db_dir
            .join("Season 1")
            .join("Dragon Ball - 517 [1080p].mkv");
        std::fs::write(&bare, b"").unwrap();
        let unnumbered = seed_unbound_file(&db, &bare, 1080).await;
        assert!(matches!(
            filename::classify(
                filename::RootKind::Shows,
                &bare,
                "Dragon Ball - 517 [1080p].mkv"
            ),
            ParsedName::Episode { episode: 0, .. }
        ));

        let report = fold_stray_folder_episodes(&db).await.unwrap();
        assert_eq!((report.repointed, report.moved, report.attached), (1, 1, 2));
        let mut want: BTreeSet<_> = [
            (dbz, 1, 1, zo1),
            (dbz, 1, 2, z2),
            (dbz, 1, 3, z3),
            (dbz, 1, 5, gt),
            (dragon, 1, 1, z1),
            (dragon, 1, 2, d2),
            (dragon, 1, 3, d3),
            (dragon, 1, 4, d4),
            (dragon, 1, 5, d5),
        ]
        .into();
        want.extend(held);
        assert_eq!(episode_slots(&db).await, want);
        let unbound: Vec<i64> = sqlx::query_scalar(
            "SELECT id FROM media_files m WHERE NOT EXISTS \
             (SELECT 1 FROM episodes e WHERE e.file_id = m.id) ORDER BY m.id",
        )
        .fetch_all(&db.pool)
        .await
        .unwrap();
        assert_eq!(unbound, vec![d2_copy, unnumbered]);
    }

    fn keyless() -> TmdbClient {
        TmdbClient::new(None)
    }

    // An unbound "ONE.PIECE.2023" file keys to the anime's "one piece" row by
    // name; that row has no file in the live-action folder, so the folder
    // decides (111110), not the name.
    #[tokio::test]
    async fn an_unbound_file_of_another_folder_does_not_take_a_same_name_slot() {
        let root = tempdir().unwrap();
        let anime_dir = show_dir(
            root.path(),
            "One Piece",
            "One Piece",
            &[(1, 1), (1, 2)],
            None,
        );
        let live = root.path().join("ONE PIECE (2023)").join("Season 1");
        std::fs::create_dir_all(&live).unwrap();
        let db = Db::connect_memory().await.unwrap();
        let anime = seed_show(&db, "One Piece", 37854, None).await;
        for e in [1, 2] {
            seed_episode_at(
                &db,
                anime,
                1,
                e,
                &episode_file(&anime_dir, "One Piece", 1, e),
                1080,
            )
            .await;
        }
        let path = live.join("ONE.PIECE.2023.S01E05.EAT.AT.BARATIE.2160p.NF.WEB-DL.mkv");
        std::fs::write(&path, b"x").unwrap();
        let file_id = seed_unbound_file(&db, &path, 2160).await;
        let stub = tmdb_stub();
        let tmdb = client(&stub);
        tmdb.begin_scan();
        let name = path.file_name().unwrap().to_str().unwrap();
        let parsed = filename::classify(filename::RootKind::Shows, &path, name);
        backfill_metadata(&db, path.to_str().unwrap(), &parsed, &tmdb)
            .await
            .unwrap();
        let owner: Option<i64> = sqlx::query_scalar(
            "SELECT s.tmdb_id FROM episodes e JOIN shows s ON s.id = e.show_id \
             WHERE e.file_id = ?",
        )
        .bind(file_id)
        .fetch_optional(&db.pool)
        .await
        .unwrap()
        .flatten();
        assert_eq!(owner, Some(111110));
    }

    // Production after that scan: the three new Bake Off files have file rows
    // and no episode row, and their slots are empty (the cascade took them).
    // The next scan binds them with no TMDB key (no episode lookup can
    // succeed): the files are unchanged, and the folder is the show's.
    #[tokio::test]
    async fn unbound_episode_files_take_their_empty_slots_on_the_next_scan() {
        let root = tempdir().unwrap();
        let show_dir = root.path().join("The Great British Bake Off");
        let db = Db::connect_memory().await.unwrap();
        let show = seed_show(&db, "The Great British Bake Off", 87012, None).await;
        let names = [
            (
                1,
                1,
                "The Great British Bake Off - S01E01 - Cakes WEBDL-1080p.mkv",
            ),
            (
                5,
                2,
                "The Great British Bake Off - S05E02 - Biscuits WEBDL-1080p.mkv",
            ),
            (
                6,
                2,
                "The Great British Bake Off - S06E02 - Biscuits WEBDL-1080p.mkv",
            ),
        ];
        let mut want = BTreeSet::new();
        let held = show_dir
            .join("Season 1")
            .join("The Great British Bake Off - S01E02 - Biscuits WEBDL-1080p.mkv");
        std::fs::create_dir_all(held.parent().unwrap()).unwrap();
        std::fs::write(&held, b"x").unwrap();
        let (size, mtime) = file_stat(&held).unwrap();
        let held_id = seed_episode_at(&db, show, 1, 2, &held, 1080).await;
        sqlx::query("UPDATE media_files SET size_bytes = ?, mtime = ? WHERE id = ?")
            .bind(size)
            .bind(&mtime)
            .bind(held_id)
            .execute(&db.pool)
            .await
            .unwrap();
        want.insert((show, 1, 2, held_id));
        for (season, episode, name) in names {
            let dir = show_dir.join(format!("Season {season}"));
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join(name);
            std::fs::write(&path, b"x").unwrap();
            let (size, mtime) = file_stat(&path).unwrap();
            let id = seed_unbound_file(&db, &path, 1080).await;
            sqlx::query("UPDATE media_files SET size_bytes = ?, mtime = ? WHERE id = ?")
                .bind(size)
                .bind(&mtime)
                .bind(id)
                .execute(&db.pool)
                .await
                .unwrap();
            want.insert((show, season, episode, id));
        }
        let roots = vec![LibraryRoot {
            path: root.path().to_path_buf(),
            kind: filename::RootKind::Shows,
        }];
        let report = scan_once(&db, &roots, &keyless()).await.unwrap();
        assert_eq!((report.files_added, report.errors), (0, 0), "all unchanged");
        assert_eq!(episode_slots(&db).await, want);
    }

    // Production 2026-11-28: Sonarr replaced three Bake Off files (dotted
    // names, 1080p) with " - " named 1080p ones between scans. The scan
    // indexed the new files before pruning the vanished ones, so each new
    // file tied its slot's vanished incumbent on resolution and lost; the
    // prune then deleted the incumbent's file row and, by cascade, the
    // episode and its watch state. The new files had no episode row.
    #[tokio::test]
    #[cfg(unix)]
    async fn a_replaced_episode_file_takes_over_its_slot_and_watch_state() {
        let stub_dir = tempdir().unwrap();
        let stub = crate::probe::write_echoing_stub_path(stub_dir.path());
        let root = tempdir().unwrap();
        let show_dir = root.path().join("The Great British Bake Off");
        let db = Db::connect_memory().await.unwrap();
        let show = seed_show(&db, "The Great British Bake Off", 87012, None).await;
        let replaced = [
            (
                1,
                1,
                "The.Great.British.Bake.Off-S01E01-Cakes.WEBDL-1080p.mkv",
                "The Great British Bake Off - S01E01 - Cakes WEBDL-1080p.mkv",
            ),
            (
                5,
                2,
                "The.Great.British.Bake.Off-S05E02-Biscuits.WEBDL-1080p.mkv",
                "The Great British Bake Off - S05E02 - Biscuits WEBDL-1080p.mkv",
            ),
            (
                6,
                2,
                "The.Great.British.Bake.Off-S06E02-Biscuits.WEBDL-1080p.mkv",
                "The Great British Bake Off - S06E02 - Biscuits WEBDL-1080p.mkv",
            ),
        ];
        let mut episode_ids = Vec::new();
        for (season, episode, old, new) in replaced {
            let dir = show_dir.join(format!("Season {season}"));
            std::fs::create_dir_all(&dir).unwrap();
            // The old file is gone from disk; its rows are still there.
            seed_episode_at(&db, show, season, episode, &dir.join(old), 1080).await;
            std::fs::write(dir.join(new), b"x").unwrap();
            let id: i64 = sqlx::query_scalar(
                "SELECT id FROM episodes WHERE show_id = ? AND season = ? AND episode = ?",
            )
            .bind(show)
            .bind(season)
            .bind(episode)
            .fetch_one(&db.pool)
            .await
            .unwrap();
            episode_ids.push(id);
        }
        sqlx::query(
            "INSERT INTO media_watch_state (sub, media_kind, media_id, watched_at, completed) \
             VALUES ('u', 'episode', ?, 't', 1)",
        )
        .bind(episode_ids[0])
        .execute(&db.pool)
        .await
        .unwrap();

        let roots = vec![LibraryRoot {
            path: root.path().to_path_buf(),
            kind: filename::RootKind::Shows,
        }];
        let report = scan_once_with_probe_bin(&db, &roots, &keyless(), stub.to_str().unwrap())
            .await
            .unwrap();
        assert_eq!(
            (report.files_added, report.files_removed, report.errors),
            (3, 3, 0)
        );
        for ((season, episode, _, new), id) in replaced.iter().zip(&episode_ids) {
            let path: Option<(i64, String)> = sqlx::query_as(
                "SELECT e.id, m.path FROM episodes e JOIN media_files m ON m.id = e.file_id \
                 WHERE e.show_id = ? AND e.season = ? AND e.episode = ?",
            )
            .bind(show)
            .bind(season)
            .bind(episode)
            .fetch_optional(&db.pool)
            .await
            .unwrap();
            let (got_id, path) = path.unwrap_or_else(|| panic!("S{season}E{episode} has no row"));
            assert_eq!(got_id, *id, "the episode row (and its watch state) is kept");
            assert!(path.ends_with(new), "{path}");
        }
        let watched: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM media_watch_state")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(watched, 1);
        let unbound: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM media_files m WHERE NOT EXISTS \
             (SELECT 1 FROM episodes e WHERE e.file_id = m.id)",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(unbound, 0);
    }

    /// Replay [`reconcile_show_matches`] over a copy of a real library. Not
    /// run by default: `SHOW_MATCH_REPLAY_DIR` names a directory holding
    /// `prod.sqlite` (a media.db copy), `tree/tv_shows/` (the show folders,
    /// files may be empty) and `tmdb.json` (canonical request key to TMDB body,
    /// `null` for a 404). Requests the file lacks answer 500 (transient) and
    /// are listed in `misses.txt`; the outcome goes to `result.json`.
    #[tokio::test]
    #[ignore = "needs SHOW_MATCH_REPLAY_DIR"]
    async fn replay_real_library() {
        let dir = std::env::var("SHOW_MATCH_REPLAY_DIR").expect("SHOW_MATCH_REPLAY_DIR");
        let dir = PathBuf::from(dir);
        let db = Db::connect_memory().await.unwrap();
        sqlx::query("ATTACH DATABASE ? AS prod")
            .bind(dir.join("prod.sqlite").to_str().unwrap())
            .execute(&db.pool)
            .await
            .unwrap();
        for table in ["media_files", "shows", "episodes", "collection_items"] {
            let cols = |schema: &'static str| {
                sqlx::query_scalar::<_, String>("SELECT name FROM pragma_table_info(?, ?)")
                    .bind(table)
                    .bind(schema)
                    .fetch_all(&db.pool)
            };
            let main = cols("main").await.unwrap();
            let prod: BTreeSet<String> = cols("prod").await.unwrap().into_iter().collect();
            let common: Vec<String> = main.into_iter().filter(|c| prod.contains(c)).collect();
            let common = common.join(", ");
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "INSERT INTO main.{table} ({common}) SELECT {common} FROM prod.{table}"
            )))
            .execute(&db.pool)
            .await
            .unwrap();
        }
        let tree = format!("{}/", dir.join("tree").join("tv_shows").display());
        sqlx::query(
            "UPDATE media_files SET path = ? || substr(path, length('/media/tv_shows/') + 1) \
             WHERE path LIKE '/media/tv_shows/%'",
        )
        .bind(&tree)
        .execute(&db.pool)
        .await
        .unwrap();
        let before: Vec<(i64, Option<i64>, String)> =
            sqlx::query_as("SELECT id, tmdb_id, title FROM shows ORDER BY id")
                .fetch_all(&db.pool)
                .await
                .unwrap();
        let files_before: Vec<(i64, i64)> = sqlx::query_as("SELECT show_id, file_id FROM episodes")
            .fetch_all(&db.pool)
            .await
            .unwrap();

        let responses: BTreeMap<String, serde_json::Value> = serde_json::from_str(
            &std::fs::read_to_string(dir.join("tmdb.json")).unwrap_or("{}".into()),
        )
        .unwrap();
        let misses: Arc<Mutex<BTreeSet<String>>> = Arc::default();
        let seen = Arc::clone(&misses);
        let stub = StubServer::start(move |raw| {
            let (path, params) = request(raw);
            let mut key = path.clone();
            for (k, v) in &params {
                key.push_str(&format!("&{k}={v}"));
            }
            match responses.get(&key) {
                Some(serde_json::Value::Null) => (404, "{}".into()),
                Some(body) => (200, body.to_string()),
                None if path.contains("/season/") || path.ends_with("/content_ratings") => {
                    (404, "{}".into())
                }
                None => {
                    seen.lock().unwrap().insert(key);
                    (500, "{}".into())
                }
            }
        });
        let tmdb = client(&stub);
        tmdb.begin_scan();
        // The scan's order: the unchanged-file backfill, then the passes.
        let paths: Vec<String> = sqlx::query_scalar(
            "SELECT path FROM media_files WHERE path >= ? AND path < ? ORDER BY path",
        )
        .bind(&tree)
        .bind(format!("{}0", tree.trim_end_matches('/')))
        .fetch_all(&db.pool)
        .await
        .unwrap();
        for path in &paths {
            let p = Path::new(path);
            let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            // The walk skips a sample and the prune drops its row.
            if is_sample_file(name) {
                sqlx::query("DELETE FROM media_files WHERE path = ?")
                    .bind(path)
                    .execute(&db.pool)
                    .await
                    .unwrap();
                continue;
            }
            let parsed = filename::classify(filename::RootKind::Shows, p, name);
            backfill_metadata(&db, path, &parsed, &tmdb).await.unwrap();
        }
        sqlx::query("DELETE FROM shows WHERE id NOT IN (SELECT DISTINCT show_id FROM episodes)")
            .execute(&db.pool)
            .await
            .unwrap();
        let slot_files_before: HashMap<i64, i64> =
            sqlx::query_as::<_, (i64, i64)>("SELECT id, file_id FROM episodes")
                .fetch_all(&db.pool)
                .await
                .unwrap()
                .into_iter()
                .collect();
        let report = reconcile_show_matches(&db, &tmdb).await.unwrap();
        // Rows that kept their slot but now play another file.
        let mut repointed: Vec<serde_json::Value> = Vec::new();
        for (id, season, episode, title, file_id, path) in
            sqlx::query_as::<_, (i64, i64, i64, Option<String>, i64, String)>(
                "SELECT e.id, e.season, e.episode, e.title, e.file_id, m.path FROM episodes e \
                 JOIN media_files m ON m.id = e.file_id ORDER BY m.path",
            )
            .fetch_all(&db.pool)
            .await
            .unwrap()
        {
            if slot_files_before
                .get(&id)
                .is_some_and(|before| *before != file_id)
            {
                repointed.push(serde_json::json!({
                    "slot": [season, episode], "title": title,
                    "path": path.strip_prefix(&tree).unwrap_or(&path),
                }));
            }
        }
        // The next scan's pass: everything already settled.
        let second = reconcile_show_matches(&db, &tmdb).await.unwrap();
        // The episode-order pass, then the next scan's (settled: nothing).
        type Slot = (i64, i64, i64);
        let titles = || async {
            sqlx::query_as::<_, (i64, i64, i64, Option<String>)>(
                "SELECT show_id, season, episode, title FROM episodes \
                 WHERE season >= 1 AND episode >= 1",
            )
            .fetch_all(&db.pool)
            .await
            .unwrap()
            .into_iter()
            .map(|(show, s, e, t)| ((show, s, e), t))
            .collect::<BTreeMap<Slot, Option<String>>>()
        };
        let titles_before = titles().await;
        let group_requests_before = stub.total_hits();
        let groups = reconcile_episode_groups(&db, &tmdb).await.unwrap();
        let placeholders = title_placeholders_by_name(&db).await.unwrap();
        let group_requests = stub.total_hits() - group_requests_before;
        let groups_again = reconcile_episode_groups(&db, &tmdb).await.unwrap();
        let placeholders_again = title_placeholders_by_name(&db).await.unwrap();
        let titles_after = titles().await;
        let grouped: Vec<(i64, String, Option<String>)> = sqlx::query_as(
            "SELECT id, title, tmdb_episode_group FROM shows WHERE tmdb_episode_group IS NOT NULL",
        )
        .fetch_all(&db.pool)
        .await
        .unwrap();
        let regrouped: Vec<serde_json::Value> = grouped
            .iter()
            .map(|(show, title, group)| {
                let rows: Vec<(&Slot, &Option<String>)> =
                    titles_after.iter().filter(|(k, _)| k.0 == *show).collect();
                let was = |k: &Slot| titles_before.get(k).cloned().flatten();
                let untitled_before = rows.iter().filter(|(k, _)| was(k).is_none()).count();
                let untitled_after = rows.iter().filter(|(_, t)| t.is_none()).count();
                let newly_titled = rows
                    .iter()
                    .filter(|(k, t)| was(k).is_none() && t.is_some())
                    .count();
                let retitled = rows
                    .iter()
                    .filter(|(k, t)| was(k).is_some() && t.is_some() && was(k) != **t)
                    .count();
                let cleared = rows
                    .iter()
                    .filter(|(k, t)| was(k).is_some() && t.is_none())
                    .count();
                let samples: Vec<serde_json::Value> = rows
                    .iter()
                    .map(|(k, t)| serde_json::json!([k.1, k.2, was(k), t]))
                    .collect();
                serde_json::json!({
                    "show_id": show, "title": title, "group": group, "rows": rows.len(),
                    "untitled_before": untitled_before, "untitled_after": untitled_after,
                    "newly_titled": newly_titled, "retitled": retitled, "cleared": cleared,
                    "rows_detail": samples,
                })
            })
            .collect();
        // The next scan's backfill: what it still asks TMDB for.
        tmdb.begin_scan();
        let first_scan_requests = stub.total_hits();
        for path in &paths {
            let p = Path::new(path);
            let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if is_sample_file(name) {
                continue;
            }
            let parsed = filename::classify(filename::RootKind::Shows, p, name);
            backfill_metadata(&db, path, &parsed, &tmdb).await.unwrap();
        }
        let second_scan_requests = stub.total_hits() - first_scan_requests;
        let second_scan_hits: Vec<String> = stub.hits()[first_scan_requests..]
            .iter()
            .map(|p| {
                let (path, query) = p.split_once('?').unwrap_or((p, ""));
                let kept: Vec<&str> = query
                    .split('&')
                    .filter(|kv| kv.split('=').next() != Some("api_key"))
                    .collect();
                format!("{path}?{}", kept.join("&"))
            })
            .collect();
        let second_scan_episode_requests = stub.hit_count_containing("/season/");
        let after: BTreeMap<i64, Option<i64>> =
            sqlx::query_as::<_, (i64, Option<i64>)>("SELECT id, tmdb_id FROM shows")
                .fetch_all(&db.pool)
                .await
                .unwrap()
                .into_iter()
                .collect();
        let changes: Vec<serde_json::Value> = before
            .iter()
            .filter(|(id, tmdb_id, _)| after.get(id) != Some(tmdb_id))
            .map(|(id, tmdb_id, title)| {
                serde_json::json!({
                    "show_id": id, "title": title, "before": tmdb_id,
                    "after": after.get(id).copied().flatten(), "deleted": !after.contains_key(id),
                })
            })
            .collect();
        // Where a merged row's files went.
        let mut merged_into: BTreeMap<i64, BTreeSet<i64>> = BTreeMap::new();
        for (show, file_id) in &files_before {
            if after.contains_key(show) {
                continue;
            }
            let owner: Option<i64> =
                sqlx::query_scalar("SELECT show_id FROM episodes WHERE file_id = ?")
                    .bind(file_id)
                    .fetch_optional(&db.pool)
                    .await
                    .unwrap();
            merged_into.entry(*show).or_default().extend(owner);
        }
        // Every file whose owning rows changed, grouped by (before, after).
        let mut owners_before: BTreeMap<i64, BTreeSet<i64>> = BTreeMap::new();
        for (show, file_id) in &files_before {
            owners_before.entry(*file_id).or_default().insert(*show);
        }
        let mut owners_after: BTreeMap<i64, BTreeSet<i64>> = BTreeMap::new();
        for (show, file_id) in
            sqlx::query_as::<_, (i64, i64)>("SELECT show_id, file_id FROM episodes")
                .fetch_all(&db.pool)
                .await
                .unwrap()
        {
            owners_after.entry(file_id).or_default().insert(show);
        }
        let mut moves: BTreeMap<String, (usize, String)> = BTreeMap::new();
        for (file_id, was) in &owners_before {
            let now = owners_after.get(file_id).cloned().unwrap_or_default();
            if &now == was {
                continue;
            }
            let path: String = sqlx::query_scalar("SELECT path FROM media_files WHERE id = ?")
                .bind(file_id)
                .fetch_optional(&db.pool)
                .await
                .unwrap()
                .unwrap_or_else(|| "(sample, pruned)".to_string());
            let entry = moves
                .entry(format!("{was:?} -> {now:?}"))
                .or_insert((0, path));
            entry.0 += 1;
        }
        let mut attached: Vec<String> = Vec::new();
        for (file_id, now) in &owners_after {
            if owners_before.contains_key(file_id) {
                continue;
            }
            let path: String = sqlx::query_scalar("SELECT path FROM media_files WHERE id = ?")
                .bind(file_id)
                .fetch_one(&db.pool)
                .await
                .unwrap();
            let folder = crate::show_match::show_folder(Path::new(&path))
                .map(|f| f.display().to_string())
                .unwrap_or_default();
            let slots: Vec<(i64, i64, i64)> =
                sqlx::query_as("SELECT show_id, season, episode FROM episodes WHERE file_id = ?")
                    .bind(file_id)
                    .fetch_all(&db.pool)
                    .await
                    .unwrap();
            attached.push(format!("{slots:?} {path}"));
            let entry = moves
                .entry(format!("unbound -> {now:?} in {folder}"))
                .or_insert((0, path));
            entry.0 += 1;
        }
        let shared_after = owners_after.values().filter(|o| o.len() > 1).count();
        let unbound_after: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM media_files m WHERE NOT EXISTS \
             (SELECT 1 FROM episodes e WHERE e.file_id = m.id)",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap();
        // Display titles that changed, and why every file is still unbound.
        let titles_after: BTreeMap<i64, String> =
            sqlx::query_as::<_, (i64, String)>("SELECT id, title FROM shows")
                .fetch_all(&db.pool)
                .await
                .unwrap()
                .into_iter()
                .collect();
        let retitled: Vec<serde_json::Value> = before
            .iter()
            .filter_map(|(id, _, title)| {
                let now = titles_after.get(id)?;
                (now != title)
                    .then(|| serde_json::json!({"show_id": id, "before": title, "after": now}))
            })
            .collect();
        let unbound_rows: Vec<(i64, String)> = sqlx::query_as(
            "SELECT m.id, m.path FROM media_files m WHERE NOT EXISTS \
             (SELECT 1 FROM episodes e WHERE e.file_id = m.id) \
             AND NOT EXISTS (SELECT 1 FROM movies v WHERE v.file_id = m.id) \
             AND m.path >= ? AND m.path < ? ORDER BY m.path",
        )
        .bind(&tree)
        .bind(format!("{}0", tree.trim_end_matches('/')))
        .fetch_all(&db.pool)
        .await
        .unwrap();
        let mut unbound: Vec<serde_json::Value> = Vec::new();
        for (_, path) in &unbound_rows {
            let p = Path::new(path);
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let (season, episode) = match filename::classify(filename::RootKind::Shows, p, name) {
                ParsedName::Episode {
                    season, episode, ..
                } => (season, episode),
                _ => (-1, -1),
            };
            let folder = crate::show_match::show_folder(p)
                .and_then(|f| f.to_str().map(str::to_string))
                .unwrap_or_default();
            let holder: Option<(i64, String)> = sqlx::query_as(
                "SELECT e.show_id, m.path FROM episodes e JOIN media_files m ON m.id = e.file_id \
                 WHERE e.season = ? AND e.episode = ? AND e.show_id IN \
                 (SELECT e2.show_id FROM episodes e2 JOIN media_files m2 ON m2.id = e2.file_id \
                  WHERE m2.path >= ? AND m2.path < ?) LIMIT 1",
            )
            .bind(season)
            .bind(episode)
            .bind(format!("{folder}/"))
            .bind(format!("{folder}0"))
            .fetch_optional(&db.pool)
            .await
            .unwrap();
            let reason = match (episode, holder) {
                (0, _) | (-1, _) => "unnumbered".to_string(),
                (_, Some((show, held))) => format!("slot held by show {show}: {held}"),
                (_, None) => "no row holds files in its folder".to_string(),
            };
            unbound.push(serde_json::json!({
                "path": path.strip_prefix(&tree).unwrap_or(path),
                "slot": [season, episode],
                "reason": reason,
            }));
        }
        // Files named by a series-wide number, or by no number the parser
        // reads, and where they sit now.
        let mut absolute: Vec<serde_json::Value> = Vec::new();
        for (show, title, season, episode, path, episode_title) in
            sqlx::query_as::<_, (i64, String, i64, i64, String, Option<String>)>(
                "SELECT s.id, s.title, e.season, e.episode, m.path, e.title FROM episodes e \
             JOIN shows s ON s.id = e.show_id JOIN media_files m ON m.id = e.file_id \
             WHERE e.episode > 0 ORDER BY m.path",
            )
            .fetch_all(&db.pool)
            .await
            .unwrap()
        {
            let name = Path::new(&path)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("");
            let number = filename::absolute_number(name);
            let unparsed = !matches!(
                filename::classify(filename::RootKind::Shows, Path::new(&path), name),
                ParsedName::Episode { episode, .. } if episode > 0
            );
            if number.is_some() || unparsed {
                absolute.push(serde_json::json!({
                    "show_id": show, "title": title, "number": number,
                    "slot": [season, episode], "episode_title": episode_title,
                    "path": path.strip_prefix(&tree).unwrap_or(&path),
                }));
            }
        }
        let misses: Vec<String> = misses.lock().unwrap().iter().cloned().collect();
        std::fs::write(dir.join("misses.txt"), misses.join("\n")).unwrap();
        std::fs::write(
            dir.join("result.json"),
            serde_json::to_string_pretty(&serde_json::json!({
                "checked": report.checked, "rematched": report.rematched,
                "merged": report.merged, "transient": report.transient,
                "folded": report.folded, "file_moves": moves, "shared_after": shared_after,
                "unbound_after": unbound_after, "attached": attached,
                "second_pass": format!("{second:?}"), "strays_moved": report.strays_moved,
                "strays_repointed": report.strays_repointed,
                "orphans_attached": report.orphans_attached,
                "reslotted": report.reslotted, "retitled_count": report.retitled,
                "rekeyed": report.rekeyed, "absolute_placed": report.absolute_placed,
                "title_repointed": report.title_repointed, "repointed": repointed,
                "absolute": absolute,
                "retitled": retitled, "unbound": unbound,
                "changes": changes, "merged_into": merged_into, "after": after,
                "requests": first_scan_requests,
                "second_scan_requests": second_scan_requests,
                "second_scan_hits": second_scan_hits,
                "episode_requests_both_scans": second_scan_episode_requests,
                "episode_requests": stub.hit_count_containing("/season/"),
                "groups": format!("{groups:?}"), "groups_again": format!("{groups_again:?}"),
                "placeholders": placeholders, "placeholders_again": placeholders_again,
                "group_requests": group_requests, "regrouped": regrouped,
            }))
            .unwrap(),
        )
        .unwrap();
    }
}
