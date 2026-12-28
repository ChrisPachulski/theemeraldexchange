//! HLS media playlist serving and native or trick-play master playlist synthesis.

use super::*;

impl SessionManager {
    /// The session's on-disk media playlist as it may be SERVED: with
    /// `#EXT-X-ENDLIST` only once the main child has finished the title.
    ///
    /// An ffmpeg that dies mid-title (a damaged packet, any crash) still
    /// closes its playlist with `#EXT-X-ENDLIST` on the way out. Until the
    /// supervisor has seen the exit and repaired or respawned, that is what
    /// is on disk, and a client that reads it takes the film for finished at
    /// the point of the crash: hls.js stops re-reading the playlist for good.
    /// The window is short on an idle box and seconds long on a loaded one.
    /// So the end marker is withheld until the title really has ended; a
    /// client that reads the playlist a moment too early just reads it again.
    ///
    /// `None` = unknown session; `Some(Err)` = the playlist is not written yet.
    pub async fn media_playlist(&self, id: &str) -> Option<std::io::Result<Vec<u8>>> {
        let (path, finished, copy) = {
            let guard = self.sessions.lock().await;
            let s = guard.get(id)?;
            let copy = (!s.finished && s.repairable_copy() && !s.whole_title_playlist_served)
                .then(|| (s.announced.clone(), s.start_number, s.max_served_segment));
            (s.manifest_path(), s.finished, copy)
        };
        if let Some((announced, first, fetched)) = copy {
            let mut last = announced.lock().await;
            return Some(
                tokio::fs::read_to_string(path)
                    .await
                    .and_then(|text| publication::copy_view(text, first, fetched, &mut last)),
            );
        }
        Some(tokio::fs::read(&path).await.map(|bytes| {
            if finished {
                bytes
            } else {
                without_endlist(bytes)
            }
        }))
    }

    /// Path to a session's playlist, if it exists in the map.
    pub async fn manifest_path(&self, id: &str) -> Option<PathBuf> {
        self.sessions
            .lock()
            .await
            .get(id)
            .map(|s| s.manifest_path())
    }

    /// Build a complete VOD playlist for `id`, for serving to native (AVPlayer)
    /// clients instead of the growing on-disk EVENT playlist (which AVKit renders
    /// as a live stream). `None` when the session is unknown, has no known
    /// duration, is not `on_grid`, or is a COPY-remux whose keyframe map is not
    /// cached yet — callers then fall back to the on-disk playlist.
    ///
    /// A RE-ENCODE has uniform `HLS_SEGMENT_SECS` segments: `-force_key_frames`
    /// pins a keyframe (and thus a segment cut) to every boundary, so its list
    /// follows from the duration alone. A COPY-remux — HEVC→fMP4 or H264→TS —
    /// has nothing to force: ffmpeg cuts at the SOURCE's own keyframes, yielding
    /// ragged, variable-length segments (a 43-min HEVC copy produces ~587
    /// uneven segments, not the `ceil(dur/2)`=1304 uniform ones). A list that
    /// disagrees with the real files on count or per-segment `EXTINF` makes
    /// AVPlayer abort with `CoreMediaErrorDomain -4`, so a copy's list is made
    /// from the title's keyframe map, which gives the cuts ffmpeg makes
    /// (`vod_manifest::synthesize_copy`). When that map is not cached this
    /// returns `None` and reads it in the background for the next play.
    pub async fn vod_manifest(&self, id: &str) -> Option<String> {
        // A pre-encoded session serves its entry's real, finished playlist.
        if let Some(playlist) = self.preencoded_manifest(id, true).await {
            return Some(playlist);
        }
        // Snapshot what synthesis needs, then drop the map lock — the copy path
        // touches the keyframe cache (disk IO) and must not hold it across that.
        let (reencodes, fmp4, duration_opt, start_secs, input_path, junctions, on_grid) = {
            let guard = self.sessions.lock().await;
            let s = guard.get(id)?;
            let fmp4 = matches!(
                &s.plan,
                TranscodePlan::Transcode {
                    segment_format: SegmentFormat::Fmp4,
                    ..
                }
            );
            (
                s.plan.reencodes_video(),
                fmp4,
                s.duration_secs.filter(|d| *d > 0),
                // A playlist already handed out is made for the same offset
                // again, whatever a backfill has done to the encoder since.
                s.playlist_start_secs.unwrap_or(s.start_secs),
                s.input_path.clone(),
                s.crash_junctions.clone(),
                s.on_grid,
            )
        };
        if !on_grid {
            return None;
        }
        let duration = duration_opt? as f64;
        let mark =
            |m: Option<String>| m.map(|m| crate::vod_manifest::mark_discontinuities(m, &junctions));

        if reencodes {
            // RE-ENCODE: `-force_key_frames` makes segments uniform, so the list
            // is derivable from the duration alone.
            return mark(crate::vod_manifest::synthesize(duration, start_secs, fmp4));
        }

        // COPY-remux: segments are cut at the SOURCE's own (irregular) keyframes,
        // so the finite VOD list can only come from the keyframe map. On a cache
        // HIT, synthesize a real scrubber; on a MISS, return None (caller serves
        // the on-disk EVENT playlist) and warm the cache in the background so the
        // next play is a scrubber from 0:00 instead of "live". The hot path NEVER
        // blocks — first-play scrubbing is handled ahead of time by the browse
        // prewarm (media-core fires `POST /api/transcode/warm` for the continue
        // episode on detail open), using the seconds the user spends on the detail
        // page so the cache is hot by the time Play is pressed.
        match crate::keyframes::load(&self.cache_root, std::path::Path::new(&input_path)).await {
            Some(kf) => {
                let list = mark(crate::vod_manifest::synthesize_copy(
                    &kf, duration, start_secs, fmp4,
                ));
                if list.is_some()
                    && let Some(s) = self.sessions.lock().await.get_mut(id)
                {
                    s.whole_title_playlist_served = true;
                    s.playlist_start_secs.get_or_insert(start_secs);
                }
                list
            }
            None => {
                self.spawn_keyframe_warm(input_path);
                None
            }
        }
    }

