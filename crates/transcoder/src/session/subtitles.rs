//! Session subtitle playlists, cached track publication, direct-play extraction, and picture subtitle OCR.

use super::*;

impl SessionManager {
    /// Build the subtitle MEDIA playlist (`subs.m3u8`) for `id`, or `None` when
    /// the session is unknown, has no sidecar subtitle, or no known duration.
    pub async fn subs_playlist(&self, id: &str) -> Option<String> {
        let duration = {
            let guard = self.sessions.lock().await;
            let s = guard.get(id)?;
            s.subtitle.as_ref()?;
            s.duration_secs.filter(|d| *d > 0)? as f64
        };
        crate::subs_manifest::subs_playlist(duration)
    }

    /// The subtitle tracks `id` can serve right now, in the order they became
    /// available, and whether an extraction is still adding to them. `None`
    /// for an unknown session.
    pub async fn subtitles(&self, id: &str) -> Option<(Vec<Offer>, bool)> {
        let (subs, dir, input) = {
            let sessions = self.sessions.lock().await;
            let s = sessions.get(id)?;
            (s.subs.clone(), s.dir.clone(), s.input_path.clone())
        };
        // Read `pending` first: a track published in between is then still
        // reported, never a finished list that misses it.
        let pending = subs.pending() || self.image_subtitles_running(&input);
        // Tracks that reached the cache since the session began (read from
        // images, or by a preparation) join it here.
        if let Some(manifest) = self.cached_subtitles(&input).await {
            let ready: Vec<String> = subs.ready().into_iter().map(|o| o.key).collect();
            for track in manifest.offered() {
                if !ready.contains(&track.key)
                    && crate::subs::offer::is_valid_key(&track.key)
                    && publish_file(&dir, &track_file_name(&track.key), track.vtt.as_bytes()).await
                {
                    subs.add(Offer::of(track));
                }
            }
        }
        Some((subs.ready(), pending))
    }

    /// Whether `path`'s image subtitles are being read, or wait their turn.
    pub fn image_subtitles_running(&self, path: &str) -> bool {
        self.image_reads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(path)
    }

    /// Replace how picture subtitles are read during playback.
    pub fn with_play_ocr(mut self, play_ocr: Option<PlayOcr>) -> Self {
        self.play_ocr = play_ocr.map(PlayOcrPolicy::full);
        self
    }

    #[cfg(test)]
    pub(super) fn with_play_ocr_policy(mut self, policy: Option<PlayOcrPolicy>) -> Self {
        self.play_ocr = policy;
        self
    }

    pub(super) fn note_image_retry(&self, path: &str) {
        let mut retry = self.image_retry.lock().unwrap_or_else(|e| e.into_inner());
        retry.retain(|_, at| at.elapsed() < IMAGE_OCR_RETRY);
        if !retry.contains_key(path)
            && retry.len() >= MAX_IMAGE_RETRY_ENTRIES
            && let Some(oldest) = retry
                .iter()
                .min_by_key(|(_, at)| **at)
                .map(|(k, _)| k.clone())
        {
            retry.remove(&oldest);
        }
        retry.insert(path.to_string(), std::time::Instant::now());
    }

    /// Quick-mode file gate: regular non-symlink file within `max_bytes`, and
    /// canonical path within a canonical configured media root, bounded in time
    /// so slow shares fail closed without stalling first-play grants.
    async fn is_safe_quick_file(&self, path: &std::path::Path, max_bytes: u64) -> bool {
        let roots = &self.media_roots;
        let check = async {
            let Ok(meta) = tokio::fs::symlink_metadata(path).await else {
                return false;
            };
            if !meta.file_type().is_file() || meta.len() > max_bytes {
                return false;
            }
            if roots.is_empty() {
                return true;
            }
            let Ok(canon_path) = tokio::fs::canonicalize(path).await else {
                return false;
            };
            for root in roots {
                if let Ok(canon_root) = tokio::fs::canonicalize(root).await
                    && canon_path.starts_with(&canon_root)
                {
                    return true;
                }
            }
            false
        };
        tokio::time::timeout(QUICK_OCR_STAT_TIMEOUT, check)
            .await
            .unwrap_or(false)
    }

