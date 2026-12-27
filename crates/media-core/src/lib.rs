//! media-core (M3) — The Emerald Exchange Rust library server.
//!
//! Scans local media roots, owns `media.db`, and serves a direct-play
//! library + watch state to Hono over the internal-principal boundary
//! (§4 Hybrid D). Hono proxies `/api/media/*`; media-core never speaks to
//! the SPA directly. ffprobe (and ffmpeg, for a configured Whisper CLI) are
//! runtime deps invoked via `tokio::process::Command` — no FFI bindings.
//! Artwork is decoded, resized and WebP-encoded in process (`artwork`).

pub mod artwork;
pub mod auth;
pub mod backup;
pub mod capability;
pub mod codec_tags;
pub mod config;
pub mod cron;
pub mod db;
pub mod dup_gate;
pub mod episode_group;
pub mod episode_text;
pub mod error;
pub mod filename;
#[doc(hidden)]
pub mod fuzz_api;
pub mod lang_gate;
pub mod launch;
pub mod local_input;
pub mod marker_detect;
pub mod marker_pass;
pub mod models;
pub mod moments;
pub mod night;
pub mod playback_budget;
pub mod plex_import;
pub mod podcasts;
pub mod probe;
pub mod rate_limit;
pub mod release_name;
pub mod room;
pub mod route_table;
pub mod routes;
pub mod runtime_evidence;
pub mod scanner;
pub mod serve;
pub mod show_match;
pub mod ssrf_guard;
pub mod subtitle_prep;
pub mod subtitles;
pub mod tmdb;
pub mod tmdb_split;

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use tokio::sync::Semaphore;

/// Default cap on concurrent direct-play streams when `MEDIA_STREAM_CONCURRENCY`
/// is unset. Sized for a single-NAS homelab: enough for a household, low enough
/// that a burst of stalled reads against a degraded NFS volume cannot exhaust
/// tokio tasks. Operators raise it via the env var. (DECISION: the exact value
/// is operability tuning; the requirement is merely that a cap EXISTS.)
pub const DEFAULT_STREAM_CONCURRENCY: usize = 16;

/// Resolve the stream concurrency cap from `MEDIA_STREAM_CONCURRENCY`, clamped
/// to at least 1, falling back to [`DEFAULT_STREAM_CONCURRENCY`].
pub fn stream_concurrency_from_env() -> usize {
    std::env::var("MEDIA_STREAM_CONCURRENCY")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .map(|n| n.max(1))
        .unwrap_or(DEFAULT_STREAM_CONCURRENCY)
}

/// Current `media.db` schema version, DERIVED from the migration ledger so it
/// can never silently drift from `db::MIGRATIONS`: it is always the version of
/// the last embedded migration. Adding a migration to `db::MIGRATIONS`
/// automatically advances this — there is no separate constant to remember to
/// bump (the prior hand-maintained literal was the drift hazard `/health`'s
/// schema gate depends on, see `routes::health`).
pub const SCHEMA_VERSION: i64 = db::MIGRATIONS[db::MIGRATIONS.len() - 1].0;

/// Shared application state, cheap to clone (pool + Arc'd config). The
/// `scanning` flag guards the background scan so a second `POST /scan`
/// returns `409` while one is already in flight.
#[derive(Clone)]
pub struct AppState {
    pub db: db::Db,
    pub config: Arc<config::Config>,
    pub tmdb: tmdb::TmdbClient,
    pub scanning: Arc<AtomicBool>,
    /// Caps concurrent direct-play streams (§7-2). A permit is held for the
    /// lifetime of each `stream_file` response; when the pool is exhausted the
    /// handler returns 503 instead of spawning an unbounded number of long-lived
    /// tasks against a possibly-degraded volume. Cloning `AppState` shares the
    /// same `Semaphore` (Arc), so the cap is process-wide.
    pub stream_semaphore: Arc<Semaphore>,
    /// Artwork store: disk-capped variant cache plus the 2-permit CPU pool.
    pub artwork: Arc<artwork::Store>,
    /// The spoken-line index; `None` with the feature off.
    pub moments: Option<moments::store::Store>,
}

