//! Child process supervision, crash and damage recovery, scratch-full handling, and respawning.

use super::*;

impl SessionManager {
    /// Record that a client fetched main-pipeline segment `name` (anything
    /// else is ignored). A damage repair never replaces a fetched segment.
    pub async fn note_segment_served(&self, id: &str, name: &str) {
        let Some(idx) = segment_index(name) else {
            return;
        };
        if let Some(s) = self.sessions.lock().await.get_mut(id) {
            s.max_served_segment = Some(s.max_served_segment.map_or(idx, |m| m.max(idx)));
        }
    }

    /// A copy-remux child's muxer refused its FIRST packets: arrange for the
    /// crash respawn that follows to run the same stretch again, still as a
    /// stream copy, with missing video timestamps filled in
    /// (`args::FILL_MISSING_VIDEO_TS`). Returns true when it did.
    ///
    /// This is what a Matroska file with timestamps before zero does: its
    /// leading video packets arrive untimed, the muxer rejects them, and
    /// ffmpeg exits having listed one empty segment. Counting that segment as
    /// progress skipped the title's first seconds.
    ///
    /// ORDER OF THE TWO RECOVERIES. ffmpeg reports this refusal with the same
    /// "Invalid data found when processing input" a damaged packet gets, so
    /// [`begin_damage_repair`](Self::begin_damage_repair) would take it for
    /// damage and re-encode the whole title. This runs FIRST, where the exit
    /// is handled, and the repair stands down while a retry is pending. What tells the two apart is the playlist: a refused start
    /// lists only empty segments; damage is met after media was written. The
    /// retry happens once per session: if the copy dies again, with or
    /// without media, the damage repair takes it from there.
    ///
    /// The empty playlist is removed here, before the restart backoff, so a
    /// client polling meanwhile does not read its `#EXT-X-ENDLIST`.
    pub(super) async fn begin_untimed_retry(&self, id: &str) -> bool {
        let dir = {
            let guard = self.sessions.lock().await;
            let Some(s) = guard.get(id) else {
                return false;
            };
            if s.fill_missing_ts || s.tolerant || s.plan.reencodes_video() {
                return false;
            }
            s.dir.clone()
        };
        if !listed_only_empty_segments(&dir.join("index.m3u8")).await {
            return false;
        }
        {
            let mut guard = self.sessions.lock().await;
            let Some(s) = guard.get_mut(id) else {
                return false;
            };
            s.fill_missing_ts = true;
            s.restart_refused = true;
        }
        clear_pipeline_outputs(&dir, id).await;
        tracing::warn!(session = %id, "ffmpeg's muxer refused the first packets; starting over with missing video timestamps filled in");
        true
    }

