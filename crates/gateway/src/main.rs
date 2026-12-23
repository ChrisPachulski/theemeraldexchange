use std::time::Duration;

use gateway::config::{Config, auth_posture};
use gateway::{AppState, backup, telemetry, trailer};
use tracing::Level;
use tracing_subscriber::Layer;
use tracing_subscriber::filter::{LevelFilter, filter_fn};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

/// A drain that outlives this is cut short so a deploy never wedges.
const SHUTDOWN_BACKSTOP: Duration = Duration::from_secs(15);

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // The sentry-tracing layer reports to whichever client is bound when an
    // event fires, so it can go in before the DSN is known.
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "eex_gateway=info,gateway=info,auth=info".into()),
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
        let (config, upstream) = (config.clone(), gateway::upstream::Upstream::default());
        tokio::spawn(async move { telemetry::self_check(&config, &upstream).await });
    }

    let port = config.port;
    let tunnel_socket = match &config.tunnel_socket_path {
        Some(path) => Some(gateway::ingress::bind(path).inspect_err(|e| {
            tracing::error!(
                "[boot] cannot bind TUNNEL_SOCKET_PATH {}: {e}. The directory must be \
                 writable by this user; a volume first created by another container is \
                 root-owned (remove the volume and start the gateway first).",
                path.display()
            );
        })?),
        None => None,
    };
    let listener = tokio::net::TcpListener::bind(("0.0.0.0", port)).await?;
    tracing::info!("backend listening on http://localhost:{port}");
    let state = AppState::new(pool.clone(), config);
    // Members' finished titles reach the recommender without anyone asking.
    let history = gateway::tonight::spawn_reconcile(state.clone());
    let app = gateway::router(state);
    match tunnel_socket {
        None => {
            axum::serve(listener, app)
                .with_graceful_shutdown(shutdown_signal())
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
            let tcp = axum::serve(listener, gateway::ingress::untrusted(app.clone()))
                .with_graceful_shutdown(wait(stopped.clone()));
            let unix = axum::serve(socket.listener, app).with_graceful_shutdown(wait(stopped));
            let signal = async {
                shutdown_signal().await;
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
    sweep.abort();
    snapshots.abort();
    pool.close().await;
    Ok(())
}

/// SIGTERM (docker stop) or SIGINT starts the drain and arms the backstop.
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
    tokio::spawn(async {
        tokio::time::sleep(SHUTDOWN_BACKSTOP).await;
        tracing::error!("grace window exceeded; forcing exit");
        std::process::exit(1);
    });
}