    /// Build the trick-play MASTER playlist for `id` (native + re-encode only),
    /// or `None` when the session is unknown, is a COPY-remux, or has no known
    /// duration — the caller then serves the plain (synthesized) media playlist.
    ///
    /// Gated identically to [`vod_manifest`](Self::vod_manifest)'s re-encode
    /// branch: only a RE-ENCODE session gets uniform, keyframe-aligned segments
    /// and a thumbnail rendition (the sampling pass in
    /// `spawn_trickplay_thumbs` runs on the same
    /// gate). The env flag itself is checked in the route so this stays a pure
    /// data transform. `RESOLUTION` is omitted rather than fabricated (the source
    /// aspect isn't carried here); the variant plays fine without it.
    pub async fn trickplay_master(&self, id: &str) -> Option<String> {
        let (bandwidth_bps, subtitle, audio, codecs) = {
            let guard = self.sessions.lock().await;
            let s = guard.get(id)?;
            // The video child is either a finished pre-encode or is
            // synthesized for an on-grid live transcode. Off-grid live
            // transcodes keep their growing media playlist instead.
            if !s.plan.reencodes_video()
                || (!s.on_grid && !s.is_preencoded())
                || !s
                    .duration_secs
                    .is_some_and(|d| crate::vod_manifest::usable_duration(d as f64))
            {
                return None;
            }
            // Advertise the source's average bitrate as the variant BANDWIDTH (a
            // required attribute); fall back to a sane default when the grant
            // didn't carry one.
            let bandwidth_bps = s
                .source_avg_kbps
                .map(|kbps| kbps.saturating_mul(1000))
                .unwrap_or(6_000_000);
            (
                bandwidth_bps,
                (s.subtitle.clone(), s.subs.clone(), s.dir.clone()),
                s.alt_audio_renditions(),
                // `Some` only for an HEVC/AV1 re-encode; an H.264 session's
                // master stays byte-identical.
                crate::codec_string::variant_codecs(&s.plan, &s.audio_tracks),
            )
        };
        let mut subtitles = Self::advertisable_subtitles(subtitle).await;
        if let Some((key, picture)) = self.native_picture_for_master(id).await {
            let complete = crate::subs_manifest::track_playlist_name(&key);
            subtitles.retain(|track| track.uri != complete);
            subtitles.push(picture);
        }
        // The I-frame rendition is real here (re-encode ⇒ the thumbnail pass runs
        // on the same gate). Alternate audio joins it when the flag is on.
        Some(crate::codec_string::with_codecs(
            crate::trickplay::master(bandwidth_bps, None, true, &subtitles, &audio),
            codecs.as_deref(),
        ))
    }