    /// A copy-remux child died on a DAMAGED source packet: switch the session
    /// from copying to re-encoding and cut the damaged tail off its playlist,
    /// so the crash respawn that follows writes that stretch again, cleanly,
    /// instead of skipping it. Returns true when it did.
    ///
    /// One damaged packet used to end the film. ffmpeg exits at the first
    /// packet its bitstream filter rejects, listing the truncated segment and
    /// `#EXT-X-ENDLIST`; the respawn then resumed a whole segment later with
    /// the same argv and died the same way, while the damaged packets that
    /// had passed sat in the listed segments and stopped the browser with
    /// MEDIA_ERR_DECODE.
    ///
    /// A copy cannot be made safe: Chrome's decoders treat a damaged packet
    /// as fatal, and dropping the packets ffmpeg's bitstream filters can
    /// recognise (`h264_mp4toannexb,h264_metadata`) still left some that
    /// Chrome refused (tried on the rig). ffmpeg's own decoders conceal the
    /// damage, so the repair DECODES: from the damaged segment on, the
    /// session re-encodes video and audio and the output is clean. A healthy
    /// title never gets here and keeps its pure stream copy.
    ///
    /// Damage is taken from the child itself: a stderr line
    /// [`crate::args::is_damage_stderr_line`] recognises, or exit status
    /// [`crate::args::FFMPEG_EXIT_INVALID_DATA`]. The stderr line is what
    /// works everywhere: ffmpeg 5.1 (Debian bookworm, production) exits 1 for
    /// every error and only 6.x exits 183. Only a finite
    /// stream copy into MPEG-TS is repaired (an fMP4 playlist cannot change
    /// to MPEG-TS segments mid-way); everything else keeps the plain crash
    /// respawn.
    ///
    /// `damage_line` is [`Self::child_failure`] for the child that
    /// exited: its own stderr, read to the end, closing with a damage line.
    ///
    /// Called once, when the exit is seen, BEFORE the restart backoff, so a
    /// client polling the playlist meanwhile does not read `#EXT-X-ENDLIST`
    /// and take the film for finished.
    pub(super) async fn begin_damage_repair(
        &self,
        id: &str,
        exit_code: Option<i32>,
        damage_line: bool,
    ) -> bool {
        // A child killed by a signal (no exit status) did not die of what it
        // read, whatever it printed earlier.
        if exit_code.is_none() {
            return false;
        }
        let (
            dir,
            input,
            current_first,
            start_secs,
            start_millis,
            max_served,
            keyframe_secs,
            announced,
        ) = {
            let guard = self.sessions.lock().await;
            let Some(s) = guard.get(id) else {
                return false;
            };
            let damaged = damage_line || exit_code == Some(crate::args::FFMPEG_EXIT_INVALID_DATA);
            // A refused start is retried as a copy first (see
            // begin_untimed_retry). Repair applies to damage after media.
            if !damaged || !s.repairable_copy() {
                return false;
            }
            if s.whole_title_playlist_served {
                // The client's playlist announces the rest of the film on the
                // keyframe grid; 2 s re-encoded segments under those names
                // would play at the wrong positions. Plain crash respawn.
                tracing::warn!(
                    session = %id,
                    "source is damaged, but a client holds this session's whole-title playlist; not repairing"
                );
                return false;
            }
            (
                s.dir.clone(),
                s.input_path.clone(),
                s.start_number,
                s.start_secs,
                s.start_millis,
                s.max_served_segment,
                s.keyframe_secs,
                s.announced.clone(),
            )
        };
        let last = announced.lock().await;
        let playlist_path = dir.join("index.m3u8");
        let text = tokio::fs::read_to_string(&playlist_path)
            .await
            .unwrap_or_default();
        let cut = plan_damage_cut(&text, current_first, max_served.max(*last));
        let written = match &cut.playlist {
            Some(kept) => {
                let partial = dir.join("index.m3u8.repair");
                match tokio::fs::write(&partial, kept).await {
                    Ok(()) => tokio::fs::rename(&partial, &playlist_path).await,
                    Err(e) => Err(e),
                }
            }
            None => match tokio::fs::remove_file(&playlist_path).await {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            },
        };
        drop(last);
        if let Err(e) = written {
            tracing::warn!(session = %id, error = %e, "damage repair could not rewrite the playlist");
            return false;
        }
        let began = self
            .copy_began(id, &input, start_secs, start_millis, keyframe_secs)
            .await;
        let resume = began + cut.kept_secs;
        let mut guard = self.sessions.lock().await;
        let Some(s) = guard.get_mut(id) else {
            return false;
        };
        s.tolerant = true;
        s.repair_resume_secs = Some(resume);
        // The re-encoded segments are cut every HLS_SEGMENT_SECS, not at the
        // source's keyframes: serve the on-disk playlist from here on.
        s.on_grid = false;
        if let TranscodePlan::Transcode { video, audio, .. } = &mut s.plan {
            // No scale and no tone-map: a browser-safe copy needed neither.
            // The source's average bitrate still caps the ladder.
            *video = crate::plan::VideoOp::EncodeH264 {
                scale_to_height: None,
                tone_map: false,
                burn_subtitle_index: None,
                source_height: None,
            };
            if *audio == crate::plan::AudioOp::Copy {
                *audio = crate::plan::AudioOp::EncodeAac {
                    bitrate_kbps: crate::plan::DOWNMIX_AAC_BITRATE_KBPS,
                };
            }
        }
        tracing::warn!(
            session = %id,
            resume_secs = resume,
            "source is damaged; re-encoding from the damaged segment on"
        );
        // The session was admitted as a stream copy, which costs the CPU
        // nothing. From here it re-encodes: count it against the CPU cap by
        // the same rule a start uses (see `start`), so the cap that keeps
        // the box usable for everything else it runs sees the load. Never
        // refused: the film is already playing.
        let cpu = !self.uses_full_hw_pipeline(
            &s.plan,
            s.source_codec.as_deref(),
            s.source_profile.as_deref(),
        );
        if cpu && s._permit.as_mut().is_some_and(|p| !p.charge_cpu()) {
            let (_, cpu_active) = self.limiter.active();
            tracing::warn!(
                session = %id,
                cpu_active,
                max_cpu = self.limiter.caps().max_cpu,
                "no CPU transcode slot free for a damaged title's re-encode; it keeps playing over the cap"
            );
        }
        true
    }

