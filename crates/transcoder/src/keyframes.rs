//! Per-source-file keyframe cache.
//!
//! A COPY-remux session cuts HLS segments at the SOURCE's own (irregular)
//! keyframes, so its finite VOD playlist (`vod_manifest::synthesize_copy`) can
//! only be built from the keyframe PTS list — and extracting that list is a
//! full-file demux (`ffprobe -show_entries packet`), ~17s for a 77-min HEVC rip
//! and longer for a feature. That is far too slow to run while AVPlayer is
//! waiting on the manifest, so the list is computed ONCE per file and cached on
//! the durable scratch disk, keyed by (path, mtime, size) for invalidation.
//!
//! With a warm cache a movie gets a real scrubber from 0:00 on every play — the
//! same finite-VOD experience a re-encoded title already has. See
//! [`crate::session::SessionManager::vod_manifest`] (lazy populate on miss) and
//! the boot-spawned warmer in `main.rs` (proactive fill so even a first play is
//! never "live").
//!
//! A file the probe can read but gets no usable keyframes from is cached too, as
//! an empty list: an AVI's keyframe packets carry no timestamp (`N/A`), and a
//! broken file fails the same way every time. Without that record the hourly
//! warmer re-read all ~675 library AVIs end to end on every pass (2026-10-26).

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use media_core::launch::{self, Tool};
use tokio::process::Command;

/// Scratch subdirectory holding cached keyframe lists. The boot sweep clears
/// stale SESSION dirs but explicitly skips this one (the cache is durable).
pub(crate) const KFCACHE_DIRNAME: &str = "kfcache";

/// Hard ceiling on a single keyframe probe. A 4K feature's full demux can run a
/// couple of minutes; past this something is wrong (stalled mount) and we bail
/// to the on-disk EVENT fallback rather than hang a warmer slot forever.
const PROBE_TIMEOUT: Duration = Duration::from_secs(300);

/// Ceiling on reading a container's start time from its header.
const START_TIME_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(serde::Serialize, serde::Deserialize)]
struct CacheEntry {
    /// Absolute source path — verified on read so a hash collision can never
    /// serve one file's keyframes for another.
    path: String,
    mtime_secs: u64,
    mtime_nanos: u32,
    size: u64,
    /// Source video keyframe presentation times (seconds), ascending, as the
    /// container stamps them. Empty when the probe got nothing usable from this
    /// file: tried, not worth retrying.
    keyframes: Vec<f64>,
    /// The container's start time (seconds): what its timestamps read at the
    /// position a player, the title's duration and ffmpeg's `-ss` all call 0.
    /// A transport stream rarely starts at 0 (1.4 s from ffmpeg's muxer, hours
    /// from a broadcast), so resume offsets only line up with `keyframes` once
    /// this is taken off (see [`on_title_timeline`]). `None` in an entry
    /// written before this was recorded; [`ensure`] fills it in.
    #[serde(default)]
    start_time: Option<f64>,
}

impl CacheEntry {
    /// An entry with keyframes but no recorded start time: usable as it is,
    /// and completed by the next [`ensure`] without another full-file demux.
    fn lacks_start_time(&self) -> bool {
        self.start_time.is_none() && !self.keyframes.is_empty()
    }

    /// The keyframes on the title's own timeline (see [`on_title_timeline`]).
    fn into_title_keyframes(self) -> Vec<f64> {
        on_title_timeline(self.keyframes, self.start_time)
    }
}

/// Move container keyframe times onto the title's timeline, where the file
/// starts at 0: the timeline of a resume offset, the duration, the synthesized
/// manifest and ffmpeg's `-ss`. Without this a file whose first PTS is 86400 s
/// has no keyframe at or before any resume offset, so a resume was planned as a
/// start from 0. An unknown start time leaves the times as they are.
fn on_title_timeline(mut keyframes: Vec<f64>, start_time: Option<f64>) -> Vec<f64> {
    if let Some(start) = start_time.filter(|s| s.is_finite() && *s != 0.0) {
        for k in &mut keyframes {
            // ffprobe prints microseconds; the subtraction must not leave a
            // keyframe a rounding error short of the cut it falls on.
            *k = ((*k - start) * 1e6).round() / 1e6;
        }
    }
    keyframes
}

