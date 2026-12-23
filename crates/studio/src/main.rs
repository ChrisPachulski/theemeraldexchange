//! `studio serve` runs the server from `STUDIO_*` environment variables.
//! `studio demo` seeds three sample tenants and serves them on localhost.
//! `studio routes` prints the route inventory.

use std::net::SocketAddr;
use std::path::PathBuf;
use studio::billing::payments::PaymentsChoice;
use studio::config::Config;
use studio::state::AppState;

type Res<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn init_logs(json: bool, default_filter: &str) {
    use tracing_subscriber::EnvFilter;
    let filter =
        EnvFilter::try_from_env("STUDIO_LOG").unwrap_or_else(|_| EnvFilter::new(default_filter));
    let builder = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr);
    if json {
        builder.json().flatten_event(true).init();
    } else {
        builder.compact().init();
    }
}

async fn serve(state: AppState, addr: SocketAddr, banner: Vec<String>) -> Res<()> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    state.spawn_background();
    for line in banner {
        println!("{line}");
    }
    tracing::info!(%addr, version = env!("CARGO_PKG_VERSION"), "listening");
    let app = studio::routes::app(state.clone());
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async {
        let _ = tokio::signal::ctrl_c().await;
    })
    .await?;
    state.flush_usage().await;
    Ok(())
}

fn flag(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .cloned()
}

#[tokio::main]
async fn main() -> Res<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("serve") => {
            init_logs(true, "info");
            let cfg = Config::from_env()?;
            if cfg.dev_mode {
                tracing::warn!(
                    "STUDIO_DEV is on: the tenant header is honoured and cookies are not Secure. Not for production."
                );
            }
            match cfg.payments {
                PaymentsChoice::None => tracing::warn!(
                    "no payment provider is configured (STUDIO_PAYMENTS): checkout is unavailable"
                ),
                PaymentsChoice::Test => {
                    tracing::warn!("payments are simulated (test mode): no money moves")
                }
            }
            let addr: SocketAddr = std::env::var("STUDIO_BIND")
                .unwrap_or_else(|_| "127.0.0.1:8787".into())
                .parse()?;
            serve(AppState::open(cfg).await?, addr, Vec::new()).await
        }
        Some("demo") => {
            init_logs(false, "warn,studio=info,studio::http=warn");
            let port: u16 = flag(&args, "--port")
                .and_then(|p| p.parse().ok())
                .unwrap_or(8787);
            let dir = flag(&args, "--data")
                .map(PathBuf::from)
                .unwrap_or_else(|| std::env::temp_dir().join("emerald-studio-demo"));
            studio::demo::prepare_dir(&dir)?;
            eprintln!(
                "Seeding the demo in {} (about a minute: nine short videos are converted)...",
                dir.display()
            );
            let state = AppState::open(studio::demo::demo_config(dir)).await?;
            let info = studio::demo::seed(&state, port).await?;
            serve(state, SocketAddr::from(([127, 0, 0, 1], port)), info.lines).await
        }
        Some("routes") => {
            for r in studio::routes::inventory() {
                println!("{:<7} {:<48} {:?}", r.method.as_str(), r.path, r.area);
            }
            Ok(())
        }
        _ => {
            eprintln!("usage: studio <serve|demo [--port N] [--data DIR]|routes>");
            std::process::exit(2);
        }
    }
}
