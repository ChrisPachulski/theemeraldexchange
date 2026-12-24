//! The recurring jobs, in process (they were host cron lines running
//! `docker exec ... python -m workers.*`): the tuner at 03:30, TMDB
//! changes then featurize at 04:00, and every hour (plus once at boot) the
//! retention sweep and the ranker warm. Times are the container's local time.

use std::future::Future;
use std::sync::Arc;

use chrono::{DateTime, Local};
use media_core::cron::{every_on, parse_cron};
use sqlx::SqlitePool;
use tokio::task::JoinHandle;

use crate::config::Config;
use crate::recipes::Caches;

pub const TUNE_CRON: &str = "30 3 * * *";
pub const NIGHTLY_CRON: &str = "0 4 * * *";
pub const HOURLY_CRON: &str = "0 * * * *";

/// Wire the three jobs to their schedules. The hourly job also runs once now.
pub fn spawn<O, OF, N, NF, H, HF>(tune: O, nightly: N, hourly: H) -> Vec<JoinHandle<()>>
where
    O: FnMut() -> OF + Send + 'static,
    OF: Future<Output = ()> + Send + 'static,
    N: FnMut() -> NF + Send + 'static,
    NF: Future<Output = ()> + Send + 'static,
    H: FnMut() -> HF + Send + 'static,
    HF: Future<Output = ()> + Send + 'static,
{
    spawn_on(Local::now, tune, nightly, hourly)
}

/// [`spawn`] reading the wall clock from `now` (see [`every_on`]).
fn spawn_on<C, O, OF, N, NF, H, HF>(
    now: C,
    tune: O,
    nightly: N,
    mut hourly: H,
) -> Vec<JoinHandle<()>>
where
    C: Fn() -> DateTime<Local> + Clone + Send + 'static,
    O: FnMut() -> OF + Send + 'static,
    OF: Future<Output = ()> + Send + 'static,
    N: FnMut() -> NF + Send + 'static,
    NF: Future<Output = ()> + Send + 'static,
    H: FnMut() -> HF + Send + 'static,
    HF: Future<Output = ()> + Send + 'static,
{
    let cron = |e: &str| parse_cron(e).expect("schedule constants parse");
    vec![
        tokio::spawn(every_on(now.clone(), cron(TUNE_CRON), tune)),
        tokio::spawn(every_on(now.clone(), cron(NIGHTLY_CRON), nightly)),
        tokio::spawn(async move {
            hourly().await;
            every_on(now, cron(HOURLY_CRON), hourly).await;
        }),
    ]
}

/// The production jobs over the server's pool, config and recipe caches.
pub fn start(pool: SqlitePool, config: Arc<Config>, caches: Arc<Caches>) -> Vec<JoinHandle<()>> {
    let (p1, c1, k1) = (pool.clone(), config.clone(), caches.clone());
    let (p2, c2) = (pool.clone(), config.clone());
    spawn(
        move || {
            let (pool, config, caches) = (p1.clone(), c1.clone(), k1.clone());
            async move {
                match crate::tuner::run(&pool, &config, &caches).await {
                    Ok(line) => tracing::info!("tuner: {line}"),
                    Err(e) => tracing::error!("tuner failed: {e}"),
                }
            }
        },
        move || {
            let (pool, config) = (p2.clone(), c2.clone());
            async move { nightly(&pool, &config).await }
        },
        move || {
            let (pool, config, caches) = (pool.clone(), config.clone(), caches.clone());
            async move {
                if let Err(e) =
                    crate::http::events::sweep_retention_once(&pool, config.rec_log_retention_days)
                        .await
                {
                    tracing::error!("retention sweep failed: {e}");
                }
                if let Err(e) =
                    crate::recipes::ranker::warm_if_active(&pool, &config, &caches).await
                {
                    tracing::error!("ranker cache warm failed: {e}");
                }
                if let Err(e) =
                    crate::recipes::ranker_prior::warm_if_active(&pool, &config, &caches).await
                {
                    tracing::error!("ranker_prior cache warm failed: {e}");
                }
            }
        },
    )
}

/// Titles hydrated before certificates were ingested: one bounded batch a
/// night until none is left (then this is a single cheap query). Only search
/// reads them, so with search off nobody pays for twenty minutes of requests.
async fn certificates(pool: &SqlitePool, config: &Config) -> crate::Result<(u64, u64)> {
    if !config.search_enabled {
        return Ok((0, 0));
    }
    let client = crate::tmdb::TmdbClient::from_config(config)?;
    crate::ingest::backfill_certifications(pool, &client, None).await
}