/// `(mtime_secs, mtime_nanos, size)` identity used to invalidate the cache when
/// the underlying file changes (re-grab, re-mux). `None` if the file is gone.
/// Shared with [`crate::subcache`], which invalidates the same way.
pub(crate) async fn file_identity(path: &Path) -> Option<(u64, u32, u64)> {
    let md = tokio::fs::metadata(path).await.ok()?;
    let modified = md.modified().ok()?;
    let dur = modified.duration_since(UNIX_EPOCH).ok()?;
    Some((dur.as_secs(), dur.subsec_nanos(), md.len()))
}

/// Deterministic cache filename for a path. `DefaultHasher` (fixed-key SipHash)
/// is stable within a binary; a hash change across builds only forces a one-time
/// re-warm, and collisions are caught by the stored `path` check on read.
fn cache_file(cache_root: &Path, path: &Path) -> PathBuf {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    path.hash(&mut h);
    cache_root.join(format!("{:016x}.json", h.finish()))
}

/// The cached entry for `path` if present AND still valid for the file's
/// current (mtime, size), including an empty one. `None` on any
/// miss/mismatch/IO error.
async fn cached(cache_root: &Path, path: &Path) -> Option<CacheEntry> {
    let (mtime_secs, mtime_nanos, size) = file_identity(path).await?;
    let bytes = tokio::fs::read(cache_file(cache_root, path)).await.ok()?;
    let entry: CacheEntry = serde_json::from_slice(&bytes).ok()?;
    let fresh = entry.path == path.to_string_lossy()
        && entry.mtime_secs == mtime_secs
        && entry.mtime_nanos == mtime_nanos
        && entry.size == size;
    fresh.then_some(entry)
}

/// Return the cached keyframe list for `path`, on the title's timeline (the
/// file starts at 0), if present, still valid, and non-empty. `None` on any
/// miss/mismatch/IO error or a file that had none.
pub(crate) async fn load(cache_root: &Path, path: &Path) -> Option<Vec<f64>> {
    cached(cache_root, path)
        .await
        .map(CacheEntry::into_title_keyframes)
        .filter(|kf| !kf.is_empty())
}

/// True when this version of `path` was already probed, whether or not it gave
/// keyframes, so the warmer never reads it end to end again. An entry that
/// still lacks its start time is not done: [`ensure`] completes it cheaply.
pub(crate) async fn tried(cache_root: &Path, path: &Path) -> bool {
    cached(cache_root, path)
        .await
        .is_some_and(|e| !e.lacks_start_time())
}

/// Probe `path`'s keyframes and cache them, returning the list. Skips the probe
/// when a valid entry already exists (returning its list, or `None` for a file
/// that had none), so the warmer and the lazy path are both idempotent and
/// cheap on a warm cache. A probe that timed out or never started is not
/// cached: that says nothing about the file.
pub(crate) async fn ensure(cache_root: &Path, ffmpeg_bin: &str, path: &Path) -> Option<Vec<f64>> {
    if let Some(mut entry) = cached(cache_root, path).await {
        if entry.lacks_start_time() {
            // Written before the start time was recorded: read it from the
            // header (no demux) and keep the keyframes. A probe that did not
            // run leaves the entry for the next call.
            if let Some(start) = probe_start_time(ffmpeg_bin, path).await {
                entry.start_time = Some(start);
                if let Ok(json) = serde_json::to_vec(&entry) {
                    write_atomic(cache_root, &cache_file(cache_root, path), &json).await;
                }
            }
        }
        let keyframes = entry.into_title_keyframes();
        return (!keyframes.is_empty()).then_some(keyframes);
    }
    let (mtime_secs, mtime_nanos, size) = file_identity(path).await?;
    let (keyframes, start_time) = probe(ffmpeg_bin, path).await?;
    let entry = CacheEntry {
        path: path.to_string_lossy().into_owned(),
        mtime_secs,
        mtime_nanos,
        size,
        keyframes,
        start_time: Some(start_time),
    };
    if let Ok(json) = serde_json::to_vec(&entry) {
        write_atomic(cache_root, &cache_file(cache_root, path), &json).await;
    }
    let keyframes = entry.into_title_keyframes();
    (!keyframes.is_empty()).then_some(keyframes)
}