    /// Title time of the first picture of a stream copy started at
    /// `start_secs` + `start_millis`.
    ///
    /// The copy began at the keyframe before the time it was asked for.
    /// Counting from that time instead would skip that much film and put every
    /// later subtitle out by it. A copy spawned with the exact seek began on
    /// that keyframe, by construction; asking ffmpeg with the whole second
    /// would name a different one (often a GOP earlier, see
    /// args::COPY_SEEK_BACKOFF_SECS).
    async fn copy_began(
        &self,
        id: &str,
        input: &str,
        start_secs: u64,
        start_millis: u32,
        keyframe_secs: Option<f64>,
    ) -> f64 {
        if let Some(keyframe) = keyframe_secs {
            return keyframe;
        }
        if start_secs == 0 && start_millis == 0 {
            return 0.0;
        }
        if let Some(began) =
            copy_start_secs(&self.ffmpeg_bin, input, start_secs, start_millis).await
        {
            return began;
        }
        // Not silent: from here the join may be off by up to one keyframe
        // interval (the copy began before the time it was asked for).
        tracing::warn!(
            session = %id,
            start_secs,
            "could not read where the copy began; resuming from the second it was asked for"
        );
        start_secs as f64 + f64::from(start_millis) / 1000.0
    }

    /// Whether the current ffmpeg's segments come out empty (see
    /// [`OutputWatch`]). Not asked of a live channel, whose segments are
    /// deleted as it goes.
    pub(super) async fn write_failed(
        &self,
        id: &str,
        watch: &mut OutputWatch,
        exited: bool,
    ) -> bool {
        let dir = match self.sessions.lock().await.get(id) {
            Some(s) if !crate::args::is_live_media_kind(&s.info_kind) => s.dir.clone(),
            _ => return false,
        };
        watch.write_failed(&dir, exited).await
    }

    /// Resolves once [`write_failed`](Self::write_failed) says so.
    async fn until_write_fails(&self, id: &str, watch: &mut OutputWatch) {
        let mut checks = tokio::time::interval(self.scratch.check_every);
        checks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        checks.tick().await;
        while !self.write_failed(id, watch, false).await {
            checks.tick().await;
        }
    }

    /// The (dead) ffmpeg's last segments never reached the disk: cut the
    /// playlist back to what did, remove the rest, and leave the session so
    /// that a crash respawn goes on from there. The segment before the first
    /// empty one is where the disk ran out, so it goes too unless a client has
    /// it. A client polling meanwhile sees the good segments, or "not ready".
    async fn cut_unwritten(&self, id: &str, watch: &OutputWatch) {
        let snapshot = self.sessions.lock().await.get(id).map(|s| {
            (
                s.dir.clone(),
                s.input_path.clone(),
                s.plan.reencodes_video(),
                s.start_number,
                (s.start_secs, s.start_millis, s.keyframe_secs),
                s.max_served_segment,
            )
        });
        let Some((dir, input, reencodes, first, started, served)) = snapshot else {
            return;
        };
        let path = dir.join("index.m3u8");
        let on_disk = tokio::fs::read_to_string(&path).await.unwrap_or_default();
        let text = if listed_segments(&on_disk).is_empty() {
            &watch.playlist
        } else {
            &on_disk
        };
        let mut entries = listed_segments(text);
        for (n, (line, ..)) in entries.iter().enumerate() {
            let name = text.lines().nth(*line).unwrap_or_default().trim();
            if is_empty_file(&dir.join(name)).await {
                entries.truncate(n);
                break;
            }
        }
        let keep = entries.len().saturating_sub(1);
        let cut = cut_playlist(text, &entries, keep, first, served);
        let kept = listed_segments(cut.playlist.as_deref().unwrap_or_default());
        let last_kept = kept.last().map(|e| e.1);

        // Files first: the playlist may need the room.
        if let Ok(mut rd) = tokio::fs::read_dir(&dir).await {
            while let Ok(Some(entry)) = rd.next_entry().await {
                let name = entry.file_name();
                let unwritten = match name.to_str().and_then(segment_index) {
                    Some(index) => last_kept.is_none_or(|last| index > last),
                    None => name == "init.mp4" && is_empty_file(&entry.path()).await,
                };
                if unwritten {
                    let _ = tokio::fs::remove_file(entry.path()).await;
                }
            }
        }
        let written = match &cut.playlist {
            None => match tokio::fs::remove_file(&path).await {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            },
            // A prefix of what is there needs no room.
            Some(text) if on_disk.starts_with(text.as_str()) => {
                match tokio::fs::OpenOptions::new().write(true).open(&path).await {
                    Ok(f) => f.set_len(text.len() as u64).await,
                    Err(e) => Err(e),
                }
            }
            Some(text) => tokio::fs::write(&path, text).await,
        };
        if let Err(e) = written {
            tracing::warn!(session = %id, error = %e, "could not cut the playlist back to what was written");
        }
        // A copy's segments are as long as its source's keyframes are apart:
        // go on from the time the kept ones end, a hair later so that ffmpeg
        // picks the keyframe there and not the one before.
        let (start_secs, start_millis, keyframe) = started;
        let resume = if reencodes || (start_secs == 0 && cut.kept_secs == 0.0) {
            None
        } else {
            let began = self
                .copy_began(id, &input, start_secs, start_millis, keyframe)
                .await;
            Some(began + cut.kept_secs + 0.05)
        };
        tracing::warn!(
            session = %id,
            kept_segments = kept.len(),
            "ffmpeg's segments are empty files: the scratch disk is full or failing"
        );
        if let Some(s) = self.sessions.lock().await.get_mut(id) {
            s.repair_resume_secs = resume;
            // It got further, so this is not a crash loop.
            if last_kept.is_some_and(|last| last >= first) {
                s.restarts = 0;
            }
        }
    }

