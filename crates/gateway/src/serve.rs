//! The gateway's run loop, shared by the `eex-gateway` binary and the
//! single-program `emerald` binary (which runs all five services in one
//! process and hands each its listener).

use std::future::Future;

use crate::config::{Config, auth_posture};
use crate::{AppState, backup, telemetry, trailer};

pub type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// How one process runs the gateway.
#[derive(Default)]
pub struct Options {
    /// An already-bound listener; None binds `0.0.0.0:PORT`.
    pub listener: Option<tokio::net::TcpListener>,
    /// ffmpeg >= 6 is only needed by the trailer mux. The container image
    /// ships it, so `eex-gateway` refuses to boot without it; the single
    /// program runs on whatever the machine has and only warns.
    pub ffmpeg_optional: bool,
}

/// Open server.db, start the sweeps and serve until `shutdown` resolves.
pub async fn serve(
    opts: Options,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<(), BoxError> {
    let config =
        Config::from_env().inspect_err(|e| tracing::error!("gateway config error: {e}"))?;
    let _sentry_guard = telemetry::init(&config);
    if config.telemetry_dsn.is_none() && config.telemetry_dsn_internal.is_none() {
        tracing::warn!(
            "EEX_TELEMETRY_DSN is not set: telemetry is off. Set TELEMETRY_ENABLED=1 in \
             deployments that run the telemetry stack so a lost DSN fails loudly."
        );
    }

    // The trailer mux spawns ffmpeg: a missing or pre-6 build fails the boot
    // instead of every mux at runtime.
    match trailer::check_ffmpeg(&config.ext.ffprobe_bin).await {
        Ok(trailer::FfmpegOk::Version(v)) => {
            tracing::info!("ffmpeg version={v} path={}", config.ext.ffprobe_bin);
        }
        Ok(trailer::FfmpegOk::Unrecognized(v)) => tracing::warn!(
            "ffmpeg version={v} (unrecognised format, assuming current) path={}",
            config.ext.ffprobe_bin
        ),
        Err((found, reason)) if opts.ffmpeg_optional => tracing::warn!(
            "ffmpeg >=6.0 not available (found: {found}; {reason}): trailers are off, \
             library playback is unaffected"
        ),
        Err((found, reason)) => {
            tracing::error!("[boot] ffmpeg >=6.0 required; found: {found} ({reason})");
            std::process::exit(1);
        }
    }

    let pool = auth::db::open(&config.auth.server_db_path).await?;
    let server_id = auth::ensure_server_id(&pool).await?;
    tracing::info!(server_id, "server_id resolved");
    tracing::info!(
        posture = %serde_json::to_string(&auth_posture(&config.auth))?,
        "authentication posture"
    );
    // No owner yet: print the one-time claim code (and write it 0600 beside
    // server.db). With ADMIN_SUBS or an existing owner this mints nothing.
    if !auth::claim::boot(&pool, &config.auth).await? {
        tracing::warn!(
            "this server is unclaimed: it serves only the claim screen until someone \
             enters the claim code printed above"
        );
    }
    let sweep = auth::spawn_sweep(pool.clone(), &config.auth.token_sweep_cron);
    let snapshots = backup::spawn(pool.clone(), std::sync::Arc::new(config.clone()));
    {
        // A DSN host the docker network cannot resolve would drop every event
        // silently; say so loudly at boot, without holding the boot up.
        let (config, upstream) = (config.clone(), crate::upstream::Upstream::default());
        tokio::spawn(async move { telemetry::self_check(&config, &upstream).await });
    }

    let listener = match opts.listener {
        Some(listener) => listener,
        None => tokio::net::TcpListener::bind(("0.0.0.0", config.port)).await?,
    };
    tracing::info!(
        "backend listening on http://localhost:{}",
        listener.local_addr()?.port()
    );
    axum::serve(listener, crate::router(AppState::new(pool.clone(), config)))
        .with_graceful_shutdown(shutdown)
        .await?;
    sweep.abort();
    snapshots.abort();
    pool.close().await;
    Ok(())
}