/// Build the full axum router (public `/health` + `/version`, authed
/// `/api/media/*`).
pub fn build_router(state: AppState) -> axum::Router {
    routes::router(state)
}

/// Upsert one `scan_state` (key, value, ts) row. Best-effort: logs on failure
/// so a scan task never panics on a transient DB error.
pub(crate) async fn set_scan_state(db: &db::Db, key: &str, value: &str) {
    let ts = chrono::Utc::now().to_rfc3339();
    if let Err(e) = sqlx::query(
        "INSERT INTO scan_state (key, value, ts) VALUES (?, ?, ?) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, ts = excluded.ts",
    )
    .bind(key)
    .bind(value)
    .bind(&ts)
    .execute(&db.pool)
    .await
    {
        tracing::warn!("failed to persist scan_state {key}: {e}");
    }
}

pub(crate) async fn get_scan_state(db: &db::Db, key: &str) -> Option<String> {
    sqlx::query_scalar::<_, String>("SELECT value FROM scan_state WHERE key = ?")
        .bind(key)
        .fetch_optional(&db.pool)
        .await
        .ok()
        .flatten()
}

/// Boot: a fresh process runs no scan yet, so a `scan_state` "running" is
/// one a killed process left behind; mark it idle. On the live library a
/// manual scan of 2026-05-28 was cut short by a restart, and `GET
/// /scan/status` read "running" until 2026-11-29: only a manual scan
/// wrote the row, and none ran again. Call it before the scheduler starts.
pub async fn reset_scan_state(db: &db::Db) {
    if get_scan_state(db, "state").await.as_deref() == Some("running") {
        set_scan_state(db, "state", "idle").await;
        // Read before the macro: an await inside its arguments would make
        // this future !Send (the single program spawns the service).
        let job_id = get_scan_state(db, "job_id").await.unwrap_or_default();
        tracing::info!(
            job_id = job_id.as_str(),
            "scan_state: cleared the 'running' an earlier process left"
        );
    }
}

/// Run one scan pass, honoring the `scanning` guard so a scheduled scan and a
/// manual `POST /api/media/scan` never overlap. Returns `true` when this call
/// actually ran a scan, `false` when it bailed because another scan held the
/// slot. Best-effort throughout: scan errors are logged and counted, never
/// propagated or panicked — a deployed instance must keep serving even if a
/// scan pass fails.
pub async fn run_guarded_scan(state: &AppState, trigger: &str) -> bool {
    use std::sync::atomic::Ordering;

    // Atomically claim the scan slot; if a manual or prior scheduled scan is
    // already running, skip this tick rather than queueing or overlapping.
    if state
        .scanning
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        tracing::debug!(trigger, "scheduled scan skipped: a scan is already running");
        return false;
    }

    tracing::info!(trigger, "starting scheduled library scan");
    let job_id = chrono::Utc::now().timestamp_millis().to_string();
    run_claimed_scan(state, trigger, &job_id).await;
    true
}

/// One full scan (video, music, then [`run_extra_passes`]) for a caller that
/// holds the `scanning` slot, scheduled or manual, recorded in `scan_state`:
/// "running" with its job id and start time first, then the report, then
/// "idle" with the finish time, and the slot released. The passes run on
/// their own task, so a panic anywhere in them still reaches the reset. A
/// process killed mid-scan leaves "running", which [`reset_scan_state`]
/// clears at the next boot.
pub(crate) async fn run_claimed_scan(state: &AppState, trigger: &str, job_id: &str) {
    set_scan_state(&state.db, "state", "running").await;
    set_scan_state(&state.db, "job_id", job_id).await;
    set_scan_state(&state.db, "started_at", &chrono::Utc::now().to_rfc3339()).await;
    set_scan_state(&state.db, "finished_at", "").await;

    let passes = {
        let state = state.clone();
        let trigger = trigger.to_string();
        tokio::spawn(async move { scan_passes(&state, &trigger).await })
    };
    finish_claimed_scan(state, trigger, passes).await;
}

