//! Token bucket per caller key, as the Hono rateLimit middleware: `capacity`
//! tokens, `refill` added back per whole interval. Shared by iptv (search,
//! DVR) and the gateway (*arr/SAB mutations); each limiter keeps its own
//! buckets.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::Json;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::json;

// ponytail: buckets are never evicted; one household is a handful of keys. Add
// a sweep if callers ever become unbounded.
pub struct RateLimiter {
    capacity: u32,
    refill: u32,
    interval: Duration,
    buckets: Mutex<HashMap<String, (u32, Instant)>>,
}

impl RateLimiter {
    pub fn new(capacity: u32, refill: u32, interval: Duration) -> Self {
        RateLimiter {
            capacity,
            refill,
            interval,
            buckets: Mutex::new(HashMap::new()),
        }
    }

    /// Take a token for `key`, or the 429 the Hono middleware answers:
    /// Retry-After plus `retry_after_ms`.
    // The 429 is the cold path; boxing it buys nothing.
    #[allow(clippy::result_large_err)]
    pub fn check(&self, key: &str) -> Result<(), Response> {
        self.take(key).map_err(|retry_ms| {
            (
                StatusCode::TOO_MANY_REQUESTS,
                [(header::RETRY_AFTER, retry_ms.div_ceil(1000).to_string())],
                Json(json!({ "error": "rate_limited", "retry_after_ms": retry_ms })),
            )
                .into_response()
        })
    }

    /// Ok, or the milliseconds until the next refill.
    pub fn take(&self, key: &str) -> Result<(), u64> {
        self.take_at(key, Instant::now())
    }

    /// [`Self::take`] at a given instant, so the tests step the clock instead
    /// of sleeping through it.
    fn take_at(&self, key: &str, now: Instant) -> Result<(), u64> {
        let mut buckets = self.buckets.lock().unwrap();
        let (tokens, last) = buckets
            .entry(key.to_string())
            .or_insert((self.capacity, now));
        let elapsed = now.duration_since(*last);
        if elapsed >= self.interval {
            let refills = (elapsed.as_millis() / self.interval.as_millis().max(1)) as u32;
            *tokens = self
                .capacity
                .min(tokens.saturating_add(refills.saturating_mul(self.refill)));
            *last = now;
        }
        if *tokens == 0 {
            return Err(self
                .interval
                .saturating_sub(now.duration_since(*last))
                .as_millis() as u64);
        }
        *tokens -= 1;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // rateLimit.test.ts: refill per whole interval, the capacity clamp, no
    // refill before a full interval, per-key and per-limiter isolation.
    // The tests step an explicit clock (`take_at`): three takes "inside one
    // 10 ms interval" on the real clock stopped being true whenever the
    // thread was descheduled between them on a loaded runner.
    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn refills_in_whole_intervals() {
        let l = RateLimiter::new(2, 2, 50 * MS);
        let t0 = Instant::now();
        assert!(l.take_at("a", t0).is_ok() && l.take_at("a", t0).is_ok());
        assert_eq!(l.take_at("a", t0 + 10 * MS), Err(40));
        assert!(l.take_at("b", t0 + 10 * MS).is_ok(), "per key");
        assert_eq!(l.take_at("a", t0 + 49 * MS), Err(1));
        assert!(l.take_at("a", t0 + 50 * MS).is_ok());
    }

    #[test]
    fn refill_is_clamped_to_capacity() {
        let l = RateLimiter::new(2, 2, 10 * MS);
        let t0 = Instant::now();
        assert!(l.take_at("a", t0).is_ok());
        // Ten intervals later the bucket holds its capacity, not 1 + 10 * 2.
        let t = t0 + 100 * MS;
        let got: Vec<bool> = (0..3).map(|_| l.take_at("a", t).is_ok()).collect();
        assert_eq!(got, [true, true, false]);
    }

    #[test]
    fn no_refill_inside_an_interval() {
        let l = RateLimiter::new(1, 1, Duration::from_secs(60));
        let t0 = Instant::now();
        assert!(l.take_at("a", t0).is_ok());
        assert!(l.take_at("a", t0).is_err());
        assert_eq!(l.take_at("a", t0 + 59_999 * MS), Err(1));
        assert!(l.take_at("a", t0 + 60_000 * MS).is_ok());
    }

    #[test]
    fn limiters_keep_their_own_buckets() {
        let (a, b) = (
            RateLimiter::new(1, 1, Duration::from_secs(60)),
            RateLimiter::new(1, 1, Duration::from_secs(60)),
        );
        assert!(a.take("sub:x").is_ok());
        assert!(a.take("sub:x").is_err());
        assert!(b.take("sub:x").is_ok());
    }

    #[tokio::test]
    async fn the_429_carries_retry_after_and_the_hint() {
        let l = RateLimiter::new(1, 1, Duration::from_secs(60));
        assert!(l.check("k").is_ok());
        let res = l.check("k").unwrap_err();
        assert_eq!(res.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(res.headers()[header::RETRY_AFTER], "60");
        let body = axum::body::to_bytes(res.into_body(), 1024).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["error"], "rate_limited");
        assert!(v["retry_after_ms"].as_u64().unwrap() <= 60_000);
    }
}
