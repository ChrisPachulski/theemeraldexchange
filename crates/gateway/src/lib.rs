//! gateway: the public /api surface that replaces the Hono backend. It links
//! crates/auth in-process (its router, extractors, CSRF layer and server.db
//! pool) and reaches the internal services (recommender, media-core,
//! transcoder, iptv) and the *arr/SAB/TMDB/OMDb upstreams through one client.

pub mod account;
pub mod activity;
pub mod agents;
pub mod ai;
pub mod app;
pub mod arr;
pub mod backup;
pub mod config;
#[doc(hidden)]
pub mod fuzz_api;
pub mod ingress;
pub mod jellyfin_import;
pub mod jsonl;
pub mod layout;
pub mod media_token;
pub mod moments;
pub mod parental;
pub mod plain_search;
pub mod plex;
pub mod plex_import;
pub mod principal;
pub mod proxy;
pub mod ratings;
pub mod recommender;
pub mod recovery;
pub mod routes;
pub mod serve;
pub mod stores;
pub mod suggestions;
pub mod syncplay;
pub mod telemetry;
pub mod tmdb;
pub mod tonight;
pub mod trailer;
pub mod updates;
pub mod upstream;
pub mod usage;

#[cfg(test)]
mod edge_goldens;
#[cfg(all(test, unix))]
mod playback_probe_test;
#[cfg(test)]
mod store_goldens;
#[cfg(test)]
mod testutil;

pub use app::router;

use std::path::PathBuf;
use std::sync::Arc;

use auth::AuthState;
use axum::extract::FromRef;
use sqlx::SqlitePool;

use crate::config::Config;
use crate::upstream::Upstream;

#[derive(Clone)]
pub struct AppState {
    pub auth: AuthState,
    pub config: Arc<Config>,
    pub upstream: Upstream,
    /// The built SPA (./dist), when SERVE_SPA serves it same-origin.
    pub spa_dir: Option<PathBuf>,
    /// The per-user JSON stores.
    pub stores: Arc<stores::Stores>,
    /// Serializes the two-store feedback writes per title.
    pub item_locks: Arc<routes::ItemLocks>,
    pub syncplay: Arc<syncplay::Syncplay>,
    /// server.db's server_id for internal principals, once resolved.
    pub server_id: Arc<tokio::sync::OnceCell<String>>,
    /// Reservation ledgers, mutate limiters and the grab log.
    pub arr: Arc<arr::ArrState>,
    /// The title_ratings fill queue.
    pub ratings: Arc<ratings::Ratings>,
    /// Trailer resolver caches and the mux single-flight.
    pub trailers: Arc<trailer::Trailers>,
    /// The suggestion strip's caches, rotation and media.db handle.
    pub suggestions: Arc<suggestions::Suggestions>,
    /// Plain-language search: its limiter and the TMDB details cache.
    pub plain_search: Arc<plain_search::PlainSearch>,
    /// Remembered lines: the route's limiter.
    pub moments: Arc<moments::Moments>,
    /// data/usage.jsonl: one line per Claude call.
    pub usage: Arc<jsonl::JsonlLog>,
    /// The streaming proxies' client and the grant's readiness timings.
    pub proxy: Arc<proxy::Proxy>,
    /// Radarr/Sonarr certification caches for the rating gate.
    pub certs: Arc<parental::Certs>,
    /// The per-sub "Play in Plex" link maps.
    pub plex_links: Arc<plex::Links>,
    /// POST /api/telemetry/tunnel's bucket.
    pub tunnel: Arc<media_core::rate_limit::RateLimiter>,
    /// /api/tmdb/stills' answers and series' TVDB orders.
    pub stills_cache: Arc<tmdb::StillsCache>,
    /// The Tonight row's event log.
    pub tonight: Arc<tonight::Tonight>,
    /// When something was last played (the self-updater waits for quiet).
    pub activity: Arc<activity::Activity>,
}

impl AppState {
    pub fn new(pool: SqlitePool, config: Config) -> AppState {
        AppState {
            auth: AuthState::new(pool, config.auth.clone()),
            // EEX_SPA_DIR: where the built web app lives when it is not ./dist
            // (the single program unpacks its embedded copy into the data dir).
            spa_dir: config.auth.serve_spa.then(|| {
                std::env::var("EEX_SPA_DIR")
                    .ok()
                    .filter(|v| !v.trim().is_empty())
                    .map_or_else(|| PathBuf::from("./dist"), PathBuf::from)
            }),
            upstream: Upstream::new(&config),
            stores: Arc::new(stores::Stores::new(&config)),
            item_locks: Arc::default(),
            syncplay: Arc::default(),
            server_id: Arc::default(),
            arr: Arc::new(arr::ArrState::new(&config, arr::shared::Timings::default())),
            ratings: Arc::default(),
            trailers: Arc::default(),
            suggestions: Arc::default(),
            plain_search: Arc::default(),
            moments: Arc::default(),
            usage: Arc::new(jsonl::JsonlLog::new(&config.usage_log_path)),
            proxy: Arc::new(proxy::Proxy::new(proxy::Timings::default(), &config)),
            certs: Arc::default(),
            plex_links: Arc::default(),
            tunnel: Arc::new(telemetry::tunnel_limiter()),
            stills_cache: Arc::default(),
            tonight: Arc::new(tonight::Tonight::new(&config)),
            activity: Arc::new(activity::Activity::new(&config.auth.server_db_path)),
            config: Arc::new(config),
        }
    }
}

/// RequireAuth/RequireAdmin take the auth half of the state.
impl FromRef<AppState> for AuthState {
    fn from_ref(st: &AppState) -> AuthState {
        st.auth.clone()
    }
}