/// The tail of [`run_claimed_scan`]: await the passes' task (a panic or
/// cancellation is recorded as the report), then mark `scan_state` idle
/// and release the `scanning` slot whatever happened.
async fn finish_claimed_scan(state: &AppState, trigger: &str, passes: tokio::task::JoinHandle<()>) {
    use std::sync::atomic::Ordering;

    if let Err(e) = passes.await {
        tracing::warn!(trigger, "scan task ended abnormally: {e}");
        set_scan_state(
            &state.db,
            "last_report",
            &serde_json::json!({ "error": e.to_string() }).to_string(),
        )
        .await;
    }
    set_scan_state(&state.db, "finished_at", &chrono::Utc::now().to_rfc3339()).await;
    set_scan_state(&state.db, "state", "idle").await;
    state.scanning.store(false, Ordering::SeqCst);
}

/// The passes of [`run_claimed_scan`]; each logs its own outcome.
async fn scan_passes(state: &AppState, trigger: &str) {
    // The video pass runs on its own spawned task (scan_once_isolated) too,
    // so its panic surfaces as an Err here.
    match scanner::scan_once_isolated(
        state.db.clone(),
        state.config.library_roots.clone(),
        state.tmdb.clone(),
    )
    .await
    {
        Ok(report) => {
            if trigger == "manual" {
                tracing::info!(
                    trigger,
                    files_seen = report.files_seen,
                    files_added = report.files_added,
                    files_updated = report.files_updated,
                    errors = report.errors,
                    tmdb_requests = report.tmdb_requests,
                    tmdb_searches = report.tmdb_searches,
                    "manual scan complete"
                );
            } else {
                tracing::info!(
                    trigger,
                    files_seen = report.files_seen,
                    files_added = report.files_added,
                    files_updated = report.files_updated,
                    errors = report.errors,
                    tmdb_requests = report.tmdb_requests,
                    tmdb_searches = report.tmdb_searches,
                    "scheduled scan complete"
                );
            }
            let json = serde_json::to_string(&report).unwrap_or_else(|_| "{}".into());
            set_scan_state(&state.db, "last_report", &json).await;
        }
        Err(e) => {
            // Never abort the scheduler on a scan error — log and move on.
            tracing::warn!(trigger, "library scan failed: {e}");
            set_scan_state(
                &state.db,
                "last_report",
                &serde_json::json!({ "error": e.to_string() }).to_string(),
            )
            .await;
        }
    }

    // Music library scan (independent of the video roots + prune above). A
    // no-op when MUSIC_LIBRARY_PATHS is unset. Its summary lands in
    // `last_music_report`; the video report above drives /scan/status.
    match scanner::scan_music_isolated(
        state.db.clone(),
        state.config.music_roots.clone(),
        state.config.artwork_dir.clone(),
        state.artwork.clone(),
    )
    .await
    {
        Ok(report) => {
            tracing::info!(
                trigger,
                files_seen = report.files_seen,
                files_added = report.files_added,
                tracks = report.tracks,
                errors = report.errors,
                "music scan complete"
            );
            let json = serde_json::to_string(&report).unwrap_or_else(|_| "{}".into());
            set_scan_state(&state.db, "last_music_report", &json).await;
        }
        Err(e) => {
            tracing::warn!(trigger, "music scan failed: {e}");
            set_scan_state(
                &state.db,
                "last_music_report",
                &serde_json::json!({ "error": e.to_string() }).to_string(),
            )
            .await;
        }
    }

    run_extra_passes(state, trigger).await;
}

