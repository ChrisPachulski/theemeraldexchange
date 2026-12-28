//! Session startup, grant coalescing, seek and backfill coordination, and teardown.

use super::*;

impl SessionManager {
    /// Spawn one ffmpeg child for a session directory. Shared by `start` and the
    /// supervisor respawn path so the argument vector is computed identically.
    /// The child's stderr is drained into `tracing::warn` (tagged by session id)
    /// on a detached task so a full pipe buffer never stalls ffmpeg — mirroring
    /// `proc.stderr.on('data', …)` in iptvRemux.ts.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn spawn_child(
        &self,
        session_id: &str,
        opts_input: &str,
        plan: &TranscodePlan,
        dir: &PathBuf,
        start_secs: u64,
        keyframe_secs: Option<f64>,
        fill_missing_ts: bool,
        source_codec: Option<&str>,
        source_profile: Option<&str>,
        source_odd_size: bool,
        start_millis: u32,
        source_avg_kbps: Option<u32>,
        client_max_kbps: Option<u32>,
        media_kind: &str,
        start_number: u64,
        hls_secs: Option<f64>,
    ) -> Result<Child, StartError> {
        let dir_str = dir.to_string_lossy();
        // Full-hardware VAAPI decode is gated on: the resolved encoder being
        // VAAPI, the boot probe having confirmed the VPP+encode chain
        // (`vaapi_hw_decode`), the SOURCE codec being one the iGPU can decode
        // — `-hwaccel_output_format vaapi` hard-fails with no software fallback
        // on an undecodable codec/profile (e.g. MPEG-4/DivX or H.264 High 10) —
        // and the plan being a video re-encode without subtitle burn-in. The
        // shared helper is also what the CPU-cap accounting keys on, so they
        // cannot drift.
        let hw_decode = self.uses_full_hw_pipeline(plan, source_codec, source_profile);
        let mut args = ffmpeg_args_for(&ArgSpec {
            plan,
            input: opts_input,
            session_dir: &dir_str,
            start_secs,
            keyframe_secs,
            fill_missing_ts,
            encoder: self.encoder,
            hw_decode,
            source_codec,
            media_kind,
            start_number,
            source_avg_kbps,
            client_max_kbps,
            source_odd_size,
            start_millis,
        });
        if let Some(hls_secs) = hls_secs {
            crate::args::set_hls_time(&mut args, hls_secs);
        }
        let mut cmd = match launch::command(Tool::Ffmpeg, &self.ffmpeg_bin, &args) {
            Ok(cmd) => cmd,
            Err(e) => {
                tracing::warn!(error = %e, "ffmpeg pass not started");
                return Err(StartError::Spawn(e.to_string()));
            }
        };
        cmd.current_dir(dir)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        let mut child = spawn_retrying_etxtbsy(&mut cmd)
            .await
            .map_err(|e| StartError::Spawn(e.to_string()))?;

        if let Some(stderr) = child.stderr.take() {
            let converts_dv = matches!(
                plan,
                TranscodePlan::Transcode {
                    video: crate::plan::VideoOp::EncodeDolbyVision { .. },
                    ..
                }
            );
            let id = session_id.to_string();
            let tail = Arc::new(StderrTail::default());
            let child_tail = tail.clone();
            let reader = tokio::spawn(async move {
                use tokio::io::{AsyncBufReadExt, BufReader};
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        tracing::warn!(session = %id, "ffmpeg: {trimmed}");
                        child_tail.note(trimmed);
                        if converts_dv && vulkan_init_failed(trimmed) {
                            child_tail.missing_vulkan.store(true, Ordering::Relaxed);
                        }
                    }
                }
            });
            // Replaces the previous child's entry: the verdict the supervisor
            // reads belongs to this child alone.
            self.stderr_watch
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(session_id.to_string(), StderrWatch { reader, tail });
        }
        Ok(child)
    }

    /// Put the session's subtitle tracks in place, without ever making `start`
    /// wait for ffmpeg.
    ///
    /// * The file was prepared before (a manifest in [`crate::subcache`]):
    ///   every offered track is written into the session dir NOW, so each
    ///   exists before `start` returns and the native master can advertise it
    ///   from 0:00.
    /// * Otherwise ONE detached extraction writes all the text streams in a
    ///   single niced ffmpeg pass (the container is demuxed once), publishes
    ///   each track as it lands and stores the manifest for the next play. It
    ///   is a separate process from the live transcode, started and reaped by
    ///   its own task: a slow or failed pass only means the title plays
    ///   without selectable subtitles for now.
    ///
    /// Every file is written to a `.partial` sibling and renamed, so a track
    /// either is complete or 404s. That matters twice: the asset route stamps
    /// these `immutable`, so a half-written file would stay half-written in
    /// the player's cache; and AVPlayer will not start an item while a
    /// rendition it selected is unavailable (The Polar Express, 2026-11-22:
    /// 42 s extraction, never started), so the master lists a track only once
    /// its file exists (see `advertisable_subtitles`).
    ///
    /// `legacy` is the one track older clients are told about; its cues are
    /// also published under the original `subtitles.vtt` name.
    pub(super) async fn spawn_session_subtitles(
        &self,
        session_id: &str,
        input: &str,
        dir: &std::path::Path,
        legacy: Option<&SidecarSubtitle>,
        streams: &[TextStream],
    ) -> Arc<SessionSubs> {
        let subs = Arc::new(SessionSubs::default());
        let mut streams = streams.to_vec();
        // A caller that only names the single track still gets it.
        if let Some(l) = legacy
            && !streams.iter().any(|s| s.index == l.source_index)
        {
            streams.push(TextStream {
                index: l.source_index,
                language: l.language.clone(),
                title: None,
                forced: l.forced,
                sdh: false,
            });
        }
        let legacy_key = legacy.map(|l| crate::subs::embedded::key(l.source_index));
        let cache_root = self.tmp_root.join(crate::subcache::SUBCACHE_DIRNAME);
        let source = PathBuf::from(input);

        let cached = crate::subcache::load_manifest(&cache_root, &source).await;
        if let Some(manifest) = &cached {
            for track in manifest.offered() {
                if crate::subs::offer::is_valid_key(&track.key)
                    && publish_file(dir, &track_file_name(&track.key), track.vtt.as_bytes()).await
                {
                    subs.add(Offer::of(track));
                }
            }
            // The single-track file keeps its old contract: published whenever
            // the stream was extracted, even with no cue in it.
            if let Some(track) = manifest.tracks.iter().find(|t| {
                Some(&t.key) == legacy_key.as_ref()
                    && !t.vtt.is_empty()
                    && t.sync.offered(&t.source)
            }) {
                publish_file(dir, SIDECAR_SUBTITLE_NAME, track.vtt.as_bytes()).await;
            }
            // Prepared, or at least every stream already had its quick pass.
            let covered = streams
                .iter()
                .all(|s| manifest.tracks.iter().any(|t| t.key == s.key()));
            if manifest.complete || covered {
                tracing::debug!(session = %session_id, tracks = subs.ready().len(), "subtitles served from cache");
                return subs;
            }
            // Only what is missing: a stream that never converts must not have
            // the others read again on every play.
            streams.retain(|s| !manifest.tracks.iter().any(|t| t.key == s.key()));
        } else if let Some(l) = legacy
            && let Some(vtt) = crate::subcache::load(&cache_root, &source, l.source_index).await
        {
            // An entry from before whole manifests were cached: that one track
            // is available now; the pass below adds the rest.
            let stream = streams.iter().find(|s| s.index == l.source_index);
            if publish_file(dir, SIDECAR_SUBTITLE_NAME, vtt.as_bytes()).await
                && let Some(stream) = stream
            {
                let track = crate::subs::embedded::track_from_vtt(stream, vtt);
                if track.offered()
                    && publish_file(dir, &track_file_name(&track.key), track.vtt.as_bytes()).await
                {
                    subs.add(Offer::of(&track));
                }
            }
        }

        // Nothing to extract. Checked only after the cache: a file without a
        // text stream can still have prepared tracks (read from images, from a
        // file beside it, or transcribed).
        if streams.is_empty() {
            return subs;
        }

        // One output per stream. The single-track file is ffmpeg's LAST output
        // and keeps its `subtitles.vtt.partial` name.
        streams.sort_by_key(|s| Some(s.key()) == legacy_key);
        let outputs: Vec<(i64, PathBuf)> = streams
            .iter()
            .map(|s| {
                let name = if Some(s.key()) == legacy_key {
                    SIDECAR_SUBTITLE_NAME.to_string()
                } else {
                    track_file_name(&s.key())
                };
                (s.index, dir.join(format!("{name}.partial")))
            })
            .collect();
        let made_from = crate::subcache::source_identity(&source).await;
        subs.pending.store(true, Ordering::Release);
        let guard = PendingGuard(subs.clone());
        let ffmpeg_bin = self.ffmpeg_bin.clone();
        let input = input.to_string();
        let dir = dir.to_path_buf();
        let id = session_id.to_string();
        let shared = subs.clone();
        let task = tokio::spawn(async move {
            let _guard = guard;
            let done =
                crate::subs::embedded::extract_outputs(&ffmpeg_bin, &input, &outputs, &dir, None)
                    .await;
            let mut tracks = Vec::with_capacity(streams.len());
            let mut offers = Vec::with_capacity(streams.len());
            for ((stream, (_, partial)), ok) in streams.iter().zip(&outputs).zip(done) {
                let document = match ok {
                    true => tokio::fs::read_to_string(partial).await.ok(),
                    false => None,
                };
                let Some(document) = document else {
                    let _ = tokio::fs::remove_file(partial).await;
                    tracks.push((stream.index, crate::subs::embedded::failed_track(stream)));
                    continue;
                };
                let track = crate::subs::embedded::track_from_vtt(stream, document);
                let is_legacy = Some(&track.key) == legacy_key.as_ref();
                // Atomic publish: the complete file becomes visible in one
                // rename. A failed rename leaves the `.partial` behind (never
                // served), so the worst case is "no subtitles", never a
                // truncated track.
                let published = if is_legacy {
                    tokio::fs::rename(partial, dir.join(SIDECAR_SUBTITLE_NAME))
                        .await
                        .is_ok()
                        && (!track.offered()
                            || publish_file(
                                &dir,
                                &track_file_name(&track.key),
                                track.vtt.as_bytes(),
                            )
                            .await)
                } else if track.offered() {
                    tokio::fs::rename(partial, dir.join(track_file_name(&track.key)))
                        .await
                        .is_ok()
                } else {
                    let _ = tokio::fs::remove_file(partial).await;
                    false
                };
                if published && track.offered() {
                    offers.push((stream.index, Offer::of(&track)));
                }
                if !published && (is_legacy || track.offered()) {
                    tracing::warn!(session = %id, key = %track.key, "subtitle track extracted but could not be published");
                }
                tracks.push((stream.index, track));
            }
            // Listed and cached in the container's stream order, whatever
            // order ffmpeg was given the outputs in.
            offers.sort_by_key(|(index, _)| *index);
            tracks.sort_by_key(|(index, _)| *index);
            for (_, offer) in offers {
                shared.add(offer);
            }
            let tracks = tracks.into_iter().map(|(_, track)| track).collect();
            let tracks = crate::subs::embedded::converted(tracks);
            tracing::debug!(session = %id, tracks = shared.ready().len(), "subtitle tracks extracted");
            // Keep the cues so the next play of this file has them before the
            // player reads the master. Never replaces a completed manifest.
            let Some(made_from) = made_from else {
                return;
            };
            crate::subcache::merge_manifest(
                &cache_root,
                &source,
                crate::subs::Manifest {
                    tracks,
                    complete: false,
                    rule: 0,
                },
                made_from,
            )
            .await;
        });
        self.track_sidecar(session_id, task);
        subs
    }

    /// Identity key for grant coalescing: a new grant matching a live session's
    /// (owner, device, media kind/id, sub, source path) is the same logical
    /// playback — the same title the same principal is already streaming on
    /// the same device — regardless of resume offset. The offset decides
    /// reuse-vs-supersede inside [`start`].
    ///
    /// [`start`]: SessionManager::start
    pub(super) fn coalesce_key(opts: &StartOpts) -> String {
        // \u{1} (SOH) cannot appear in a filesystem path or these id fields, so
        // it is an unambiguous, collision-free field separator.
        format!(
            "{}\u{1}{}\u{1}{}\u{1}{}\u{1}{}\u{1}{}",
            opts.owner.as_deref().unwrap_or(""),
            // Devices start side by side: no one waits at another's gate.
            opts.device.as_deref().unwrap_or(""),
            opts.media_kind,
            opts.media_id,
            opts.sub,
            opts.input_path,
        )
    }

    /// Find a live session for the same coalesce identity as `opts`. Returns its
    /// id and whether it is the SAME playback — same resume offset, plan and
    /// bitrate cap (`true` → a duplicate to reuse; `false` → a stale session at
    /// another offset, or one built for other options, to supersede).
    /// Only heartbeat-fresh sessions (within the idle window) qualify, so we
    /// never hand back one the sweeper is about to reap.
    async fn find_owner_title_session(&self, opts: &StartOpts) -> Option<(SessionId, bool)> {
        let now = now_secs();
        let sessions = self.sessions.lock().await;
        sessions.iter().find_map(|(id, s)| {
            let same_title = s.info_kind == opts.media_kind
                && s.info_id == opts.media_id
                && s.sub == opts.sub
                && s.owner.as_deref() == opts.owner.as_deref()
                // Another device's session is neither joined nor superseded.
                && s.device == opts.device
                && s.input_path == opts.input_path
                // Its last holder has left: it is being torn down.
                && s.holders > 0
                && now.saturating_sub(s.last_seen) <= IDLE_TIMEOUT.as_secs();
            same_title.then(|| {
                let same_playback = s.requested_start_secs == opts.start_secs
                    && s.plan == opts.plan
                    && s.client_max_kbps == opts.client_max_kbps;
                (id.clone(), same_playback)
            })
        })
    }

    /// Start a session. Acquires a concurrency permit (mapping a cap hit to
    /// [`StartError::Busy`] → 503 transcoder_busy), creates the tmpdir, spawns
    /// ffmpeg, and registers the session. Returns the session id.
    ///
    /// Duplicate / rapid-retry grants are COALESCED: a per-identity gate
    /// serializes same-title starts, and inside it a grant that matches a live
    /// session at the same resume offset reuses that session (no second slot),
    /// while one at a DIFFERENT offset supersedes the stale session (stops it so
    /// its slot frees) before starting fresh. This is what turns a re-tap of a
    /// still-draining CPU-capped title from a 503 into instant playback.
    ///
    /// All of this is within ONE device (`StartOpts::device`). A grant from
    /// another device of the account neither reuses nor supersedes: it starts
    /// a session of its own, and when no slot is free it is refused with
    /// [`StartError::Busy`] while the first device plays on. Grants that name
    /// no device share among themselves.
    ///
    /// Each grant that reuses a session is one more HOLDER of it, because a
    /// retry cannot be told from a second player (a second browser of the
    /// account names no device): both are handed the same id, and a stop from
    /// one must not end playback on the other (see [`release`](Self::release)).
    pub async fn start(&self, opts: StartOpts) -> Result<SessionId, StartError> {
        self.start_grant(opts, false, None).await
    }

    pub(crate) async fn start_grant(
        &self,
        opts: StartOpts,
        force_reencode: bool,
        deadline: Option<tokio::time::Instant>,
    ) -> Result<SessionId, StartError> {
        // Defense-in-depth path confinement (§ audit 1-3). When media roots are
        // configured, the source path MUST lexically resolve (incl. `..`) under
        // one of them. principal_layer already gates WHO may call grant; this
        // bounds WHAT ffmpeg may be pointed at even for an authorized caller, so
        // a crafted source_path cannot read arbitrary container files. Checked
        // before acquiring a permit so a rejected request consumes no slot.
        if !self.is_source_path_allowed(&opts.input_path) {
            return Err(StartError::Forbidden(opts.input_path.clone()));
        }

        // Remember this title's directory so the keyframe warmer prioritizes it
        // (and its sibling episodes — a season folder) over the rest of the
        // library. Makes the NEXT episode of what you're watching a VOD scrubber
        // instead of a "live"/stalling EVENT playlist.
        if let Some(parent) = std::path::Path::new(&opts.input_path).parent() {
            self.note_hot_dir(parent.to_path_buf()).await;
        }

        // Grant coalescing / supersede (CPU-cap relief). Acquire the per-identity
        // gate FIRST so two SIMULTANEOUS grants for the same title can't both
        // race past the cap: the second blocks here until the first has
        // registered its session, then coalesces onto it below.
        let gate = {
            let mut gates = self.start_gates.lock().await;
            gates
                .entry(Self::coalesce_key(&opts))
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone()
        };
        let _gate = match deadline {
            Some(until) => tokio::time::timeout_at(until, gate.lock())
                .await
                .map_err(|_| StartError::PlanningTimeout)?,
            None => gate.lock().await,
        };
        if deadline.is_some_and(|d| tokio::time::Instant::now() >= d) {
            return Err(StartError::PlanningTimeout);
        }

        match self.find_owner_title_session(&opts).await {
            // Same title, offset and options → duplicate/retry: reuse the live session.
            // The client gets the same manifest and we burn no second (scarce,
            // CPU-capped) slot — the fix for the "temporarily unavailable" 503 a
            // re-tap of a still-draining title produced.
            Some((existing, true)) => {
                // A session stopped since the lookup is not joined: the grant
                // starts a fresh one below.
                if let Some(holders) = self.join(&existing).await {
                    tracing::info!(
                        session = %existing,
                        media_kind = %opts.media_kind,
                        media_id = opts.media_id,
                        holders,
                        "coalescing duplicate grant onto live session (no new slot)"
                    );
                    return Ok(existing);
                }
            }
            // Same title, DIFFERENT offset or options → the prior session is stale
            // (the user re-opened at a new resume point or changed Quality, or another
            // client needs another plan; its abandoned client otherwise
            // lingers until the 30s idle reap). Stop it so its slot frees for the
            // fresh start instead of the new grant 503ing against the single CPU
            // slot the dead session still pins.
            Some((stale, false)) => {
                tracing::info!(
                    session = %stale,
                    media_kind = %opts.media_kind,
                    media_id = opts.media_id,
                    "superseding stale same-title session at a new resume offset"
                );
                self.stop(&stale).await;
            }
            None => {}
        }

        // Pre-encoded hit: the title is already on disk under the exact argv
        // this session would run, so serve it — no ffmpeg, and no permit, so a
        // full house can never refuse it. `None` (feature off, or any miss)
        // falls through to the live path below unchanged.
        // A decode recovery requests new bytes. Its H.264/AAC plan also
        // supersedes the failed copy in the identity check above.
        if !force_reencode && let Some(session_id) = self.try_start_preencoded(&opts).await {
            return Ok(session_id);
        }

        // A stored result or a verified DV copy needs no conversion. Only
        // the live DV plan requires libplacebo, including on the CPU path.
        if matches!(
            opts.plan,
            TranscodePlan::Transcode {
                video: crate::plan::VideoOp::EncodeDolbyVision { .. },
                ..
            }
        ) {
            let limit = tokio::time::Instant::now() + Duration::from_secs(2);
            let until = deadline.map_or(limit, |d| d.min(limit));
            if !tokio::time::timeout_at(until, self.dolby_vision_available())
                .await
                .map_err(|_| StartError::PlanningTimeout)?
            {
                return Err(StartError::DolbyVisionUnsupported);
            }
        }
        if deadline.is_some_and(|d| tokio::time::Instant::now() >= d) {
            return Err(StartError::PlanningTimeout);
        }

        // Charge the stricter CPU cap for every session that does REAL work on
        // the CPU. Two rules, both load-based (not encoder-family-based):
        //
        // * A copy-remux (most local titles — they transcode only because the
        //   container/audio isn't browser-safe) uses ~no CPU regardless of
        //   encoder, so it counts against the global cap alone. Without this,
        //   a box with no HW encoder throttled the household to ONE stream and
        //   a second title 503'd.
        // * A video re-encode charges the CPU cap UNLESS it runs the full-HW
        //   VAAPI pipeline (GPU decode + VPP + encode). Keying on the encoder
        //   family alone under-counted: a VAAPI-encode session whose
        //   decode/tone-map/scale run in software (probe failed, source codec or
        //   profile not HW-safe, subtitle burn) still hammers the CPU — a 4K HDR
        //   software decode+tonemap saturates cores even though `-c:v` is
        //   h264_vaapi.
        let cpu_charge = opts.plan.reencodes_video()
            && !self.uses_full_hw_pipeline(
                &opts.plan,
                opts.source_codec.as_deref(),
                opts.source_profile.as_deref(),
            );
        let permit = self
            .limiter
            .try_acquire(cpu_charge)
            .map_err(StartError::Busy)?;

        let now = now_secs();
        let session_id = format!(
            "tx:{}:{}:{}:{}-{}",
            sanitize(&opts.media_kind),
            opts.media_id,
            sanitize(&opts.sub),
            now,
            START_SEQ.fetch_add(1, Ordering::Relaxed),
        );
        // Defensive same-key handling: the sequence suffix makes a collision
        // unreachable, but if one ever appears anyway, fully stop (kill + reap
        // + dir removal) the previous session BEFORE creating the dir — two
        // encoders must never share a session dir.
        if self.sessions.lock().await.contains_key(&session_id) {
            tracing::warn!(session = %session_id, "session id collision; stopping previous session");
            self.stop(&session_id).await;
        }
        let dir = self.tmp_root.join(sanitize(&session_id));
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|e| StartError::Io(e.to_string()))?;

        if let Some(room) = opts.plan.room() {
            let wav = dir.join(crate::args::ROOM_IMPULSES_NAME);
            tokio::fs::write(wav, room.impulse_wav())
                .await
                .map_err(|e| StartError::Io(e.to_string()))?;
        }

        // Subtitles (best-effort): cached tracks are written now; anything
        // else comes from ONE detached, niced ffmpeg pass that is not the live
        // stream's process, so it can never hold a video segment open (the
        // stall that killed inline extraction). `start` never waits on it.
        let subs = self
            .spawn_session_subtitles(
                &session_id,
                &opts.input_path,
                &dir,
                opts.subtitle.as_ref(),
                &opts.subtitle_tracks,
            )
            .await;

        // Trick-play thumbnails (TRANSCODER_TRICKPLAY, default ON since S5):
        // a detached one-shot samples the source into tiny all-keyframe segments
        // for AVPlayer's scrubbing preview. Re-encode only — the synthesized VOD
        // media playlist + uniform keyframe grid is what makes the master's
        // rendition coherent (a copy-remux session has no encoder to add one
        // cheaply). See [`crate::trickplay`].
        if crate::trickplay::enabled() && opts.plan.reencodes_video() {
            self.spawn_trickplay_thumbs(&session_id, &opts.input_path, &dir);
        }

        // Native full-timeline VOD alignment (see `grid_start`); off the grid,
        // a raw `-ss` + start_number 0 matching the on-disk (EVENT) fallback.
        let grid = self
            .grid_start(
                &opts.plan,
                &opts.input_path,
                opts.duration_secs,
                opts.start_secs,
            )
            .await;
        let (eff_start, eff_start_number, keyframe_secs, hls_secs) =
            grid.as_ref().map_or((opts.start_secs, 0, None, None), |g| {
                (g.secs, g.number, g.keyframe_secs, g.hls_secs)
            });

        // Alternate-audio renditions (experimental; TRANSCODER_ALT_AUDIO, default
        // OFF): for each EXTRA audio track the plan selected, a detached one-shot
        // segments that track into its own `audio_{n}.m3u8` rendition beside the
        // segments — the URI the native master advertises. The primary stays
        // muxed in-band, so the main stream is untouched; a failed pass just
        // drops that one language from the picker. Native + multi-track only
        // (empty `extra_audio` otherwise). See [`crate::trickplay`].
        // Resumed VOD sessions on the grid preserve title-rooted PTS/tfdt via
        // `-output_ts_offset`, so from-0 renditions align at any resume offset;
        // off-grid copy-remuxes and live streams have no finite master and skip
        // the detached passes (`alt_audio_advertisable`).
        let mut audio_renditions_spawned = false;
        if crate::trickplay::alt_audio_enabled()
            && alt_audio_advertisable(grid.is_some(), false, &opts.media_kind)
            && let TranscodePlan::Transcode { extra_audio, .. } = &opts.plan
            && !extra_audio.is_empty()
        {
            self.spawn_audio_renditions(&session_id, &opts.input_path, &dir, extra_audio);
            audio_renditions_spawned = true;
        }

        let child = self
            .spawn_child(
                &session_id,
                &opts.input_path,
                &opts.plan,
                &dir,
                eff_start,
                keyframe_secs,
                false,
                opts.source_codec.as_deref(),
                opts.source_profile.as_deref(),
                opts.source_odd_size,
                0,
                opts.source_avg_kbps,
                opts.client_max_kbps,
                &opts.media_kind,
                eff_start_number,
                hls_secs,
            )
            .await
            .inspect_err(|_| self.abort_sidecars(&session_id))?;

        // Alternate-audio renditions for an `alt_audio` (hls.js) client: ONE
        // detached pass segments every extra track, seeked to the same `eff`
        // and stamped with the same ts offset as the main child, so hls.js
        // lines them up with the video even on a resumed session. Best-effort
        // like the passes above: a failure leaves only the in-band primary.
        if let TranscodePlan::Transcode { alt_audio, .. } = &opts.plan
            && !alt_audio.is_empty()
        {
            let args = crate::trickplay::audio_renditions_args(
                &opts.input_path,
                &dir.to_string_lossy(),
                alt_audio,
                crate::args::input_seek(eff_start, 0, keyframe_secs),
                crate::args::ALT_AUDIO_TS_OFFSET_SECS,
            );
            self.spawn_one_shot(&session_id, &dir, args, "web audio rendition");
        }

        let (ctl_tx, ctl_rx) = mpsc::unbounded_channel();
        let session = Session {
            info_kind: opts.media_kind,
            info_id: opts.media_id,
            sub: opts.sub,
            dir,
            started_at: now,
            last_seen: now,
            start_secs: eff_start,
            requested_start_secs: opts.start_secs,
            holders: 1,
            crash_junctions: Vec::new(),
            whole_title_playlist_served: false,
            finished: false,
            max_served_segment: None,
            announced: Default::default(),
            tolerant: false,
            repair_resume_secs: None,
            start_millis: 0,
            keyframe_secs,
            hls_secs,
            playlist_start_secs: None,
            backfill_segment: None,
            on_grid: grid.is_some(),
            start_number: eff_start_number,
            fill_missing_ts: false,
            restart_refused: false,
            restarts: 0,
            ctl: ctl_tx,
            _permit: Some(permit),
            preencoded: None,
            audio_renditions_spawned,
            plan: opts.plan,
            input_path: opts.input_path,
            source_codec: opts.source_codec,
            source_profile: opts.source_profile,
            source_odd_size: opts.source_odd_size,
            source_hdr: opts.source_hdr,
            hdr_variant: Arc::default(),
            source_avg_kbps: opts.source_avg_kbps,
            client_max_kbps: opts.client_max_kbps,
            duration_secs: opts.duration_secs,
            owner: opts.owner,
            device: opts.device,
            subtitle: opts.subtitle,
            subs,
            audio_tracks: opts.audio_tracks,
        };

        self.sessions
            .lock()
            .await
            .insert(session_id.clone(), session);
        self.spawn_supervisor(session_id.clone(), child, ctl_rx);
        Ok(session_id)
    }

    /// Count a grant coalesced onto session `id` as one more holder and return
    /// how many hold it now. `None` when the session is gone, or its last
    /// holder has left and it is being torn down. The grant is also a sign of
    /// life, so the idle reap does not take the session before the new
    /// client's first request.
    pub(super) async fn join(&self, id: &str) -> Option<u32> {
        let mut sessions = self.sessions.lock().await;
        let s = sessions.get_mut(id).filter(|s| s.holders > 0)?;
        s.holders += 1;
        s.last_seen = now_secs();
        Some(s.holders)
    }

    /// Push a session's last heartbeat `secs` into the past.
    #[cfg(test)]
    pub(crate) async fn age_for_test(&self, id: &str, secs: u64) {
        if let Some(s) = self.sessions.lock().await.get_mut(id) {
            s.last_seen = s.last_seen.saturating_sub(secs);
        }
    }

    /// Refresh a session's heartbeat. Returns `false` for an unknown id so the
    /// route can answer 404 — a client whose session was reaped must be able
    /// to detect the death instead of heart-beating a ghost forever.
    pub async fn heartbeat(&self, id: &str) -> bool {
        match self.sessions.lock().await.get_mut(id) {
            Some(s) => {
                s.last_seen = now_secs();
                true
            }
            None => false,
        }
    }

    /// The owner (verified principal sub) of a session. Outer `None` = no such
    /// session; `Some(None)` = the session exists but was created without a
    /// verified principal (Off/log posture).
    pub async fn session_owner(&self, id: &str) -> Option<Option<String>> {
        self.sessions.lock().await.get(id).map(|s| s.owner.clone())
    }

    /// The Dolby Vision record a session's copied video carries, if any.
    pub(crate) async fn copied_dolby_vision(&self, id: &str) -> Option<crate::dovi::DoviP8> {
        let guard = self.sessions.lock().await;
        guard.get(id)?.plan.copied_dolby_vision()
    }

    /// Seek: ask the supervisor to kill the current ffmpeg and respawn it with
    /// a new `-ss` offset (ffmpeg can't seek a live HLS encode in place). The
    /// supervisor — the sole owner of the Child — performs the kill, the dir
    /// clear, and the respawn, so the old process is provably dead before the
    /// new one writes into the dir (the old map-side `child.take()` found
    /// `None` in steady state and left the first ffmpeg racing the second).
    /// Returns `false` for an unknown session or a failed respawn.
    /// Where playback from `start_secs` begins on the native VOD manifest's
    /// ABSOLUTE segment grid: `(spawn secs, first segment number)`, so the
    /// synthesized `[0,total]` manifest references on-disk files one-for-one and
    /// AVPlayer's scrubber shows true position / full duration (`#EXT-X-START`
    /// carries the resume point).
    ///
    /// RE-ENCODE: `-force_key_frames` puts cuts on a clean grid, so quantize the
    /// seek DOWN to the segment grid and number it `⌊start/seg⌋`; playback is at
    /// most one segment early — imperceptible.
    ///
    /// COPY-remux: segments are cut at the source's RAGGED keyframes. The same
    /// `vod_manifest::copy_grid` the manifest uses maps the offset to
    /// (start_idx, base) on the full-title cut grid; we spawn `-ss base` +
    /// `-start_number start_idx` so the suffix segments land at their absolute
    /// slots, with the `-hls_time` that makes them the segments the manifest
    /// lists. `base` is a fractional keyframe PTS; stored truncated it would
    /// re-derive a SMALLER index (the helper picks the largest bound <= start),
    /// so the session keeps its CEIL — it sits in [base, next_bound) and
    /// round-trips to the same start_idx. ffmpeg is NOT given that: `-ss` with
    /// a stream copy starts on some keyframe before the seek point, often a
    /// GOP before `base`, so the spawn gets `base` itself (`keyframe_secs`) and
    /// the argv makes the copy start exactly there (see
    /// `args::COPY_SEEK_BACKOFF_SECS`), which is what the suffix list assumes.
    /// Needs a keyframe-cache HIT and a known duration (the manifest path needs
    /// both too); otherwise `None`: there is no grid, and the caller numbers
    /// freely against the on-disk (EVENT) playlist.
    pub(super) async fn grid_start(
        &self,
        plan: &TranscodePlan,
        input: &str,
        duration_secs: Option<i64>,
        start_secs: u64,
    ) -> Option<GridStart> {
        if start_secs == 0 {
            return Some(GridStart {
                secs: 0,
                number: 0,
                keyframe_secs: None,
                hls_secs: None,
            });
        }
        if plan.reencodes_video() {
            let n = start_secs / u64::from(crate::args::HLS_SEGMENT_SECS);
            return Some(GridStart {
                secs: n * u64::from(crate::args::HLS_SEGMENT_SECS),
                number: n,
                keyframe_secs: None,
                hls_secs: None,
            });
        }
        let total = duration_secs.filter(|d| *d > 0)? as f64;
        let kf = crate::keyframes::load(&self.cache_root, std::path::Path::new(input))
            .await
            .filter(|kf| !kf.is_empty())?;
        let grid = crate::vod_manifest::copy_grid(&kf, total, start_secs);
        let base = grid.starts[grid.first as usize];
        Some(
            self.copy_grid_start(input, grid.first, base, grid.hls_secs)
                .await,
        )
    }

    /// A copy that starts with segment `number`, on the keyframe at `base`.
    async fn copy_grid_start(
        &self,
        input: &str,
        number: u64,
        base: f64,
        hls_secs: f64,
    ) -> GridStart {
        // Segment 0 starts with the file, not on a keyframe to seek to; and a
        // file stamped before zero keeps the whole-second seek.
        let exact = number > 0
            && crate::keyframes::exact_seek_trusted(&self.cache_root, std::path::Path::new(input))
                .await;
        GridStart {
            secs: base.ceil() as u64,
            number,
            keyframe_secs: exact.then_some(base),
            hls_secs: off_default_hls_secs(hls_secs),
        }
    }

    /// Where a copy-remux restarts to write segment `index` of the playlist
    /// made for `playlist_start` (a backfill). Not [`grid_start`](Self::grid_start)
    /// from the segment's whole second: two segments can start within one
    /// second, and after the resume point the playlist's segments need not be
    /// the full-title ones (see `vod_manifest::copy_grid`). `None` without the
    /// keyframe map or the duration, or past the last segment.
    pub(super) async fn backfill_start(
        &self,
        input: &str,
        duration_secs: Option<i64>,
        playlist_start: u64,
        index: u64,
    ) -> Option<GridStart> {
        let total = duration_secs.filter(|d| *d > 0)? as f64;
        let kf = crate::keyframes::load(&self.cache_root, std::path::Path::new(input)).await?;
        let (base, hls_secs) =
            crate::vod_manifest::copy_segment_root(&kf, total, playlist_start, index)?;
        Some(self.copy_grid_start(input, index, base, hls_secs).await)
    }

    /// Title time, in seconds, of the first frame a session plays. A resume
    /// starts up to a segment before the offset the grant asked for (see
    /// `grid_start`), and a client that puts whole-title
    /// subtitles on the session's timeline needs the real one. `None` when it
    /// is not known: a copy-remux that does not seek to an exact keyframe begins
    /// at whichever one precedes the offset, and a crash moved the recorded start past
    /// what the playlist still begins with.
    pub async fn media_start_secs(&self, id: &str) -> Option<f64> {
        if let Some(start) = self.preencoded_start_secs(id).await {
            return Some(start);
        }
        let sessions = self.sessions.lock().await;
        let s = sessions.get(id).filter(|s| s.crash_junctions.is_empty())?;
        if s.start_secs == 0 || s.plan.reencodes_video() {
            return Some(s.start_secs as f64);
        }
        s.keyframe_secs
    }

    /// Produce a segment a native client asks for that the running encoder will
    /// never write: one before its first segment (a scrub back past the resume
    /// point) or far past its frontier (a jump ahead). The synthesized manifest
    /// lists the whole title, so these are legitimate requests; restart the
    /// encoder on that segment. Returns whether a backfill started.
    pub async fn backfill(&self, id: &str, index: u64) -> bool {
        let Some((dir, first, plan, input, duration, playlist_start)) =
            self.sessions.lock().await.get(id).and_then(|s| {
                s.on_grid.then(|| {
                    (
                        s.dir.clone(),
                        s.start_number,
                        s.plan.clone(),
                        s.input_path.clone(),
                        s.duration_secs,
                        s.playlist_start_secs.unwrap_or(s.start_secs),
                    )
                })
            })
        else {
            return false;
        };
        let frontier = max_segment_index(&dir)
            .await
            .map_or(first, |m| m.max(first));
        if index >= first && index <= frontier + BACKFILL_AHEAD_SEGMENTS {
            return false;
        }
        // A copy-remux restarts on the keyframe the CLIENT's playlist starts
        // the segment on (see backfill_start); the lookup here only refuses a
        // segment that playlist does not have.
        let copy = !plan.reencodes_video();
        if copy
            && self
                .backfill_start(&input, duration, playlist_start, index)
                .await
                .is_none()
        {
            return false;
        }
        if !self.backfilling.lock().await.insert(id.to_string()) {
            return false; // another request's backfill is already re-encoding
        }
        tracing::info!(session = %id, segment = index, "backfilling a segment off the encoder's range");
        let started = if copy {
            self.restart(id, |s| s.backfill_segment = Some(index)).await
        } else {
            self.seek(id, index * u64::from(crate::args::HLS_SEGMENT_SECS))
                .await
        };
        self.backfilling.lock().await.remove(id);
        started
    }

    pub async fn seek(&self, id: &str, to_secs: u64) -> bool {
        if let Some(done) = self.preencoded_seek(id, to_secs).await {
            return done;
        }
        self.restart(id, |s| {
            s.start_secs = to_secs;
            // The client asked for another timeline and reads its playlist again.
            s.playlist_start_secs = None;
            s.backfill_segment = None;
        })
        .await
    }

    /// Have the supervisor restart the session's ffmpeg once `change` has said
    /// where (see [`respawn`](Self::respawn)); whether the new child started.
    pub(super) async fn restart(&self, id: &str, change: impl FnOnce(&mut Session)) -> bool {
        let ctl = {
            let mut guard = self.sessions.lock().await;
            let Some(s) = guard.get_mut(id) else {
                return false;
            };
            change(s);
            s.last_seen = now_secs();
            s.ctl.clone()
        };
        // Send + await OUTSIDE the map lock: the supervisor takes the lock to
        // snapshot respawn params, so holding it here would deadlock.
        let (ack_tx, ack_rx) = oneshot::channel();
        if ctl.send(SessionCmd::Restart { ack: ack_tx }).is_err() {
            return false; // supervisor already exited (session torn down)
        }
        matches!(
            tokio::time::timeout(CTL_ACK_TIMEOUT, ack_rx).await,
            Ok(Ok(true))
        )
    }

    pub(super) fn track_sidecar(&self, session_id: &str, task: tokio::task::JoinHandle<()>) {
        let mut tasks = self.sidecar_tasks.lock().unwrap_or_else(|e| e.into_inner());
        tasks
            .entry(session_id.to_string())
            .or_default()
            .push(task.abort_handle());
    }

    /// Wait briefly for this child's stderr reader to finish. Without a
    /// conclusive diagnosis keep the normal bounded restart behavior.
    pub(super) async fn child_failure(&self, id: &str) -> ChildFailure {
        let watch = self
            .stderr_watch
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id);
        let Some(StderrWatch { reader, tail }) = watch else {
            return ChildFailure::Other;
        };
        match tokio::time::timeout(STDERR_DRAIN_TIMEOUT, reader).await {
            Ok(Ok(())) if tail.missing_vulkan.load(Ordering::Relaxed) => {
                ChildFailure::MissingVulkan
            }
            Ok(Ok(())) if tail.died_of_damage() => ChildFailure::Damage,
            _ => ChildFailure::Other,
        }
    }

    pub(super) fn abort_sidecars(&self, session_id: &str) {
        self.stderr_watch
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id);
        let tasks = self
            .sidecar_tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id);
        for task in tasks.into_iter().flatten() {
            task.abort();
        }
    }

    /// A client's stop: give up ONE holder of the session, and tear it down
    /// (see [`stop`](Self::stop)) only when that was the last. Identical grants
    /// share a session (see [`start`](Self::start)), so two players the
    /// principal does not tell apart hold the same id; stopping it outright
    /// when one closed its player ended the film on the other. A session with
    /// a single holder is torn down at once, so its slot frees as before. A
    /// holder that never stops is not waited for: the idle reap ends the
    /// session once nobody heartbeats or pulls from it. Idempotent for an
    /// unknown id.
    pub async fn release(&self, id: &str) {
        {
            let mut sessions = self.sessions.lock().await;
            if let Some(s) = sessions.get_mut(id) {
                s.holders = s.holders.saturating_sub(1);
                if s.holders > 0 {
                    tracing::info!(
                        session = %id,
                        holders = s.holders,
                        "a holder stopped; the session stays for the others"
                    );
                    return;
                }
            }
        }
        self.stop(id).await;
    }

    /// Stop and remove a session whatever its holders (a supersede, the idle
    /// reap, an admin): SIGTERM, then SIGKILL after a grace period, then
    /// remove the tmpdir. Idempotent. Mirrors `stopRemuxSession`.
    pub async fn stop(&self, id: &str) {
        self.abort_sidecars(id);
        let removed = self.sessions.lock().await.remove(id);
        let Some(s) = removed else { return };
        // Ask the supervisor (sole Child owner) to kill the real ffmpeg and
        // confirm it is dead BEFORE removing the dir — removing first would let
        // a still-running encoder recreate segments (or pin tmpfs space via its
        // open fds). A send/recv failure means the supervisor already exited,
        // i.e. the process is already reaped.
        let (ack_tx, ack_rx) = oneshot::channel();
        if s.ctl.send(SessionCmd::Shutdown { ack: ack_tx }).is_ok() {
            let _ = tokio::time::timeout(CTL_ACK_TIMEOUT, ack_rx).await;
        }
        remove_dir_logged(&s.dir, id, "stop").await;
        // Permit drops with `s` here, freeing the concurrency slot.
    }

    /// Inventory of live sessions (§4.5 phase 7).
    pub async fn list(&self) -> Vec<SessionInfo> {
        self.sessions
            .lock()
            .await
            .iter()
            .map(|(id, s)| s.info(id))
            .collect()
    }
}