/// TMDB changes, then featurize so changed overviews/genres/keywords reach
/// the embeddings. Featurize runs even when the ingest fails (they were two
/// independent cron lines).
async fn nightly(pool: &SqlitePool, config: &Config) {
    let changes = async {
        let client = Arc::new(crate::tmdb::TmdbClient::from_config(config)?);
        let opts = crate::ingest::Opts::parse(&["--mode".into(), "changes".into()])
            .map_err(crate::Error::Invalid)?;
        crate::ingest::run(pool, client, &opts, chrono::Local::now().date_naive()).await
    };
    if let Err(e) = changes.await {
        tracing::error!("nightly TMDB changes ingest failed: {e}");
    }
    match certificates(pool, config).await {
        Ok((0, 0)) => {}
        Ok((stored, failed)) => {
            tracing::info!("nightly certificates: stored={stored} failed={failed}");
        }
        Err(e) => tracing::error!("nightly certificate backfill failed: {e}"),
    }
    let featurize = async {
        let embedder = Arc::new(crate::embed::Embedder::load(&config.model_dir)?);
        crate::featurize::run(pool, embedder, None).await
    };
    if let Err(e) = featurize.await {
        tracing::error!("nightly featurize failed: {e}");
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    // The cron strings say what the old host crontab said.
    #[test]
    fn schedules_match_the_old_crontab() {
        let at = |s: &str| {
            chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M")
                .unwrap()
                .and_local_timezone(Local)
                .unwrap()
        };
        let from = at("2026-10-18 02:10");
        let next = |e: &str| {
            parse_cron(e)
                .unwrap()
                .find_next_occurrence(&from, false)
                .unwrap()
        };
        assert_eq!(next(TUNE_CRON), at("2026-10-18 03:30"));
        assert_eq!(next(NIGHTLY_CRON), at("2026-10-18 04:00"));
        assert_eq!(next(HOURLY_CRON), at("2026-10-18 03:00"));
    }

    /// With search off the night asks TMDB for nothing more than before: no
    /// client is even made (this config has no credentials to make one).
    #[tokio::test]
    async fn certificates_are_fetched_only_for_search() {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open(&dir.path().join("exchange.db"))
            .await
            .unwrap();
        let config = |on: &'static str| {
            Config::from_lookup(move |k| {
                (k == "RECOMMENDER_SEARCH_ENABLED").then(|| on.to_string())
            })
            .unwrap()
        };
        assert_eq!(certificates(&pool, &config("0")).await.unwrap(), (0, 0));
        assert!(certificates(&pool, &config("1")).await.is_err());
    }

    // spawn() runs the hourly job at boot and each job at its own first
    // occurrence, injected jobs standing in for the real ones.
    #[tokio::test(start_paused = true)]
    async fn spawn_wires_each_job_to_its_schedule() {
        let log = Arc::new(Mutex::new(Vec::<&str>::new()));
        let job = |name: &'static str| {
            let log = log.clone();
            move || {
                let log = log.clone();
                async move { log.lock().unwrap().push(name) }
            }
        };
        // The schedule reads a wall clock that advances with the paused tokio
        // clock. On the system clock the jobs computed their first occurrence
        // from a later "now" than this test did: a different hour if the test
        // straddled one, and early fires by however long it was stalled.
        let now = Local::now();
        let start = tokio::time::Instant::now();
        let clock = move || now + start.elapsed();
        let handles = spawn_on(clock, job("tune"), job("nightly"), job("hourly"));
        tokio::task::yield_now().await;
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        assert_eq!(
            *log.lock().unwrap(),
            ["hourly"],
            "hourly runs at boot, nothing else"
        );

        // Each job fires at its own first occurrence and not before.
        let count = |name: &str| log.lock().unwrap().iter().filter(|n| **n == name).count();
        let mut firsts: Vec<(chrono::DateTime<Local>, &str)> = [
            (TUNE_CRON, "tune"),
            (NIGHTLY_CRON, "nightly"),
            (HOURLY_CRON, "hourly"),
        ]
        .iter()
        .map(|(e, n)| {
            (
                parse_cron(e)
                    .unwrap()
                    .find_next_occurrence(&now, false)
                    .unwrap(),
                *n,
            )
        })
        .collect();
        firsts.sort();
        let second = std::time::Duration::from_secs(1);
        for (at, name) in firsts {
            let due = start + (at - now).to_std().unwrap();
            let before = if name == "hourly" { 1 } else { 0 };
            // Two jobs due at the same minute: the second's "before" has passed.
            if tokio::time::Instant::now() < due - second {
                tokio::time::sleep_until(due - second).await;
                assert_eq!(count(name), before, "{name} before its time");
            }
            tokio::time::sleep_until(due + second).await;
            assert_eq!(count(name), before + 1, "{name} at its time");
        }
        handles.iter().for_each(JoinHandle::abort);
    }
}
