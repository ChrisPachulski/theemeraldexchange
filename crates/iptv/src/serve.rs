//! The iptv service's run loop, shared by the `iptv` binary and the single-program
//! `emerald` binary (which hands each service its listener).

use std::future::Future;

pub type BoxError = Box<dyn std::error::Error + Send + Sync>;
use std::sync::Arc;

use crate::{
    ad_detect, api, backup, config::Config, db, dvr, feed_sweep, scheduler, sync::CatalogSync,
    tuner,
};

/// Open iptv.db, start the schedulers and serve until `shutdown` resolves,
/// then stop every remux and recording. `listener`: an already-bound socket;
/// None binds IPTV_HOST:IPTV_PORT.
pub async fn serve(
    listener: Option<tokio::net::TcpListener>,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<(), BoxError> {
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
    // DVR: a tick now (resuming anything in flight), then every 20 s, or every
    // second while an antenna channel records (DVR_ENABLED; else state.dvr is None).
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
        .then(|| crate::psip_guide::spawn(state.streams.clone(), pool.clone()));

    let _jobs = if config.sync_enabled() {
        scheduler::spawn(sync, &config.iptv_sync_cron)
    } else if config.tuners_enabled() {
        // Antenna only: no catalog to sync, but the guide still needs its feeds.
        tracing::info!("iptv catalog sync off (no Xtream creds); antenna guide for stored tuners");
        let tuners = state.streams.tuners.clone();
        vec![crate::epg::spawn_guide_only(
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
    let listener = match listener {
        Some(listener) => listener,
        None => tokio::net::TcpListener::bind(addr).await?,
    };
    tracing::info!("iptv listening on http://{}", listener.local_addr()?);
    let streams = state.streams.clone();
    let recorder = state.dvr.clone();
    // Without this a segment's last bytes wait up to 40 ms for a delayed ACK.
    let listener = axum::serve::ListenerExt::tap_io(listener, |s| {
        let _ = s.set_nodelay(true);
    });
    axum::serve(listener, api::router(state))
        .with_graceful_shutdown(shutdown)
        .await?;
    // Stop every remux ffmpeg and wait (bounded) for them to exit.
    streams
        .live
        .remux
        .drain(std::time::Duration::from_secs(5))
        .await;
    // Stop scheduling, then SIGTERM every recording and wait (bounded). An open
    // window stays 'recording' and resumes on the next boot (an antenna recording into a new part).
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
