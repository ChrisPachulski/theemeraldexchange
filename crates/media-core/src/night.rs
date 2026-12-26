//! When the skip-marker pass may work: inside the household's quiet hours, up
//! to a nightly amount of work, and never while anybody uses the box.
//!
//! The NAS also runs Plex, the transcoder and the recorder, so "nobody uses
//! it" is asked of each: this service's own direct-play streams and recent
//! watch reports, the transcoder's sessions, the live-TV service's streams and
//! recordings, and the machine's load, which is where a Plex transcode shows.
//! What none of them shows is a Plex direct play; the pass's ffmpeg has idle
//! disk priority for that. A service that answers with an error counts as in
//! use; one that is not running cannot be.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use chrono::{DateTime, Timelike, Utc};

use crate::AppState;

/// How often a running pass re-checks whether the box is in use.
pub const CHECK_EVERY: Duration = Duration::from_secs(15);
/// A watch report this recent means somebody is watching.
const WATCHING_SECS: i64 = 180;
const ASK_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_HOURS: (u32, u32) = (9, 15);
const DEFAULT_MINUTES: u64 = 120;
const DEFAULT_GB: u64 = 200;

/// Quiet hours and the most one night may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Start and end hour, UTC; an end before the start runs past midnight.
    pub hours: (u32, u32),
    pub work: Duration,
    pub bytes: u64,
}

/// `9-15`: start hour 0 to 23, end hour 1 to 24 (or before the start).
pub fn parse_hours(text: &str) -> Option<(u32, u32)> {
    let (start, end) = text.trim().split_once('-')?;
    let (start, end) = (start.trim().parse().ok()?, end.trim().parse().ok()?);
    (start <= 23 && end <= 24 && start != end).then_some((start, end))
}

impl Limits {
    /// `MEDIA_MARKER_HOURS_UTC`, `MEDIA_MARKER_NIGHT_MINUTES` and
    /// `MEDIA_MARKER_NIGHT_GB`; a value that does not parse is the default.
    pub fn from_env() -> Self {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Self {
        let number = |name: &str, default: u64| {
            get(name)
                .and_then(|v| v.trim().parse::<u64>().ok())
                .filter(|n| *n > 0)
                .unwrap_or(default)
        };
        Limits {
            hours: get("MEDIA_MARKER_HOURS_UTC")
                .and_then(|v| parse_hours(&v))
                .unwrap_or(DEFAULT_HOURS),
            work: Duration::from_secs(
                number("MEDIA_MARKER_NIGHT_MINUTES", DEFAULT_MINUTES).saturating_mul(60),
            ),
            bytes: number("MEDIA_MARKER_NIGHT_GB", DEFAULT_GB).saturating_mul(1_000_000_000),
        }
    }

    pub fn open_at(&self, now: DateTime<Utc>) -> bool {
        let (start, end) = self.hours;
        let hour = now.hour();
        if start < end {
            hour >= start && hour < end
        } else {
            hour >= start || hour < end
        }
    }
}

/// What a pass consults before each file and each judgement. One is made per
/// night, so its allowance lasts the night however many passes run in it.
#[derive(Debug, Clone)]
pub struct Gate {
    limits: Option<Limits>,
    /// Set while the box is in use; a running ffmpeg is stopped on it.
    pub paused: Arc<AtomicBool>,
    work_ms: Arc<AtomicU64>,
    bytes: Arc<AtomicU64>,
}

impl Gate {
    /// No limits and never paused.
    pub fn open() -> Self {
        Gate {
            limits: None,
            paused: Arc::default(),
            work_ms: Arc::default(),
            bytes: Arc::default(),
        }
    }

    pub fn tonight(limits: Limits) -> Self {
        Gate {
            limits: Some(limits),
            ..Gate::open()
        }
    }

    pub fn spend(&self, work_ms: u64, bytes: u64) {
        self.work_ms.fetch_add(work_ms, Ordering::Relaxed);
        self.bytes.fetch_add(bytes, Ordering::Relaxed);
    }

    /// `(milliseconds worked, bytes read)` so far.
    pub fn spent(&self) -> (u64, u64) {
        (
            self.work_ms.load(Ordering::Relaxed),
            self.bytes.load(Ordering::Relaxed),
        )
    }

    /// Whether the night still has hours, minutes and bytes left at `now`.
    pub fn has_room(&self, now: DateTime<Utc>) -> bool {
        let (work_ms, bytes) = self.spent();
        self.limits.is_none_or(|l| {
            l.open_at(now) && (work_ms as u128) < l.work.as_millis() && bytes < l.bytes
        })
    }

