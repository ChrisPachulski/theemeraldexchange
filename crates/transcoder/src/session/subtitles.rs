//! Session subtitle playlists, cached track publication, direct-play extraction, and picture subtitle OCR.

use std::path::Path;

use super::*;

/// Outcome of an explicit on-demand picture-subtitle request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PictureReadOutcome {
    Started,
    AlreadyRunning,
    Ready,
    Disabled,
    PlaybackInactive,
    Busy,
    Unavailable,
    WorkerUnavailable,
}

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

    pub async fn enable_native_picture(
        &self,
        id: &str,
        track: &media_core::models::SubtitleTrack,
    ) -> bool {
        let (subs, duration, fmp4, resume, uses_title_playlist) = {
            let guard = self.sessions.lock().await;
            let Some(s) = guard.get(id) else { return false };
            // AVPlayer can hold a copied Dolby Vision title at zero when
            // its complete video playlist advertises a still-growing forced
            // picture track. Let OCR finish as usual and offer the complete
            // track through the prepared subtitle path instead.
            if s.plan.copied_dolby_vision().is_some() {
                return false;
            }
            let fmp4 = matches!(
                &s.plan,
                TranscodePlan::Transcode {
                    segment_format: SegmentFormat::Fmp4,
                    ..
                }
            );
            let Some(duration) = s
                .duration_secs
                .filter(|d| crate::vod_manifest::usable_duration(*d as f64))
            else {
                return false;
            };
            (
                s.subs.clone(),
                duration as u64,
                fmp4,
                s.start_secs,
                s.on_grid || s.is_preencoded(),
            )
        };
        let mut picture = subs.native_picture.lock().await;
        if picture.is_some() {
            return false;
        }
        let mut rendition = crate::subs_manifest::NativePicture::new(
            Offer {
                key: crate::subs::prepare::image_key(track.index),
                language: track.language.clone(),
                title: track.title.clone(),
                forced: true,
                sdh: false,
                source: "ocr",
                shifted: false,
            },
            duration,
            fmp4,
        );
        rendition.set_resume(resume, uses_title_playlist);
        *picture = Some(rendition);
        true
    }

    pub(crate) async fn clear_native_picture(&self, id: &str) {
        let subs = self.sessions.lock().await.get(id).map(|s| s.subs.clone());
        if let Some(subs) = subs {
            *subs.native_picture.lock().await = None;
        }
    }

    pub(crate) async fn native_picture_rendition(
        &self,
        id: &str,
    ) -> Option<(String, crate::subs_manifest::SubtitleRendition)> {
        let subs = self.sessions.lock().await.get(id)?.subs.clone();
        let picture = subs.native_picture.lock().await;
        let picture = picture.as_ref()?;
        Some((picture.key.clone(), picture.rendition.clone()))
    }

    fn native_ocr_is_yielding_to_load(&self) -> bool {
        self.play_ocr
            .and_then(PlayOcrPolicy::on_demand)
            .is_some_and(|policy| {
                crate::subs::background::load().is_some_and(|load| load >= policy.rules.max_load)
            })
    }

    /// An optional, cold rendition cannot be allowed to hold video startup
    /// when the OCR worker must yield to server load.
    pub(super) async fn native_picture_for_master(
        &self,
        id: &str,
    ) -> Option<(String, crate::subs_manifest::SubtitleRendition)> {
        let subs = self.sessions.lock().await.get(id)?.subs.clone();
        let mut picture = subs.native_picture.lock().await;
        let picture = picture.as_mut()?;
        if !picture.master_advertised
            && picture.resume_window.is_none()
            && self.native_ocr_is_yielding_to_load()
        {
            return None;
        }
        picture.master_advertised = true;
        Some((picture.key.clone(), picture.rendition.clone()))
    }

    pub async fn native_picture_playlist(&self, id: &str) -> Option<String> {
        let (subs, input) = {
            let guard = self.sessions.lock().await;
            let s = guard.get(id)?;
            (s.subs.clone(), s.input_path.clone())
        };
        let (key, announced) = {
            let state = subs.native_picture.lock().await;
            let picture = state.as_ref()?;
            (picture.key.clone(), picture.is_announced())
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
        let (pending, coverage, manifest) = loop {
            let coverage = self
                .image_reads
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .get(&input)
                .cloned();
            let pending = coverage.is_some();
            let coverage_ms = coverage.map_or(0, |value| value.load(Ordering::Acquire));
            let manifest = self.cached_subtitles(&input).await.unwrap_or_default();
            let any_pictures = manifest.offered().any(|track| {
                track.key == key
                    || crate::subs::offer::full_key_for_opening_preview(&track.key) == Some(&key)
            });
            let has_window = subs
                .native_picture
                .lock()
                .await
                .as_ref()?
                .resume_window
                .is_some();
            if announced
                || !pending
                || any_pictures
                || has_window
                || tokio::time::Instant::now() >= deadline
            {
                break (pending, coverage_ms, manifest);
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        };
        let full = manifest.offered().find(|track| track.key == key);
        let latest = full.or_else(|| {
            manifest
                .offered()
                .filter_map(|track| {
                    let (base, version) = crate::subs::offer::opening_preview_version(&track.key)?;
                    (base == key).then_some((version, track))
                })
                .max_by_key(|(version, _)| *version)
                .map(|(_, track)| track)
        });
        let mut picture = subs.native_picture.lock().await;
        let picture = picture.as_mut()?;
        // A seeked preview belongs only to this resume session. Once the full
        // extraction is available, subsequent segments use the original track.
        let vtt = if full.is_none() {
            match (
                picture.resume_window.as_ref().map(|(vtt, _)| vtt.as_str()),
                latest.map(|t| t.vtt.as_str()),
            ) {
                (Some(window), None) => window.to_owned(),
                (Some(window), Some(scanned)) => {
                    let mut cues = crate::subs::vtt::parse(scanned);
                    for cue in crate::subs::vtt::parse(window) {
                        if !cues.iter().any(|other| {
                            other.text == cue.text && other.start_ms.abs_diff(cue.start_ms) <= 40
                        }) {
                            cues.push(cue);
                        }
                    }
                    crate::subs::vtt::write(&cues)
                }
                (None, scanned) => scanned.unwrap_or("").to_owned(),
            }
        } else {
            latest
                .map(|track| track.vtt.as_str())
                .unwrap_or("")
                .to_owned()
        };
        let window_coverage = picture.resume_window.as_ref().map_or(0, |(_, ms)| *ms);
        let no_caption_progress = !picture.is_announced()
            && coverage == 0
            && vtt.is_empty()
            && self.native_ocr_is_yielding_to_load();
        picture.append(
            &vtt,
            coverage.max(window_coverage),
            full.is_some() || !pending || no_caption_progress,
        );
        Some(picture.playlist())
    }

    pub async fn native_picture_segment(&self, id: &str, index: usize) -> Option<Vec<u8>> {
        let subs = self.sessions.lock().await.get(id)?.subs.clone();
        let picture = subs.native_picture.lock().await;
        picture.as_ref()?.segment(index)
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
            .contains_key(path)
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

    #[cfg(test)]
    pub(crate) fn with_quick_play_ocr_for_test(mut self) -> Self {
        let mut quick = PlayOcrPolicy::quick();
        quick.rules.max_load = f64::INFINITY;
        self.play_ocr = Some(quick);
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

    /// File gate for picture OCR: regular non-symlink file, optional size cap
    /// (`Some` in quick mode, `None` for explicit on-demand), and canonical
    /// path within a canonical configured media root, bounded in time so slow
    /// shares fail closed without stalling requests.
    async fn is_safe_ocr_file(&self, path: &std::path::Path, max_bytes: Option<u64>) -> bool {
        let roots = &self.media_roots;
        let check = async {
            let Ok(meta) = tokio::fs::symlink_metadata(path).await else {
                return false;
            };
            if !meta.file_type().is_file() || max_bytes.is_some_and(|limit| meta.len() > limit) {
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

    /// Whether `path` has a real active watcher for this exact caller right
    /// now: an active session owned by the caller's principal (`None` in
    /// unverified dev mode) or a recent direct-play subtitle poll by the same
    /// principal. Never records a fake direct viewer and never lets a caller
    /// piggyback on another member's playback (even as an admin).
    async fn has_active_watcher(
        &self,
        path: &str,
        caller: Option<&emerald_contracts::internal_principal::InternalClaims>,
    ) -> bool {
        let caller_sub = caller.map(|c| c.sub.as_str());
        let session_watched = {
            let sessions = self.sessions.lock().await;
            sessions
                .values()
                .any(|s| s.input_path == path && s.owner.as_deref() == caller_sub)
        };
        if session_watched {
            return true;
        }
        let mut asked = self.image_asked.lock().unwrap_or_else(|e| e.into_inner());
        asked.retain(|_, at| at.elapsed() < DIRECT_VIEWER_TTL);
        asked.contains_key(&(path.to_string(), caller_sub.map(str::to_string)))
    }

    /// Note that a viewer without a session (direct play) asked for `path`'s
    /// tracks in unverified dev mode.
    pub fn direct_viewer_asked(&self, path: &str) {
        self.direct_viewer_asked_by(path, None);
    }

    /// Note that a direct-play viewer (`sub`, or `None` in unverified dev mode)
    /// asked for `path`'s tracks: they are still there.
    pub fn direct_viewer_asked_by(&self, path: &str, sub: Option<&str>) {
        let mut asked = self.image_asked.lock().unwrap_or_else(|e| e.into_inner());
        asked.retain(|_, at| at.elapsed() < DIRECT_VIEWER_TTL);
        asked.insert(
            (path.to_string(), sub.map(str::to_string)),
            std::time::Instant::now(),
        );
    }

    /// Whether the picture subtitles of `path` may be read right now.
    pub(super) async fn read_turn(&self, path: &str, policy: &PlayOcrPolicy) -> ReadTurn {
        let direct = {
            let mut asked = self.image_asked.lock().unwrap_or_else(|e| e.into_inner());
            asked.retain(|_, at| at.elapsed() < DIRECT_VIEWER_TTL);
            asked.keys().any(|(p, _)| p == path)
        };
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
    /// file (`Self::read_turn`). Each track is cached, and offered, as soon
    /// as it is read. Returns whether the file is being read or waits its turn.
    ///
    /// [`image_streams_at_play`]: crate::subs::prepare::image_streams_at_play
    pub async fn spawn_image_subtitles(
        &self,
        path: &str,
        tracks: &[media_core::models::SubtitleTrack],
        tools: Option<&crate::subs::ocr::OcrTools>,
    ) -> bool {
        if !self.is_source_path_allowed(path) {
            return false;
        }
        if self.image_subtitles_running(path) {
            return true;
        }
        let (Some(tools), Some(policy)) = (tools, self.play_ocr) else {
            return false;
        };
        let streams = crate::subs::prepare::image_streams_at_play(tracks);
        if streams.is_empty() {
            return false;
        }
        if let Some(max_bytes) = policy.max_file_bytes
            && !self
                .is_safe_ocr_file(std::path::Path::new(path), Some(max_bytes))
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
        matches!(
            self.launch_image_read(path, unread, tools, policy, false),
            PictureReadOutcome::Started | PictureReadOutcome::AlreadyRunning
        )
    }

    /// Explicit on-demand picture-subtitle request for a title with an active
    /// watcher. Allowed only when first-play OCR is enabled (`self.play_ocr`),
    /// caps the read rate at 20 MB/s, keeps load/quiet/queue/cooldown/cancel
    /// bounds, and lifts only the 32 MiB auto-quick limit under a 60-minute
    /// wall timeout.
    pub async fn request_image_subtitles(
        &self,
        path: &str,
        tracks: &[media_core::models::SubtitleTrack],
        tools: Option<&crate::subs::ocr::OcrTools>,
        caller: Option<&emerald_contracts::internal_principal::InternalClaims>,
    ) -> PictureReadOutcome {
        let Some(policy) = self.play_ocr.and_then(PlayOcrPolicy::on_demand) else {
            return PictureReadOutcome::Disabled;
        };
        if !self.is_source_path_allowed(path) {
            return PictureReadOutcome::Unavailable;
        }
        if !self.has_active_watcher(path, caller).await {
            return PictureReadOutcome::PlaybackInactive;
        }
        let streams = crate::subs::prepare::image_streams_at_play(tracks);
        if streams.is_empty() {
            return PictureReadOutcome::Unavailable;
        }
        if !self
            .is_safe_ocr_file(std::path::Path::new(path), None)
            .await
        {
            return PictureReadOutcome::Unavailable;
        }
        if self.image_subtitles_running(path) {
            return PictureReadOutcome::AlreadyRunning;
        }
        let manifest = self.cached_subtitles(path).await.unwrap_or_default();
        let has_offered_image = manifest.offered().any(|t| {
            streams
                .iter()
                .any(|s| t.key == crate::subs::prepare::image_key(s.index))
        });
        if manifest.complete {
            return if has_offered_image {
                PictureReadOutcome::Ready
            } else {
                PictureReadOutcome::Unavailable
            };
        }
        let unread: Vec<_> = streams
            .into_iter()
            .filter(|s| {
                let key = crate::subs::prepare::image_key(s.index);
                !manifest.tracks.iter().any(|t| t.key == key)
            })
            .collect();
        if unread.is_empty() {
            return if has_offered_image {
                PictureReadOutcome::Ready
            } else {
                PictureReadOutcome::Unavailable
            };
        }
        let Some(tools) = tools else {
            return PictureReadOutcome::WorkerUnavailable;
        };
        self.launch_image_read(path, unread, tools, policy, true)
    }

    fn launch_image_read(
        &self,
        path: &str,
        unread: Vec<media_core::models::SubtitleTrack>,
        tools: &crate::subs::ocr::OcrTools,
        policy: PlayOcrPolicy,
        verify_file: bool,
    ) -> PictureReadOutcome {
        let coverage = Arc::new(std::sync::atomic::AtomicU64::new(0));
        {
            let mut reads = self.image_reads.lock().unwrap_or_else(|e| e.into_inner());
            if reads.contains_key(path) {
                return PictureReadOutcome::AlreadyRunning;
            }
            {
                let mut retry = self.image_retry.lock().unwrap_or_else(|e| e.into_inner());
                retry.retain(|_, at| at.elapsed() < IMAGE_OCR_RETRY);
                if retry.contains_key(path) {
                    return PictureReadOutcome::Busy;
                }
            }
            if reads.len() >= MAX_IMAGE_READS {
                return PictureReadOutcome::Busy;
            }
            reads.insert(path.to_string(), coverage.clone());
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
                failed = mgr.read_images(path, &unread, &tools, policy.max_file_bytes, verify_file, &coverage) => {
                    if failed {
                        mgr.note_image_retry(path);
                    }
                }
                () = supervise => {
                    tracing::debug!(path, "nobody watches; picture subtitles left for later");
                }
                () = deadline => {
                    mgr.note_image_retry(path);
                    tracing::debug!(path, "picture subtitles timed out; left for later");
                }
            }
        });
        PictureReadOutcome::Started
    }

    async fn read_resume_pictures(
        &self,
        path: &str,
        unread: &[media_core::models::SubtitleTrack],
        tools: &crate::subs::ocr::OcrTools,
        made_from: crate::subcache::SourceIdentity,
    ) {
        use crate::subs::vtt;
        let Some((track, codec)) = unread.iter().find_map(|track| {
            let codec = track.codec.as_deref()?;
            (track.forced && crate::subs::ocr::ImageCodec::from_name(codec).is_some())
                .then_some((track, codec))
        }) else {
            return;
        };
        let viewers: Vec<_> = self
            .sessions
            .lock()
            .await
            .values()
            .filter(|session| session.input_path == path && session.start_secs > 0)
            .map(|session| {
                (
                    session.start_secs,
                    session.dir.clone(),
                    session.subs.clone(),
                )
            })
            .collect();
        // Multiple devices can share one bounded read if their resume points
        // match. Do not multiply the I/O budget for other positions.
        let Some(start) = viewers.iter().map(|(start, _, _)| *start).min() else {
            return;
        };
        let seek = start.saturating_sub(2);
        let attempt = crate::subs::ocr::read_resume_images(
            tools,
            Path::new(path),
            track.index,
            codec,
            track.language.as_deref(),
            seek,
        );
        let Ok(Ok((mut cues, coverage))) =
            tokio::time::timeout(Duration::from_secs(7), attempt).await
        else {
            return;
        };
        if crate::subcache::source_identity(Path::new(path)).await != Some(made_from) {
            return;
        }
        cues.retain(|cue| cue.end_ms > start.saturating_mul(1000));
        let Some(end) = cues.iter().map(|cue| cue.end_ms).max() else {
            return;
        };
        let key = format!("opening-ocr-{}-r{end}", track.index);
        let text = vtt::write(&cues);
        for (_, directory, subs) in viewers.into_iter().filter(|(at, _, _)| *at == start) {
            if let Some(picture) = subs.native_picture.lock().await.as_mut() {
                picture.resume_window = Some((text.clone(), coverage));
            }
            if publish_file(&directory, &track_file_name(&key), text.as_bytes()).await {
                subs.add(Offer {
                    key: key.clone(),
                    language: track.language.clone(),
                    title: track.title.clone(),
                    forced: track.forced,
                    sdh: false,
                    source: "ocr",
                    shifted: false,
                });
            }
        }
    }

    async fn read_images(
        &self,
        path: &str,
        unread: &[media_core::models::SubtitleTrack],
        tools: &crate::subs::ocr::OcrTools,
        max_file_bytes: Option<u64>,
        verify_file: bool,
        coverage: &std::sync::atomic::AtomicU64,
    ) -> bool {
        let source = std::path::Path::new(path);
        let Ok(_slot) = self.image_slot.clone().acquire_owned().await else {
            return false;
        };
        if (verify_file || max_file_bytes.is_some())
            && !self.is_safe_ocr_file(source, max_file_bytes).await
        {
            return false;
        }
        let Some(made_from) = crate::subcache::source_identity(source).await else {
            return false;
        };
        let cache_root = self.subtitle_cache_root();
        let native = self.sessions.lock().await.values().any(|session| {
            session.input_path == path
                && session
                    .subs
                    .native_picture
                    .try_lock()
                    .is_ok_and(|picture| picture.is_some())
        });
        if verify_file {
            self.read_resume_pictures(path, unread, tools, made_from)
                .await;
        }
        let opening_attempt = verify_file && made_from.2 > QUICK_OCR_MAX_BYTES;
        if opening_attempt && !native {
            self.prepare_opening_pictures(source, unread, tools, made_from)
                .await;
        }
        let cached = if opening_attempt {
            self.cached_subtitles(path).await
        } else {
            None
        };
        let observe = opening_attempt && !cached.as_ref().is_some_and(|m| m.complete);
        let preview_track = observe
            .then(|| {
                unread.iter().find(|track| {
                    track.forced
                        && track
                            .codec
                            .as_deref()
                            .map(str::trim)
                            .and_then(crate::subs::ocr::ImageCodec::from_name)
                            .is_some()
                })
            })
            .flatten();
        let reader = match preview_track {
            Some(track) => {
                crate::subs::prepare::ImageReader::open_with_picture_preview(
                    tools,
                    source,
                    unread,
                    track,
                    native.then_some(coverage),
                    move |cues| async move {
                        self.cache_opening_pictures(source, track, cues, made_from)
                            .await;
                    },
                )
                .await
            }
            None => crate::subs::prepare::ImageReader::open(tools, source, unread).await,
        };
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

    async fn prepare_opening_pictures(
        &self,
        source: &std::path::Path,
        tracks: &[media_core::models::SubtitleTrack],
        tools: &crate::subs::ocr::OcrTools,
        identity: crate::subcache::SourceIdentity,
    ) {
        use crate::subs::ocr;
        let Some((track, codec)) = tracks
            .iter()
            .filter(|track| track.forced)
            .find_map(|track| {
                let codec = track.codec.as_deref()?.trim();
                ocr::ImageCodec::from_name(codec)?;
                Some((track, codec))
            })
        else {
            return;
        };
        let Some(key) =
            crate::subs::offer::opening_ocr_key(&crate::subs::prepare::image_key(track.index))
        else {
            return;
        };
        let root = self.subtitle_cache_root();
        if crate::subcache::load_manifest(&root, source)
            .await
            .is_some_and(|m| {
                m.tracks.iter().any(|t| {
                    crate::subs::offer::full_key_for_opening_preview(&t.key)
                        == crate::subs::offer::full_key_for_opening_preview(&key)
                })
            })
        {
            return;
        }
        let attempt =
            ocr::read_opening_images(tools, source, track.index, codec, track.language.as_deref());
        let Ok(Ok(cues)) = tokio::time::timeout(Duration::from_secs(8), attempt).await else {
            return;
        };
        self.cache_opening_pictures(source, track, cues, identity)
            .await;
    }

    async fn cache_opening_pictures(
        &self,
        source: &std::path::Path,
        track: &media_core::models::SubtitleTrack,
        cues: Vec<crate::subs::Cue>,
        identity: crate::subcache::SourceIdentity,
    ) {
        use crate::subs::{Manifest, PreparedTrack, SyncVerdict, TrackSource, vtt};
        if cues.is_empty() {
            return;
        }
        let Some(key) =
            crate::subs::offer::opening_ocr_key(&crate::subs::prepare::image_key(track.index))
        else {
            return;
        };
        let key = format!(
            "{key}-r{}",
            cues.iter().map(|cue| cue.end_ms).max().unwrap_or(0)
        );
        let opening = PreparedTrack {
            key,
            source: TrackSource::Ocr { index: track.index },
            language: track.language.clone(),
            title: track.title.clone(),
            forced: track.forced,
            sdh: crate::subs::embedded::title_marks_sdh(track.title.as_deref()),
            sync: SyncVerdict::Unchecked {
                reason: "source timestamps".into(),
            },
            cues: cues.len(),
            vtt: vtt::write(&cues),
        };
        crate::subcache::merge_manifest(
            &self.subtitle_cache_root(),
            source,
            Manifest {
                tracks: vec![opening],
                ..Manifest::default()
            },
            identity,
        )
        .await;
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
            .has_key(key)
            .then(|| s.dir.join(track_file_name(key)))
    }

    /// Whether `id` serves MPEG-TS segments (as opposed to fMP4). Used to
    /// inject the 1.4 s `X-TIMESTAMP-MAP` header when serving WebVTT to native
    /// HLS clients on MPEG-TS sessions.
    pub async fn is_mpegts(&self, id: &str) -> bool {
        let guard = self.sessions.lock().await;
        guard.get(id).is_some_and(|s| {
            matches!(
                s.plan,
                TranscodePlan::Transcode {
                    segment_format: SegmentFormat::MpegTs,
                    ..
                }
            )
        })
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
    /// and once per `QUICK_SUBTITLES_RETRY` for the same file, whatever came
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
