//! The account check in front of every grant: what the provider answered, and
//! whether that answer is a reason to refuse. A failed check is kept in
//! provider_checks, so an outage can be explained after the logs are gone.
use std::time::Duration;

use emerald_fetch::{Url, header::RETRY_AFTER};
use sqlx::SqlitePool;

use crate::xtream::{FetchError, Upstream, fetch_guarded, retry_at};

const TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Check {
    Up,
    Failed(Failure),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Failure {
    pub cause: &'static str,
    pub http_status: Option<u16>,
    pub retry_after_s: Option<i64>,
}

impl Failure {
    fn of(cause: &'static str) -> Self {
        Failure {
            cause,
            http_status: None,
            retry_after_s: None,
        }
    }

    /// The account page broke (5xx) or hung; it is a different service from
    /// the streams, so playback may still work. A 4xx (expired line, bad
    /// login, rate limit) or an unreachable host would refuse the stream too,
    /// and dialing into it feeds the provider's abuse block.
    pub fn try_anyway(&self) -> bool {
        self.cause == "timeout" || self.http_status.is_some_and(|s| s >= 500)
    }
}

impl Check {
    pub fn allows_playback(&self) -> bool {
        match self {
            Check::Up => true,
            Check::Failed(f) => f.try_anyway(),
        }
    }
}

/// Ask the bare account endpoint. Only a 2xx is up.
pub(crate) async fn run(http: &Upstream, url: Url, pool: &SqlitePool) -> Check {
    let started = tokio::time::Instant::now();
    let now = chrono::Utc::now().timestamp();
    let failure = match tokio::time::timeout(TIMEOUT, fetch_guarded(http, url, None, false)).await {
        Ok(Ok(r)) if r.status().is_success() => return Check::Up,
        Ok(Ok(r)) => Failure {
            cause: "http",
            http_status: Some(r.status().as_u16()),
            retry_after_s: r
                .headers()
                .get(RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| retry_at(v, now))
                .map(|at| at - now),
        },
        Err(_) | Ok(Err(FetchError::Timeout)) => Failure::of("timeout"),
        Ok(Err(FetchError::Failed(_))) => Failure::of("connect"),
        Ok(Err(
            FetchError::Blocked(_) | FetchError::BadRedirect | FetchError::TooManyRedirects,
        )) => Failure::of("redirect"),
    };
    let took_ms = started.elapsed().as_millis() as i64;
    tracing::warn!(
        cause = failure.cause,
        http_status = failure.http_status,
        retry_after_s = failure.retry_after_s,
        took_ms,
        tried = failure.try_anyway(),
        "provider account check failed"
    );
    // The viewer never waits for SQLite.
    let pool = pool.clone();
    tokio::spawn(async move {
        if let Err(e) = keep(&pool, failure, took_ms).await {
            tracing::warn!(error = %e, "provider check not recorded");
        }
    });
    Check::Failed(failure)
}

async fn keep(pool: &SqlitePool, f: Failure, took_ms: i64) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO provider_checks (at_ms,took_ms,cause,http_status,retry_after_s,tried) \
         VALUES (?,?,?,?,?,?)",
    )
    .bind(chrono::Utc::now().timestamp_millis())
    .bind(took_ms)
    .bind(f.cause)
    .bind(f.http_status)
    .bind(f.retry_after_s)
    .bind(f.try_anyway())
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_broken_or_hung_account_page_lets_playback_try() {
        let http = |s| Failure {
            http_status: Some(s),
            ..Failure::of("http")
        };
        for s in [500, 502, 503, 504, 521] {
            assert!(http(s).try_anyway(), "{s}");
        }
        // A rate limit or a refused account: dialing on makes it worse.
        for s in [401, 403, 404, 429] {
            assert!(!http(s).try_anyway(), "{s}");
        }
        assert!(Failure::of("timeout").try_anyway());
        assert!(!Failure::of("connect").try_anyway());
        assert!(!Failure::of("redirect").try_anyway());
    }
}
