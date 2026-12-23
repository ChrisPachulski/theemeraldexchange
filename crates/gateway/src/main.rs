use std::time::Duration;

use tracing::Level;
use tracing_subscriber::Layer;
use tracing_subscriber::filter::{LevelFilter, filter_fn};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

/// A drain that outlives this is cut short so a deploy never wedges.
const SHUTDOWN_BACKSTOP: Duration = Duration::from_secs(15);

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // eex-gateway import-plex [PATH] [flags] | reset-password [NAME]
    // | passkey-passwords
    let mut argv = std::env::args().skip(1);
    let command = argv.next();
    if command.as_deref() == Some("import-plex") {
        use gateway::plex_import::{Options, Paths, run_cli};
        let done = Options::parse(argv).and_then(|opts| {
            tokio::runtime::Runtime::new()
                .map_err(|e| e.to_string())?
                .block_on(run_cli(&Paths::from_env(), &opts))
        });
        if let Err(msg) = done {
            eprintln!("import-plex: {msg}");
            std::process::exit(1);
        }
        return Ok(());
    }
    if command.as_deref() == Some("reset-password") {
        let db = std::env::var("SERVER_DB_PATH").unwrap_or_else(|_| "./data/server.db".into());
        let name = argv.next();
        let text = tokio::runtime::Runtime::new()?
            .block_on(gateway::recovery::reset_password(&db, name.as_deref()))?;
        print!("{text}");
        return Ok(());
    }
    // eex-gateway busy [IDLE_SECS]: is anyone watching? (the self-updater)
    if command.as_deref() == Some("busy") {
        let db = std::env::var("SERVER_DB_PATH").unwrap_or_else(|_| "./data/server.db".into());
        let idle = match argv.next() {
            Some(s) => Duration::from_secs(s.parse()?),
            None => gateway::activity::DEFAULT_IDLE,
        };
        let playing = gateway::activity::playing(&db, idle);
        println!("{}", if playing { "busy playback" } else { "idle" });
        return Ok(());
    }
    if command.as_deref() == Some("passkey-passwords") {
        let db = std::env::var("SERVER_DB_PATH").unwrap_or_else(|_| "./data/server.db".into());
        let text =
            tokio::runtime::Runtime::new()?.block_on(gateway::recovery::passkey_passwords(&db))?;
        print!("{text}");
        return Ok(());
    }
    // Zero-config first run: secrets absent from the environment come from
    // <data dir>/secrets.env (generated once). Before any thread exists.
    let data_dir = std::env::var("SERVER_DB_PATH").unwrap_or_else(|_| "./data/server.db".into());
    let data_dir = std::path::Path::new(&data_dir)
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map_or_else(|| std::path::PathBuf::from("./data"), |p| p.to_path_buf());
    // Only what this boot would otherwise refuse to start without, so a
    // deployment (or dev run) that boots today behaves exactly as before:
    // two always, two more in production, the event secret with the local
    // recommender on.
    let mut names = vec!["SESSION_SECRET", "STREAM_TOKEN_SECRET"];
    if std::env::var("NODE_ENV").as_deref() == Ok("production") {
        names.extend(["DEVICE_TOKEN_SECRET", "INTERNAL_PRINCIPAL_SECRET"]);
    }
    if std::env::var("USE_LOCAL_RECOMMENDER").as_deref() == Ok("1") {
        names.push("RECOMMENDER_EVENT_SECRET");
    }
    emerald_contracts::firstrun::apply_env_for_service(Some(&data_dir), &names)?;
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(run())
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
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

    gateway::serve::serve(gateway::serve::Options::default(), shutdown_signal())
        .await
        .map_err(|e| e as Box<dyn std::error::Error>)?;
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