    /// Whether the client of `id` still has segments ahead of the last one it
    /// fetched.
    async fn has_unplayed(&self, id: &str) -> bool {
        let (path, served) = match self.sessions.lock().await.get(id) {
            Some(s) => (s.manifest_path(), s.max_served_segment),
            None => return false,
        };
        let text = tokio::fs::read_to_string(path).await.unwrap_or_default();
        listed_segments(&text)
            .last()
            .is_some_and(|last| served.is_none_or(|s| last.1 > s))
    }

    /// Kill the current ffmpeg (if any) and respawn a fresh one for `id`.
    /// Used by the supervisor for both crash recovery and seek restarts; it is
    /// the ONLY respawn path, keeping the supervisor the sole Child owner.
    ///
    /// The resume position depends on `mode`:
    /// * [`RespawnMode::Seek`] — the session's `start_secs` was just set to
    ///   the seek target by `seek()`; honor it exactly.
    /// * [`RespawnMode::Crash`] — resume at the approximate FURTHEST-ENCODED
    ///   position (`spawn offset + segments_written × segment length`, derived
    ///   from the highest segment index in the session dir). Respawning at the
    ///   stale grant/seek offset silently rewound playback to the session's
    ///   start on every crash. A copy-remux on the grid, whose segments are as
    ///   long as the source's keyframes are apart, resumes instead on the
    ///   keyframe its playlist starts the next segment on (see
    ///   [`backfill_start`](Self::backfill_start)).
    ///
    /// Either way segment numbering continues from the furthest segment
    /// (`-start_number`), so numbering is MONOTONIC across respawns and a
    /// stale cached playlist can never alias an old segment name onto new
    /// media. The new spawn params are persisted to the session BEFORE the
    /// spawn so a further crash compounds from them and `SessionInfo` reports
    /// the real position.
    ///
    /// The session map is re-checked immediately before the dir is cleared AND
    /// again after the spawn, so a `stop()` racing this never has its removed
    /// dir recreated behind it (a leak on the bounded /scratch tmpfs) and never
    /// leaves an unsupervised encoder.
    pub(super) async fn respawn(&self, id: &str, mode: RespawnMode) -> Respawn {
        let (
            input,
            plan,
            dir,
            start_secs,
            source_codec,
            source_profile,
            source_odd_size,
            source_avg_kbps,
            client_max_kbps,
            media_kind,
            prev_number,
            duration_secs,
            repair_resume_secs,
            fill_missing_ts,
            retry_untimed,
            start_millis,
            prev_hls_secs,
            backfill,
            copy_playlist_start,
        ) = {
            let mut guard = self.sessions.lock().await;
            let Some(s) = guard.get_mut(id) else {
                return Respawn::Gone;
            };
            (
                s.input_path.clone(),
                s.plan.clone(),
                s.dir.clone(),
                s.start_secs,
                s.source_codec.clone(),
                s.source_profile.clone(),
                s.source_odd_size,
                s.source_avg_kbps,
                s.client_max_kbps,
                s.info_kind.clone(),
                s.start_number,
                s.duration_secs,
                s.repair_resume_secs,
                s.fill_missing_ts,
                // Decided when the exit was seen (begin_untimed_retry).
                s.restart_refused,
                s.start_millis,
                s.hls_secs,
                // A backfill names the playlist segment to start with; only
                // the restart it asked for may take it.
                match mode {
                    RespawnMode::Seek => s
                        .backfill_segment
                        .take()
                        .map(|index| (s.playlist_start_secs.unwrap_or(s.start_secs), index)),
                    RespawnMode::Crash => None,
                },
                // The offset the playlist of a copy on the grid is made for:
                // a crashed one goes on with that playlist's next segment.
                match mode {
                    RespawnMode::Crash if s.on_grid && !s.plan.reencodes_video() => {
                        Some(s.playlist_start_secs.unwrap_or(s.start_secs))
                    }
                    _ => None,
                },
            )
        };
        let crash = matches!(mode, RespawnMode::Crash);
        let retry_untimed = crash && retry_untimed;
        let mut keyframe_secs = None;
        let mut hls_secs = None;
        let mut crashed_playlist_start = None;
        let grid = if crash {
            None
        } else if let Some((playlist_start, index)) = backfill {
            self.backfill_start(&input, duration_secs, playlist_start, index)
                .await
        } else {
            self.grid_start(&plan, &input, duration_secs, start_secs)
                .await
        };
        let (start_arg, next_number, spawn_secs, on_grid) = if retry_untimed {
            // Nothing was written, so there is no position to resume from:
            // the same stretch again, numbered and cut as it was.
            hls_secs = prev_hls_secs;
            (prev_number, prev_number, start_secs, None)
        } else if crash {
            let (start_arg, next) = crash_resume(&dir, prev_number, id).await;
            // A copy's segments run from keyframe to keyframe, not every
            // HLS_SEGMENT_SECS: it goes on at the keyframe its playlist starts
            // segment `next` on, cut as a backfill of that segment is, so the
            // files stay the ones the playlist names.
            let copy = match copy_playlist_start {
                Some(playlist_start) => {
                    self.backfill_start(&input, duration_secs, playlist_start, next)
                        .await
                }
                None => None,
            };
            let spawn_secs = match copy {
                Some(g) => {
                    keyframe_secs = g.keyframe_secs;
                    hls_secs = g.hls_secs;
                    crashed_playlist_start = copy_playlist_start;
                    g.secs
                }
                // A damage repair resumes where the playlist it cut ends;
                // any other crash at the encoder frontier.
                None => repair_resume_secs.map_or_else(
                    || crash_resume_secs(start_secs, prev_number, next),
                    |at| at as u64,
                ),
            };
            (start_arg, next, spawn_secs, None)
        } else if let Some(g) = grid {
            // A seek lands on the same absolute grid the native manifest lists.
            keyframe_secs = g.keyframe_secs;
            hls_secs = g.hls_secs;
            (g.number, g.number, g.secs, Some(true))
        } else {
            // No grid (copy-remux without a keyframe map): number past
            // everything written so stale on-disk playlist entries can't alias
            // new media. Derive the furthest-written segment BEFORE clearing.
            let next = max_segment_index(&dir)
                .await
                .map_or(prev_number, |m| m.saturating_add(1).max(prev_number));
            (next, next, start_secs, Some(false))
        };
        // Whole milliseconds, rounded down so the frame at the join is kept. A
        // later crash of the same child counts on from the same fraction.
        let start_millis = match repair_resume_secs {
            // On its playlist's keyframe, which no fraction of a second names.
            _ if crashed_playlist_start.is_some() => 0,
            Some(at) if crash => (at.fract() * 1000.0) as u32,
            _ if crash => start_millis,
            _ => 0,
        };
        {
            let mut guard = self.sessions.lock().await;
            let Some(s) = guard.get_mut(id) else {
                return Respawn::Gone;
            };
            s.start_secs = spawn_secs;
            s.start_millis = start_millis;
            s.keyframe_secs = keyframe_secs;
            s.hls_secs = hls_secs;
            s.start_number = next_number;
            s.repair_resume_secs = None;
            s.restart_refused = false;
            s.finished = false;
            if retry_untimed {
                // Nothing was written: there is no seam to mark.
            } else if crash {
                s.crash_junctions.push(next_number);
            } else {
                s.crash_junctions.clear();
                s.announced = Default::default();
                s.max_served_segment = None;
            }
            if let Some(on_grid) = on_grid {
                s.on_grid = on_grid;
            }
            // `start_secs` has moved on, and the files written so far are
            // that playlist's: it is the one made from here on too.
            if let Some(playlist_start) = crashed_playlist_start {
                s.playlist_start_secs.get_or_insert(playlist_start);
            }
        }
        // A seek starts another timeline: clear the main pipeline's outputs so
        // the fresh ffmpeg writes against a clean playlist. Without this,
        // `append_list` re-writes index.m3u8 referencing new segments while the
        // player may still hold the old list — stale media on every restart.
        // (Numbering continuity is preserved by `-start_number` above, not by
        // keeping old files around.) A SELECTIVE clear (not a whole-dir wipe)
        // so the one-shot sidecar assets subtitles.vtt / thumb_* / audio_* —
        // which only start() produces and a respawn never regenerates —
        // survive the restart. A crash continues the same timeline, so it
        // appends instead (see crash_resume).
        if !crash || retry_untimed {
            clear_pipeline_outputs(&dir, id).await;
        }
        if let Err(e) = tokio::fs::create_dir_all(&dir).await {
            tracing::warn!(session = %id, error = %e, "failed to recreate session dir for respawn");
            return Respawn::Failed;
        }
        match self
            .spawn_child(
                id,
                &input,
                &plan,
                &dir,
                spawn_secs,
                keyframe_secs,
                fill_missing_ts,
                source_codec.as_deref(),
                source_profile.as_deref(),
                source_odd_size,
                start_millis,
                source_avg_kbps,
                client_max_kbps,
                &media_kind,
                start_arg,
                hls_secs,
            )
            .await
        {
            Ok(mut child) => {
                // A stop() may have removed the session while we spawned; kill
                // the fresh child and clean the recreated dir rather than
                // leaving either behind.
                if !self.sessions.lock().await.contains_key(id) {
                    kill_child(&mut child, id).await;
                    remove_dir_logged(&dir, id, "respawn raced stop").await;
                    return Respawn::Gone;
                }
                Respawn::Ok(child)
            }
            Err(e) => {
                tracing::warn!(session = %id, error = %e, "ffmpeg respawn failed");
                Respawn::Failed
            }
        }
    }