    /// Wait out any use of the box, then whether to go on.
    pub async fn go_on(&self, poll: Duration) -> bool {
        loop {
            if !self.has_room(Utc::now()) {
                return false;
            }
            if !self.paused.load(Ordering::Relaxed) {
                return true;
            }
            tokio::time::sleep(poll).await;
        }
    }
}

/// Looks for use of the box.
pub struct Watch {
    state: AppState,
    streams: usize,
    http: emerald_fetch::InternalFetcher,
    iptv: Option<String>,
}

impl Watch {
    /// `streams` is the size of the direct-play pool. The live-TV service is
    /// asked only when `MEDIA_IPTV_URL` names it.
    pub fn new(state: AppState, streams: usize, iptv: Option<String>) -> Self {
        Watch {
            state,
            streams,
            http: emerald_fetch::InternalFetcher::builder()
                .timeout(ASK_TIMEOUT)
                // Never take the principal to wherever a redirect points.
                .no_redirects()
                .build()
                .expect("HTTP client (TLS init)"),
            iptv: iptv
                .map(|u| u.trim().trim_end_matches('/').to_string())
                .filter(|u| !u.is_empty()),
        }
    }

    /// What is using the box, or `None`.
    pub async fn in_use(&self) -> Option<&'static str> {
        if self.state.stream_semaphore.available_permits() < self.streams {
            return Some("streaming");
        }
        if watched_since(&self.state.db, Utc::now()).await {
            return Some("watching");
        }
        if load_is_high(load()) {
            return Some("load");
        }
        if let Some(url) = self.state.config.transcoder_url.as_deref()
            && self.reports_activity(url, "/api/transcode/sessions").await
        {
            return Some("transcoding");
        }
        if let Some(url) = &self.iptv
            && self.reports_activity(url, "/internal/activity").await
        {
            return Some("live TV or recording");
        }
        None
    }

    /// Whether the service configured at `base` counts anything as `active`.
    async fn reports_activity(&self, base: &str, path: &str) -> bool {
        let url = format!("{}{path}", base.trim_end_matches('/'));
        let mut request = self.http.for_origin(base).get(url);
        if let Some(bearer) = service_bearer(&self.state.config) {
            request = request.bearer_auth(bearer);
        }
        let answer = match request.send().await {
            Ok(answer) => answer,
            // Nothing listens there: the service is not running.
            Err(e) => return e.is_timeout() || !e.is_connect(),
        };
        if !answer.status().is_success() {
            return true;
        }
        let body: serde_json::Value = answer.json().await.unwrap_or_default();
        body["active"].as_u64() != Some(0)
    }
}

fn service_bearer(config: &crate::config::Config) -> Option<String> {
    use emerald_contracts::internal_principal::{
        DEFAULT_TTL_SECS, InternalClaims, encrypt_with_secret,
    };
    let secret = config.internal_principal_secret.as_ref()?;
    let now = Utc::now().timestamp();
    let claims = InternalClaims {
        iss: "eex".into(),
        sub: "service:media-core-markers".into(),
        role: "service".into(),
        auth_mode: "service".into(),
        server_id: config.server_id.clone(),
        device_id: None,
        req_id: format!("mc-night-{now}"),
        iat: now,
        exp: now + DEFAULT_TTL_SECS,
    };
    Some(encrypt_with_secret(secret.as_bytes(), &claims))
}

/// Whether anybody's position moved in the last [`WATCHING_SECS`]. Every client
/// reports it while playing, however the bytes reach it.
async fn watched_since(db: &crate::db::Db, now: DateTime<Utc>) -> bool {
    let newest: Result<Option<String>, _> = sqlx::query_scalar(
        "SELECT MAX(julianday(watched_at)) || '' FROM media_watch_state \
         WHERE julianday(watched_at) > julianday(?)",
    )
    .bind((now - chrono::Duration::seconds(WATCHING_SECS)).to_rfc3339())
    .fetch_one(&db.pool)
    .await;
    !matches!(newest, Ok(None))
}

/// The machine's one-minute load average, from `getloadavg(3)`: glibc reads
/// the first number of /proc/loadavg, and macOS has one too. `None` when the
/// platform cannot say.
fn load() -> Option<f64> {
    let mut avg = [0f64; 1];
    // SAFETY: getloadavg writes at most the one double asked for.
    let n = unsafe { libc::getloadavg(avg.as_mut_ptr(), 1) };
    (n >= 1).then_some(avg[0])
}