    /// Note that a viewer without a session (direct play) asked for `path`'s
    /// tracks: they are still there.
    pub fn direct_viewer_asked(&self, path: &str) {
        let mut asked = self.image_asked.lock().unwrap_or_else(|e| e.into_inner());
        asked.retain(|_, at| at.elapsed() < DIRECT_VIEWER_TTL);
        asked.insert(path.to_string(), std::time::Instant::now());
    }

    /// Whether the picture subtitles of `path` may be read right now.
    pub(super) async fn read_turn(&self, path: &str, policy: &PlayOcrPolicy) -> ReadTurn {
        let direct = self
            .image_asked
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(path)
            .is_some_and(|at| at.elapsed() < DIRECT_VIEWER_TTL);
        let now = now_secs();
        let (watched, starting) = {
            let sessions = self.sessions.lock().await;
            (
                sessions.values().any(|s| s.input_path == path),
                sessions.values().any(|s| {
                    (!policy.skip_own_quiet || s.input_path != path)
                        && now.saturating_sub(s.started_at) < policy.rules.quiet.as_secs()
                }),
            )
        };
        if !watched && !direct {
            return ReadTurn::Stop;
        }
        let loaded = crate::subs::background::load().is_some_and(|l| l >= policy.rules.max_load);
        match starting || loaded {
            true => ReadTurn::Wait,
            false => ReadTurn::Go,
        }
    }

    /// Start reading the picture subtitles of a file somebody is playing,
    /// unless they were read before: the forced track and the main one in the
    /// household's first language ([`image_streams_at_play`]). The rest is the
    /// nightly pass's.
    ///
    /// Nothing waits for it, and it gives way to everything: one file at a
    /// time, idle CPU and disk priority, a bounded read rate, no work while the
    /// machine is loaded or playback is starting (small-file `quick` mode skips
    /// the startup quiet for its own read), and none once nobody watches the
    /// file ([`Self::read_turn`]). Each track is cached, and offered, as soon
    /// as it is read. Returns whether the file is being read or waits its turn.
    ///
    /// [`image_streams_at_play`]: crate::subs::prepare::image_streams_at_play
    pub async fn spawn_image_subtitles(
        &self,
        path: &str,
        tracks: &[media_core::models::SubtitleTrack],
        tools: Option<&crate::subs::ocr::OcrTools>,
    ) -> bool {
        let (Some(tools), Some(policy)) = (tools, self.play_ocr) else {
            return false;
        };
        if !self.is_source_path_allowed(path) {
            return false;
        }
        let streams = crate::subs::prepare::image_streams_at_play(tracks);
        if streams.is_empty() {
            return false;
        }
        if let Some(max_bytes) = policy.max_file_bytes
            && !self
                .is_safe_quick_file(std::path::Path::new(path), max_bytes)
                .await
        {
            return false;
        }
        let manifest = self.cached_subtitles(path).await.unwrap_or_default();
        if manifest.complete {
            return false;
        }
        let unread: Vec<_> = streams
            .into_iter()
            .filter(|s| {
                let key = crate::subs::prepare::image_key(s.index);
                !manifest.tracks.iter().any(|t| t.key == key)
            })
            .collect();
        if unread.is_empty() {
            return false;
        }
        {
            let mut reads = self.image_reads.lock().unwrap_or_else(|e| e.into_inner());
            if reads.contains(path) {
                return true;
            }
            {
                let mut retry = self.image_retry.lock().unwrap_or_else(|e| e.into_inner());
                retry.retain(|_, at| at.elapsed() < IMAGE_OCR_RETRY);
                if retry.contains_key(path) {
                    return false;
                }
            }
            if reads.len() >= MAX_IMAGE_READS {
                return false;
            }
            reads.insert(path.to_string());
        }
        let guard = ImageRead {
            reads: self.image_reads.clone(),
            path: path.to_string(),
        };
        let background = Arc::new(crate::subs::background::Background::new(
            policy.rules.bytes_per_sec,
        ));
        let tools = crate::subs::ocr::OcrTools {
            threads: 1,
            background: Some(background.clone()),
            ..tools.clone()
        };
        let mgr = self.clone();
        tokio::spawn(async move {
            let path = guard.path.as_str();
            let supervise = async {
                loop {
                    match mgr.read_turn(path, &policy).await {
                        ReadTurn::Go => background.pause(false),
                        ReadTurn::Wait => background.pause(true),
                        ReadTurn::Stop => break,
                    }
                    tokio::time::sleep(READ_TURN_POLL).await;
                }
            };
            let deadline = async {
                match policy.timeout {
                    Some(limit) => tokio::time::sleep(limit).await,
                    None => std::future::pending::<()>().await,
                }
            };
            // Dropping the read kills its process, wherever it was.
            tokio::select! {
                failed = mgr.read_images(path, &unread, &tools, policy.max_file_bytes) => {
                    if failed {
                        mgr.note_image_retry(path);
                    }
                }
                () = supervise => {
                    tracing::debug!(path, "nobody watches; picture subtitles left for later");
                }
                () = deadline => {
                    mgr.note_image_retry(path);
                    tracing::debug!(path, "quick picture subtitles timed out; left for later");
                }
            }
        });
        true
    }