    /// Supervisor task: the SOLE owner of this session's ffmpeg child. It
    /// watches for an UNEXPECTED exit and restarts with exponential backoff up
    /// to [`MAX_RESTARTS`], and services [`SessionCmd`]s from `seek()`/`stop()`
    /// — which never touch a process directly — killing/respawning the child
    /// itself so a kill always reaches the real process.
    pub(super) fn spawn_supervisor(
        &self,
        id: SessionId,
        child: Child,
        mut ctl: mpsc::UnboundedReceiver<SessionCmd>,
    ) {
        let this = self.clone();
        tokio::spawn(async move {
            let mut slot = ChildSlot::Running(child);
            // When the CURRENT child was spawned, and how long the child that
            // most recently CRASHED had run. A long-enough run resets the
            // restart budget (see effective_restart_count); failed respawns
            // record ZERO so a permanently-broken respawn can never reset its
            // own budget into a retry livelock.
            let mut spawned_at = std::time::Instant::now();
            let mut last_run = Duration::ZERO;
            loop {
                slot = match slot {
                    ChildSlot::Running(mut child) => {
                        let mut watch = OutputWatch::default();
                        tokio::select! {
                            _ = this.until_write_fails(&id, &mut watch) => {
                                kill_child(&mut child, &id).await;
                                this.cut_unwritten(&id, &watch).await;
                                ChildSlot::ScratchFull
                            }
                            status = child.wait() => {
                                // A CLEAN exit (status 0) means ffmpeg reached
                                // EOF — the transcode is COMPLETE, not crashed.
                                // Restarting would re-run the whole title from
                                // seg_00000 and yank the segments the player is
                                // still draining; park instead and let the idle
                                // reaper (or a later seek) collect the session.
                                // But a full disk ends in a clean exit too.
                                if this.write_failed(&id, &mut watch, true).await {
                                    this.cut_unwritten(&id, &watch).await;
                                    ChildSlot::ScratchFull
                                } else if matches!(status.as_ref(), Ok(st) if st.success()) {
                                    tracing::info!(
                                        session = %id,
                                        "ffmpeg completed (clean exit); keeping segments for drain"
                                    );
                                    if let Some(s) = this.sessions.lock().await.get_mut(&id) {
                                        s.finished = true;
                                    }
                                    ChildSlot::Completed
                                } else {
                                    let code = status.as_ref().ok().and_then(|st| st.code());
                                    tracing::warn!(session = %id, ?code, "ffmpeg exited unexpectedly");
                                    // Before the backoff: see begin_damage_repair.
                                    // The order matters: a refused start
                                    // reads as damage too, and is retried as
                                    // a copy first (see begin_untimed_retry).
                                    // Like the repair, never on a signal kill.
                                    let failure = this.child_failure(&id).await;
                                    if code.is_some() && matches!(failure, ChildFailure::MissingVulkan) {
                                        tracing::warn!(session = %id, "Vulkan initialization failed; stopping Dolby Vision conversion");
                                        this.dolby_vision.lost_device();
                                        this.abort_sidecars(&id);
                                        let dir = this.sessions.lock().await.remove(&id).map(|session| session.dir);
                                        if let Some(dir) = dir {
                                            remove_dir_logged(&dir, &id, "Vulkan unavailable").await;
                                        }
                                        return;
                                    }
                                    let damage_line = matches!(failure, ChildFailure::Damage);
                                    if !(code.is_some() && this.begin_untimed_retry(&id).await) {
                                        this.begin_damage_repair(&id, code, damage_line).await;
                                    }
                                    last_run = spawned_at.elapsed();
                                    ChildSlot::Crashed
                                }
                            }
                            cmd = ctl.recv() => match cmd {
                                Some(SessionCmd::Restart { ack }) => {
                                    kill_child(&mut child, &id).await;
                                    match this.respawn(&id, RespawnMode::Seek).await {
                                        Respawn::Ok(new) => {
                                            let _ = ack.send(true);
                                            spawned_at = std::time::Instant::now();
                                            ChildSlot::Running(new)
                                        }
                                        Respawn::Failed => {
                                            let _ = ack.send(false);
                                            last_run = Duration::ZERO;
                                            ChildSlot::Crashed
                                        }
                                        Respawn::Gone => {
                                            let _ = ack.send(false);
                                            return;
                                        }
                                    }
                                }
                                Some(SessionCmd::Shutdown { ack }) => {
                                    kill_child(&mut child, &id).await;
                                    let _ = ack.send(());
                                    return;
                                }
                                // Session dropped without a Shutdown (defensive
                                // — stop() always sends one): don't orphan the
                                // encoder.
                                None => {
                                    kill_child(&mut child, &id).await;
                                    return;
                                }
                            }
                        }
                    }

                    // Transcode finished; nothing to watch. Only a command can
                    // change anything: a seek revives the session, a stop (or
                    // the session being dropped) ends it.
                    ChildSlot::Completed => match ctl.recv().await {
                        Some(SessionCmd::Restart { ack }) => {
                            match this.respawn(&id, RespawnMode::Seek).await {
                                Respawn::Ok(new) => {
                                    let _ = ack.send(true);
                                    spawned_at = std::time::Instant::now();
                                    ChildSlot::Running(new)
                                }
                                Respawn::Failed => {
                                    let _ = ack.send(false);
                                    last_run = Duration::ZERO;
                                    ChildSlot::Crashed
                                }
                                Respawn::Gone => {
                                    let _ = ack.send(false);
                                    return;
                                }
                            }
                        }
                        Some(SessionCmd::Shutdown { ack }) => {
                            let _ = ack.send(());
                            return;
                        }
                        None => return,
                    },

                    // The scratch disk took no more. Room comes back when a
                    // session somebody left is reaped (or this one is: stop()
                    // reaches it here). A client with segments still to play
                    // keeps its session however long that takes; one with
                    // none gets a 404 after a while and asks again.
                    ChildSlot::ScratchFull => {
                        let since = tokio::time::Instant::now();
                        let mut checks = tokio::time::interval(this.scratch.check_every);
                        loop {
                            tokio::select! {
                                _ = checks.tick() => {}
                                cmd = ctl.recv() => match cmd {
                                    Some(SessionCmd::Restart { ack }) => {
                                        match this.respawn(&id, RespawnMode::Seek).await {
                                            Respawn::Ok(new) => {
                                                let _ = ack.send(true);
                                                spawned_at = std::time::Instant::now();
                                                break ChildSlot::Running(new);
                                            }
                                            Respawn::Failed => {
                                                let _ = ack.send(false);
                                                last_run = Duration::ZERO;
                                                break ChildSlot::Crashed;
                                            }
                                            Respawn::Gone => {
                                                let _ = ack.send(false);
                                                return;
                                            }
                                        }
                                    }
                                    Some(SessionCmd::Shutdown { ack }) => {
                                        let _ = ack.send(());
                                        return;
                                    }
                                    None => return,
                                }
                            }
                            let dir = match this.sessions.lock().await.get(&id) {
                                Some(s) => s.dir.clone(),
                                None => return,
                            };
                            if (this.scratch.has_room)(&dir) {
                                last_run = Duration::ZERO;
                                break ChildSlot::Crashed;
                            }
                            if since.elapsed() >= this.scratch.give_up_after
                                && !this.has_unplayed(&id).await
                            {
                                tracing::warn!(
                                    session = %id,
                                    "the scratch disk stayed full; tearing down session"
                                );
                                this.sessions.lock().await.remove(&id);
                                remove_dir_logged(&dir, &id, "scratch-full teardown").await;
                                return;
                            }
                        }
                    }

                    // Crashed (or a respawn failed): retry with backoff under
                    // the restart cap, or tear the session down at the cap — a
                    // childless session must never sit idle holding its Permit.
                    ChildSlot::Crashed => {
                        let attempt = {
                            let mut guard = this.sessions.lock().await;
                            let Some(s) = guard.get_mut(&id) else { return };
                            // A sustained healthy run before this crash resets
                            // the budget: only consecutive short-lived children
                            // (a real crash-loop) accumulate toward the cap.
                            let reset = effective_restart_count(s.restarts, last_run);
                            if reset != s.restarts {
                                tracing::info!(
                                    session = %id,
                                    ran_secs = last_run.as_secs(),
                                    "child ran healthily before crashing; resetting restart budget"
                                );
                                s.restarts = reset;
                            }
                            if s.restarts >= MAX_RESTARTS {
                                tracing::warn!(
                                    session = %id,
                                    "ffmpeg exceeded restart cap; tearing down session"
                                );
                                let dir = s.dir.clone();
                                guard.remove(&id);
                                drop(guard);
                                remove_dir_logged(&dir, &id, "restart-cap teardown").await;
                                return;
                            }
                            s.restarts += 1;
                            s.restarts
                        };
                        // Consume the run measurement: a failed RESPAWN below
                        // re-enters this branch and must not reuse it.
                        last_run = Duration::ZERO;
                        // Exponential backoff: 100ms * 2^(attempt-1), capped at
                        // ~2s — but stay responsive to commands while waiting.
                        let backoff = Duration::from_millis(
                            100u64.saturating_mul(1 << (attempt - 1)).min(2_000),
                        );
                        tracing::warn!(session = %id, attempt, ?backoff, "restarting ffmpeg with backoff");
                        let mut pending_ack: Option<oneshot::Sender<bool>> = None;
                        tokio::select! {
                            _ = tokio::time::sleep(backoff) => {}
                            cmd = ctl.recv() => match cmd {
                                // A seek during backoff: respawn immediately
                                // (below) and ack with the outcome.
                                Some(SessionCmd::Restart { ack }) => pending_ack = Some(ack),
                                Some(SessionCmd::Shutdown { ack }) => {
                                    let _ = ack.send(());
                                    return;
                                }
                                None => return,
                            }
                        }
                        // A seek that landed during the backoff already updated
                        // start_secs to its target — honor it. A plain crash
                        // recovery resumes at the furthest-encoded position.
                        let mode = if pending_ack.is_some() {
                            RespawnMode::Seek
                        } else {
                            RespawnMode::Crash
                        };
                        let outcome = this.respawn(&id, mode).await;
                        if let Some(ack) = pending_ack {
                            let _ = ack.send(matches!(outcome, Respawn::Ok(_)));
                        }
                        match outcome {
                            Respawn::Ok(new) => {
                                spawned_at = std::time::Instant::now();
                                ChildSlot::Running(new)
                            }
                            Respawn::Failed => ChildSlot::Crashed,
                            Respawn::Gone => return,
                        }
                    }
                };
            }
        });
    }
}
