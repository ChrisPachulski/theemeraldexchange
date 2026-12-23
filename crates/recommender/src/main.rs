use std::sync::Arc;

use recommender::{config::Config, db, http};
use tracing::Level;
use tracing_subscriber::Layer;
use tracing_subscriber::filter::{LevelFilter, filter_fn};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

/// The compose service publishes this port; the address never changes.
const LISTEN: ([u8; 4], u16) = ([0, 0, 0, 0], 8000);
/// How often the search index checks whether the catalog moved.
const SEARCH_REFRESH: std::time::Duration = std::time::Duration::from_secs(600);

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // §15 telemetry, as in iptv: the guard lives for all of main and the
    // sentry-tracing layer turns error! events into Glitchtip issues.
    let _sentry_guard = init_telemetry();
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "recommender=info,eex_recommender=info,media_core=info".into()),
        )
        .with(tracing_subscriber::fmt::layer().with_writer(std::io::stderr))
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

    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(cmd) = args.first() {
        return cli(cmd, &args[1..]).await;
    }

    let config = Arc::new(
        Config::from_env().inspect_err(|e| tracing::error!("recommender config error: {e}"))?,
    );
    tracing::info!("recommender starting; db={}", config.db_path.display());
    let pool = db::open(&config.db_path).await?;
    let caches = Arc::new(recommender::recipes::Caches::default());
    let _jobs = recommender::schedule::start(pool.clone(), config.clone(), caches.clone());

    // Search answers from memory, which costs about 400 MB: nothing is
    // loaded unless it is switched on. When it is, the index builds in the
    // background (/search says 503 until then) and follows the catalog, which
    // the nightly ingest and featurize move.
    let search = Arc::new(
        recommender::search::Service::new(pool.clone(), config.model_dir.clone())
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

    let listener = tokio::net::TcpListener::bind(std::net::SocketAddr::from(LISTEN)).await?;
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
    .with_graceful_shutdown(shutdown_signal())
    .await?;
    Ok(())
}

/// The job subcommands; the server runs when none is given.
async fn cli(cmd: &str, args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    match (cmd, args) {
        ("featurize", rest) => {
            let limit = match rest {
                [] => None,
                [flag, n] if flag == "--limit" => Some(n.parse::<i64>()?),
                _ => return Err("usage: eex-recommender featurize [--limit N]".into()),
            };
            let config = Config::from_env()?;
            let pool = db::open(&config.db_path).await?;
            let embedder = Arc::new(recommender::embed::Embedder::load(&config.model_dir)?);
            recommender::featurize::run(&pool, embedder, limit).await?;
            pool.close().await;
            Ok(())
        }
        ("ingest", rest) => {
            let opts = recommender::ingest::Opts::parse(rest).map_err(|e| {
                format!(
                    "{e}; usage: eex-recommender ingest --mode bootstrap|changes|retry-errors|certifications \
                     [--concurrency N] [--limit N] [--skip-enumerate] [--retry-errors] \
                     [--max-attempts N]"
                )
            })?;
            let config = Config::from_env()?;
            let client = Arc::new(recommender::tmdb::TmdbClient::from_config(&config)?);
            let pool = db::open(&config.db_path).await?;
            let today = chrono::Local::now().date_naive();
            let res = recommender::ingest::run(&pool, client, &opts, today).await;
            pool.close().await;
            Ok(res?)
        }
        ("optimize", []) => {
            let config = Config::from_env()?;
            let pool = db::open(&config.db_path).await?;
            let res =
                recommender::optimizer::run(&pool, &config, recommender::optimizer::ANTHROPIC_URL)
                    .await;
            pool.close().await;
            let report = res?;
            println!("{report:?}");
            Ok(())
        }
        ("replay-eval", rest) => {
            let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
            let opts = recommender::replay_eval::Opts::parse(rest, env).map_err(|e| {
                format!(
                    "{e}; usage: eex-recommender replay-eval [--snap DIR] [--cutoff YYYY-MM-DD] \
                     [--recipe ranker|fused] [--kind movie|tv|both] [--params JSON] [--show N]"
                )
            })?;
            let owner = env("EEX_OWNER_SUB")
                .ok_or("replay-eval needs EEX_OWNER_SUB (the household sub to replay)")?;
            Ok(recommender::replay_eval::run(&opts, owner).await?)
        }
        ("search-eval", rest) => {
            let env = |k: &str| std::env::var(k).ok();
            let mut opts = recommender::search::eval::Opts::default();
            let (mut db, mut model) = (None, None);
            let mut it = rest.iter();
            while let Some(flag) = it.next() {
                match (flag.as_str(), it.next()) {
                    ("--db", Some(v)) => db = Some(std::path::PathBuf::from(v)),
                    ("--model", Some(v)) => model = Some(std::path::PathBuf::from(v)),
                    ("--search-model", Some(v)) => opts.search_model_dir = Some(v.into()),
                    ("--vectors", Some(v)) => opts.vectors = Some(v.into()),
                    ("--cache", Some(v)) => opts.cache_dir = Some(v.into()),
                    _ => {
                        return Err(
                            "usage: eex-recommender search-eval --db PATH [--model DIR] \
                             [--search-model DIR] [--vectors FILE] [--cache DIR]"
                                .into(),
                        );
                    }
                }
            }
            opts.db = db
                .or_else(|| env("RECOMMENDER_DB_PATH").map(Into::into))
                .ok_or("search-eval needs --db PATH (or RECOMMENDER_DB_PATH)")?;
            opts.model_dir = model.unwrap_or_else(|| recommender::config::model_dir(env));
            Ok(recommender::search::eval::run(opts).await?)
        }
        ("search-vectors", rest) => {
            let limit = match rest {
                [] => None,
                [flag, n] if flag == "--limit" => Some(n.parse::<usize>()?),
                _ => return Err("usage: eex-recommender search-vectors [--limit N]".into()),
            };
            let env = |k: &str| std::env::var(k).ok();
            let db = env("RECOMMENDER_DB_PATH")
                .ok_or("search-vectors needs RECOMMENDER_DB_PATH")?;
            let pool = db::open(std::path::Path::new(&db)).await?;
            let dir = recommender::config::search_model_dir(env);
            let embedder = Arc::new(recommender::embed::Embedder::load(&dir)?);
            let rest = |_| std::time::Duration::ZERO;
            recommender::search::vectors::catch_up(&pool, embedder, limit, rest).await?;
            pool.close().await;
            Ok(())
        }
        ("verify-embedding", [baseline]) => {
            // Reads only RECOMMENDER_MODEL_DIR: the image check runs without secrets.
            let model_dir = recommender::config::model_dir(|k| std::env::var(k).ok());
            let report =
                recommender::embed::verify_baseline(&model_dir, std::path::Path::new(baseline))
                    .await?;
            println!("{report}");
            Ok(())
        }
        ("verify-search-embedding", [baseline]) => {
            let dir = recommender::config::search_model_dir(|k| std::env::var(k).ok());
            let worst = recommender::embed::verify_search_baseline(
                &dir,
                std::path::Path::new(baseline),
            )?;
            println!("{{\"status\":\"ok\",\"least_cosine\":{worst}}}");
            Ok(())
        }
        _ => Err(format!(
            "unknown command {cmd:?}; usage: eex-recommender [featurize [--limit N] | \
             ingest --mode M ... | optimize | replay-eval ... | search-eval --db PATH ... | \
             search-vectors [--limit N] | verify-embedding <baseline.json> | verify-search-embedding <baseline.json>]"
        )
        .into()),
    }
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