/// The photo, audiobook and YouTube passes, then the library poster prefetch
/// and the blurhash backfill,
/// shared by the scheduled scan and the manual POST /scan so neither runs a
/// narrower scan than the other. The caller holds the `scanning` guard.
/// Best-effort: each logs its own failure and is a no-op when its roots env
/// is unset.
pub(crate) async fn run_extra_passes(state: &AppState, trigger: &str) {
    match scanner::scan_photos_isolated(
        state.db.clone(),
        state.config.photo_roots.clone(),
        state.artwork.clone(),
    )
    .await
    {
        Ok(report) => tracing::info!(
            trigger,
            files_seen = report.files_seen,
            files_added = report.files_added,
            errors = report.errors,
            "photo scan complete"
        ),
        Err(e) => tracing::warn!(trigger, "photo scan failed: {e}"),
    }
    match scanner::scan_audiobooks_isolated(
        state.db.clone(),
        state.config.audiobook_roots.clone(),
        state.config.artwork_dir.clone(),
        state.artwork.clone(),
    )
    .await
    {
        Ok(report) => tracing::info!(
            trigger,
            files_seen = report.files_seen,
            files_added = report.files_added,
            errors = report.errors,
            "audiobook scan complete"
        ),
        Err(e) => tracing::warn!(trigger, "audiobook scan failed: {e}"),
    }
    match scanner::scan_youtube_isolated(state.db.clone(), state.config.youtube_roots.clone()).await
    {
        Ok(report) => tracing::info!(
            trigger,
            files_seen = report.files_seen,
            files_added = report.files_added,
            files_removed = report.files_removed,
            errors = report.errors,
            "youtube scan complete"
        ),
        Err(e) => tracing::warn!(trigger, "youtube scan failed: {e}"),
    }
    artwork::prefetch_library(state).await;
    artwork::backfill(state).await;
}

/// Spawn the one-shot `media_files.video_codec_tag` backfill
/// ([`codec_tags::backfill_video_codec_tags`]) on its own task, after
/// [`codec_tags::BOOT_DELAY`]. Detached in `main`; it never blocks startup or
/// the API and yields to any running scan.
pub fn spawn_codec_tag_backfill(state: AppState) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        tokio::time::sleep(codec_tags::BOOT_DELAY).await;
        codec_tags::backfill_video_codec_tags(
            &state.db,
            "ffprobe",
            &state.scanning,
            codec_tags::BackfillPacing::default(),
        )
        .await;
    })
}

/// Spawn room-correction housekeeping: drop the test programmes an earlier
/// build encoded, then delete expired measuring sessions every hour. Detached
/// in `main`.
pub fn spawn_room_cleanup(state: AppState) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        routes::clear_room_programmes(&state).await;
        loop {
            if let Err(e) = routes::purge_room_sessions(&state).await {
                tracing::warn!("room session cleanup failed: {e}");
            }
            tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
        }
    })
}

/// Spawn the duplicate-episode gate ([`dup_gate::run_pass`]) on its own task:
/// one pass after [`dup_gate::BOOT_DELAY`], then one every [`dup_gate::IDLE`],
/// so the first pass covers the library and later ones only new or changed
/// episode files. Detached in `main`; yields to any running scan. Returns
/// `None` when `MEDIA_DUPLICATE_GATE` turns it off.
pub fn spawn_duplicate_gate(state: AppState) -> Option<tokio::task::JoinHandle<()>> {
    if !dup_gate::enabled_from_env() {
        tracing::info!("duplicate-episode gate disabled (MEDIA_DUPLICATE_GATE)");
        return None;
    }
    Some(tokio::spawn(async move {
        tokio::time::sleep(dup_gate::BOOT_DELAY).await;
        loop {
            dup_gate::run_pass(
                &state.db,
                "ffmpeg",
                &state.scanning,
                dup_gate::Pacing::default(),
            )
            .await;
            tokio::time::sleep(dup_gate::IDLE).await;
        }
    }))
}