    async fn read_images(
        &self,
        path: &str,
        unread: &[media_core::models::SubtitleTrack],
        tools: &crate::subs::ocr::OcrTools,
        max_file_bytes: Option<u64>,
    ) -> bool {
        let source = std::path::Path::new(path);
        let Ok(_slot) = self.image_slot.clone().acquire_owned().await else {
            return false;
        };
        if let Some(max_bytes) = max_file_bytes
            && !self.is_safe_quick_file(source, max_bytes).await
        {
            return false;
        }
        let Some(made_from) = crate::subcache::source_identity(source).await else {
            return false;
        };
        let cache_root = self.subtitle_cache_root();
        let reader = crate::subs::prepare::ImageReader::open(tools, source, unread).await;
        let mut any_failed = false;
        for stream in unread {
            let (track, failed) = reader.read(stream).await;
            // Cached even when nothing could be read from it, so the next play
            // does not try again; only a passing failure is left out.
            if failed.is_none() {
                let read = crate::subs::Manifest {
                    tracks: vec![track],
                    complete: false,
                    rule: 0,
                };
                crate::subcache::merge_manifest(&cache_root, source, read, made_from).await;
            } else {
                any_failed = true;
            }
        }
        any_failed
    }

    /// The file of the ready subtitle track `key` of session `id`. `None` for
    /// an unknown session, a malformed key, or a track that is not ready:
    /// only names this session itself published resolve to a path.
    pub async fn subtitle_track_path(&self, id: &str, key: &str) -> Option<PathBuf> {
        if !crate::subs::offer::is_valid_key(key) {
            return None;
        }
        let guard = self.sessions.lock().await;
        let s = guard.get(id)?;
        s.subs
            .ready()
            .iter()
            .any(|o| o.key == key)
            .then(|| s.dir.join(track_file_name(key)))
    }

    /// The media playlist (`subs_<key>.m3u8`) of one ready track, or `None`
    /// when the track is not ready or the session has no known duration.
    pub async fn subtitle_track_playlist(&self, id: &str, key: &str) -> Option<String> {
        self.subtitle_track_path(id, key).await?;
        let duration = {
            let guard = self.sessions.lock().await;
            guard.get(id)?.duration_secs.filter(|d| *d > 0)? as f64
        };
        crate::subs_manifest::track_playlist(duration, key)
    }

    /// One nightly subtitle preparation at a time (see
    /// [`crate::subs::prepare`]); `None` while one is running.
    pub fn try_subprep_slot(&self) -> Option<tokio::sync::OwnedSemaphorePermit> {
        self.subprep.clone().try_acquire_owned().ok()
    }

