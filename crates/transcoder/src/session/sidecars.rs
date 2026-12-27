//! Trick-play thumbnails, alternate-audio renditions, keyframe warming, asset paths, and idle sweeping.

use super::*;

impl SessionManager {
    /// Build the trick-play I-FRAMES-ONLY playlist for `id` (native + re-encode
    /// only), or `None` on the same gate as [`trickplay_master`](Self::trickplay_master).
    /// Pure function of the known duration — the thumbnail segments it lists are
    /// produced asynchronously by the sampling pass and 404 gracefully until
    /// written (see [`crate::trickplay::iframe_playlist`]).
    pub async fn trickplay_iframe(&self, id: &str) -> Option<String> {
        let duration = {
            let guard = self.sessions.lock().await;
            let s = guard.get(id)?;
            if !s.plan.reencodes_video() {
                return None;
            }
            s.duration_secs.filter(|d| *d > 0)? as f64
        };
        crate::trickplay::iframe_playlist(duration)
    }

    /// Kick the detached, one-shot THUMBNAIL sampling pass for a re-encode
    /// session (best-effort; mirrors [`spawn_session_subtitles`](Self::spawn_session_subtitles)).
    /// A SEPARATE short ffmpeg process samples the source into tiny all-keyframe
    /// `thumb_%05d.ts` segments beside the main stream, with no `-re`/main-HLS
    /// coupling, so it never delays the live stream's first segment. A failure
    /// just means the title plays without scrubbing thumbnails — `start` never
    /// blocks on it. Only spawned when `TRANSCODER_TRICKPLAY` is enabled.
    pub(super) fn spawn_trickplay_thumbs(
        &self,
        session_id: &str,
        input: &str,
        dir: &std::path::Path,
    ) {
        let args = crate::trickplay::thumb_args(
            input,
            &dir.to_string_lossy(),
            crate::trickplay::TRICKPLAY_INTERVAL_SECS,
            crate::trickplay::THUMB_WIDTH,
        );
        let mut cmd = match launch::command(Tool::Ffmpeg, &self.ffmpeg_bin, &args) {
            Ok(cmd) => cmd,
            Err(e) => {
                tracing::warn!(error = %e, "ffmpeg pass not started");
                return;
            }
        };
        cmd.current_dir(dir)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        let id = session_id.to_string();
        let task = tokio::spawn(async move {
            let mut child = match spawn_retrying_etxtbsy(&mut cmd).await {
                Ok(child) => child,
                Err(e) => {
                    tracing::warn!(session = %id, error = %e, "failed to spawn trickplay thumbnail pass");
                    return;
                }
            };
            let stderr = child.stderr.take();
            if let Some(stderr) = stderr {
                use tokio::io::{AsyncBufReadExt, BufReader};
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        tracing::warn!(session = %id, "trickplay ffmpeg: {trimmed}");
                    }
                }
            }
            match child.wait().await {
                Ok(status) if status.success() => {
                    tracing::debug!(session = %id, "trickplay thumbnails complete")
                }
                Ok(status) => {
                    tracing::warn!(session = %id, %status, "trickplay thumbnail pass exited non-zero")
                }
                Err(e) => {
                    tracing::warn!(session = %id, error = %e, "trickplay thumbnail pass could not be awaited")
                }
            }
        });
        self.track_sidecar(session_id, task);
    }

    /// Kick a detached, one-shot ffmpeg pass per EXTRA audio track (best-effort;
    /// mirrors [`spawn_trickplay_thumbs`](Self::spawn_trickplay_thumbs)). Each
    /// pass segments its one track into its own `audio_{n}.m3u8` rendition beside
    /// the main stream — no `-re`/main-HLS coupling, so it never delays the live
    /// stream's first segment. A failed pass just drops that language from the
    /// picker; `start` never blocks on it. Only called when `TRANSCODER_ALT_AUDIO`
    /// is enabled and the plan selected extra tracks.
    pub(super) fn spawn_audio_renditions(
        &self,
        session_id: &str,
        input: &str,
        dir: &std::path::Path,
        extra_audio: &[(usize, crate::plan::AudioOp)],
    ) {
        for (audio_index, op) in extra_audio {
            let args = crate::trickplay::audio_rendition_args(
                input,
                &dir.to_string_lossy(),
                *audio_index,
                op,
            );
            self.spawn_one_shot(session_id, dir, args, "audio rendition");
        }
    }

    /// Run one detached, best-effort ffmpeg pass in `dir`: stderr drained into
    /// the log tagged `what`, the child reaped, any failure logged and
    /// otherwise ignored — `start` never waits on it.
    pub(super) fn spawn_one_shot(
        &self,
        session_id: &str,
        dir: &std::path::Path,
        args: Vec<String>,
        what: &'static str,
    ) {
        let mut cmd = match launch::command(Tool::Ffmpeg, &self.ffmpeg_bin, &args) {
            Ok(cmd) => cmd,
            Err(e) => {
                tracing::warn!(error = %e, "ffmpeg pass not started");
                return;
            }
        };
        cmd.current_dir(dir)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        let id = session_id.to_string();
        let task = tokio::spawn(async move {
            let mut child = match spawn_retrying_etxtbsy(&mut cmd).await {
                Ok(child) => child,
                Err(e) => {
                    tracing::warn!(session = %id, error = %e, "failed to spawn {what} pass");
                    return;
                }
            };
            if let Some(stderr) = child.stderr.take() {
                use tokio::io::{AsyncBufReadExt, BufReader};
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        tracing::warn!(session = %id, "{what} ffmpeg: {trimmed}");
                    }
                }
            }
            match child.wait().await {
                Ok(status) if status.success() => tracing::debug!(session = %id, "{what} complete"),
                Ok(status) => tracing::warn!(session = %id, %status, "{what} pass exited non-zero"),
                Err(e) => {
                    tracing::warn!(session = %id, error = %e, "{what} pass could not be awaited")
                }
            }
        });
        self.track_sidecar(session_id, task);
    }

    /// The alternate-audio MASTER for an `alt_audio` (hls.js) session (see
    /// [`crate::trickplay::audio_master`]), or `None` when the session is
    /// unknown or has no web renditions — the grant then hands out the plain
    /// `index.m3u8`, exactly as without the flag.
    pub async fn web_master(&self, id: &str) -> Option<String> {
        let guard = self.sessions.lock().await;
        let s = guard.get(id)?;
        let audio = s.web_audio_renditions();
        if audio.is_empty() {
            return None;
        }
        let bandwidth_bps = s
            .source_avg_kbps
            .map(|kbps| kbps.saturating_mul(1000))
            .unwrap_or(6_000_000);
        Some(crate::codec_string::with_codecs(
            crate::trickplay::audio_master(bandwidth_bps, &audio),
            crate::codec_string::variant_codecs(&s.plan, &s.audio_tracks).as_deref(),
        ))
    }

    /// Make sure the browser JPEG for trick-play thumbnail `name`
    /// (`thumb_%05d.jpg`) exists in the session dir, converting its
    /// single-I-frame `.ts` sibling on first request (see
    /// [`crate::trickplay::thumb_jpeg_args`]). Each thumbnail converts at most
    /// once, so a session's total work is bounded by its thumbnail count. False
    /// for an unknown session, a non-thumbnail name, or a thumbnail the sampler
    /// hasn't written (copy-remux sessions have none).
    pub async fn thumb_jpeg(&self, id: &str, name: &str) -> bool {
        let Some(stem) = name
            .strip_suffix(".jpg")
            .filter(|s| s.starts_with("thumb_"))
        else {
            return false;
        };
        let Some(jpg) = self.asset_path(id, name).await else {
            return false;
        };
        if tokio::fs::try_exists(&jpg).await.unwrap_or(false) {
            return true;
        }
        // Conversions run one at a time: they sit outside the transcode caps,
        // so a burst of misses must queue rather than start an ffmpeg each, and
        // a waiter for the same frame then finds its JPEG already made.
        // ponytail: one global permit; a small pool if scrubbing ever queues visibly.
        static CONVERT: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
        let _permit = CONVERT.acquire().await.expect("semaphore never closed");
        if tokio::fs::try_exists(&jpg).await.unwrap_or(false) {
            return true;
        }
        // Resolved like any asset: beside the JPEG for a live session, in the
        // store entry for a pre-encoded one.
        let Some(ts) = self.asset_path(id, &format!("{stem}.ts")).await else {
            return false;
        };
        if !tokio::fs::try_exists(&ts).await.unwrap_or(false) {
            return false;
        }
        // A unique scratch name so two racing requests never write one file;
        // the rename publishes a complete JPEG or nothing.
        let partial = jpg.with_file_name(format!(
            "{name}.{}.partial",
            START_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let args =
            crate::trickplay::thumb_jpeg_args(&ts.to_string_lossy(), &partial.to_string_lossy());
        let mut cmd = match launch::command(Tool::Ffmpeg, &self.ffmpeg_bin, &args) {
            Ok(cmd) => cmd,
            Err(e) => {
                tracing::warn!(error = %e, "ffmpeg pass not started");
                return false;
            }
        };
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        let converted = match spawn_retrying_etxtbsy(&mut cmd).await {
            Ok(mut child) => matches!(
                tokio::time::timeout(Duration::from_secs(10), child.wait()).await,
                Ok(Ok(status)) if status.success()
            ),
            Err(e) => {
                tracing::warn!(session = %id, error = %e, "failed to spawn thumbnail jpeg conversion");
                false
            }
        };
        if converted && tokio::fs::rename(&partial, &jpg).await.is_ok() {
            return true;
        }
        let _ = tokio::fs::remove_file(&partial).await;
        false
    }

    /// Probe + cache `path`'s keyframes in the background, deduped against any
    /// in-flight probe for the same file. Used on a copy-session manifest miss
    /// and by the boot warmer. Returns immediately; the cache is populated for a
    /// later play.
    pub fn spawn_keyframe_warm(&self, path: String) {
        let cache_root = self.cache_root.clone();
        let ffmpeg_bin = self.ffmpeg_bin.clone();
        let warming = self.warming.clone();
        tokio::spawn(async move {
            // Claim the path; bail if another probe already owns it.
            if !warming.lock().await.insert(path.clone()) {
                return;
            }
            let _ = crate::keyframes::ensure(&cache_root, &ffmpeg_bin, std::path::Path::new(&path))
                .await;
            warming.lock().await.remove(&path);
        });
    }

    /// Proactively populate the keyframe cache for the whole confined library so
    /// even a FIRST play of a copy-remux movie gets a finite VOD scrubber instead
    /// of the "live" badge. Deliberately gentle so it can never brown-out a
    /// co-tenant (Plex): it probes ONE file at a time, ONLY while no session is
    /// active (so it never competes with live playback for the library disk), and
    /// pauses between files. A full first pass over a large library takes hours
    /// but each file is cached once on durable scratch; thereafter copy movies
    /// are VOD from 0:00. Re-scans hourly to catch newly-added titles. Detached;
    /// runs for the process lifetime. No-op when no media roots are confined
    /// (dev/tests).
    pub async fn run_keyframe_warmer(&self) {
        if self.media_roots.is_empty() {
            return;
        }
        loop {
            let mut files = self.collect_video_files().await;
            // Prioritize the directories of recently-played titles so the show
            // you're actively bingeing warms first, ahead of a large library's
            // alphabetical tail. Pure reordering — the gentle one-at-a-time,
            // idle-gated throttling below is unchanged (Plex-safe).
            {
                let hot = self.hot_dirs.lock().await;
                if !hot.is_empty() {
                    files.sort_by_key(|p| {
                        let parent = std::path::Path::new(p)
                            .parent()
                            .map(std::path::Path::to_path_buf);
                        parent
                            .and_then(|pp| hot.iter().position(|h| *h == pp))
                            .unwrap_or(usize::MAX)
                    });
                }
            }
            let total = files.len();
            let mut warmed = 0u32;
            for path in files {
                let p = std::path::Path::new(&path);
                // Cheap skip for files already probed, with or without
                // keyframes (a stat + small read).
                if crate::keyframes::tried(&self.cache_root, p).await {
                    continue;
                }
                // Yield the disk entirely to live playback: wait until idle.
                while !self.is_empty().await {
                    tokio::time::sleep(WARM_IDLE_POLL).await;
                }
                if crate::keyframes::ensure(&self.cache_root, &self.ffmpeg_bin, p)
                    .await
                    .is_some()
                {
                    warmed += 1;
                }
                tokio::time::sleep(WARM_FILE_DELAY).await;
            }
            if warmed > 0 {
                tracing::info!(warmed, total, "keyframe warmer: pass complete");
            }
            tokio::time::sleep(WARM_RESCAN_INTERVAL).await;
        }
    }

    /// Spawn [`run_keyframe_warmer`] as a detached background task. Returns the
    /// handle (tests may abort it).
    pub fn spawn_keyframe_warmer(&self) -> tokio::task::JoinHandle<()> {
        let this = self.clone();
        tokio::spawn(async move { this.run_keyframe_warmer().await })
    }

    /// Recursively list video files under the confined media roots (by extension;
    /// keyframes are codec-agnostic). Best-effort: unreadable dirs are skipped,
    /// and so are hidden ones (`.pokemon_foreign_quarantine`, `.kipper_staging`):
    /// they hold quarantined or half-imported files nobody browses to. Playing
    /// one still warms it lazily.
    pub(super) async fn collect_video_files(&self) -> Vec<String> {
        let mut out = Vec::new();
        let mut stack: Vec<PathBuf> = self.media_roots.clone();
        while let Some(dir) = stack.pop() {
            let mut rd = match tokio::fs::read_dir(&dir).await {
                Ok(rd) => rd,
                Err(_) => continue,
            };
            while let Ok(Some(entry)) = rd.next_entry().await {
                let Ok(ft) = entry.file_type().await else {
                    continue;
                };
                let path = entry.path();
                if ft.is_dir() {
                    if !entry.file_name().to_string_lossy().starts_with('.') {
                        stack.push(path);
                    }
                } else if ft.is_file()
                    && path
                        .extension()
                        .and_then(|e| e.to_str())
                        .map(|e| WARM_EXTS.contains(&e.to_ascii_lowercase().as_str()))
                        .unwrap_or(false)
                {
                    out.push(path.to_string_lossy().into_owned());
                }
            }
        }
        out
    }

    /// True when a segment file for `id` exists on disk right now. Used by the
    /// native wait-for-segment path to poll for the encoder frontier without
    /// holding the sessions lock across the wait.
    pub async fn segment_exists(&self, id: &str, name: &str) -> bool {
        match self.asset_path(id, name).await {
            // An empty file is one whose bytes have not been (or never will
            // be, on a full disk) written.
            Some(path) => tokio::fs::metadata(&path).await.is_ok_and(|m| m.len() > 0),
            None => false,
        }
    }

    /// Resolve a named asset (an HLS segment or the playlist) inside a session's
    /// dir, defending against path traversal. The HLS manifest references
    /// segments by bare filename (`seg_%05d.ts`), so the player requests them
    /// relative to the manifest URL; this maps that name back to a file on disk.
    ///
    /// Returns `None` for an unknown session OR for any `name` that is not a
    /// single, safe path component (no `/`, `\`, `.` / `..`, or NUL) — so a
    /// crafted segment name can never escape the session dir to read library
    /// bytes the caller was not granted.
    pub async fn asset_path(&self, id: &str, name: &str) -> Option<PathBuf> {
        if !is_safe_segment_name(name) {
            return None;
        }
        let dir = self
            .sessions
            .lock()
            .await
            .get(id)
            .map(|s| s.asset_dir(name))?;
        Some(dir.join(name))
    }

    /// Number of live sessions.
    pub async fn len(&self) -> usize {
        self.sessions.lock().await.len()
    }

    /// True when no sessions are live.
    pub async fn is_empty(&self) -> bool {
        self.len().await == 0
    }

    /// Run one idle sweep: reap any session whose last heartbeat is older than
    /// [`IDLE_TIMEOUT`]. Returns the ids reaped (for tests/telemetry).
    pub async fn sweep_idle(&self) -> Vec<SessionId> {
        let now = now_secs();
        let stale: Vec<SessionId> = {
            let guard = self.sessions.lock().await;
            guard
                .iter()
                .filter(|(_, s)| now.saturating_sub(s.last_seen) > IDLE_TIMEOUT.as_secs())
                .map(|(id, _)| id.clone())
                .collect()
        };
        for id in &stale {
            tracing::info!(session = %id, "reaping idle transcode session");
            self.stop(id).await;
        }
        // Prune coalesce gates no `start` is currently holding (strong_count==1
        // means only the map's own Arc remains). Bounds the gate map — which
        // otherwise accrues one entry per distinct title/owner over the process
        // lifetime — without ever dropping a gate an in-flight start depends on.
        self.start_gates
            .lock()
            .await
            .retain(|_, g| Arc::strong_count(g) > 1);
        stale
    }

    /// Spawn the periodic idle-sweep task (5s cadence). Detached; returns the
    /// handle for tests.
    pub fn spawn_sweeper(&self) -> tokio::task::JoinHandle<()> {
        let this = self.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(SWEEP_INTERVAL);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            ticker.tick().await; // consume the immediate first tick
            loop {
                ticker.tick().await;
                this.sweep_idle().await;
            }
        })
    }
}
