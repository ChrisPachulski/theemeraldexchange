//! The recommender's run loop, shared by the `eex-recommender` binary and the single-program
//! `emerald` binary (which hands each service its listener).

use std::future::Future;

pub type BoxError = Box<dyn std::error::Error + Send + Sync>;
use std::sync::Arc;

use crate::{config::Config, db, http};

/// The compose service publishes this port; the address never changes.
const LISTEN: ([u8; 4], u16) = ([0, 0, 0, 0], 8000);

/// Open exchange.db, start the jobs and serve until `shutdown` resolves.
/// `listener`: an already-bound socket; None binds 0.0.0.0:8000.
pub async fn serve(
    listener: Option<tokio::net::TcpListener>,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<(), BoxError> {
    let config = Arc::new(
        Config::from_env().inspect_err(|e| tracing::error!("recommender config error: {e}"))?,
    );
    tracing::info!("recommender starting; db={}", config.db_path.display());
    let pool = db::open(&config.db_path).await?;
    let caches = Arc::new(crate::recipes::Caches::default());
    let _jobs = crate::schedule::start(pool.clone(), config.clone(), caches.clone());

    let listener = match listener {
        Some(listener) => listener,
        None => tokio::net::TcpListener::bind(std::net::SocketAddr::from(LISTEN)).await?,
    };
    tracing::info!("recommender listening on http://{}", listener.local_addr()?);
    axum::serve(
        listener,
        http::router(http::AppState {
            pool,
            config,
            caches,
        }),
    )
    .with_graceful_shutdown(shutdown)
    .await?;
    Ok(())
}