/// Spawn skip-marker detection ([`marker_pass::run_pass`]) on its own task. It
/// works only in the quiet hours of [`night::Limits`], up to that night's
/// minutes and bytes, and stands still while [`night::Watch`] sees the box in
/// use; the next night carries on. Detached in `main`; yields to any running
/// scan and shares its one decode slot with the duplicate gate. Returns `None`
/// unless `MEDIA_MARKER_DETECT=on`.
pub fn spawn_marker_detection(state: AppState) -> Option<tokio::task::JoinHandle<()>> {
    if !marker_pass::enabled_from_env() {
        tracing::info!("skip-marker detection disabled (set MEDIA_MARKER_DETECT=on to enable)");
        return None;
    }
    let settings = marker_pass::settings_from_env();
    let limits = night::Limits::from_env();
    let watch = Arc::new(night::Watch::new(
        state.clone(),
        stream_concurrency_from_env(),
        std::env::var("MEDIA_IPTV_URL").ok(),
    ));
    const DAY: std::time::Duration = std::time::Duration::from_secs(24 * 3600);
    Some(tokio::spawn(async move {
        tokio::time::sleep(marker_pass::BOOT_DELAY).await;
        loop {
            while !limits.open_at(chrono::Utc::now()) {
                tokio::time::sleep(marker_pass::IDLE).await;
            }
            let night = std::time::Instant::now();
            let gate = night::Gate::tonight(limits);
            gate.paused.store(
                watch.in_use().await.is_some(),
                std::sync::atomic::Ordering::Relaxed,
            );
            let (looking, paused) = (watch.clone(), gate.paused.clone());
            let lookout = tokio::spawn(async move {
                loop {
                    tokio::time::sleep(night::CHECK_EVERY).await;
                    let by = looking.in_use().await;
                    if paused.swap(by.is_some(), std::sync::atomic::Ordering::Relaxed)
                        != by.is_some()
                    {
                        tracing::debug!(by, "marker detection: the box changed hands");
                    }
                }
            });
            while gate.has_room(chrono::Utc::now()) && night.elapsed() < DAY {
                marker_pass::run_pass(
                    &state.db,
                    "ffmpeg",
                    &state.scanning,
                    marker_pass::Pacing::default(),
                    settings,
                    &gate,
                )
                .await;
                tokio::time::sleep(marker_pass::IDLE).await;
            }
            lookout.abort();
            // One allowance a night, also when the hours never close.
            while limits.open_at(chrono::Utc::now()) && night.elapsed() < DAY {
                tokio::time::sleep(marker_pass::IDLE).await;
            }
        }
    }))
}

/// Spawn the episode text gate ([`scanner::text_gate::run_pass`]) on its own
/// task: one pass after its boot delay, then one after every idle period.
/// It reads subtitle text that already exists (sidecars, the subtitle store)
/// against TMDB's episode overviews, places unnumbered files on a clear match
/// and flags numbered ones whose text names another episode. Returns `None`
/// unless `MEDIA_TEXT_GATE=on`.
pub fn spawn_text_gate(state: AppState) -> Option<tokio::task::JoinHandle<()>> {
    use scanner::text_gate;
    if !text_gate::enabled_from_env() {
        tracing::info!("episode text gate disabled (set MEDIA_TEXT_GATE=on to enable)");
        return None;
    }
    Some(tokio::spawn(async move {
        tokio::time::sleep(text_gate::BOOT_DELAY).await;
        loop {
            text_gate::run_pass(
                &state.db,
                &state.tmdb,
                &state.config.subtitles_dir,
                &state.scanning,
                text_gate::Pacing::default(),
            )
            .await;
            tokio::time::sleep(text_gate::IDLE).await;
        }
    }))
}