/// Write `bytes` to `dest` atomically (temp + rename) so a crash mid-write never
/// leaves a half-written cache file a later `load` would deserialize-fail on.
pub(crate) async fn write_atomic(cache_root: &Path, dest: &Path, bytes: &[u8]) {
    if tokio::fs::create_dir_all(cache_root).await.is_err() {
        return;
    }
    let tmp = dest.with_extension("json.tmp");
    if tokio::fs::write(&tmp, bytes).await.is_ok() {
        let _ = tokio::fs::rename(&tmp, dest).await;
    }
}

/// Whether a stream copy of `path` can be started exactly on one of its cached
/// keyframes (`-ss` just short of it with `-copypriorss 0`, see
/// `args::COPY_SEEK_BACKOFF_SECS`): only when none of them is stamped before
/// zero.
///
/// A transport stream whose 33-bit PTS wraps soon after it starts is read with
/// the part before the wrap below zero. For such a file ffmpeg 6.1 gets its
/// timestamp offset wrong when the streams it maps start later than the
/// container does (a second audio track played, the first one starting
/// earliest): every packet after the seek then sits before the seek point,
/// and `-copypriorss 0` copies none of them: no video, no audio, no error.
/// The whole-second seek copies from the keyframe it lands on whatever the
/// offset, so such a file keeps it. A wrap later in the file is read as one
/// rising timeline and is not affected.
///
/// ffmpeg 5.1.9, which production runs, does not have the fault: there the
/// exact seek copies from the intended keyframe on the same file. The guard
/// is kept for both, since the whole-second seek is what such a file gets on
/// main and costs it nothing it had.
///
/// Nor for an entry without a recorded start time: its times are the
/// container's own, ffmpeg adds the start to `-ss` once more, and the seek
/// would land past the keyframe and copy from the next one.
pub(crate) async fn exact_seek_trusted(cache_root: &Path, path: &Path) -> bool {
    cached(cache_root, path)
        .await
        .is_some_and(|e| !e.lacks_start_time() && e.keyframes.first().is_some_and(|k| *k >= 0.0))
}

/// Run a probe to completion within `limit`; `None` on timeout or spawn
/// failure. `kill_on_drop` makes a timeout kill the child: dropping the
/// `output()` future alone leaves ffprobe running (and holding its file).
pub(crate) async fn output_within(
    cmd: &mut Command,
    limit: Duration,
) -> Option<std::process::Output> {
    cmd.kill_on_drop(true);
    tokio::time::timeout(limit, cmd.output()).await.ok()?.ok()
}

/// ffprobe's arguments for one CSV line per video packet of `path`, then the
/// format's start time.
pub(crate) fn packet_args(path: &Path) -> Vec<OsString> {
    let mut args: Vec<OsString> = ["-v", "error", "-select_streams", "v:0"]
        .into_iter()
        .chain(["-show_entries", "packet=pts_time,flags:format=start_time"])
        .chain(["-of", "csv=p=0"])
        .chain(media_core::local_input::LOCAL_INPUT)
        .chain(["-i"])
        .map(OsString::from)
        .collect();
    args.push(launch::file_operand(path));
    args
}

