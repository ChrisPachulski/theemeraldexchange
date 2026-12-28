//! The session-manager side of the pre-encode store.
//!
//! Compiled as a CHILD of [`crate::session`] (`#[path]` in session.rs) so it
//! can build a [`Session`] and reach the manager's private spawn helpers
//! without widening their visibility; session.rs itself only carries the
//! one-line hooks that call in here.
//!
//! A pre-encoded session is an ordinary entry in the session map — same id
//! shape, same owner, same heartbeat and idle reaping, same URLs — with three
//! differences:
//!
//! * no ffmpeg child and no supervisor (its control channel is closed);
//! * no concurrency [`Permit`](crate::concurrency::Permit): it does no work,
//!   so it is never counted against, or refused by, the transcode caps;
//! * its media files are read from the leased store entry. The session still
//!   owns a small scratch directory for what a play writes (browser thumbnail
//!   JPEGs, a subtitle extracted on demand); stopping or reaping the session
//!   removes THAT directory and drops the lease — the entry is never written
//!   to and never deleted by a session.

use std::path::PathBuf;
use std::sync::Arc;

use super::*;
use crate::preencode::store::{EntryKey, EntryLease, SourceIdentity, argv_fingerprint};
use crate::preencode::{Handle, LiveSpec, PlayMetrics, serve};

/// Stand-in for the output directory when an argv is built only to be hashed.
const OUT_PLACEHOLDER: &str = "{OUT}";

/// The store entry behind a pre-encoded session.
pub(super) struct Preencoded {
    lease: EntryLease,
    /// Where the client asked to start (a seek moves it). The entry always
    /// covers the title from 0; this only shapes the playlist view.
    resume_secs: u64,
}

impl Session {
    /// Directory a named asset of this session is read from. For a live
    /// session that is always the session directory. For a pre-encoded one,
    /// the encoder's outputs — and the sidecars the entry carries — come from
    /// the entry; everything else (and anything the entry lacks) from the
    /// session's own scratch directory.
    pub(super) fn asset_dir(&self, name: &str) -> PathBuf {
        let Some(pre) = &self.preencoded else {
            return self.dir.clone();
        };
        let meta = pre.lease.meta();
        let pipeline = name == "index.m3u8"
            || name == "init.mp4"
            || (name.starts_with("seg_") && (name.ends_with(".ts") || name.ends_with(".m4s")));
        let from_entry = pipeline
            || (name.starts_with("thumb_") && name.ends_with(".ts") && meta.has_thumbs)
            || (is_audio_rendition_asset(name) && meta.has_audio_renditions);
        if from_entry {
            pre.lease.dir().to_path_buf()
        } else {
            self.dir.clone()
        }
    }

    pub(super) fn is_preencoded(&self) -> bool {
        self.preencoded.is_some()
    }

    /// The offset to report for the session: the client's resume point for a
    /// pre-encoded session (whose `start_secs` is always 0, the entry's origin).
    pub(super) fn position_secs(&self) -> u64 {
        self.preencoded
            .as_ref()
            .map_or(self.start_secs, |p| p.resume_secs)
    }
}

impl SessionManager {
    /// Turn the pre-encode store on for this manager (chainable; tests).
    pub fn with_preencode(mut self, handle: Arc<Handle>) -> Self {
        self.preencode = Some(handle);
        self
    }

    /// Turn the pre-encode store on in place. `serve.rs` calls this once at
    /// boot, before the manager is cloned into the router and the worker.
    pub fn set_preencode(&mut self, handle: Arc<Handle>) {
        self.preencode = Some(handle);
    }

    /// The store handle, when the feature is on.
    pub fn preencode(&self) -> Option<&Arc<Handle>> {
        self.preencode.as_ref()
    }

    /// Play counters (always present; reported only when the feature is on).
    pub fn play_metrics(&self) -> &Arc<PlayMetrics> {
        &self.play_metrics
    }

    /// True for the store directory itself, so the boot sweep of the scratch
    /// root never deletes a store that was placed inside it.
    pub(super) fn is_preencode_dir(&self, path: &std::path::Path) -> bool {
        self.preencode
            .as_ref()
            .is_some_and(|h| h.store.root() == path)
    }