/// Spawn the spoken-language gate (`lang_gate`): after a boot delay, one pass
/// over unchecked episode and movie files, then another after every idle
/// period. The listening happens in the transcoder; media-core only asks and
/// judges. Returns `None` when `MEDIA_LANGUAGE_GATE` turns it off or no
/// transcoder URL is configured.
pub fn spawn_language_gate(state: AppState) -> Option<tokio::task::JoinHandle<()>> {
    if !lang_gate::enabled_from_env() {
        tracing::info!("language gate disabled (MEDIA_LANGUAGE_GATE)");
        return None;
    }
    let Some(transcoder) = lang_gate::Transcoder::from_config(&state.config) else {
        tracing::info!("language gate idle: no MEDIA_TRANSCODER_URL");
        return None;
    };
    Some(tokio::spawn(async move {
        tokio::time::sleep(lang_gate::BOOT_DELAY).await;
        loop {
            lang_gate::run_pass(
                &state.db,
                &transcoder,
                &state.tmdb,
                &state.scanning,
                lang_gate::Pacing::default(),
            )
            .await;
            tokio::time::sleep(lang_gate::IDLE).await;
        }
    }))
}

/// Spawn the spoken-line indexer ([`moments::run_pass`]): after a boot delay,
/// one pass over the library, then another after every idle period. Returns
/// `None` when `MOMENTS_ENABLED` is off.
pub fn spawn_moments(state: AppState) -> Option<tokio::task::JoinHandle<()>> {
    let store = state.moments.clone()?;
    Some(tokio::spawn(async move {
        tokio::time::sleep(moments::BOOT_DELAY).await;
        loop {
            moments::run_pass(&state, &store, moments::Pacing::default()).await;
            tokio::time::sleep(moments::IDLE).await;
        }
    }))
}

/// Spawn the nightly subtitle preparation ([`subtitle_prep`]): runs while the
/// effective schedule window is open, ended when it closes or changes. The
/// work happens in the transcoder; media-core picks the files and keeps the
/// record. Keeps the scheduler alive whenever a transcoder URL is configured,
/// even if the window is currently disabled, so an admin can enable it without
/// restarting. Returns `None` without a transcoder URL.
pub fn spawn_subtitle_prep(state: AppState) -> Option<tokio::task::JoinHandle<()>> {
    let Some(transcoder) = subtitle_prep::Transcoder::from_config(&state.config) else {
        tracing::info!("subtitle preparation idle: no MEDIA_TRANSCODER_URL");
        return None;
    };
    let env_window = subtitle_prep::Window::from_env();
    tracing::info!(
        ?env_window,
        local_time = %chrono::Local::now().format("%H:%M %:z"),
        "subtitle preparation scheduler started"
    );
    Some(tokio::spawn(async move {
        subtitle_prep::schedule::run_scheduler(
            &state.db,
            &transcoder,
            &state.scanning,
            env_window,
            subtitle_prep::WINDOW_POLL,
            subtitle_prep::IDLE,
            subtitle_prep::SCAN_POLL,
        )
        .await;
    }))
}

