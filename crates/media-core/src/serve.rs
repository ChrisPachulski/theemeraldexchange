//! media-core's run loop, shared by the `media-core` binary and the
//! single-program `emerald` binary (which hands each service its listener).

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use crate::{
    AppState, artwork::Store as ArtworkStore, build_router, config::Config, db::Db,
    spawn_codec_tag_backfill, spawn_duplicate_gate, spawn_language_gate, spawn_marker_detection,
    spawn_moments, spawn_room_cleanup, spawn_scheduler, spawn_subtitle_prep, spawn_text_gate,
    tmdb::TmdbClient,
};

pub type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// Open media.db, start the scanner and serve until `shutdown` resolves.
/// `listener`: an already-bound socket; None binds MEDIA_CORE_HOST:PORT.
pub async fn serve(
    listener: Option<tokio::net::TcpListener>,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<(), BoxError> {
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
    let second_reading = crate::config::SecondReading::from_env();
    tracing::info!(mode = second_reading.as_str(), "second reading");
    let tmdb = TmdbClient::new(config.tmdb_api_key.clone()).with_second_reading(second_reading);
    // Seeds the image-cache byte counter with one walk of <data>/images/cache.
    let artwork = Arc::new(ArtworkStore::open(
        config.images_dir.clone(),
        config.image_cache_bytes,
    ));
    let moments = crate::moments::open(&config).await;
    let state = AppState {
        db,
        artwork,
        config: Arc::new(config),
        tmdb,
        scanning: Arc::new(AtomicBool::new(false)),
        // §7-2: cap concurrent direct-play streams so a burst of stalled reads
        // against a degraded volume cannot exhaust tokio tasks.
        stream_semaphore: Arc::new(tokio::sync::Semaphore::new(
            crate::stream_concurrency_from_env(),
        )),
        moments,
    };

    let host = state.config.host.clone();

    // No scan runs yet: a scan_state "running" is a killed process's.
    crate::reset_scan_state(&state.db).await;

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
    // Prepare every title's subtitle tracks inside the active nightly window
    // from media.db or the inherited MEDIA_SUBTITLE_WINDOW default (idle when off).
    let _subtitle_prep = spawn_subtitle_prep(state.clone());
    // Read existing subtitle text against TMDB's episode overviews: place
    // unnumbered files, flag wrong ones. Opt-in (MEDIA_TEXT_GATE=on).
    let _text_gate = spawn_text_gate(state.clone());
    // Find each episode's intro, credits and recap from the audio its season
    // shares, for the Skip button; never overwrites a marker a person set.
    let _marker_detection = spawn_marker_detection(state.clone());
    // Index the library's text subtitles for "find a moment"; off unless
    // MOMENTS_ENABLED=1.
    let _moments = spawn_moments(state.clone());

    let app = build_router(state);
    let ip: std::net::IpAddr = host
        .parse()
        .unwrap_or(std::net::IpAddr::from([127, 0, 0, 1]));
    let addr = std::net::SocketAddr::new(ip, port);
    let listener = match listener {
        Some(listener) => listener,
        None => tokio::net::TcpListener::bind(addr).await?,
    };
    tracing::info!("media-core listening on http://{}", listener.local_addr()?);
    // §7-2: the two stream abuse vectors are bounded explicitly rather than with
    // a blanket request timeout (which would truncate legitimate hours-long
    // playback): the fast JSON API carries a TimeoutLayer (see routes.rs), and
    // the number of concurrent direct-play streams is capped by the AppState
    // `stream_semaphore`, returning 503 once exhausted.
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown)
        .await?;
    Ok(())
}
