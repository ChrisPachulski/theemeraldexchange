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
    /// An already-bound listener; None binds `GATEWAY_HOST:PORT`.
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
    let state = AppState::new(pool.clone(), config);
    let config = state.config.as_ref();
    backup::prepare(&state).await.inspect_err(|e| {
        tracing::error!(
            event = "recovery",
            "gateway recovery check failed: {e}. Restore one complete gateway set (see DEPLOY.md)"
        );
    })?;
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
    let snapshots = backup::spawn(state.clone());
    {
        // A DSN host the docker network cannot resolve would drop every event
        // silently; say so loudly at boot, without holding the boot up.
        let (config, upstream) = (config.clone(), crate::upstream::Upstream::default());
        tokio::spawn(async move { telemetry::self_check(&config, &upstream).await });
    }

    let tunnel_socket = match &config.tunnel_socket_path {
        Some(path) => Some(crate::ingress::bind(path).inspect_err(|e| {
            tracing::error!(
                "[boot] cannot bind TUNNEL_SOCKET_PATH {}: {e}. The directory must be \
                 writable by this user; a volume first created by another container is \
                 root-owned (remove the volume and start the gateway first).",
                path.display()
            );
        })?),
        None => None,
    };
    let listener = match opts.listener {
        Some(listener) => listener,
        None => tokio::net::TcpListener::bind((config.host, config.port)).await?,
    };
    tracing::info!(
        "backend listening on http://localhost:{}",
        listener.local_addr()?.port()
    );
    // Members' finished titles reach the recommender without anyone asking.
    let history = crate::tonight::spawn_reconcile(state.clone());
    let cleanup = crate::account::spawn_retry(state.clone()).await?;
    let app = crate::router(state);
    match tunnel_socket {
        None => {
            axum::serve(listener, app)
                .with_graceful_shutdown(shutdown)
                .await?;
        }
        // The tunnel has its own listener: only it carries client addresses.
        Some(socket) => {
            tracing::info!("tunnel socket bound; client-address headers are ignored on TCP");
            let displaced = socket.displaced();
            tokio::spawn(async move {
                displaced.await;
                tracing::error!(
                    "the tunnel socket is no longer at its path; exiting so the restart \
                     policy binds a new one"
                );
                std::process::exit(1);
            });
            let (stop, stopped) = tokio::sync::watch::channel(false);
            let wait = |mut rx: tokio::sync::watch::Receiver<bool>| async move {
                let _ = rx.wait_for(|s| *s).await;
            };
            let tcp = axum::serve(listener, crate::ingress::untrusted(app.clone()))
                .with_graceful_shutdown(wait(stopped.clone()));
            let unix = axum::serve(socket.listener, app).with_graceful_shutdown(wait(stopped));
            let signal = async {
                shutdown.await;
                let _ = stop.send(true);
            };
            let (tcp, unix, ()) = tokio::join!(tcp, unix, signal);
            tcp?;
            unix?;
        }
    }
    if let Some(history) = history {
        history.abort();
    }
    cleanup.abort();
    sweep.abort();
    snapshots.abort();
    pool.close().await;
    Ok(())
}
