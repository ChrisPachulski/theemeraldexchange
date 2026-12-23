use std::sync::Arc;

use iptv::{
    ad_detect, api, backup, config::Config, db, dvr, feed_sweep, scheduler, sync::CatalogSync,
    tuner,
};
use tracing::Level;
use tracing_subscriber::Layer;
use tracing_subscriber::filter::{LevelFilter, filter_fn};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // §15 telemetry, as in the transcoder: the guard lives for all of main and
    // the sentry-tracing layer turns error! events into Glitchtip issues.
    let _sentry_guard = init_telemetry();
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "iptv=info,tower_http=info".into()),
        )
        .with(tracing_subscriber::fmt::layer())
        .with(sentry_tracing::SpanLayer::new().with_filter(LevelFilter::INFO))
        .with(
            sentry_tracing::BreadcrumbLayer::new().with_filter(filter_fn(|m| {
                matches!(*m.level(), Level::WARN | Level::INFO)
            })),
        )
        .with(sentry_tracing::ErrorLayer::new().with_filter(LevelFilter::ERROR))
        .init();
    // Before the first connection: see the function.
    media_core::db::stop_counting_allocations();

    let config =
        Arc::new(Config::from_env().inspect_err(|e| tracing::error!("iptv config error: {e}"))?);
    let pool = db::open(&config.iptv_db_path).await?;
    let state = api::AppState::new(pool.clone(), config.clone());
    // Before anything can tune or capture: the session dirs, and any ffmpeg
    // still writing into one, of a process that died without its cleanup.
    state.streams.live.remux.sweep_stale().await;
    let sync = CatalogSync::new(pool.clone(), config.clone());
    // Idle feed checks: every minute, only in the overnight window and only
    // when nobody has watched for 30 minutes (IPTV_FEED_CHECK=0 turns it off).
    let _sweep = feed_sweep::enabled(&config)
        .then(|| feed_sweep::spawn(sync.clone(), state.streams.clone(), config.clone()));
    // DVR: a tick now (resuming anything in flight), then per second while a
    // window is open and every 20 s otherwise (DVR_ENABLED; state.dvr is None
    // otherwise).
    let dvr_job = state
        .dvr
        .clone()
        .map(|r| dvr::spawn_scheduler(pool.clone(), r, dvr::TICK_EVERY));
    // Ad breaks in finished recordings: a catch-up pass now, then every
    // five minutes (DVR on and AD_DETECT=1; None otherwise).
    let ads = ad_detect::spawn(&state);
    let _backup = backup::spawn(pool.clone(), config.clone());
    // Network tuners: trust the devices already known before the first
    // request, then look for devices now and every ten minutes. Needs no
    // Xtream credentials, and finding no tuner changes nothing.
    if let Err(e) = state.streams.tuners.load(&pool).await {
        tracing::warn!("tuner registry load failed: {e}");
    }
    let _tuners = tuner::spawn(state.streams.tuners.clone(), pool.clone());
    // The broadcast's own guide (ATSC PSIP) for antenna channels no feed
    // could be matched to.
    let _psip = config
        .tuners_enabled()
        .then(|| iptv::psip_guide::spawn(state.streams.clone(), pool.clone()));

    let _jobs = if config.sync_enabled() {
        scheduler::spawn(sync, &config.iptv_sync_cron)
    } else if config.tuners_enabled() {
        // Antenna only: no catalog to sync, but the guide still needs its feeds.
        tracing::info!("iptv catalog sync off (no Xtream creds); antenna guide for stored tuners");
        let tuners = state.streams.tuners.clone();
        vec![iptv::epg::spawn_guide_only(
            pool.clone(),
            config.clone(),
            move || tuners.any(),
        )]
    } else {
        tracing::info!("iptv catalog sync off (IPTV_DISABLED or Xtream creds unset)");
        Vec::new()
    };

    let ip: std::net::IpAddr = config
        .host
        .parse()
        .unwrap_or(std::net::IpAddr::from([127, 0, 0, 1]));
    let addr = std::net::SocketAddr::new(ip, config.port);
    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!("iptv listening on http://{addr}");
    let streams = state.streams.clone();
    let recorder = state.dvr.clone();
    // Without this a segment's last bytes wait up to 40 ms for a delayed ACK.
    let listener = axum::serve::ListenerExt::tap_io(listener, |s| {
        let _ = s.set_nodelay(true);
    });
    axum::serve(listener, api::router(state))
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    // Stop every remux ffmpeg and wait (bounded) for them to exit.
    streams
        .live
        .remux
        .drain(std::time::Duration::from_secs(5))
        .await;
    // Stop scheduling, then SIGTERM every recording and wait (bounded). An open
    // window stays 'recording' and resumes into a new part on the next boot.
    if let Some(job) = dvr_job {
        job.abort();
    }
    if let Some(ads) = ads {
        ads.stop().await;
    }
    if let Some(r) = recorder {
        r.stop_all(std::time::Duration::from_secs(6)).await;
    }
    Ok(())
}

/// Glitchtip from `GLITCHTIP_DSN`; unset or empty is a no-op. No PII is sent.
fn init_telemetry() -> Option<sentry::ClientInitGuard> {
    let dsn = std::env::var("GLITCHTIP_DSN")
        .ok()
        .filter(|d| !d.trim().is_empty())?;
    let mut options = sentry::ClientOptions::default();
    options.release = Some(env!("CARGO_PKG_VERSION").into());
    options.send_default_pii = false;
    Some(sentry::init((dsn, options)))
}

/// Docker stops with SIGTERM, so wait for that as well as SIGINT.
async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => tokio::select! {
                _ = ctrl_c => {},
                _ = term.recv() => {},
            },
            Err(_) => ctrl_c.await,
        }
    }
    #[cfg(not(unix))]
    ctrl_c.await;
    tracing::info!("shutdown signal received");
}