    /// Build the MASTER playlist for a NATIVE session that needs one for a
    /// subtitle and/or an alternate-audio group but is NOT served by
    /// [`trickplay_master`](Self::trickplay_master) (i.e. a copy-remux, or a
    /// re-encode with trick-play disabled). Returns `None` when the session has
    /// neither a sidecar subtitle nor any advertised audio rendition, or when the
    /// finite VOD `media.m3u8` won't resolve (copy-remux without a keyframe
    /// cache) — the caller then falls through to the plain media playlist.
    /// So it does for an HDR copy whose video cannot be declared in full.
    /// Served to NATIVE clients only; web keeps the EVENT playlist + `<track>`.
    pub async fn native_master(&self, id: &str) -> Option<String> {
        let native_picture = self.native_picture_for_master(id).await;
        let has_native_picture = native_picture.is_some();
        let (subtitle, audio, bandwidth_bps, codecs, hdr_copy) = {
            let guard = self.sessions.lock().await;
            let s = guard.get(id)?;
            let has_subtitles =
                s.subtitle.is_some() || s.subs.pending() || !s.subs.ready().is_empty();
            let audio = s.alt_audio_renditions();
            // No rendition group to advertise ⇒ no master; fall through to the
            // plain media playlist (unchanged serving path).
            if !has_subtitles && audio.is_empty() && !has_native_picture {
                return None;
            }
            // An HDR copy gets a master only with its video declared.
            // AVPlayer takes a variant with no VIDEO-RANGE for SDR and fails
            // the item once the init segment says PQ (CoreMediaErrorDomain
            // -12927); it plays the variant with VIDEO-RANGE, FRAME-RATE and
            // CODECS (see [`crate::hdr_master`]). The video's part is read
            // from the source below; the audio's is known here. Without all
            // of it there is no master: the plain media playlist makes no
            // claim to contradict, and it plays. A Dolby Vision copy over
            // an HDR10 base names its record beside that; one over an HLG
            // base stays without a master, no real player having shown what
            // it takes.
            let hdr_copy = if s.source_hdr && !s.plan.reencodes_video() {
                if !self.hdr_master {
                    return None;
                }
                let dolby_vision = match s.plan.copied_dolby_vision() {
                    Some(dv) => Some(crate::hdr_master::dolby_vision_entry(dv)?),
                    None => None,
                };
                Some((
                    s.hdr_variant.clone(),
                    s.input_path.clone(),
                    crate::codec_string::audio_codecs(&s.plan, &s.audio_tracks)?,
                    dolby_vision,
                ))
            } else {
                None
            };
            let bandwidth_bps = s
                .source_avg_kbps
                .map(|kbps| kbps.saturating_mul(1000))
                .unwrap_or(6_000_000);
            let codecs = crate::codec_string::variant_codecs(&s.plan, &s.audio_tracks);
            (
                (s.subtitle.clone(), s.subs.clone(), s.dir.clone()),
                audio,
                bandwidth_bps,
                codecs,
                hdr_copy,
            )
        };
        let mut subtitles = Self::advertisable_subtitles(subtitle).await;
        if let Some((key, picture)) = native_picture {
            let complete = crate::subs_manifest::track_playlist_name(&key);
            subtitles.retain(|track| track.uri != complete);
            subtitles.push(picture);
        }
        // Subtitles that are not extracted yet leave nothing to advertise:
        // same fall-through as a session that never had any.
        if subtitles.is_empty() && audio.is_empty() {
            return None;
        }
        // The master's variant points at media.m3u8, which serves vod_manifest —
        // only advertise the master when that will actually resolve. No I-frame
        // rendition: this path has no thumbnail pass (copy-remux / trick-play off).
        if self.vod_manifest(id).await.is_none() && !has_native_picture {
            return None;
        }
        let master = crate::trickplay::master(bandwidth_bps, None, false, &subtitles, &audio);
        let Some((variant, input, audio_codecs, dolby_vision)) = hdr_copy else {
            return Some(crate::codec_string::with_codecs(master, codecs.as_deref()));
        };
        // One header read per session, by the first master a native client
        // asks for; a failed one is not retried.
        let variant = variant
            .get_or_init(|| crate::hdr_master::probe(&self.ffmpeg_bin, &input))
            .await
            .as_ref()?;
        variant.declare(master, &audio_codecs, dolby_vision.as_deref())
    }

