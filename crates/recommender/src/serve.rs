//! The recommender's run loop, shared by the `eex-recommender` binary and the single-program
//! `emerald` binary (which hands each service its listener).

use std::future::Future;

pub type BoxError = Box<dyn std::error::Error + Send + Sync>;
use std::sync::Arc;

use crate::{config::Config, db, http};

/// The compose service publishes this port; the address never changes.
const LISTEN: ([u8; 4], u16) = ([0, 0, 0, 0], 8000);
/// How often the search index checks whether the catalog moved.
const SEARCH_REFRESH: std::time::Duration = std::time::Duration::from_secs(600);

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

    // Search answers from memory, which costs about 400 MB: nothing is
    // loaded unless it is switched on. When it is, the index builds in the
    // background (/search says 503 until then) and follows the catalog, which
    // the nightly ingest and featurize move.
    let search = Arc::new(
        crate::search::Service::new(pool.clone(), config.model_dir.clone())
            .with_cache_dir(config.search_cache_dir.clone())
            .with_search_model(config.search_model_dir.clone()),
    );
    let _search_refresh = config.search_enabled.then(|| {
        let search = search.clone();
        tokio::spawn(async move {
            if let Err(e) = search.warm().await {
                tracing::error!("search index failed to load: {e}");
            }
            // Search's own title vectors are made at leisure beside this;
            // the first complete set is picked up by a refresh below.
            let vectors = search.clone();
            tokio::spawn(async move {
                loop {
                    if let Err(e) = vectors.keep_up_vectors().await {
                        tracing::error!("search vectors not brought up to date: {e}");
                    }
                    tokio::time::sleep(SEARCH_REFRESH).await;
                }
            });
            let mut tick = tokio::time::interval(SEARCH_REFRESH);
            tick.tick().await;
            loop {
                tick.tick().await;
                if let Err(e) = search.refresh().await {
                    tracing::error!("search index refresh failed: {e}");
                }
            }
        })
    });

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
            search,
        }),
    )
    .with_graceful_shutdown(shutdown)
    .await?;
    Ok(())
}