/// Spawn the background scan scheduler: an optional boot scan plus a periodic
/// scan on `config.scan_interval_secs`. Returns the [`JoinHandle`] so callers
/// (and tests) can observe or abort it. The task is detached in `main`.
///
/// * `boot_scan == false` and `scan_interval_secs == 0` → no task is spawned
///   (returns `None`); the library is then driven solely by manual `POST
///   /scan`.
/// * `scan_interval_secs == 0` with `boot_scan == true` → a single boot scan,
///   then the task exits (no periodic ticking).
///
/// The scheduler reuses [`run_guarded_scan`], so it can never collide with the
/// manual `/scan` endpoint, and a failing scan never tears the loop down.
///
/// [`JoinHandle`]: tokio::task::JoinHandle
pub fn spawn_scheduler(state: AppState) -> Option<tokio::task::JoinHandle<()>> {
    let boot_scan = state.config.boot_scan;
    let interval_secs = state.config.scan_interval_secs;

    if !boot_scan && interval_secs == 0 {
        tracing::info!("scan scheduler disabled (boot_scan=off, interval=0)");
        return None;
    }

    Some(tokio::spawn(async move {
        if boot_scan {
            run_guarded_scan(&state, "boot").await;
        }

        if interval_secs == 0 {
            tracing::info!(
                "periodic scan disabled (interval=0); scheduler exiting after boot scan"
            );
            return;
        }

        let mut ticker = tokio::time::interval(std::time::Duration::from_secs(interval_secs));
        // A long scan must not cause a burst of catch-up ticks afterwards.
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // The first tick fires immediately; consume it so the first *periodic*
        // scan happens one full interval after boot (the boot scan already
        // covered t=0).
        ticker.tick().await;
        tracing::info!(interval_secs, "periodic scan scheduler armed");
        loop {
            ticker.tick().await;
            run_guarded_scan(&state, "interval").await;
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// Build an in-memory `AppState` with empty library roots, overriding the
    /// scheduler knobs. Empty roots mean `scan_once` returns near-instantly.
    async fn test_state(boot_scan: bool, scan_interval_secs: u64) -> AppState {
        // Off-mode: no principal secret/mode wired so `Config::from_env`
        // validates cleanly without the secret.
        unsafe {
            std::env::remove_var("MEDIA_INTERNAL_PRINCIPAL_MODE");
            std::env::remove_var("RECOMMENDER_INTERNAL_PRINCIPAL_MODE");
            std::env::remove_var("INTERNAL_PRINCIPAL_SECRET");
        }
        let db = db::Db::connect_memory().await.unwrap();
        let mut config = config::Config::from_env().unwrap();
        config.boot_scan = boot_scan;
        config.scan_interval_secs = scan_interval_secs;
        config.tmdb_image_base = crate::routes::testsupport::DEAD_ORIGIN.into();
        AppState {
            db,
            artwork: Arc::new(artwork::Store::open(
                config.images_dir.clone(),
                config.image_cache_bytes,
            )),
            config: Arc::new(config),
            tmdb: tmdb::TmdbClient::new(None),
            scanning: Arc::new(AtomicBool::new(false)),
            stream_semaphore: Arc::new(Semaphore::new(DEFAULT_STREAM_CONCURRENCY)),
            moments: None,
        }
    }

    #[tokio::test]
    async fn run_guarded_scan_runs_when_idle() {
        let state = test_state(true, 0).await;
        assert!(
            run_guarded_scan(&state, "test").await,
            "an idle scan slot must run"
        );
        // The guard is released after the scan so a subsequent scan can run.
        assert!(!state.scanning.load(Ordering::SeqCst));
        assert!(run_guarded_scan(&state, "test").await);
    }

    // Live 2026-11-29: scan_state read "running" since a manual scan of
    // 2026-05-28 that a restart cut short; scheduled scans never wrote it.
    #[tokio::test]
    async fn a_scheduled_scan_records_running_then_idle_in_scan_state() {
        let state = test_state(true, 0).await;
        assert!(run_guarded_scan(&state, "test").await);
        assert_eq!(
            get_scan_state(&state.db, "state").await.as_deref(),
            Some("idle")
        );
        let finished = get_scan_state(&state.db, "finished_at")
            .await
            .unwrap_or_default();
        assert!(!finished.is_empty(), "the finish time is recorded");
        let report = get_scan_state(&state.db, "last_report")
            .await
            .unwrap_or_default();
        assert!(report.contains("tmdb_requests"), "{report}");
        assert!(!state.scanning.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn boot_clears_a_running_scan_state_left_by_a_killed_process() {
        let state = test_state(false, 0).await;
        set_scan_state(&state.db, "state", "running").await;
        set_scan_state(&state.db, "job_id", "1780008625359").await;
        reset_scan_state(&state.db).await;
        assert_eq!(
            get_scan_state(&state.db, "state").await.as_deref(),
            Some("idle")
        );
        // An idle (or never written) state is left alone.
        reset_scan_state(&state.db).await;
        assert_eq!(
            get_scan_state(&state.db, "state").await.as_deref(),
            Some("idle")
        );
    }

    // A pass that panics must not leave "running" (or the slot) behind.
    #[tokio::test]
    async fn a_panicking_scan_task_still_ends_idle() {
        let state = test_state(false, 0).await;
        state.scanning.store(true, Ordering::SeqCst);
        set_scan_state(&state.db, "state", "running").await;
        let bad = tokio::spawn(async { panic!("a pass blew up") });
        finish_claimed_scan(&state, "test", bad).await;
        assert_eq!(
            get_scan_state(&state.db, "state").await.as_deref(),
            Some("idle")
        );
        let report = get_scan_state(&state.db, "last_report")
            .await
            .unwrap_or_default();
        assert!(report.contains("error"), "{report}");
        assert!(!state.scanning.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn run_guarded_scan_skips_when_already_running() {
        let state = test_state(true, 0).await;
        // Simulate a manual scan already holding the slot.
        state.scanning.store(true, Ordering::SeqCst);
        assert!(
            !run_guarded_scan(&state, "test").await,
            "must skip when a scan already holds the guard"
        );
        // The guard must NOT be cleared by the skipped call — the in-flight
        // scan still owns it.
        assert!(state.scanning.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn scheduler_not_spawned_when_fully_disabled() {
        let state = test_state(false, 0).await;
        assert!(
            spawn_scheduler(state).is_none(),
            "boot_scan=off + interval=0 must spawn no task"
        );
    }

    #[tokio::test]
    async fn scheduler_runs_boot_scan_then_exits_when_interval_zero() {
        let state = test_state(true, 0).await;
        let handle = spawn_scheduler(state.clone()).expect("boot scan should spawn a task");
        // With interval=0 the task runs one boot scan and then returns.
        handle.await.unwrap();
        assert!(
            !state.scanning.load(Ordering::SeqCst),
            "guard must be released after the boot scan"
        );
    }

    #[tokio::test]
    async fn scheduler_stays_alive_and_ticks_on_a_short_interval() {
        // Use a 100ms interval (no test-util/paused-clock dependency) and
        // verify the spawned task arms and keeps running across at least one
        // tick without finishing. Boot scan off so we isolate the interval
        // path. Empty roots make each scan near-instant.
        let state = test_state(false, 1).await;
        let mut handle = spawn_scheduler(state.clone()).expect("interval should spawn a task");

        // A periodic scheduler (interval > 0) never exits on its own. Awaiting
        // it under a bounded timeout must therefore time out — proving the loop
        // is alive and ticking rather than having fallen through.
        let result = tokio::time::timeout(std::time::Duration::from_millis(250), &mut handle).await;
        assert!(
            result.is_err(),
            "periodic scheduler task must not finish on its own"
        );
        // Clean up the still-running task so it doesn't leak into other tests.
        handle.abort();
        // The guard release path is covered by the run_guarded_scan tests.
    }

    #[tokio::test]
    async fn spawn_subtitle_prep_stays_alive_when_transcoder_configured_without_window() {
        let state = test_state(false, 0).await;
        let mut no_tc = (*state.config).clone();
        no_tc.transcoder_url = None;
        let state_no_tc = AppState {
            config: Arc::new(no_tc),
            ..state.clone()
        };
        assert!(spawn_subtitle_prep(state_no_tc).is_none());

        let mut with_tc = (*state.config).clone();
        with_tc.transcoder_url = Some("http://127.0.0.1:4101".into());
        subtitle_prep::schedule::save_setting(
            &state.db,
            subtitle_prep::schedule::ScheduleSetting::Off {},
        )
        .await
        .unwrap();
        let state_with_tc = AppState {
            config: Arc::new(with_tc),
            ..state
        };
        let mut handle =
            spawn_subtitle_prep(state_with_tc).expect("scheduler stays alive when transcoder set");
        let res = tokio::time::timeout(std::time::Duration::from_millis(50), &mut handle).await;
        assert!(
            res.is_err(),
            "subtitle scheduler must stay alive when disabled"
        );
        handle.abort();
    }
}