/// The one-minute load above half the machine's processors (and above 2: the
/// pass itself is one).
fn load_is_high(load: Option<f64>) -> bool {
    // SAFETY: sysconf takes no pointers.
    let cpus = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) }.max(1) as f64;
    load.is_some_and(|load| load > (cpus / 2.0).max(2.0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::testsupport::test_state;
    use chrono::TimeZone;

    fn at(hour: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 23, hour, 30, 0).unwrap()
    }

    #[test]
    fn hours_minutes_and_bytes_are_read_with_defaults_for_nonsense() {
        let none = Limits::from_lookup(|_| None);
        assert_eq!(none.hours, (9, 15));
        assert_eq!(none.work, Duration::from_secs(7200));
        assert_eq!(none.bytes, 200_000_000_000);
        let set = Limits::from_lookup(|k| {
            Some(
                match k {
                    "MEDIA_MARKER_HOURS_UTC" => "22-4",
                    "MEDIA_MARKER_NIGHT_MINUTES" => "30",
                    _ => "5",
                }
                .to_string(),
            )
        });
        assert_eq!(set.hours, (22, 4));
        assert_eq!((set.work.as_secs(), set.bytes), (1800, 5_000_000_000));
        assert!(set.open_at(at(23)) && set.open_at(at(3)));
        assert!(!set.open_at(at(4)) && !set.open_at(at(12)));
        assert_eq!(Limits::from_lookup(|_| Some("0".into())), none);
        for bad in ["", "9", "9-9", "24-3", "9-25", "a-b"] {
            assert_eq!(parse_hours(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_night_ends_with_its_hours_its_minutes_or_its_bytes() {
        let limits = Limits {
            hours: (9, 15),
            work: Duration::from_secs(60),
            bytes: 1000,
        };
        let gate = Gate::tonight(limits);
        assert!(gate.has_room(at(9)) && !gate.has_room(at(15)) && !gate.has_room(at(8)));
        gate.spend(59_999, 999);
        assert!(gate.has_room(at(10)));
        gate.spend(1, 0);
        assert!(!gate.has_room(at(10)), "minutes");
        let gate = Gate::tonight(limits);
        gate.spend(0, 1000);
        assert!(!gate.has_room(at(10)), "bytes");
        assert!(Gate::open().has_room(at(20)));
    }

    #[test]
    fn a_loaded_machine_is_in_use() {
        assert!(load_is_high(Some(99999.0)));
        assert!(!load_is_high(Some(0.40)));
        assert!(!load_is_high(None));
    }

    /// Linux and macOS both have a load average to compare; only its being
    /// there is checked, what it is depends on the machine.
    #[test]
    fn the_load_is_read_on_this_machine() {
        assert!(load().is_some_and(|load| load.is_finite() && load >= 0.0));
    }

    #[tokio::test]
    async fn a_stream_and_a_fresh_position_are_use_and_an_old_one_is_not() {
        let state = test_state().await;
        let db = state.db.clone();
        let now = Utc::now();
        assert!(!watched_since(&db, now).await);
        let report = |secs: i64| {
            sqlx::query(
                "INSERT OR REPLACE INTO media_watch_state \
                 (sub, media_kind, media_id, position_secs, watched_at) \
                 VALUES ('a', 'episode', 1, 60, ?)",
            )
            .bind((now - chrono::Duration::seconds(secs)).to_rfc3339())
        };
        report(600).execute(&db.pool).await.unwrap();
        assert!(!watched_since(&db, now).await);
        report(20).execute(&db.pool).await.unwrap();
        assert!(watched_since(&db, now).await);

        let pool = state.stream_semaphore.available_permits();
        let watch = Watch::new(state.clone(), pool, None);
        let _playing = state.stream_semaphore.clone().acquire_owned().await;
        assert_eq!(watch.in_use().await, Some("streaming"));
    }

    #[tokio::test]
    async fn another_service_is_in_use_when_it_counts_something_or_fails() {
        use axum::{Json, Router, http::StatusCode, routing::get};
        let app = Router::new()
            .route(
                "/idle",
                get(|| async { Json(serde_json::json!({ "active": 0 })) }),
            )
            .route(
                "/busy",
                get(|| async { Json(serde_json::json!({ "active": 2 })) }),
            )
            .route("/odd", get(|| async { "ok" }))
            .route("/down", get(|| async { StatusCode::BAD_GATEWAY }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let watch = Watch::new(test_state().await, 1, None);
        for (path, active) in [
            ("idle", false),
            ("busy", true),
            ("odd", true),
            ("down", true),
        ] {
            assert_eq!(
                watch.reports_activity(&base, &format!("/{path}")).await,
                active,
                "{path}"
            );
        }
        server.abort();
        let _ = server.await;
        assert!(!watch.reports_activity(&base, "/idle").await, "not running");
    }
}