    /// The ffmpeg argv a live session would run for `spec` from the start of
    /// the title, writing into `out_dir`. This is the same computation as
    /// `SessionManager::spawn_child` for a fresh session (`-ss` and
    /// `-start_number` both 0): the worker runs it, and its hash is the store
    /// key, so a stored entry is by construction what a live session would
    /// have produced.
    pub fn live_argv(&self, spec: &LiveSpec<'_>, out_dir: &str) -> Vec<String> {
        let hw_decode =
            self.uses_full_hw_pipeline(spec.plan, spec.source_codec, spec.source_profile);
        ffmpeg_args_for(&ArgSpec {
            plan: spec.plan,
            input: spec.input,
            session_dir: out_dir,
            start_secs: 0,
            start_millis: 0,
            keyframe_secs: None,
            fill_missing_ts: false,
            source_odd_size: spec.source_odd_size,
            encoder: self.encoder,
            hw_decode,
            source_codec: spec.source_codec,
            media_kind: spec.media_kind,
            start_number: 0,
            source_avg_kbps: spec.source_avg_kbps,
            client_max_kbps: spec.client_max_kbps,
        })
    }

    /// The store key of `spec` for the source file as it is on disk now.
    /// `None` when the file cannot be stat'ed.
    pub async fn preencode_key(&self, spec: &LiveSpec<'_>) -> Option<EntryKey> {
        let source = SourceIdentity::of(spec.input).await?;
        let argv = self.live_argv(spec, OUT_PLACEHOLDER);
        Some(EntryKey {
            source,
            fingerprint: argv_fingerprint(&argv, spec.input, OUT_PLACEHOLDER),
        })
    }

    /// Does the plan need alternate-audio renditions beside the main stream
    /// (web `alt_audio`, or native `extra_audio` with the flag on)? Mirrors the
    /// two rendition passes in [`SessionManager::start`].
    pub fn plan_wants_audio_renditions(plan: &TranscodePlan) -> bool {
        let TranscodePlan::Transcode {
            extra_audio,
            alt_audio,
            ..
        } = plan
        else {
            return false;
        };
        !alt_audio.is_empty() || (crate::trickplay::alt_audio_enabled() && !extra_audio.is_empty())
    }