/// Extract video keyframe PTS (seconds, ascending) and the container's start
/// time via a full-file packet demux.
/// `ffprobe ... -show_entries packet=pts_time,flags:format=start_time` emits
/// one CSV line per video packet (`<pts>,<flags>`); a keyframe's flags begin
/// with `K`. The format's start time follows on a line of its own. Bounded by
/// [`PROBE_TIMEOUT`]. A file ffprobe rejects, or one with no timed keyframes,
/// gives an empty list; a timeout or spawn failure gives `None`, so it is tried
/// again later. Either way the caller falls back to EVENT.
async fn probe(ffmpeg_bin: &str, path: &Path) -> Option<(Vec<f64>, f64)> {
    let mut cmd =
        launch::command(Tool::Ffprobe, ffprobe_bin(ffmpeg_bin), &packet_args(path)).ok()?;
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::null());

    // A timeout drops the output() future; kill_on_drop then kills ffprobe.
    cmd.kill_on_drop(true);
    let output = match tokio::time::timeout(PROBE_TIMEOUT, cmd.output()).await {
        Ok(Ok(o)) if o.status.success() => o,
        Ok(Ok(o)) => {
            tracing::warn!(
                path = %path.display(),
                code = ?o.status.code(),
                "keyframe probe exited non-zero"
            );
            return Some((Vec::new(), 0.0));
        }
        Ok(Err(e)) => {
            tracing::warn!(path = %path.display(), error = %e, "keyframe probe spawn failed");
            return None;
        }
        Err(_) => {
            tracing::warn!(path = %path.display(), "keyframe probe timed out");
            return None;
        }
    };

    let csv = String::from_utf8_lossy(&output.stdout);
    let mut kf = parse_keyframes(&csv);
    // Packets arrive in DECODE order; presentation times reorder around
    // B-frames, so sort to get a clean ascending timeline.
    kf.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    kf.dedup();
    Some((kf, parse_start_time(&csv)))
}

/// ffprobe's arguments for the format's start time alone.
pub(crate) fn start_time_args(path: &Path) -> Vec<OsString> {
    let mut args: Vec<OsString> = ["-v", "error", "-show_entries", "format=start_time"]
        .into_iter()
        .chain(["-of", "csv=p=0"])
        .chain(media_core::local_input::LOCAL_INPUT)
        .chain(["-i"])
        .map(OsString::from)
        .collect();
    args.push(launch::file_operand(path));
    args
}

/// The container start time alone, from the header: for a cache entry that
/// predates it. `None` when ffprobe did not run to a clean exit, so it is
/// asked again later; a file that states none starts at 0.
async fn probe_start_time(ffmpeg_bin: &str, path: &Path) -> Option<f64> {
    let args = start_time_args(path);
    let mut cmd = launch::command(Tool::Ffprobe, ffprobe_bin(ffmpeg_bin), &args).ok()?;
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::null());
    let output = output_within(&mut cmd, START_TIME_PROBE_TIMEOUT).await?;
    output
        .status
        .success()
        .then(|| parse_start_time(&String::from_utf8_lossy(&output.stdout)))
}

/// The format's `start_time` in the probe's CSV: the one line that is a bare
/// number (packet lines are `<pts>,<flags>`). 0 when absent or `N/A`.
fn parse_start_time(csv: &str) -> f64 {
    csv.lines()
        .rev()
        .filter(|line| !line.contains(','))
        .find_map(|line| line.trim().parse::<f64>().ok())
        .filter(|s| s.is_finite())
        .unwrap_or(0.0)
}

/// Parse `pts_time,flags` CSV lines, keeping the pts of keyframe packets
/// (`flags` starting with `K`). Lines with a non-numeric / `N/A` pts are skipped.
pub(crate) fn parse_keyframes(csv: &str) -> Vec<f64> {
    csv.lines()
        .filter_map(|line| {
            let (pts, flags) = line.split_once(',')?;
            flags.trim_start().starts_with('K').then_some(())?;
            pts.trim().parse::<f64>().ok()
        })
        .filter(|p| p.is_finite())
        .collect()
}

