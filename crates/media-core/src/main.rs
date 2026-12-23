use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use media_core::{
    AppState, artwork::Store as ArtworkStore, build_router, config::Config, db::Db,
    spawn_codec_tag_backfill, spawn_duplicate_gate, spawn_language_gate, spawn_marker_detection,
    spawn_room_cleanup, spawn_scheduler, spawn_subtitle_prep, spawn_text_gate, tmdb::TmdbClient,
};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "media_core=info,tower_http=info".into()),
        )
        .init();
    // Before the first connection: see the function.
    media_core::db::stop_counting_allocations();

    let config = Config::from_env().map_err(|e| {
        tracing::error!("media-core config error: {e}");
        e
    })?;
    tracing::info!(
        port = config.port,
        db = %config.db_path,
        roots = ?config.library_roots,
        mode = ?config.principal_mode,
        "media-core starting"
    );

    let db = Db::connect(&config.db_path).await?;
    let port = config.port;
    // MEDIA_SECOND_READING (off | dry-run | on), read once: how far the path
    // parser's second reading of a file acts. Default dry-run: list only.
    let second_reading = media_core::config::SecondReading::from_env();
    tracing::info!(mode = second_reading.as_str(), "second reading");
    let tmdb = TmdbClient::new(config.tmdb_api_key.clone()).with_second_reading(second_reading);
    // Seeds the image-cache byte counter with one walk of <data>/images/cache.
    let artwork = Arc::new(ArtworkStore::open(
        config.images_dir.clone(),
        config.image_cache_bytes,
    ));
    let state = AppState {
        db,
        artwork,
        config: Arc::new(config),
        tmdb,
        scanning: Arc::new(AtomicBool::new(false)),
        // §7-2: cap concurrent direct-play streams so a burst of stalled reads
        // against a degraded volume cannot exhaust tokio tasks.
        stream_semaphore: Arc::new(tokio::sync::Semaphore::new(
            media_core::stream_concurrency_from_env(),
        )),
    };

    let host = state.config.host.clone();

    // No scan runs yet: a scan_state "running" is a killed process's.
    media_core::reset_scan_state(&state.db).await;

    // Boot + periodic library scanner. Reuses the shared `scanning` guard so a
    // scheduled scan never overlaps a manual `POST /api/media/scan`. Without
    // this a freshly deployed instance stays empty until externally poked.
    let _scheduler = spawn_scheduler(state.clone());
    // Fill the 0017 video_codec_tag for HEVC mp4 rows scanned before it, so an
    // hev1 file (no picture on AVPlayer) stops direct-playing without a rescan.
    let _codec_tags = spawn_codec_tag_backfill(state.clone());
    // Expired room-measuring sessions and their encoded test programmes.
    let _room_cleanup = spawn_room_cleanup(state.clone());
    // Flag episode slots of one show that hold the same recording (a
    // mislabelled release); flags only, never removes a file.
    let _duplicate_gate = spawn_duplicate_gate(state.clone());
    // Flag files whose default audio track does not speak the language its tag
    // claims (a dub tagged eng); the transcoder listens, flags only.
    let _language_gate = spawn_language_gate(state.clone());
    // Prepare every title's subtitle tracks inside the nightly window; idle
    // until MEDIA_SUBTITLE_WINDOW names one.
    let _subtitle_prep = spawn_subtitle_prep(state.clone());
    // Read existing subtitle text against TMDB's episode overviews: place
    // unnumbered files, flag wrong ones. Opt-in (MEDIA_TEXT_GATE=on).
    let _text_gate = spawn_text_gate(state.clone());
    // Find each episode's intro, credits and recap from the audio its season
    // shares, for the Skip button; never overwrites a marker a person set.
    let _marker_detection = spawn_marker_detection(state.clone());

    let app = build_router(state);
    let ip: std::net::IpAddr = host
        .parse()
        .unwrap_or(std::net::IpAddr::from([127, 0, 0, 1]));
    let addr = std::net::SocketAddr::new(ip, port);
    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!("media-core listening on http://{addr}");
    // §7-2: the two stream abuse vectors are bounded explicitly rather than with
    // a blanket request timeout (which would truncate legitimate hours-long
    // playback): the fast JSON API carries a TimeoutLayer (see routes.rs), and
    // the number of concurrent direct-play streams is capped by the AppState
    // `stream_semaphore`, returning 503 once exhausted.
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    Ok(())
}

/// Wait for a shutdown signal so axum's graceful shutdown can drain in-flight
/// requests before the process exits.
///
/// Docker `stop`/compose `down` deliver **SIGTERM** to PID 1 — not SIGINT — so
/// trapping only `ctrl_c()` (SIGINT) means the graceful path never fires in
/// prod: after the stop grace Docker sends SIGKILL and hard-aborts in-flight
/// requests on each redeploy. We therefore select over BOTH signals (matching
/// the transcoder's handler).
async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        // If we can't install the SIGTERM handler, degrade to SIGINT-only
        // rather than aborting boot.
        let mut sigterm = match signal(SignalKind::terminate()) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!("could not install SIGTERM handler: {e}; SIGINT only");
                ctrl_c.await;
                tracing::info!(signal = "SIGINT", "shutdown signal received");
                return;
            }
        };
        tokio::select! {
            _ = ctrl_c => tracing::info!(signal = "SIGINT", "shutdown signal received"),
            _ = sigterm.recv() => tracing::info!(signal = "SIGTERM", "shutdown signal received"),
        }
    }

    #[cfg(not(unix))]
    {
        ctrl_c.await;
        tracing::info!(signal = "SIGINT", "shutdown signal received");
    }
}