    /// The lookup at session start. On a hit, registers a session over the
    /// entry and returns its id; on any miss returns `None` and `start`
    /// carries on exactly as before.
    pub(super) async fn try_start_preencoded(&self, opts: &StartOpts) -> Option<SessionId> {
        let handle = self.preencode.as_ref()?;
        if !matches!(opts.plan, TranscodePlan::Transcode { .. }) {
            return None;
        }
        // Room filters are one listener's, and the argv names their file but
        // not what is in it: the key cannot tell two profiles apart.
        if opts.plan.room().is_some() {
            return None;
        }
        let key = self
            .preencode_key(&LiveSpec {
                plan: &opts.plan,
                input: &opts.input_path,
                source_codec: opts.source_codec.as_deref(),
                source_profile: opts.source_profile.as_deref(),
                source_odd_size: opts.source_odd_size,
                source_avg_kbps: opts.source_avg_kbps,
                client_max_kbps: opts.client_max_kbps,
                media_kind: &opts.media_kind,
            })
            .await?;
        let lease = handle.store.lookup(&key)?;
        // The renditions a master would advertise must be in the entry; an
        // entry encoded before the flag was on is a miss, not half a play.
        if Self::plan_wants_audio_renditions(&opts.plan) && !lease.meta().has_audio_renditions {
            return None;
        }
        // The entry directory was deleted behind the store's back.
        if !tokio::fs::try_exists(lease.dir().join("index.m3u8"))
            .await
            .unwrap_or(false)
        {
            let id = lease.id().to_string();
            drop(lease);
            handle.store.forget(&id);
            tracing::warn!(entry = %id, "pre-encoded entry is missing on disk; falling back to a live session");
            return None;
        }

        let now = now_secs();
        let session_id = format!(
            "tx:{}:{}:{}:{}-{}",
            sanitize(&opts.media_kind),
            opts.media_id,
            sanitize(&opts.sub),
            now,
            START_SEQ.fetch_add(1, Ordering::Relaxed),
        );
        let dir = self.tmp_root.join(sanitize(&session_id));
        if let Err(e) = tokio::fs::create_dir_all(&dir).await {
            tracing::warn!(session = %session_id, error = %e, "no scratch dir for a pre-encoded session; falling back to a live session");
            return None;
        }

        // Subtitles, and thumbnails the entry does not carry, are produced
        // exactly as for a live session: into the session's own dir, from the
        // subtitle cache or by a detached best-effort pass.
        let subs = self
            .spawn_session_subtitles(
                &session_id,
                &opts.input_path,
                &dir,
                opts.subtitle.as_ref(),
                &opts.subtitle_tracks,
            )
            .await;
        let has_thumbs = lease.meta().has_thumbs;
        if !has_thumbs && crate::trickplay::enabled() && opts.plan.reencodes_video() {
            self.spawn_trickplay_thumbs(&session_id, &opts.input_path, &dir);
        }

        tracing::info!(
            session = %session_id,
            entry = %lease.id(),
            media_kind = %opts.media_kind,
            media_id = opts.media_id,
            resume_secs = opts.start_secs,
            "serving pre-encoded title (no ffmpeg, no transcode slot)"
        );
        handle.store.persist_meta(lease.id());

        // No supervisor: the receiver is dropped at once, so a Shutdown/Restart
        // send fails immediately — which stop() already treats as "no process".
        let (ctl, _no_supervisor) = mpsc::unbounded_channel();
        let opts = opts.clone();
        let session = Session {
            info_kind: opts.media_kind,
            info_id: opts.media_id,
            sub: opts.sub,
            dir,
            started_at: now,
            last_seen: now,
            // The entry covers the title from 0; the resume point lives in
            // `preencoded` and only shapes the playlist.
            start_secs: 0,
            requested_start_secs: opts.start_secs,
            holders: 1,
            crash_junctions: Vec::new(),
            // Not on the synthesized grid: the entry's own playlist is served,
            // and there is never anything to backfill.
            on_grid: false,
            whole_title_playlist_served: false,
            finished: true,
            max_served_segment: None,
            announced: Default::default(),
            tolerant: false,
            repair_resume_secs: None,
            start_millis: 0,
            keyframe_secs: None,
            hls_secs: None,
            playlist_start_secs: None,
            backfill_segment: None,
            fill_missing_ts: false,
            restart_refused: false,
            start_number: 0,
            restarts: 0,
            ctl,
            _permit: None,
            preencoded: Some(Preencoded {
                lease,
                resume_secs: opts.start_secs,
            }),
            audio_renditions_spawned: true,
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
        Some(session_id)
    }

    /// True when `id` is a live session served from the store.
    pub async fn is_preencoded(&self, id: &str) -> bool {
        self.sessions
            .lock()
            .await
            .get(id)
            .is_some_and(Session::is_preencoded)
    }

    /// Entry directory + resume point of a pre-encoded session.
    async fn preencoded_view(&self, id: &str) -> Option<(PathBuf, u64)> {
        let guard = self.sessions.lock().await;
        let pre = guard.get(id)?.preencoded.as_ref()?;
        Some((pre.lease.dir().to_path_buf(), pre.resume_secs))
    }

    /// The media playlist of a pre-encoded session for a native (AVPlayer) or
    /// web (hls.js) client — see [`crate::preencode::serve`]. `None` for any
    /// other session, so callers fall through to the live path untouched.
    pub async fn preencoded_manifest(&self, id: &str, native: bool) -> Option<String> {
        let (dir, resume) = self.preencoded_view(id).await?;
        let text = tokio::fs::read_to_string(dir.join("index.m3u8"))
            .await
            .ok()?;
        Some(if native {
            serve::native_view(&text, resume)
        } else {
            serve::web_view(&text, resume)
        })
    }

    /// Title time at which a web play of a pre-encoded session begins: the
    /// start of the segment holding the resume point. `None` for any other
    /// session.
    pub(super) async fn preencoded_start_secs(&self, id: &str) -> Option<f64> {
        let (dir, resume) = self.preencoded_view(id).await?;
        let text = tokio::fs::read_to_string(dir.join("index.m3u8"))
            .await
            .ok()?;
        Some(serve::web_view_start_secs(&text, resume))
    }

    /// An alternate-audio rendition playlist as this session's client should
    /// see it. Unchanged for a live session, for a native client (full
    /// timeline) and for a play from the start; for a resumed web play it is
    /// cut to begin where the video view does.
    pub async fn preencoded_rendition_view(&self, id: &str, native: bool, body: String) -> String {
        if native {
            return body;
        }
        let Some((dir, resume)) = self.preencoded_view(id).await else {
            return body;
        };
        if resume == 0 {
            return body;
        }
        match tokio::fs::read_to_string(dir.join("index.m3u8")).await {
            Ok(video) => serve::rendition_view(&body, serve::web_view_start_secs(&video, resume)),
            Err(_) => body,
        }
    }

    /// Seek on a pre-encoded session: nothing to respawn — move the resume
    /// point (the next playlist fetch reflects it) and report success. `None`
    /// for any other session.
    pub(super) async fn preencoded_seek(&self, id: &str, to_secs: u64) -> Option<bool> {
        let mut guard = self.sessions.lock().await;
        let s = guard.get_mut(id)?;
        let pre = s.preencoded.as_mut()?;
        pre.resume_secs = to_secs;
        s.requested_start_secs = to_secs;
        s.last_seen = now_secs();
        Some(true)
    }
}