    /// Where prepared subtitles are cached.
    pub fn subtitle_cache_root(&self) -> PathBuf {
        self.tmp_root.join(crate::subcache::SUBCACHE_DIRNAME)
    }

    /// A fresh scratch directory for one preparation. Under the scratch root,
    /// so the boot sweep removes one a crash left behind.
    pub fn subtitle_work_dir(&self) -> PathBuf {
        self.tmp_root.join(format!(
            "subwork-{}-{}",
            std::process::id(),
            START_SEQ.fetch_add(1, Ordering::Relaxed)
        ))
    }

    /// The prepared subtitles cached for the source file `path`, if any.
    pub async fn cached_subtitles(&self, path: &str) -> Option<crate::subs::Manifest> {
        crate::subcache::load_manifest(&self.subtitle_cache_root(), std::path::Path::new(path))
            .await
    }

    /// Whether a quick extraction for `path` is running (see
    /// [`spawn_quick_subtitles`](Self::spawn_quick_subtitles)).
    pub fn quick_subtitles_running(&self, path: &str) -> bool {
        self.quick_subs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(path)
    }

    /// Kick the quick extraction for a file that plays WITHOUT a session
    /// (direct play): one detached, niced ffmpeg pass over all its text
    /// streams, storing an incomplete manifest. Returns whether an extraction
    /// for the file is now running. One file at a time for the whole process,
    /// and once per [`QUICK_SUBTITLES_RETRY`] for the same file, whatever came
    /// of it; a busy extractor just means this file is tried again the next
    /// time it is asked for.
    pub fn spawn_quick_subtitles(&self, path: &str, streams: Vec<TextStream>) -> bool {
        if streams.is_empty() || !self.is_source_path_allowed(path) {
            return false;
        }
        {
            let mut running = self.quick_subs.lock().unwrap_or_else(|e| e.into_inner());
            if running.contains(path) {
                return true;
            }
            let mut tried = self.quick_tried.lock().unwrap_or_else(|e| e.into_inner());
            tried.retain(|_, at| at.elapsed() < QUICK_SUBTITLES_RETRY);
            if tried.contains_key(path) {
                return false;
            }
            let Ok(slot) = self.quick_slot.clone().try_acquire_owned() else {
                return false;
            };
            tried.insert(path.to_string(), std::time::Instant::now());
            running.insert(path.to_string());
            let running = self.quick_subs.clone();
            let ffmpeg_bin = self.ffmpeg_bin.clone();
            let cache_root = self.subtitle_cache_root();
            let work_dir = self.subtitle_work_dir();
            let path = path.to_string();
            tokio::spawn(async move {
                let _slot = slot;
                let made_from = crate::subcache::source_identity(std::path::Path::new(&path)).await;
                let restraint =
                    crate::subs::background::Background::new(QUICK_SUBTITLES_BYTES_PER_SEC);
                restraint.pause(false);
                let extraction = crate::subs::embedded::extract(
                    &ffmpeg_bin,
                    &path,
                    &streams,
                    &work_dir,
                    Some(&restraint),
                );
                match tokio::time::timeout(QUICK_SUBTITLES_TIMEOUT, extraction).await {
                    Ok(Ok(tracks)) => {
                        let tracks = crate::subs::embedded::converted(tracks);
                        crate::subcache::merge_manifest(
                            &cache_root,
                            std::path::Path::new(&path),
                            crate::subs::Manifest {
                                tracks,
                                complete: false,
                                rule: 0,
                            },
                            made_from.unwrap_or_default(),
                        )
                        .await;
                    }
                    Ok(Err(e)) => {
                        tracing::warn!(error = %e, "quick subtitle extraction could not start")
                    }
                    Err(_) => {
                        // Dropping the future killed ffmpeg (kill_on_drop).
                        let _ = tokio::fs::remove_dir_all(&work_dir).await;
                        tracing::warn!("quick subtitle extraction timed out");
                    }
                }
                running
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&path);
            });
        }
        true
    }
}