    /// The subtitle renditions a master may list: those whose file EXISTS at
    /// this moment. A master must never advertise a rendition the player
    /// cannot fetch yet: tvOS auto-selects it and AVPlayer then will not start
    /// the item at all (it sits at 0:00 retrying the file).
    ///
    /// Only while this session's extraction is still running and nothing is
    /// ready does the master wait, up to [`MASTER_SUBTITLE_WAIT`], as it always
    /// has: a small file finishes inside that and gets its subtitles on the
    /// first play. Tracks that land later are in [`crate::subcache`] for the
    /// next play, and in the session's track list for a web player now.
    ///
    /// Prepared tracks each get their own rendition; a session that has only
    /// the single `subtitles.vtt` (its cues were empty, or it predates the
    /// manifest cache) advertises that one as before.
    pub(super) async fn advertisable_subtitles(
        (legacy, subs, dir): (Option<SidecarSubtitle>, Arc<SessionSubs>, PathBuf),
    ) -> Vec<SubtitleRendition> {
        let sidecar = dir.join(SIDECAR_SUBTITLE_NAME);
        let mut waited = Duration::ZERO;
        loop {
            let mut ready = Vec::new();
            for offer in subs.ready() {
                // Native HLS clients can keep the initial master for the whole
                // title. Only the web track list can replace an opening track.
                if crate::subs::offer::full_key_for_opening_preview(&offer.key).is_some() {
                    continue;
                }
                if tokio::fs::try_exists(dir.join(track_file_name(&offer.key)))
                    .await
                    .unwrap_or(false)
                {
                    ready.push(offer);
                }
            }
            if !ready.is_empty() {
                return crate::subs_manifest::renditions(&ready);
            }
            if let Some(legacy) = &legacy
                && tokio::fs::try_exists(&sidecar).await.unwrap_or(false)
            {
                return vec![crate::subs_manifest::sidecar_rendition(legacy)];
            }
            if !subs.pending() || waited >= MASTER_SUBTITLE_WAIT {
                return Vec::new();
            }
            tokio::time::sleep(MASTER_SUBTITLE_POLL).await;
            waited += MASTER_SUBTITLE_POLL;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn native_master_waits_only_for_an_unfinished_track() {
        let directory = tempfile::tempdir().unwrap();
        let subs = Arc::new(SessionSubs::default());
        let mut track = Offer {
            key: "opening-ocr-3".into(),
            language: Some("eng".into()),
            title: None,
            forced: true,
            sdh: false,
            source: "ocr",
            shifted: false,
        };
        std::fs::write(
            directory.path().join(track_file_name(&track.key)),
            "WEBVTT\n",
        )
        .unwrap();
        subs.add(track.clone());
        let input = || (None, subs.clone(), directory.path().to_owned());
        subs.pending
            .store(true, std::sync::atomic::Ordering::Release);
        let awaiting_track = tokio::time::Instant::now();
        assert!(
            SessionManager::advertisable_subtitles(input())
                .await
                .is_empty()
        );

        assert!(awaiting_track.elapsed() >= MASTER_SUBTITLE_WAIT);

        track.key = "ocr-3".into();
        std::fs::write(
            directory.path().join(track_file_name(&track.key)),
            "WEBVTT\n",
        )
        .unwrap();
        subs.add(track);
        let ready = tokio::time::Instant::now();
        assert_eq!(
            SessionManager::advertisable_subtitles(input()).await.len(),
            1
        );
        assert_eq!(ready.elapsed(), Duration::ZERO);
    }
}