/// Derive `ffprobe` from the configured `ffmpeg` path (same install prefix),
/// mirroring `routes::ffprobe_bin`.
fn ffprobe_bin(ffmpeg_bin: &str) -> String {
    match ffmpeg_bin.strip_suffix("ffmpeg") {
        Some(prefix) => format!("{prefix}ffprobe"),
        None => "ffprobe".to_string(),
    }
}

/// Test-only: seed a valid cache entry for `path`'s current identity, so a
/// `load` hit can be exercised without running a real `ffprobe`.
#[cfg(test)]
pub(crate) async fn seed_for_test(cache_root: &Path, path: &Path, keyframes: Vec<f64>) {
    seed_with_start_for_test(cache_root, path, keyframes, 0.0).await;
}

/// Test-only: [`seed_for_test`] for a file whose timestamps start at
/// `start_time`; `keyframes` are container times, as the probe reads them.
#[cfg(test)]
pub(crate) async fn seed_with_start_for_test(
    cache_root: &Path,
    path: &Path,
    keyframes: Vec<f64>,
    start_time: f64,
) {
    let (mtime_secs, mtime_nanos, size) = file_identity(path).await.expect("seed: file must exist");
    let entry = CacheEntry {
        path: path.to_string_lossy().into_owned(),
        mtime_secs,
        mtime_nanos,
        size,
        keyframes,
        start_time: Some(start_time),
    };
    let json = serde_json::to_vec(&entry).unwrap();
    write_atomic(cache_root, &cache_file(cache_root, path), &json).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    // 2026-10-16 review item 17: timeout(cmd.output()) dropped the future on
    // timeout but left the ffprobe running (no kill_on_drop).
    #[tokio::test]
    async fn a_timed_out_probe_is_killed() {
        use std::io::Write;

        // The child's stdin is the read end of a pipe, so a write to the other
        // end fails with EPIPE exactly when the child is gone. (The test used
        // to have `sh` write its pid to a file and read it back after the
        // timeout; on a loaded machine the kill landed before `sh` had run.)
        let (stdin, mut probe_alive) = std::io::pipe().unwrap();
        let mut cmd = Command::new("sleep");
        cmd.arg("30").stdin(stdin);
        assert!(
            output_within(&mut cmd, Duration::from_millis(300))
                .await
                .is_none()
        );
        drop(cmd); // our own copy of the read end
        for _ in 0..200 {
            if probe_alive
                .write(b"x")
                .is_err_and(|e| e.kind() == std::io::ErrorKind::BrokenPipe)
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("timed-out probe is still running");
    }

    #[test]
    fn parses_only_keyframe_packets_in_decode_order() {
        // Mirrors real `ffprobe -show_entries packet=pts_time,flags -of csv=p=0`
        // output: keyframes flagged `K_`, others `__`, pts in decode order.
        let csv = "0.000000,K_\n0.209000,__\n0.125000,__\n11.511000,K_\nN/A,K_\n13.347000,K__\n";
        let kf = parse_keyframes(csv);
        assert_eq!(kf, vec![0.0, 11.511, 13.347]);
    }

    #[test]
    fn ffprobe_derived_from_ffmpeg_prefix() {
        assert_eq!(ffprobe_bin("/usr/bin/ffmpeg"), "/usr/bin/ffprobe");
        assert_eq!(ffprobe_bin("ffmpeg"), "ffprobe");
    }

    /// A stand-in `ffmpeg` whose sibling `ffprobe` counts its runs in `runs` and
    /// then executes `body`.
    fn fake_ffmpeg(dir: &Path, body: &str) -> (String, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let runs = dir.join("runs");
        let probe = dir.join("ffprobe");
        std::fs::write(
            &probe,
            format!("#!/bin/sh\necho run >> {}\n{body}\n", runs.display()),
        )
        .unwrap();
        std::fs::set_permissions(&probe, std::fs::Permissions::from_mode(0o755)).unwrap();
        (dir.join("ffmpeg").to_string_lossy().into_owned(), runs)
    }

    fn runs(file: &Path) -> usize {
        std::fs::read_to_string(file).map_or(0, |s| s.lines().count())
    }

    // 2026-10-26: AVI keyframes come back as `N/A,K_`, so the list was empty,
    // nothing was cached, and the hourly warmer re-read every AVI end to end.
    #[tokio::test]
    async fn a_file_without_timed_keyframes_is_probed_once() {
        let tmp = tempfile::tempdir().unwrap();
        let (ffmpeg, count) = fake_ffmpeg(tmp.path(), "echo 'N/A,K_'; echo 'N/A,__'");
        let video = tmp.path().join("show.avi");
        std::fs::write(&video, b"avi").unwrap();
        let cache = tmp.path().join(KFCACHE_DIRNAME);

        assert!(!tried(&cache, &video).await);
        assert!(ensure(&cache, &ffmpeg, &video).await.is_none());
        assert!(ensure(&cache, &ffmpeg, &video).await.is_none());
        assert_eq!(runs(&count), 1, "the second ensure re-read the file");
        assert!(tried(&cache, &video).await);
        assert!(
            load(&cache, &video).await.is_none(),
            "an empty list is no scrubber"
        );
    }

    #[tokio::test]
    async fn a_file_ffprobe_rejects_is_probed_once() {
        let tmp = tempfile::tempdir().unwrap();
        let (ffmpeg, count) = fake_ffmpeg(tmp.path(), "exit 1");
        let video = tmp.path().join("broken.mkv");
        std::fs::write(&video, b"mkv").unwrap();
        let cache = tmp.path().join(KFCACHE_DIRNAME);

        ensure(&cache, &ffmpeg, &video).await;
        ensure(&cache, &ffmpeg, &video).await;
        assert_eq!(runs(&count), 1);
    }

    #[tokio::test]
    async fn a_changed_file_is_probed_again() {
        let tmp = tempfile::tempdir().unwrap();
        let (ffmpeg, count) = fake_ffmpeg(tmp.path(), "exit 1");
        let video = tmp.path().join("regrab.mkv");
        std::fs::write(&video, b"old").unwrap();
        let cache = tmp.path().join(KFCACHE_DIRNAME);

        ensure(&cache, &ffmpeg, &video).await;
        std::fs::write(&video, b"replaced with a new grab").unwrap();
        assert!(!tried(&cache, &video).await);
        ensure(&cache, &ffmpeg, &video).await;
        assert_eq!(runs(&count), 2);
    }

    #[tokio::test]
    async fn a_probe_that_never_ran_is_not_remembered() {
        let tmp = tempfile::tempdir().unwrap();
        let video = tmp.path().join("movie.mkv");
        std::fs::write(&video, b"mkv").unwrap();
        let cache = tmp.path().join(KFCACHE_DIRNAME);
        let missing = tmp.path().join("no-such-dir").join("ffmpeg");

        assert!(
            ensure(&cache, &missing.to_string_lossy(), &video)
                .await
                .is_none()
        );
        assert!(!tried(&cache, &video).await);
    }

    fn millis(times: &[f64]) -> Vec<i64> {
        times.iter().map(|t| (t * 1000.0).round() as i64).collect()
    }

    #[test]
    fn start_time_is_the_bare_number_line() {
        // A TS packet line can end in a comma; the format line never has one.
        assert_eq!(
            parse_start_time("86400.000000,K__,\n86400.125000,___,\n86399.978667\n"),
            86399.978667
        );
        assert_eq!(parse_start_time("0.000000,K_\n-0.021000\n"), -0.021);
        assert_eq!(parse_start_time("0.000000,K_\nN/A\n"), 0.0);
        assert_eq!(parse_start_time("0.000000,K_\n"), 0.0);
        assert_eq!(parse_start_time(""), 0.0);
        // The format line is not mistaken for a packet.
        assert_eq!(parse_keyframes("2.000000,K_\n86399.978667\n"), [2.0]);
    }

    // Rig finding 4 (seek-large-start-ts-at-5): an MPEG-TS whose first PTS is
    // 86400 s cached keyframes at 86400, 86402, ... A resume at 5 s found none
    // at or before it and was spawned with no `-ss`: playback from 0.
    #[tokio::test]
    async fn cached_keyframes_are_on_the_title_timeline() {
        let tmp = tempfile::tempdir().unwrap();
        let (ffmpeg, _) = fake_ffmpeg(
            tmp.path(),
            "echo '86400.000000,K__,'; echo '86400.125000,___,'; echo '86402.000000,K__,'; \
             echo '86404.000000,K__,'; echo '86399.978667'",
        );
        let video = tmp.path().join("broadcast.ts");
        std::fs::write(&video, b"ts").unwrap();
        let cache = tmp.path().join(KFCACHE_DIRNAME);

        let probed = ensure(&cache, &ffmpeg, &video).await.unwrap();
        assert_eq!(millis(&probed), [21, 2021, 4021]);
        let loaded = load(&cache, &video).await.unwrap();
        assert_eq!(millis(&loaded), [21, 2021, 4021]);
        // The same list the warm path hands the resume: 5 s is in segment 2,
        // which starts on the keyframe 4.021 s into the title.
        let (index, base) = crate::vod_manifest::copy_resume_base(&loaded, 12.0, 5);
        assert_eq!((index, (base * 1000.0).round() as i64), (2, 4021));
    }

    // Entries written before the start time was recorded (every title already
    // on disk) must not need a second full-file demux to get one.
    #[tokio::test]
    async fn an_entry_without_a_start_time_is_completed_from_the_header() {
        let tmp = tempfile::tempdir().unwrap();
        // Only the header question is answered: a packet demux would print
        // packet lines and the list would change.
        let (ffmpeg, count) = fake_ffmpeg(tmp.path(), "echo '1.400000'");
        let video = tmp.path().join("old.ts");
        std::fs::write(&video, b"ts").unwrap();
        let cache = tmp.path().join(KFCACHE_DIRNAME);
        seed_for_test(&cache, &video, vec![1.5, 3.5, 5.5]).await;
        let file = cache_file(&cache, &video);
        let mut json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        json.as_object_mut().unwrap().remove("start_time");
        std::fs::write(&file, serde_json::to_vec(&json).unwrap()).unwrap();

        // Until it is completed the entry reads as it always did, and a resume
        // keeps the whole-second seek.
        assert!(!exact_seek_trusted(&cache, &video).await);
        assert_eq!(load(&cache, &video).await.unwrap(), [1.5, 3.5, 5.5]);
        assert!(!tried(&cache, &video).await, "the warmer must visit it");

        let completed = ensure(&cache, &ffmpeg, &video).await.unwrap();
        assert_eq!(millis(&completed), [100, 2100, 4100]);
        assert_eq!(
            millis(&load(&cache, &video).await.unwrap()),
            [100, 2100, 4100]
        );
        assert!(tried(&cache, &video).await);
        assert!(exact_seek_trusted(&cache, &video).await);
        ensure(&cache, &ffmpeg, &video).await;
        assert_eq!(runs(&count), 1, "the start time is asked for once");
    }

    #[tokio::test]
    async fn an_exact_seek_is_trusted_only_without_keyframes_before_zero() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join(KFCACHE_DIRNAME);
        let video = tmp.path().join("a.ts");
        std::fs::write(&video, b"ts").unwrap();
        assert!(!exact_seek_trusted(&cache, &video).await, "no entry");
        seed_for_test(&cache, &video, vec![0.0, 2.0, 4.0]).await;
        assert!(exact_seek_trusted(&cache, &video).await);
        // A PTS wrap 4.7 s into the file.
        seed_for_test(
            &cache,
            &video,
            vec![-4.717689, -2.717689, -0.717689, 1.282311],
        )
        .await;
        assert!(!exact_seek_trusted(&cache, &video).await);
    }

    #[tokio::test]
    async fn load_miss_when_no_cache_file() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("nope.mkv");
        assert!(load(tmp.path(), &missing).await.is_none());
    }
}
