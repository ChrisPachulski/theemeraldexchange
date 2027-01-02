//! Grants and non-remux streaming (routes/iptv/stream*.ts, sessions.ts and the
//! shared helpers): the four grant endpoints, the raw live .ts proxy with
//! sibling failover, catch-up, VOD/series range proxying, the HLS segment
//! proxy, and the sessions widget. Hono keeps auth, the live-section, rating
//! and membership checks; this service re-verifies stream tokens for kind and
//! resource, owns the concurrency slots, and is the only process that dials
//! the provider.

// Early returns hand back the ready Response; it is the cold path.
#![allow(clippy::result_large_err)]

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use emerald_contracts::stream_token::StreamKind;
use emerald_fetch::Url;
use serde_json::{Value, json};
use tokio::sync::OnceCell;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::api::{AppState, Claims, Params, js_date, param};
use crate::concurrency::{Acquire, Kind, Limit, Session, Tracker};
use crate::config::Config;
use crate::egress::Egress;
use crate::feed_verify::{LiveIo, LiveSessionRef};
use crate::hls::{self, Owner, Rewrite, internal, is_word_id, json_error, upstream_status};
use crate::playlist;
use crate::provider_check::{self, Check};
use crate::remux::Remux;
use crate::remux::tuner::Audio;
use crate::remux_map::{self, EnsureOpts, LiveMap};
use crate::siblings::sibling_feeds;
use crate::tuner::device::StreamRefusal;
use crate::tuner::hub::{self, Event};
use crate::tuner::{self, Hub, Purpose, TunerChannel, Tuners};
use crate::xtream::{self, Creds, Upstream, fetch_guarded};

/// The User-Agent every provider dial sends; the provider 503s ffmpeg's
/// default "Lavf/..." (2026-09-12).
pub const UPSTREAM_USER_AGENT: &str = "IPTVSmarters";
/// A slot idles out after this; remux gets REMUX_IDLE_MS.
const IDLE_MS: u64 = 30_000;
/// Byte routes heartbeat their slot at most this often.
const HEARTBEAT_THROTTLE: Duration = Duration::from_secs(5);
/// A clean upstream EOF this soon is a dead-placeholder slate loop, not a live
/// feed (live streams run unbounded).
pub const DEAD_FEED_CLEAN_EOF: Duration = Duration::from_secs(60);
const DEAD_FEED_MEMORY: Duration = Duration::from_secs(10 * 60);
/// How long a feed that gave no video is tried after its siblings.
const FAILING_FEED_MEMORY: Duration = Duration::from_secs(10 * 60);
/// A placeholder EOFs fast every time; a provider cap kick does it once. So a
/// feed is only tagged dead on its second fast clean EOF inside the window.
const DEAD_FEED_STRIKES_TO_TAG: u32 = 2;
/// An UP panel probe is remembered this long (a DOWN one never is).
const PROBE_OK_TTL: Duration = Duration::from_secs(60);
/// How long a raw live request waits for draining provider sockets.
const DRAIN_WAIT: Duration = Duration::from_secs(6);
/// When one viewer of a shared channel leaves, the others must be heard from
/// within this for its connection to stay: a player polls every few seconds,
/// and one that asked for the channel afresh left its old place behind.
const SHARED_QUIET: Duration = Duration::from_secs(20);
/// How long a viewer's dial waits for preempted feed-check captures to exit.
const AUX_YIELD: Duration = Duration::from_secs(3);
const REDACTED: &str = "another household member";

pub struct Streams {
    pub tracker: Arc<Tracker>,
    pub dead: Arc<DeadFeeds>,
    /// The AVPlayer live remux: ffmpeg children and the (channel, viewer) index.
    pub live: LiveMap,
    /// One feed check at a time, on tune or in the idle sweep.
    pub feed: Arc<crate::feed_verify::Scheduler>,
    /// The panel and whatever its playlists and redirects name, with the
    /// provider UA.
    pub http: Upstream,
    /// Network tuners: devices, lineups and the per-device tuner budget.
    pub tuners: Arc<Tuners>,
    leases: Mutex<HashMap<String, Lease>>,
    lease_ids: AtomicU64,
    probe_ok_until: Mutex<Option<Instant>>,
    probe_flight: Mutex<Option<Arc<OnceCell<Check>>>>,
}

struct Lease {
    id: u64,
    sub: String,
    stream_id: String,
    stop: CancellationToken,
}

impl Streams {
    /// Needs a tokio runtime: it binds the ffmpeg egress proxy and starts
    /// the remux idle reaper.
    pub fn new(config: &Config) -> Self {
        let tracker = Arc::new(Tracker::new(
            config.iptv_max_concurrent_streams as usize,
            IDLE_MS,
        ));
        let dead = Arc::new(DeadFeeds::default());
        let egress = Egress::start(&config.xtream_host);
        let tuners = Arc::new(Tuners::new(config, tracker.clone()));
        let remux = Remux::new(config, tracker.clone(), dead.clone(), egress);
        Streams {
            tuners,
            live: LiveMap::new(remux, config),
            feed: Arc::default(),
            tracker,
            dead,
            http: Upstream::new(&config.xtream_host, None, Some(UPSTREAM_USER_AGENT))
                .expect("HTTP client builds"),
            leases: Mutex::new(HashMap::new()),
            lease_ids: AtomicU64::new(0),
            probe_ok_until: Mutex::new(None),
            probe_flight: Mutex::new(None),
        }
    }

    /// Let the tuner pool end a live session it pre-empts for a recording
    /// (needs the `Arc`, so it is a step after `new`).
    pub fn wire_tuner_evictions(self: &Arc<Self>) {
        let remux = self.live.remux.clone();
        self.tuners.on_warm(move |hubs| remux.prepare(hubs));
        let weak = Arc::downgrade(self);
        self.tuners.leases.set_evictor(move |lease| {
            let Some(streams) = weak.upgrade() else {
                return;
            };
            let target = streams
                .tracker
                .list()
                .into_iter()
                .find(|x| x.session_id == lease.holder);
            if let Some(t) = target {
                streams.end_session(&t);
            }
        });
    }

    /// Release a session's slot and stop what it was playing through: the raw
    /// byte proxy, or the remux child (which holds an upstream connection).
    pub fn end_session(self: &Arc<Self>, target: &Session) {
        self.tracker.release(&target.session_id);
        let (rid, sub) = (target.resource_id.clone(), target.sub.clone());
        match target.kind {
            Kind::Live => self.stop_raw_live(&sub, &rid),
            // The remux child holds a provider connection: stop it now, not at
            // the idle reap.
            // Other viewers of this member may still be watching it.
            Kind::Remux => {
                if self.tracker.find(&sub, Kind::Remux, &rid).is_none() {
                    self.stop_remux(&rid, &sub);
                } else {
                    let streams = self.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(SHARED_QUIET).await;
                        let quiet = SHARED_QUIET.as_millis() as u64;
                        if streams
                            .tracker
                            .release_quiet(&sub, Kind::Remux, &rid, quiet)
                        {
                            streams.stop_remux(&rid, &sub);
                        }
                    });
                }
            }
            _ => {}
        }
    }

    /// Provider connections right now; this is what the upstream cap bounds.
    pub fn live_upstream_count(&self) -> usize {
        self.live.remux.live_upstream_count()
    }

    /// One physical byte proxy per viewer/channel: publish the new owner, then
    /// stop the prior proxy, so its late teardown cannot release the new one.
    fn begin_raw_live(self: &Arc<Self>, sub: &str, stream_id: &str) -> LeaseHandle {
        let key = format!("{sub}|{stream_id}");
        let id = self.lease_ids.fetch_add(1, Ordering::SeqCst);
        let stop = CancellationToken::new();
        let prev = self.leases.lock().unwrap().insert(
            key.clone(),
            Lease {
                id,
                sub: sub.into(),
                stream_id: stream_id.into(),
                stop: stop.clone(),
            },
        );
        if let Some(p) = prev {
            p.stop.cancel();
        }
        LeaseHandle {
            streams: self.clone(),
            key,
            id,
            stop,
        }
    }

    pub fn stop_raw_live(&self, sub: &str, stream_id: &str) {
        if let Some(l) = self
            .leases
            .lock()
            .unwrap()
            .remove(&format!("{sub}|{stream_id}"))
        {
            l.stop.cancel();
        }
    }

    fn stop_remux(&self, stream_id: &str, sub: &str) {
        if let Some(e) = self.live.get_active(stream_id, sub) {
            self.live.forget(stream_id, sub, &e.session_id);
        }
    }

    pub fn stop_other_raw_lives(&self, sub: &str, keep: Option<&str>) {
        let mut leases = self.leases.lock().unwrap();
        leases.retain(|_, l| {
            let stop = l.sub == sub && keep != Some(l.stream_id.as_str());
            if stop {
                l.stop.cancel();
            }
            !stop
        });
    }

    /// The §9 precedence check: is there a reason to refuse playback? UP is
    /// cached 60 s and concurrent tunes share one in-flight probe; a failed
    /// check is recorded (provider_checks) and never cached.
    pub async fn panel_allows(&self, config: &Config, pool: &sqlx::SqlitePool) -> bool {
        let Ok(creds) = Creds::from_config(config) else {
            return false;
        };
        if self
            .probe_ok_until
            .lock()
            .unwrap()
            .is_some_and(|t| Instant::now() < t)
        {
            return true;
        }
        let cell = self
            .probe_flight
            .lock()
            .unwrap()
            .get_or_insert_with(|| Arc::new(OnceCell::new()))
            .clone();
        let Ok(url) = xtream::build_player_api_url(&creds, None, &[]) else {
            return false;
        };
        let check = *cell
            .get_or_init(|| provider_check::run(&self.http, url, pool))
            .await;
        {
            let mut flight = self.probe_flight.lock().unwrap();
            if flight.as_ref().is_some_and(|c| Arc::ptr_eq(c, &cell)) {
                *flight = None;
                if check == Check::Up {
                    *self.probe_ok_until.lock().unwrap() = Some(Instant::now() + PROBE_OK_TTL);
                }
            }
        }
        check.allows_playback()
    }
}

struct LeaseHandle {
    streams: Arc<Streams>,
    key: String,
    id: u64,
    stop: CancellationToken,
}

impl LeaseHandle {
    fn is_current(&self) -> bool {
        self.streams
            .leases
            .lock()
            .unwrap()
            .get(&self.key)
            .is_some_and(|l| l.id == self.id)
    }

    /// Drop the lease if it is still ours; true when it was.
    fn dispose(&self) -> bool {
        let mut leases = self.streams.leases.lock().unwrap();
        if leases.get(&self.key).is_some_and(|l| l.id == self.id) {
            leases.remove(&self.key);
            true
        } else {
            false
        }
    }
}

type Strikes = HashMap<String, (u32, Instant)>;

/// Feeds remembered as dead-channel placeholders, and first strikes; and
/// feeds that lately stopped giving video, which only go to the back of the
/// queue. A dead feed is never dialed; a failing one is, when no other is left.
#[derive(Default)]
pub struct DeadFeeds {
    /// (dead feed -> expiry, feed -> (strikes, expiry)).
    inner: Mutex<(HashMap<String, Instant>, Strikes)>,
    /// Feed -> when its last launch ended without video.
    failing: Mutex<HashMap<String, Instant>>,
}

impl DeadFeeds {
    /// A launch got no video out of this feed: try the channel's others first
    /// for a while (2026-12-17: 70 s of redials to one stalled feed while its
    /// twin was never tried).
    pub fn fail(&self, stream_id: &str) {
        tracing::warn!(stream_id, "no video from this feed; preferring a sibling");
        let now = Instant::now();
        let mut g = self.failing.lock().unwrap();
        g.retain(|_, at| now.duration_since(*at) < FAILING_FEED_MEMORY);
        g.insert(stream_id.into(), now);
    }

    /// True while `stream_id` is remembered as failing.
    pub fn is_failing(&self, stream_id: &str) -> bool {
        self.failing
            .lock()
            .unwrap()
            .get(stream_id)
            .is_some_and(|at| at.elapsed() < FAILING_FEED_MEMORY)
    }

    /// `feeds` in the order to dial them: the given order, with failing feeds
    /// last, longest-ago failure first.
    pub fn healthy_first<'a>(&self, feeds: impl Iterator<Item = &'a str>) -> Vec<&'a str> {
        let g = self.failing.lock().unwrap();
        let mut v: Vec<&str> = feeds.collect();
        // None sorts before Some, and the sort is stable.
        v.sort_by_key(|f| {
            g.get(*f)
                .filter(|at| at.elapsed() < FAILING_FEED_MEMORY)
                .copied()
        });
        v
    }

    /// True while `stream_id` is remembered dead; self-expiring so a
    /// recovered channel is re-probed.
    pub fn is_dead(&self, stream_id: &str) -> bool {
        let mut g = self.inner.lock().unwrap();
        match g.0.get(stream_id) {
            Some(exp) if *exp > Instant::now() => true,
            Some(_) => {
                g.0.remove(stream_id);
                false
            }
            None => false,
        }
    }

    /// Record a fast clean EOF; the second inside the window tags the feed.
    pub fn strike(&self, stream_id: &str) {
        let now = Instant::now();
        let mut g = self.inner.lock().unwrap();
        let count = match g.1.get(stream_id) {
            Some((n, exp)) if *exp > now => n + 1,
            _ => 1,
        };
        if count < DEAD_FEED_STRIKES_TO_TAG {
            g.1.insert(stream_id.into(), (count, now + DEAD_FEED_MEMORY));
            tracing::warn!(
                stream_id,
                strike = count,
                "fast clean EOF; re-dialing before declaring it dead"
            );
            return;
        }
        g.1.remove(stream_id);
        g.0.insert(stream_id.into(), now + DEAD_FEED_MEMORY);
        tracing::warn!(
            stream_id,
            "fast clean EOF; tagged as a dead feed, failing over to a sibling"
        );
    }
}

// ---- helpers ---------------------------------------------------------------------

fn status_json(status: StatusCode, body: Value) -> Response {
    (status, axum::Json(body)).into_response()
}

fn unauthorized(body: Value) -> Response {
    status_json(StatusCode::UNAUTHORIZED, body)
}

fn is_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// `parsePositiveInt`: digits only, a safe integer above zero.
fn positive_int(s: &str) -> Option<i64> {
    if !is_digits(s) {
        return None;
    }
    s.parse::<i64>()
        .ok()
        .filter(|n| *n > 0 && *n <= 9_007_199_254_740_991)
}

/// JS `encodeURIComponent`.
pub(crate) fn encode_uri_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// A JS number: whole values serialize without a fraction.
fn js_num(n: f64) -> Value {
    if n.fract() == 0.0 && n.abs() < 9e15 {
        json!(n as i64)
    } else {
        json!(n)
    }
}

/// Best-effort client IP (Cloudflare first, then X-Forwarded-For), so the
/// sessions widget can tell devices apart.
fn client_ip(headers: &HeaderMap) -> Option<String> {
    let h = |k: &str| headers.get(k).and_then(|v| v.to_str().ok());
    if let Some(cf) = h("cf-connecting-ip")
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(cf.to_string());
    }
    h("x-forwarded-for")?
        .split(',')
        .map(str::trim)
        .find(|s| !s.is_empty())
        .map(String::from)
}

fn caller(claims: &Claims) -> Result<(String, bool), Response> {
    claims
        .as_ref()
        .map(|c| (c.sub.clone(), c.role == "admin"))
        .ok_or_else(|| status_json(StatusCode::UNAUTHORIZED, json!({ "error": "unauthorized" })))
}

fn creds(s: &AppState) -> Result<Creds, Response> {
    Creds::from_config(&s.config).map_err(|e| internal(&e))
}

fn url(s: &str) -> Result<Url, Response> {
    Url::parse(s).map_err(|_| json_error(StatusCode::BAD_REQUEST, "bad_upstream"))
}

/// The token's canonical sub, which must also be the forwarded principal's.
/// Membership is Hono's check.
fn member_sub(claims: &Claims, token_sub: &str) -> Result<String, Response> {
    let sub = emerald_contracts::sub::parse_sub(token_sub)
        .map_err(|_| {
            unauthorized(json!({ "error": "invalid_token", "detail": "sub_invalid_format" }))
        })?
        .raw;
    if claims.as_ref().is_some_and(|c| c.sub != sub) {
        return Err(unauthorized(
            json!({ "error": "invalid_token", "detail": "sub_mismatch" }),
        ));
    }
    Ok(sub)
}

/// checkToken: HMAC and time window, kind, and the resource when given.
/// Returns (sub, rid). Every tracked kind is multi-use within its TTL, so the
/// replay cache's only refusal (past exp) is the time window here.
pub(crate) fn check_token(
    s: &AppState,
    claims: &Claims,
    token: &str,
    kind: StreamKind,
    rid: Option<&str>,
) -> Result<(String, String), Response> {
    let c = playlist::verify(&s.config.stream_token_secret, token)
        .map_err(|d| unauthorized(json!({ "error": "invalid_token", "detail": d })))?;
    if c.k != kind || rid.is_some_and(|r| r != c.rid) {
        let error = if rid.is_none() {
            "invalid_token"
        } else {
            "token_mismatch"
        };
        return Err(unauthorized(json!({ "error": error })));
    }
    Ok((member_sub(claims, &c.sub)?, c.rid))
}

/// A title for the sessions widget, or None (the UI shows the resource id).
async fn session_title(s: &AppState, kind: Kind, rid: &str) -> Option<String> {
    let pool = &s.pool;
    let name = |sql: &'static str, id: i64| async move {
        sqlx::query_scalar::<_, String>(sql)
            .bind(id)
            .fetch_optional(pool)
            .await
            .ok()
            .flatten()
    };
    let num = |s: &str| s.parse::<i64>().ok();
    match kind {
        Kind::Live | Kind::Remux => {
            name("SELECT name FROM channels WHERE stream_id = ?", num(rid)?).await
        }
        Kind::Catchup => {
            let sid = num(rid.split('|').next()?)?;
            name("SELECT name FROM channels WHERE stream_id = ?", sid).await
        }
        Kind::Vod => name("SELECT name FROM vod WHERE stream_id = ?", num(rid)?).await,
        Kind::Series => {
            let (title, series_id): (Option<String>, i64) =
                sqlx::query_as("SELECT title, series_id FROM series_episodes WHERE episode_id = ?")
                    .bind(rid)
                    .fetch_optional(pool)
                    .await
                    .ok()
                    .flatten()?;
            match name("SELECT name FROM series WHERE series_id = ?", series_id).await {
                Some(series) => Some(match title.filter(|t| !t.is_empty()) {
                    Some(t) => format!("{series} \u{2014} {t}"),
                    None => series,
                }),
                None => title,
            }
        }
    }
}

/// Sessions with `resolvedTitle`; other members' rows redacted for a
/// non-admin (every field stays present: the Swift client decodes this shape).
async fn enrich(s: &AppState, list: Vec<Session>, caller: &str, admin: bool) -> Vec<Value> {
    let mut out = Vec::with_capacity(list.len());
    for sess in list {
        let resolved = match &sess.title {
            Some(t) => Some(t.clone()),
            None => session_title(s, sess.kind, &sess.resource_id).await,
        };
        let mut v = serde_json::to_value(&sess).expect("session serializes");
        v["resolvedTitle"] = json!(resolved);
        if !admin && sess.sub != caller {
            v["sub"] = Value::Null;
            v["ip"] = Value::Null;
            v["title"] = json!(REDACTED);
            v["resolvedTitle"] = json!(REDACTED);
        }
        out.push(v);
    }
    out
}

async fn limit_429(s: &AppState, l: Limit, caller: &str, admin: bool) -> Response {
    status_json(
        StatusCode::TOO_MANY_REQUESTS,
        json!({
            "ok": false,
            "reason": "iptv_concurrency_limit",
            "limit": l.limit,
            "current": l.current,
            "sessions": enrich(s, l.sessions, caller, admin).await,
        }),
    )
}

fn source_unavailable() -> Response {
    status_json(
        StatusCode::SERVICE_UNAVAILABLE,
        json!({ "ok": false, "reason": "source_unavailable", "available_alternatives": [] }),
    )
}

fn live_kind_cap(c: &Config) -> usize {
    c.iptv_max_concurrent_streams
        .min(c.iptv_max_upstream_connections) as usize
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// Keep the slot an on-demand byte route serves under. A slot swept while the
/// player paused is taken again under the same cap; the 429 when that fails.
async fn hold_slot(
    s: &AppState,
    headers: &HeaderMap,
    sub: &str,
    kind: Kind,
    rid: &str,
) -> Option<Response> {
    let tracker = &s.streams.tracker;
    if tracker.heartbeat_by_resource(sub, kind, rid) {
        return None;
    }
    let acquired = tracker.try_acquire(Acquire {
        sub: sub.into(),
        session_id: format!(
            "{}:{rid}:{sub}:{}",
            format!("{kind:?}").to_lowercase(),
            now_ms()
        ),
        kind,
        resource_id: rid.into(),
        ip: client_ip(headers),
        title: session_title(s, kind, rid).await,
        kind_cap: None,
        replace_live: false,
    });
    match acquired {
        Ok(()) => None,
        Err(l) => Some(limit_429(s, l, sub, false).await),
    }
}

// ---- body watcher -----------------------------------------------------------------

/// Hooks on a proxied upstream body. `on_abort` fires when the body (or the
/// request before it) is dropped without a clean upstream EOF: a client
/// disconnect, an upstream error or a stop.
#[derive(Default)]
struct Watch {
    /// Throttled per chunk; false stops the stream.
    beat: Option<Box<dyn FnMut() -> bool + Send>>,
    on_eof: Option<Box<dyn FnOnce() + Send>>,
    on_abort: Option<Box<dyn FnOnce() + Send>>,
    stop: Option<CancellationToken>,
}

impl Watch {
    fn disarm(mut self) {
        self.on_abort = None;
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        if let Some(f) = self.on_abort.take() {
            f();
        }
    }
}

/// The provider response lives in its own pump task, not in the body: a stop
/// (a retune or a sessions-widget kick) or a dropped body must close the
/// provider socket even when the client has stopped reading, and hyper only
/// polls a body when the client pulls bytes.
fn watched_body(mut res: emerald_fetch::Response, watch: Watch) -> Body {
    let (tx, rx) = tokio::sync::mpsc::channel(1);
    let stop = watch.stop.clone().unwrap_or_default();
    tokio::spawn(async move {
        loop {
            let next = tokio::select! {
                biased;
                () = stop.cancelled() => return,
                () = tx.closed() => return,
                c = res.chunk() => c,
            };
            let last = !matches!(next, Ok(Some(_)));
            tokio::select! {
                biased;
                () = stop.cancelled() => return,
                r = tx.send(next) => if r.is_err() || last { return },
            }
        }
    });
    struct St {
        rx: tokio::sync::mpsc::Receiver<Result<Option<Bytes>, emerald_fetch::TransportError>>,
        w: Watch,
        last_beat: Option<Instant>,
        done: bool,
    }
    let st = St {
        rx,
        w: watch,
        last_beat: None,
        done: false,
    };
    Body::from_stream(futures_util::stream::unfold(st, |mut st| async move {
        if st.done {
            return None;
        }
        // A closed channel without an EOF is a stop: the abort path.
        match st.rx.recv().await? {
            Ok(Some(bytes)) => {
                if let Some(beat) = st.w.beat.as_mut()
                    && st
                        .last_beat
                        .is_none_or(|t| t.elapsed() >= HEARTBEAT_THROTTLE)
                {
                    st.last_beat = Some(Instant::now());
                    if !beat() {
                        return None;
                    }
                }
                Some((Ok::<_, std::io::Error>(bytes), st))
            }
            Ok(None) => {
                st.w.on_abort = None;
                if let Some(f) = st.w.on_eof.take() {
                    f();
                }
                None
            }
            Err(e) => {
                st.done = true;
                Some((Err(std::io::Error::other(e.without_url())), st))
            }
        }
    }))
}

/// The upstream status and the Range headers a player needs, over the
/// watched body.
fn proxied(res: emerald_fetch::Response, content_type: HeaderValue, watch: Watch) -> Response {
    let status = StatusCode::from_u16(res.status().as_u16()).unwrap_or(StatusCode::OK);
    let mut kept = Vec::new();
    for name in [
        header::CONTENT_LENGTH,
        header::CONTENT_RANGE,
        header::ACCEPT_RANGES,
    ] {
        if let Some(v) = res.headers().get(&name) {
            kept.push((name, v.clone()));
        }
    }
    let mut out = Response::new(watched_body(res, watch));
    *out.status_mut() = status;
    let h = out.headers_mut();
    h.insert(header::CONTENT_TYPE, content_type);
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.extend(kept);
    out
}

fn with_headers(mut res: Response, pairs: &[(header::HeaderName, &'static str)]) -> Response {
    for (k, v) in pairs {
        res.headers_mut()
            .insert(k.clone(), HeaderValue::from_static(v));
    }
    res
}

// ---- sessions ----------------------------------------------------------------------

/// The caller's own sessions (all of them for an admin) and the provider's
/// own connection counters.
pub(crate) async fn list_sessions(State(s): State<AppState>, claims: Claims) -> Response {
    let (sub, admin) = match caller(&claims) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let mine: Vec<Session> = s
        .streams
        .tracker
        .list()
        .into_iter()
        .filter(|x| admin || x.sub == sub)
        .collect();
    let ours = enrich(&s, mine, &sub, true).await;
    let upstream = match Creds::from_config(&s.config)
        .and_then(|c| xtream::Client::new(c, s.config.iptv_list_timeout_ms))
    {
        Ok(client) => match client.account_info().await {
            Ok(info) => json!({
                "activeConnections": js_num(info.active_connections),
                "maxConnections": js_num(info.max_connections),
                "status": info.status,
            }),
            Err(_) => Value::Null,
        },
        Err(_) => Value::Null,
    };
    axum::Json(json!({ "self": sub, "upstream": upstream, "ours": ours })).into_response()
}

/// Force-release a slot: admins any, members their own. DVR slots are stopped
/// from the DVR panel, which ends the recording and the slot together.
pub(crate) async fn release_session(
    State(s): State<AppState>,
    claims: Claims,
    Path(id): Path<String>,
) -> Response {
    let (sub, admin) = match caller(&claims) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let Some(target) = s
        .streams
        .tracker
        .list()
        .into_iter()
        .find(|x| x.session_id == id)
    else {
        return json_error(StatusCode::NOT_FOUND, "not_found");
    };
    if !admin && target.sub != sub {
        return json_error(StatusCode::FORBIDDEN, "forbidden");
    }
    if target.sub.starts_with("dvr:") {
        return status_json(
            StatusCode::CONFLICT,
            json!({
                "error": "dvr_recording_session",
                "message": "stop this recording from the DVR panel (DELETE /api/dvr/recordings/:id), not the sessions widget",
            }),
        );
    }
    s.streams.end_session(&target);
    axum::Json(json!({ "ok": true, "released": id })).into_response()
}

// ---- grants ------------------------------------------------------------------------

/// `&v=`: the place in the tracker a playlist URL polls for.
fn viewer_query(session_id: &str) -> String {
    format!("&v={}", encode_uri_component(session_id))
}

/// The place in the tracker a playlist poll is for. A playlist URL from before
/// viewers were told apart names none.
fn reservation_of(
    tracker: &Tracker,
    id: &str,
    sub: &str,
    q: &[(String, String)],
) -> Option<Session> {
    let found = match param(q, "v") {
        Some(v) => tracker
            .list()
            .into_iter()
            .find(|x| x.session_id == v && x.sub == sub && x.resource_id == id),
        None => tracker.find(sub, Kind::Remux, id),
    };
    found.filter(|x| x.kind == Kind::Remux)
}

pub(crate) async fn live_grant(
    State(s): State<AppState>,
    claims: Claims,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Params,
) -> Response {
    if !is_digits(&id) {
        return json_error(StatusCode::BAD_REQUEST, "invalid_id");
    }
    // A tuner channel needs a free tuner, not the provider panel.
    let tuner_id = tuner::tuner_id(&id);
    let hint_only = param(&q, "intent") == Some("warm");
    if tuner_id.is_none() && !hint_only && !s.streams.panel_allows(&s.config, &s.pool).await {
        return source_unavailable();
    }
    let (sub, admin) = match caller(&claims) {
        Ok(c) => c,
        Err(r) => return r,
    };
    if hint_only {
        return warm_intent(&s, tuner_id).await;
    }
    // `web`: hls.js in a browser. `avplayer`: Apple's player, which also plays
    // AC-3. Provider channels are served the same to both.
    let client = param(&q, "client");
    let remux = matches!(client, Some("avplayer" | "web"));
    // A guide preview is not a watch: it must not tear down this account's
    // other tuners, or a guide focus on one device evicts a watch on another.
    let preview = param(&q, "intent") == Some("preview");
    let tracker = &s.streams.tracker;
    let borrowed = preview && remux && tracker.find(&sub, Kind::Remux, &id).is_some();
    let session_id = (!borrowed).then(|| format!("live:{id}:{sub}:{}", uuid::Uuid::new_v4()));
    if let Some(tid) = tuner_id {
        let kind = if remux { Kind::Remux } else { Kind::Live };
        if let Err(r) = tuner_admit(
            &s,
            &headers,
            TunerAdmit {
                tid,
                id: &id,
                sub: &sub,
                admin,
                kind,
                preview,
                session_id: session_id.as_deref(),
            },
        )
        .await
        {
            return r;
        }
    } else if let Some(sid) = &session_id {
        let acquired = tracker.try_acquire(Acquire {
            sub: sub.clone(),
            session_id: sid.clone(),
            kind: if remux { Kind::Remux } else { Kind::Live },
            resource_id: id.clone(),
            ip: client_ip(&headers),
            title: session_title(&s, Kind::Live, &id).await,
            // Live grants open a provider connection, hard-capped upstream.
            kind_cap: Some(live_kind_cap(&s.config)),
            replace_live: !preview,
        });
        if let Err(l) = acquired {
            return limit_429(&s, l, &sub, admin).await;
        }
    }
    if !preview {
        // Admission replaced the caller's live reservations; only now stop
        // the old renderers, so a failed admission keeps existing playback.
        s.streams.stop_other_raw_lives(&sub, None);
        s.streams
            .live
            .drop_others(&sub, if remux { id.as_str() } else { "" });
    }
    let audio = match client {
        Some("avplayer") => Audio::Ac3,
        _ => Audio::Aac,
    };
    if tuner_id.is_some() {
        if remux {
            // The picture is on its way before the player asks for it.
            start_tuner_encoder(&s, &id, &sub, audio);
        }
        warm_soon(&s);
    }
    let ttl = s.config.iptv_live_token_ttl_secs as i64;
    let secret = &s.config.stream_token_secret;
    let (url, delivery) = if remux {
        let t = playlist::sign(secret, StreamKind::Remux, &id, &sub, ttl, None);
        // Which of the member's players this is, so each keeps its own place.
        let viewer = session_id.as_deref().map(viewer_query).unwrap_or_default();
        let how = match (tuner_id, audio) {
            (None, _) => "",
            (Some(_), Audio::Aac) => "&start=1",
            (Some(_), Audio::Ac3) => "&ac3=1&master=1",
        };
        (
            format!("/api/iptv/stream/live/{id}/remux/index.m3u8?t={t}{viewer}{how}"),
            "hls",
        )
    } else {
        let t = playlist::sign(secret, StreamKind::Live, &id, &sub, ttl, None);
        (format!("/api/iptv/stream/live/{id}.ts?t={t}"), "mpegts")
    };
    let mut body = json!({ "url": url, "delivery": delivery });
    if let Some(sid) = session_id {
        body["sessionId"] = json!(sid);
    }
    if tuner_id.is_some() {
        body["source"] = json!("tuner");
    }
    // The web player may ask for one segment, and must then hold the picture.
    // Not on a tuner channel, whose player has its own way of starting.
    if remux && s.config.iptv_early_start && tuner_id.is_none() {
        body["earlyStart"] = json!(true);
    }
    axum::Json(body).into_response()
}

// ---- tuner admission -------------------------------------------------------------

/// 503 `tuner_busy`: every tuner that could carry the channel is taken. Says
/// which devices, and what holds them (channels being watched, recordings),
/// without naming who: a holder's session id carries a member's sub.
/// `external` marks the device itself answering 805 while this service
/// thought a tuner was free (another app is using the device).
async fn tuner_busy(s: &AppState, device_ids: &[String], external: bool) -> Response {
    let pool = &s.streams.tuners.leases;
    let mut devices = Vec::new();
    let mut holders = Vec::new();
    let mut seen: Vec<&String> = Vec::new();
    for id in device_ids {
        if seen.contains(&id) {
            continue;
        }
        seen.push(id);
        let name = tuner::store::device(&s.pool, id)
            .await
            .ok()
            .flatten()
            .and_then(|d| d.name);
        // An idle use would have given way: it is never the reason.
        let in_use = pool.tuners_in_use(id);
        devices.push(json!({
            "deviceId": id,
            "name": name,
            "tunerCount": pool.capacity(id),
            "inUse": in_use.iter().filter(|(_, p)| !p.is_idle()).count(),
        }));
        for l in pool
            .leases(Some(id))
            .into_iter()
            .filter(|l| !l.purpose.is_idle())
        {
            let title = match l.title {
                Some(t) => Some(t),
                None => session_title(s, Kind::Live, &l.channel.to_string()).await,
            };
            holders.push(json!({
                "deviceId": l.device_id,
                "channel": l.channel,
                "purpose": l.purpose,
                "title": title,
                "sinceMs": l.since_ms,
                "idle": l.idle,
            }));
        }
    }
    status_json(
        StatusCode::SERVICE_UNAVAILABLE,
        json!({
            "ok": false,
            "error": "tuner_busy",
            "reason": "tuner_busy",
            "message": "All tuners are in use",
            "external": external,
            "devices": devices,
            "holders": holders,
        }),
    )
}

fn device_ids(candidates: &[TunerChannel]) -> Vec<String> {
    candidates.iter().map(|c| c.device_id.clone()).collect()
}

fn lease_title(c: &TunerChannel) -> Option<String> {
    Some(format!("{} {}", c.guide_number, c.name))
}

/// The devices that can carry tuner channel `tid`, or the 404 for a channel
/// that is unknown, disabled or protected (a protected one is never stored).
async fn tuner_candidates(s: &AppState, tid: i64) -> Result<Vec<TunerChannel>, Response> {
    match s.streams.tuners.candidates(&s.pool, tid).await {
        Ok(c) if !c.is_empty() => Ok(c),
        Ok(_) => Err(json_error(StatusCode::NOT_FOUND, "not_found")),
        Err(e) => Err(internal(&e.to_string())),
    }
}

/// Lease a tuner for tracker session `session_id` on the first candidate
/// device with one free; the lease then lives as long as that session.
fn lease_any(
    s: &AppState,
    candidates: &[TunerChannel],
    purpose: Purpose,
    session_id: &str,
) -> Option<Arc<Hub>> {
    let tuners = &s.streams.tuners;
    let pool = &tuners.leases;
    let mut order: Vec<&TunerChannel> = candidates.iter().collect();
    // Tuned already (watched or warm), then a free tuner, then a warm one.
    order.sort_by_key(|c| {
        if pool.is_held(&c.device_id, c.stream_id) {
            0
        } else if pool.free(&c.device_id) > 0 {
            1
        } else {
            2
        }
    });
    order.into_iter().find_map(|c| {
        let lease = pool
            .join(&c.device_id, c.stream_id, purpose, session_id)
            .ok()?;
        lease.set_title(lease_title(c));
        lease.detach();
        // Tuning starts here, not when the player comes for the stream.
        Some(tuners.hubs.open(c))
    })
}

/// Hold the channels likely to be opened next; never waited for.
fn warm_soon(s: &AppState) {
    let (tuners, db) = (s.streams.tuners.clone(), s.pool.clone());
    tokio::spawn(async move {
        if let Err(e) = tuners.warm(&db).await {
            tracing::warn!("warming tuners failed: {e}");
        }
    });
}

/// A client says it may open this channel next (the pointer rests on it). A
/// hint: it takes no slot, evicts nobody and is never an error. `warm` says
/// whether it means anything for this channel.
async fn warm_intent(s: &AppState, tuner_id: Option<i64>) -> Response {
    let tuners = &s.streams.tuners;
    let known = match tuner_id {
        Some(tid) => tuners.channel(&s.pool, tid).await.ok().flatten().is_some(),
        None => false,
    };
    let warm = known && tuners.warmer.policy.max > 0;
    if warm {
        tuners.warmer.intent(tuner_id.unwrap_or_default());
        warm_soon(s);
    }
    axum::Json(json!({ "ok": true, "warm": warm })).into_response()
}

/// The hub tracker session `session_id` holds a lease on.
fn leased_hub(s: &AppState, session_id: &str) -> Option<Arc<Hub>> {
    let tuners = &s.streams.tuners;
    let lease = tuners.leases.lease_of(session_id)?;
    tuners.hubs.get(&lease.device_id, lease.channel)
}

/// A player asks for its playlist at least this often.
const STILL_WATCHED: Duration = Duration::from_secs(3);

/// Get the viewer's encoder going, as part of the grant.
fn start_tuner_encoder(s: &AppState, id: &str, sub: &str, audio: Audio) {
    let live = &s.streams.live;
    let Some(hub) = s
        .streams
        .tracker
        .find(sub, Kind::Remux, id)
        .and_then(|r| leased_hub(s, &r.session_id))
    else {
        return;
    };
    // Two devices of one member share a session. It has to suit both, and one
    // nobody reads any more is not taken up again: its picture is old.
    if let Some(e) = live.get_active(id, sub)
        && ((audio == Audio::Aac && e.audio == Some(Audio::Ac3))
            || !live.remux.polled_within(&e.session_id, STILL_WATCHED))
    {
        live.forget(id, sub, &e.session_id);
    }
    if let Err(e) = live.ensure_tuner(id, sub, &hub, audio, Instant::now()) {
        tracing::warn!("tuner encoder: {e}");
    }
}

struct TunerAdmit<'a> {
    tid: i64,
    id: &'a str,
    sub: &'a str,
    admin: bool,
    kind: Kind,
    preview: bool,
    /// None when a preview borrows the viewer's running session (and tuner).
    session_id: Option<&'a str>,
}

/// Admission for a tuner channel: a household slot and one of the device's
/// tuners. The Xtream connection cap is not consulted.
async fn tuner_admit(s: &AppState, headers: &HeaderMap, a: TunerAdmit<'_>) -> Result<(), Response> {
    let candidates = tuner_candidates(s, a.tid).await?;
    let Some(sid) = a.session_id else {
        return Ok(());
    };
    let tracker = &s.streams.tracker;
    let pool = &s.streams.tuners.leases;
    // What this admission would replace gives its tuner back first. Checked
    // before anything is replaced, so a refusal keeps existing playback.
    let leaving: Vec<String> = tracker
        .list()
        .into_iter()
        .filter(|x| {
            x.sub == a.sub
                && ((x.kind == a.kind && x.resource_id == a.id) || (!a.preview && x.kind.is_live()))
        })
        .map(|x| x.session_id)
        .collect();
    if !candidates
        .iter()
        .any(|c| pool.would_join(&c.device_id, c.stream_id, &leaving))
    {
        return Err(tuner_busy(s, &device_ids(&candidates), false).await);
    }
    let acquired = tracker.try_acquire(Acquire {
        sub: a.sub.into(),
        session_id: sid.into(),
        kind: a.kind,
        resource_id: a.id.into(),
        ip: client_ip(headers),
        title: session_title(s, Kind::Live, a.id).await,
        kind_cap: None,
        replace_live: !a.preview,
    });
    if let Err(l) = acquired {
        return Err(limit_429(s, l, a.sub, a.admin).await);
    }
    let purpose = if a.preview {
        Purpose::Preview
    } else {
        Purpose::Live
    };
    let Some(hub) = lease_any(s, &candidates, purpose, sid) else {
        // Lost a race for the last tuner.
        tracker.release(sid);
        return Err(tuner_busy(s, &device_ids(&candidates), false).await);
    };
    if !a.preview {
        (s.streams.tuners.warmer).watching(a.sub, hub.channel.stream_id);
    }
    Ok(())
}

/// The hub of the channel (on whichever device) tracker session `session_id`
/// holds a tuner for, leasing one now when it has none: a playlist URL reaches
/// the byte route without a grant. On a refusal the session is released.
async fn tuner_dial(s: &AppState, session_id: &str, tid: i64) -> Result<Arc<Hub>, Response> {
    let tuners = &s.streams.tuners;
    let release = |r: Response| {
        s.streams.tracker.release(session_id);
        r
    };
    if let Some(l) = tuners.leases.lease_of(session_id) {
        tuners.leases.touch(session_id);
        if let Some(hub) = tuners.hubs.get(&l.device_id, l.channel) {
            return Ok(hub);
        }
        return match tuners.channel(&s.pool, l.channel).await {
            Ok(Some(ch)) => Ok(tuners.hubs.open(&ch)),
            Ok(None) => Err(release(json_error(StatusCode::NOT_FOUND, "not_found"))),
            Err(e) => Err(release(internal(&e.to_string()))),
        };
    }
    let candidates = tuner_candidates(s, tid).await.map_err(release)?;
    match lease_any(s, &candidates, Purpose::Live, session_id) {
        Some(hub) => Ok(hub),
        None => {
            s.streams.tracker.release(session_id);
            Err(tuner_busy(s, &device_ids(&candidates), false).await)
        }
    }
}

/// The device will not give this channel. The caller releases its session
/// first when it is giving up, so that `holders` is what is left.
async fn tuner_refused(s: &AppState, ch: &TunerChannel, why: StreamRefusal) -> Response {
    match why {
        StreamRefusal::AllTunersInUse => {
            tuner_busy(s, std::slice::from_ref(&ch.device_id), true).await
        }
        StreamRefusal::Protected => json_error(StatusCode::FORBIDDEN, "content_protected"),
        _ => json_error(StatusCode::SERVICE_UNAVAILABLE, "channel_offline_upstream"),
    }
}

/// Raw MPEG-TS from a tuner: the hub's bytes, from the latest picture a
/// decoder can start at. No sibling walk and no dead-feed memory (those
/// describe provider feeds).
async fn tuner_live_ts(
    s: &AppState,
    headers: &HeaderMap,
    sub: &str,
    id: &str,
    tid: i64,
) -> Response {
    let streams = &s.streams;
    let tracker = &streams.tracker;
    let session_id = match tracker.find(sub, Kind::Live, id) {
        Some(r) => r.session_id,
        None => {
            let sid = format!("live:{id}:{sub}:{}", uuid::Uuid::new_v4());
            let acquired = tracker.try_acquire(Acquire {
                sub: sub.into(),
                session_id: sid.clone(),
                kind: Kind::Live,
                resource_id: id.into(),
                ip: client_ip(headers),
                title: session_title(s, Kind::Live, id).await,
                kind_cap: None,
                replace_live: false,
            });
            if let Err(l) = acquired {
                return limit_429(s, l, sub, false).await;
            }
            sid
        }
    };
    tracker.heartbeat_by_resource(sub, Kind::Live, id);
    let hub = match tuner_dial(s, &session_id, tid).await {
        Ok(h) => h,
        Err(r) => return r,
    };
    let lease = Arc::new(streams.begin_raw_live(sub, id));
    let mut watch = Watch::default();
    watch.on_abort = Some(Box::new({
        let (lease, streams, session_id) = (lease.clone(), streams.clone(), session_id.clone());
        move || {
            if lease.dispose() {
                streams.tracker.release(&session_id);
            }
        }
    }));
    let mut reader = hub.reader(hub::Join::Latest, false);
    let deadline = Instant::now() + MANIFEST_WAIT;
    let first = loop {
        if let Some(why) = hub.refusal() {
            // Frees the slot and the tuner before the holders are listed.
            drop(watch);
            return tuner_refused(s, &hub.channel, why).await;
        }
        tokio::select! {
            biased;
            () = lease.stop.cancelled() => {
                return json_error(StatusCode::GONE, "session_gone");
            }
            ev = reader.next() => match ev {
                Some(Event::Data(d)) => break d.bytes,
                Some(_) => {}
                None => return json_error(StatusCode::GONE, "session_gone"),
            },
            () = hub.stirred(Duration::from_millis(250)) => {}
        }
        if Instant::now() >= deadline {
            return json_error(StatusCode::SERVICE_UNAVAILABLE, "tuner_unreachable");
        }
    };
    let beat = {
        let (lease, streams, sub, id) = (
            lease.clone(),
            streams.clone(),
            sub.to_string(),
            id.to_string(),
        );
        move || {
            if !lease.is_current() || !streams.tracker.has(&session_id) {
                return false;
            }
            streams.tracker.heartbeat_by_resource(&sub, Kind::Live, &id);
            streams.tuners.leases.touch(&session_id);
            true
        }
    };
    struct St<B> {
        first: Option<Bytes>,
        reader: hub::Reader,
        beat: B,
        last_beat: Option<Instant>,
        stop: CancellationToken,
        /// Releases the session when the body is dropped or ends.
        _watch: Watch,
    }
    let st = St {
        first: Some(first),
        reader,
        beat,
        last_beat: None,
        stop: lease.stop.clone(),
        _watch: watch,
    };
    // The hub reads the device, not this body: a client that stops reading
    // costs nobody else anything and is moved forward when it returns.
    let body = futures_util::stream::unfold(st, |mut st| async move {
        if st
            .last_beat
            .is_none_or(|t| t.elapsed() >= HEARTBEAT_THROTTLE)
        {
            st.last_beat = Some(Instant::now());
            if !(st.beat)() {
                return None;
            }
        }
        if let Some(b) = st.first.take() {
            return Some((Ok::<_, std::io::Error>(b), st));
        }
        loop {
            let ev = tokio::select! {
                biased;
                () = st.stop.cancelled() => return None,
                ev = st.reader.next() => ev?,
            };
            if let Event::Data(d) = ev {
                return Some((Ok(d.bytes), st));
            }
        }
    });
    with_headers(
        Response::new(Body::from_stream(body)),
        &[
            (header::CONTENT_TYPE, "video/mp2t"),
            (header::CACHE_CONTROL, "no-store, no-transform"),
            (header::HeaderName::from_static("x-accel-buffering"), "no"),
        ],
    )
}

/// How long a playlist request that asks for a segment not made yet
/// (`_HLS_msn`) is held.
const BLOCK_LIMIT: Duration = Duration::from_secs(6);

/// The playlist of a tuner channel's encoder session. Query flags the grant
/// put into the URL: `start=1` answer at the first segment and offer blocking
/// reloads (hls.js); `ac3=1` the client plays AC-3; `master=1` a one-line
/// master playlist that announces the captions, whose variant is this URL
/// without the flag.
async fn tuner_manifest(
    s: &AppState,
    claims: &Claims,
    id: &str,
    tid: i64,
    sub: &str,
    q: &[(String, String)],
) -> Response {
    let token = param(q, "t").unwrap_or("");
    let tracker = &s.streams.tracker;
    let Some(reservation) = reservation_of(tracker, id, sub, q) else {
        return json_error(StatusCode::GONE, "session_gone");
    };
    tracker.heartbeat(&reservation.session_id);
    let playlist = |body: String| {
        with_headers(
            Response::new(Body::from(body)),
            &[
                (header::CONTENT_TYPE, "application/vnd.apple.mpegurl"),
                (header::CACHE_CONTROL, "no-store"),
            ],
        )
    };
    let ac3 = param(q, "ac3") == Some("1");
    if param(q, "master") == Some("1") {
        return playlist(format!(
            "#EXTM3U\n#EXT-X-VERSION:4\n#EXT-X-INDEPENDENT-SEGMENTS\n\
             #EXT-X-MEDIA:TYPE=CLOSED-CAPTIONS,GROUP-ID=\"cc\",NAME=\"English\",LANGUAGE=\"en\",\
             AUTOSELECT=YES,DEFAULT=NO,INSTREAM-ID=\"CC1\"\n\
             #EXT-X-STREAM-INF:BANDWIDTH=13000000,CLOSED-CAPTIONS=\"cc\"\n\
             index.m3u8?t={}{}{}\n",
            encode_uri_component(token),
            param(q, "v").map(viewer_query).unwrap_or_default(),
            if ac3 { "&ac3=1" } else { "" }
        ));
    }
    let web = param(q, "start") == Some("1");
    let hub = match tuner_dial(s, &reservation.session_id, tid).await {
        Ok(h) => h,
        Err(r) => return r,
    };
    let live = &s.streams.live;
    let audio = if ac3 { Audio::Ac3 } else { Audio::Aac };
    // A running session keeps the sound it has (see start_tuner_encoder).
    let ensure = || live.ensure_tuner(id, sub, &hub, audio, Instant::now());
    let msn: Option<i64> = param(q, "_HLS_msn").and_then(|v| v.parse().ok());
    let wanted = if web { 1 } else { START_SEGMENTS };
    let started = Instant::now();
    let (text, session) = loop {
        let entry = match ensure() {
            Ok(Some(e)) => e,
            Ok(None) => return remux_unavailable(live, &[]),
            Err(e) => return internal(&e),
        };
        // The viewer left at this very moment, and what `ensure` started would
        // run on for nobody.
        if tracker.find(sub, Kind::Remux, id).is_none() {
            live.forget(id, sub, &entry.session_id);
            return json_error(StatusCode::GONE, "session_gone");
        }
        live.remux.heartbeat(&entry.session_id);
        let text = tokio::fs::read_to_string(&entry.manifest_path)
            .await
            .unwrap_or_default();
        let n = text
            .lines()
            .filter(|l| remux_map::is_seg_file(l.trim()))
            .count();
        let waited = started.elapsed();
        let new = msn.is_none_or(|m| live.newest_sequence(&text, id, sub, &entry.session_id) >= m)
            || waited >= BLOCK_LIMIT;
        if n >= wanted && new {
            break (text, entry.session_id);
        }
        // Nothing to show and the device says why.
        if n == 0
            && let Some(why) = hub.refusal()
        {
            return tuner_refused(s, &hub.channel, why).await;
        }
        if waited >= MANIFEST_WAIT {
            if n > 0 {
                break (text, entry.session_id);
            }
            return remux_unavailable(live, &[]);
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
        if !tracker.has(&reservation.session_id) {
            return json_error(StatusCode::GONE, "session_gone");
        }
    };
    // The wait may have outlived the token.
    if let Err(r) = check_token(s, claims, token, StreamKind::Remux, Some(id)) {
        return r;
    }
    let mut body = live.rewrite(&text, id, &session, sub);
    if web {
        body = body.replacen(
            "#EXTM3U\n",
            "#EXTM3U\n#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES\n",
            1,
        );
    }
    playlist(body)
}

pub(crate) async fn catchup_grant(
    State(s): State<AppState>,
    claims: Claims,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Params,
) -> Response {
    if !is_digits(&id) {
        return json_error(StatusCode::BAD_REQUEST, "invalid_id");
    }
    let start_utc = param(&q, "startUtc").unwrap_or("").to_string();
    let duration = positive_int(param(&q, "durationMin").unwrap_or(""));
    let start = (!start_utc.is_empty())
        .then(|| js_date(&start_utc))
        .flatten();
    let (Some(start), Some(duration)) = (start, duration) else {
        return json_error(StatusCode::BAD_REQUEST, "invalid_params");
    };
    // The rid is streamId|startUtc|durationMin; a '|' would inject a segment.
    if start_utc.contains('|') {
        return json_error(StatusCode::BAD_REQUEST, "rid_invalid");
    }
    let channel: Option<(i64, Option<i64>)> = match sqlx::query_as(
        "SELECT tv_archive, tv_archive_duration FROM channels WHERE stream_id = ?",
    )
    .bind(id.parse::<i64>().unwrap_or(-1))
    .fetch_optional(&s.pool)
    .await
    {
        Ok(c) => c,
        Err(e) => return internal(&e.to_string()),
    };
    let Some((archive, days)) = channel else {
        return json_error(StatusCode::NOT_FOUND, "not_found");
    };
    if archive != 1 {
        return json_error(StatusCode::BAD_REQUEST, "catchup_unavailable");
    }
    let cutoff = chrono::Utc::now() - chrono::TimeDelta::days(days.unwrap_or(7));
    if start < cutoff {
        return json_error(StatusCode::BAD_REQUEST, "beyond_archive_window");
    }
    if !s.streams.panel_allows(&s.config, &s.pool).await {
        return source_unavailable();
    }
    let (sub, admin) = match caller(&claims) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let rid = format!("{id}|{start_utc}|{duration}");
    let session_id = format!("catchup:{id}:{start_utc}:{sub}:{}", now_ms());
    let acquired = s.streams.tracker.try_acquire(Acquire {
        sub: sub.clone(),
        session_id: session_id.clone(),
        kind: Kind::Catchup,
        resource_id: rid.clone(),
        ip: client_ip(&headers),
        title: session_title(&s, Kind::Catchup, &rid).await,
        kind_cap: None,
        replace_live: false,
    });
    if let Err(l) = acquired {
        return limit_429(&s, l, &sub, admin).await;
    }
    // A finite archive re-presents this token on every seek: playback TTL.
    let t = playlist::sign(
        &s.config.stream_token_secret,
        StreamKind::Catchup,
        &rid,
        &sub,
        s.config.iptv_ondemand_token_ttl_secs as i64,
        None,
    );
    axum::Json(json!({
        "url": format!(
            "/api/iptv/stream/catchup/{id}/{}/{duration}.ts?t={t}",
            encode_uri_component(&start_utc)
        ),
        "delivery": "mpegts",
        "sessionId": session_id,
    }))
    .into_response()
}

/// The VOD/series grant body: ext from container_extension.
fn on_demand_grant(
    s: &AppState,
    kind: StreamKind,
    id: &str,
    sub: &str,
    ext: Option<String>,
    session_id: String,
) -> Response {
    let ext = ext.unwrap_or_else(|| "mp4".into()).to_lowercase();
    let t = playlist::sign(
        &s.config.stream_token_secret,
        kind,
        id,
        sub,
        s.config.iptv_ondemand_token_ttl_secs as i64,
        None,
    );
    let hls = ext == "m3u8";
    axum::Json(json!({
        "url": format!("/api/iptv/stream/{}/{id}/{ext}?t={t}", kind.as_wire()),
        "delivery": if hls { "hls" } else { "progressive" },
        "mime": mime(&ext, hls),
        "sessionId": session_id,
    }))
    .into_response()
}

fn mime(ext: &str, hls: bool) -> &'static str {
    match (hls, ext) {
        (true, _) => "application/vnd.apple.mpegurl",
        (false, "mkv") => "video/x-matroska",
        _ => "video/mp4",
    }
}

pub(crate) async fn vod_grant(
    State(s): State<AppState>,
    claims: Claims,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if !is_digits(&id) {
        return json_error(StatusCode::BAD_REQUEST, "invalid_id");
    }
    let (sub, admin) = match caller(&claims) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let detail: Option<(String, Option<String>)> =
        match sqlx::query_as("SELECT name, container_extension FROM vod WHERE stream_id = ?")
            .bind(id.parse::<i64>().unwrap_or(-1))
            .fetch_optional(&s.pool)
            .await
        {
            Ok(d) => d,
            Err(e) => return internal(&e.to_string()),
        };
    let Some((name, ext)) = detail else {
        return json_error(StatusCode::NOT_FOUND, "not_found");
    };
    if !s.streams.panel_allows(&s.config, &s.pool).await {
        return source_unavailable();
    }
    let session_id = format!("vod:{id}:{sub}:{}", now_ms());
    let acquired = s.streams.tracker.try_acquire(Acquire {
        sub: sub.clone(),
        session_id: session_id.clone(),
        kind: Kind::Vod,
        resource_id: id.clone(),
        ip: client_ip(&headers),
        title: Some(name),
        kind_cap: None,
        replace_live: false,
    });
    if let Err(l) = acquired {
        return limit_429(&s, l, &sub, admin).await;
    }
    on_demand_grant(&s, StreamKind::Vod, &id, &sub, ext, session_id)
}

pub(crate) async fn series_grant(
    State(s): State<AppState>,
    claims: Claims,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if !is_word_id(&id) {
        return json_error(StatusCode::BAD_REQUEST, "invalid_id");
    }
    let (sub, admin) = match caller(&claims) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let row: Option<(Option<String>,)> = match sqlx::query_as(
        "SELECT container_extension FROM series_episodes WHERE episode_id = ?",
    )
    .bind(&id)
    .fetch_optional(&s.pool)
    .await
    {
        Ok(r) => r,
        Err(e) => return internal(&e.to_string()),
    };
    let Some((ext,)) = row else {
        return json_error(StatusCode::NOT_FOUND, "not_found");
    };
    if !s.streams.panel_allows(&s.config, &s.pool).await {
        return source_unavailable();
    }
    let session_id = format!("series:{id}:{sub}:{}", now_ms());
    let acquired = s.streams.tracker.try_acquire(Acquire {
        sub: sub.clone(),
        session_id: session_id.clone(),
        kind: Kind::Series,
        resource_id: id.clone(),
        ip: client_ip(&headers),
        title: session_title(&s, Kind::Series, &id).await,
        kind_cap: None,
        replace_live: false,
    });
    if let Err(l) = acquired {
        return limit_429(&s, l, &sub, admin).await;
    }
    on_demand_grant(&s, StreamKind::Series, &id, &sub, ext, session_id)
}

// ---- byte routes -------------------------------------------------------------------

/// Raw live MPEG-TS for browsers and external players. Playlist URLs arrive
/// without a grant, so a missing reservation is taken here under the cap.
pub(crate) async fn live_ts(
    State(s): State<AppState>,
    claims: Claims,
    headers: HeaderMap,
    Path(file): Path<String>,
    Query(q): Params,
) -> Response {
    let Some(id) = file.strip_suffix(".ts").filter(|i| !i.is_empty()) else {
        return json_error(StatusCode::NOT_FOUND, "not_found");
    };
    let (sub, _) = match check_token(
        &s,
        &claims,
        param(&q, "t").unwrap_or(""),
        StreamKind::Live,
        Some(id),
    ) {
        Ok(v) => v,
        Err(r) => return r,
    };
    if let Some(tid) = tuner::tuner_id(id) {
        return tuner_live_ts(&s, &headers, &sub, id, tid).await;
    }
    let streams = &s.streams;
    let tracker = &streams.tracker;
    let session_id = match tracker.find(&sub, Kind::Live, id) {
        Some(r) => r.session_id,
        None => {
            let sid = format!("live:{id}:{sub}:{}", uuid::Uuid::new_v4());
            let acquired = tracker.try_acquire(Acquire {
                sub: sub.clone(),
                session_id: sid.clone(),
                kind: Kind::Live,
                resource_id: id.into(),
                ip: client_ip(&headers),
                title: session_title(&s, Kind::Live, id).await,
                kind_cap: Some(live_kind_cap(&s.config)),
                replace_live: false,
            });
            if let Err(l) = acquired {
                return limit_429(&s, l, &sub, false).await;
            }
            sid
        }
    };
    tracker.heartbeat_by_resource(&sub, Kind::Live, id);
    // A feed check's capture never holds a slot a viewer needs.
    streams.live.remux.yield_aux("raw-live", AUX_YIELD).await;
    // A replaced remux child can still be draining its provider socket.
    let cap = s.config.iptv_max_upstream_connections as usize;
    let deadline = Instant::now() + DRAIN_WAIT;
    while streams.live_upstream_count() > cap && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(100)).await;
        if !tracker.has(&session_id) {
            return json_error(StatusCode::GONE, "session_gone");
        }
    }
    if streams.live_upstream_count() > cap {
        tracker.release(&session_id);
        return status_json(
            StatusCode::TOO_MANY_REQUESTS,
            json!({
                "ok": false,
                "reason": "iptv_concurrency_limit",
                "limit": cap,
                "current": streams.live_upstream_count(),
                "sessions": enrich(&s, tracker.list(), &sub, false).await,
            }),
        );
    }
    let upstream = match streams.upstream_for(&s.pool, &s.config, id).await {
        Ok(u) => u,
        Err(e) => return e.response(),
    };
    let candidates = match sibling_feeds(&s.pool, id).await {
        Ok(c) => c,
        Err(e) => return internal(&e.to_string()),
    };

    let lease = Arc::new(streams.begin_raw_live(&sub, id));
    let release = {
        let (lease, streams, session_id) = (lease.clone(), streams.clone(), session_id.clone());
        move || {
            if lease.dispose() {
                streams.tracker.release(&session_id);
            }
        }
    };
    let mut watch = Watch::default();
    watch.on_abort = Some(Box::new(release.clone()));
    watch.stop = Some(lease.stop.clone());
    // Walk self then siblings, skipping remembered placeholders; a down or
    // refused candidate falls through to the next.
    let mut dialed = None;
    let order: Vec<String> = streams
        .dead
        .healthy_first(candidates.iter().map(String::as_str))
        .into_iter()
        .map(String::from)
        .collect();
    for feed in order {
        if streams.dead.is_dead(&feed) {
            continue;
        }
        let target = match Url::parse(&upstream.feed_url(&feed)) {
            Ok(u) => u,
            Err(_) => return internal("xtream_bad_host"),
        };
        // A superseded lease drops its dial before headers arrive, so a
        // retune never holds a second provider socket next to the new one.
        let dial = tokio::select! {
            biased;
            () = lease.stop.cancelled() => {
                release();
                return json_error(StatusCode::GONE, "session_gone");
            }
            r = fetch_guarded(&streams.http, target, None, false) => r,
        };
        match dial {
            Ok(res) if res.status().is_success() => {
                dialed = Some((feed, res));
                break;
            }
            Ok(_) => {}
            Err(e) if e.is_blocked() => {}
            Err(e) => return internal(&format!("{e:?}")),
        }
    }
    let Some((feed, upstream)) = dialed else {
        // Every candidate dead or down: off the air upstream (terminal).
        return json_error(StatusCode::SERVICE_UNAVAILABLE, "channel_offline_upstream");
    };
    let dialed_at = Instant::now();
    watch.beat = Some(Box::new({
        let (lease, streams, sub, id, session_id) = (
            lease.clone(),
            streams.clone(),
            sub.clone(),
            id.to_string(),
            session_id.clone(),
        );
        move || {
            if !lease.is_current() || !streams.tracker.has(&session_id) {
                return false;
            }
            streams.tracker.heartbeat_by_resource(&sub, Kind::Live, &id);
            true
        }
    }));
    watch.on_eof = Some(Box::new({
        let (lease, streams) = (lease.clone(), streams.clone());
        move || {
            if !lease.is_current() {
                return;
            }
            if dialed_at.elapsed() <= DEAD_FEED_CLEAN_EOF {
                streams.dead.strike(&feed);
            }
            release();
        }
    }));
    let res = Response::new(watched_body(upstream, watch));
    with_headers(
        res,
        &[
            (header::CONTENT_TYPE, "video/mp2t"),
            (header::CACHE_CONTROL, "no-store, no-transform"),
            (header::HeaderName::from_static("x-accel-buffering"), "no"),
        ],
    )
}

pub(crate) async fn catchup_ts(
    State(s): State<AppState>,
    claims: Claims,
    headers: HeaderMap,
    Path((id, start_utc, file)): Path<(String, String, String)>,
    Query(q): Params,
) -> Response {
    if !is_digits(&id) {
        return json_error(StatusCode::BAD_REQUEST, "invalid_id");
    }
    let Some(duration) = file.strip_suffix(".ts").and_then(positive_int) else {
        return json_error(StatusCode::BAD_REQUEST, "invalid_params");
    };
    let Some(start) = js_date(&start_utc) else {
        return json_error(StatusCode::BAD_REQUEST, "invalid_params");
    };
    let rid = format!("{id}|{start_utc}|{duration}");
    let (sub, _) = match check_token(
        &s,
        &claims,
        param(&q, "t").unwrap_or(""),
        StreamKind::Catchup,
        Some(&rid),
    ) {
        Ok(v) => v,
        Err(r) => return r,
    };
    if let Some(r) = hold_slot(&s, &headers, &sub, Kind::Catchup, &rid).await {
        return r;
    }
    let creds = match creds(&s) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let target = match url(&format!(
        "{}/streaming/timeshift.php?username={}&password={}&stream={id}&start={}&duration={duration}",
        creds.host,
        encode_uri_component(&creds.username),
        encode_uri_component(&creds.password),
        start.format("%Y-%m-%d:%H-%M"),
    )) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let tracker_owner = s.streams.clone();
    let (beat_sub, beat_rid) = (sub.clone(), rid.clone());
    let mut watch = Watch::default();
    watch.beat = Some(Box::new({
        let streams = s.streams.clone();
        move || {
            streams
                .tracker
                .heartbeat_by_resource(&beat_sub, Kind::Catchup, &beat_rid);
            true
        }
    }));
    watch.on_abort = Some(Box::new(move || {
        tracker_owner
            .tracker
            .release_by_resource(&sub, Kind::Catchup, &rid);
    }));
    match fetch_guarded(&s.streams.http, target, None, false).await {
        Ok(res) if res.status().is_success() => with_headers(
            Response::new(watched_body(res, watch)),
            &[
                (header::CONTENT_TYPE, "video/mp2t"),
                (header::CACHE_CONTROL, "no-store"),
            ],
        ),
        Ok(res) => {
            watch.disarm();
            upstream_status(res.status())
        }
        Err(e) => {
            watch.disarm();
            if e.is_blocked() {
                json_error(StatusCode::BAD_REQUEST, "bad_upstream")
            } else {
                internal(&format!("{e:?}"))
            }
        }
    }
}

pub(crate) async fn vod_bytes(
    state: State<AppState>,
    claims: Claims,
    headers: HeaderMap,
    Path((id, ext)): Path<(String, String)>,
    q: Params,
) -> Response {
    on_demand_bytes(state, claims, headers, Kind::Vod, id, ext, q).await
}

pub(crate) async fn series_bytes(
    state: State<AppState>,
    claims: Claims,
    headers: HeaderMap,
    Path((id, ext)): Path<(String, String)>,
    q: Params,
) -> Response {
    on_demand_bytes(state, claims, headers, Kind::Series, id, ext, q).await
}

/// VOD/series bytes: an HLS playlist is rewritten (tagged with this grant so
/// segment fetches keep its slot), anything else is range-proxied.
async fn on_demand_bytes(
    State(s): State<AppState>,
    claims: Claims,
    headers: HeaderMap,
    kind: Kind,
    id: String,
    ext: String,
    Query(q): Params,
) -> Response {
    let ext = ext.to_lowercase();
    // Both land raw in the provider URL, so plain tokens only.
    let ext_ok = (1..=5).contains(&ext.len())
        && ext
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
    if !is_word_id(&id) || !ext_ok {
        return json_error(StatusCode::BAD_REQUEST, "invalid_id");
    }
    let (token_kind, path, owner_kind) = match kind {
        Kind::Vod => (StreamKind::Vod, "movie", "vod"),
        _ => (StreamKind::Series, "series", "series"),
    };
    let (sub, _) = match check_token(
        &s,
        &claims,
        param(&q, "t").unwrap_or(""),
        token_kind,
        Some(&id),
    ) {
        Ok(v) => v,
        Err(r) => return r,
    };
    if let Some(r) = hold_slot(&s, &headers, &sub, kind, &id).await {
        return r;
    }
    let creds = match creds(&s) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let upstream = format!(
        "{}/{path}/{}/{}/{id}.{ext}",
        creds.host,
        encode_uri_component(&creds.username),
        encode_uri_component(&creds.password)
    );
    if ext == "m3u8" {
        // The playlist is fetched once; its segment fetches carry the grant.
        let owner = Owner {
            kind: owner_kind,
            id: id.clone(),
        };
        return hls::fetch_and_rewrite(&rewrite(&s, &sub), &upstream, Some(&owner)).await;
    }
    let target = match url(&upstream) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let streams = s.streams.clone();
    let mut watch = Watch::default();
    watch.on_abort = Some(Box::new(move || {
        streams.tracker.release_by_resource(&sub, kind, &id);
    }));
    let range = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
    match fetch_guarded(&s.streams.http, target, range, false).await {
        Ok(res) if res.status().is_success() => {
            proxied(res, HeaderValue::from_static(mime(&ext, false)), watch)
        }
        Ok(res) => {
            watch.disarm();
            upstream_status(res.status())
        }
        Err(e) => {
            watch.disarm();
            if e.is_blocked() {
                json_error(StatusCode::BAD_REQUEST, "bad_upstream")
            } else {
                internal(&format!("{e:?}"))
            }
        }
    }
}

/// Segments the first manifest response waits for.
pub(crate) const START_SEGMENTS: usize = 4;
/// What a native player's later answers need: it may reject a live playlist
/// with one segment.
pub(crate) const NATIVE_MIN_SEGMENTS: usize = 2;
/// Well inside the client's 25 s readiness watchdog. A feed that declares a
/// track late is probed twice, the second time for ten seconds.
pub(crate) const MANIFEST_WAIT: Duration = Duration::from_secs(15);

/// 503 for a missing session: terminal when every candidate feed is dead,
/// otherwise a transient warming retry (re-dialing here is the churn that
/// trips the provider's abuse block, so the throttle decides).
fn remux_unavailable(live: &LiveMap, candidates: &[String]) -> Response {
    if live.is_offline(candidates) {
        return json_error(StatusCode::SERVICE_UNAVAILABLE, "channel_offline_upstream");
    }
    with_headers(
        json_error(StatusCode::SERVICE_UNAVAILABLE, "remux_warming"),
        &[(header::RETRY_AFTER, "3")],
    )
}

/// Check that the stream behind this viewer's session carries the channel they
/// picked; if it carries another, switch them (feed_verify). Cheap per poll: a
/// session is only ever checked once.
fn start_feed_check(s: &AppState, creds: &Creds, e: &remux_map::Entry) {
    let (Ok(tuned), Ok(dialed)) = (e.stream_id.parse(), e.dialed_stream_id.parse()) else {
        return;
    };
    let streams = s.streams.clone();
    let io = Arc::new(LiveIo::new(
        streams.live.remux.clone(),
        streams.dead.clone(),
        creds,
    ));
    let r = LiveSessionRef {
        tuned,
        dialed,
        session_id: e.session_id.clone(),
        dir: e.dir.clone(),
        started_at_ms: chrono::Utc::now().timestamp_millis()
            - e.started_at.elapsed().as_millis() as i64,
    };
    let (st, stream_id, sub, sid) = (
        streams.clone(),
        e.stream_id.clone(),
        e.sub.clone(),
        e.session_id.clone(),
    );
    let is_active = Arc::new(move || {
        st.live
            .get_active(&stream_id, &sub)
            .is_some_and(|x| x.session_id == sid)
    });
    let (st, stream_id, sub, sid) = (
        streams.clone(),
        e.stream_id.clone(),
        e.sub.clone(),
        e.session_id.clone(),
    );
    streams
        .feed
        .schedule_live(io, s.pool.clone(), r, is_active, move |to| {
            st.live
                .redirect(&stream_id, &sub, &to.to_string(), &sid, Instant::now())
        });
}

/// The AVPlayer live playlist: ensure the viewer's remux session, wait for a
/// small starting window, and serve it rewritten to signed segment URLs.
pub(crate) async fn remux_manifest(
    State(s): State<AppState>,
    claims: Claims,
    Path(id): Path<String>,
    Query(q): Params,
) -> Response {
    if !is_digits(&id) {
        return json_error(StatusCode::BAD_REQUEST, "invalid_id");
    }
    let token = param(&q, "t").unwrap_or("");
    let (sub, _) = match check_token(&s, &claims, token, StreamKind::Remux, Some(&id)) {
        Ok(v) => v,
        Err(r) => return r,
    };
    if let Some(tid) = tuner::tuner_id(&id) {
        return tuner_manifest(&s, &claims, &id, tid, &sub, &q).await;
    }
    let tracker = &s.streams.tracker;
    // Every poll keeps the grant's slot alive; a released slot never reopens.
    let Some(reservation) = reservation_of(tracker, &id, &sub, &q) else {
        return json_error(StatusCode::GONE, "session_gone");
    };
    tracker.heartbeat(&reservation.session_id);
    let owns = || tracker.has(&reservation.session_id);
    let upstream = match s.streams.upstream_for(&s.pool, &s.config, &id).await {
        Ok(u) => u,
        Err(e) => return e.response(),
    };
    let url_for = |sid: &str| upstream.feed_url(sid);
    let live = &s.streams.live;
    let feeds_of = async || -> Result<Vec<String>, Response> {
        sibling_feeds(&s.pool, &id)
            .await
            .map_err(|e| internal(&e.to_string()))
    };
    let dialing = live.get_active(&id, &sub).is_none();
    // Itself first, then siblings; dead placeholders are skipped. Resolved
    // only for a dial: the scan walks every channel, too slow for each poll.
    let mut candidates = if dialing {
        match feeds_of().await {
            Ok(c) => c,
            Err(r) => return r,
        }
    } else {
        Vec::new()
    };
    let ensure = |feeds: &[String]| {
        live.ensure(
            &EnsureOpts {
                stream_id: &id,
                sub: &sub,
                feeds,
                url_for: &url_for,
            },
            Instant::now(),
        )
    };
    // About to dial for a viewer: a feed check's capture gives up its slot first.
    if dialing {
        live.remux.yield_aux("remux", AUX_YIELD).await;
    }
    // The viewer's other channels were freed at grant time, not here: on this
    // hot path two overlapping sessions of one sub would kill each other.
    let mut entry = match ensure(&candidates) {
        Ok(Some(e)) => e,
        Ok(None) => return remux_unavailable(live, &candidates),
        Err(e) => return internal(&e),
    };
    live.remux.heartbeat(&entry.session_id);
    if s.config.iptv_feed_check
        && let Some(creds) = upstream.creds()
    {
        start_feed_check(&s, creds, &entry);
    }
    // The web player asks with `start=1`: it plays a single segment, and holds
    // the picture itself until it can go on. A native player starts on whatever
    // is listed, and with fewer than START_SEGMENTS it stalls on healthy feeds.
    let holds = param(&q, "start") == Some("1");
    let later = if holds { 1 } else { NATIVE_MIN_SEGMENTS };
    let deadline = Instant::now() + MANIFEST_WAIT;
    // A channel not yet known to deliver evenly waits for a window that rides
    // out a pause, but only before this session's first answer: a player that
    // has started would be starved by the wait. Asked anew each time round, as
    // a sibling feed may have taken over.
    let ready = |e: &remux_map::Entry| {
        live.remux.is_settled(&e.session_id)
            && match live.remux.full_start(&e.dialed_stream_id) {
                _ if !live.remux.early_starts() => {
                    remux_map::manifest_ready(&e.manifest_path, START_SEGMENTS)
                }
                _ if live.has_served(&id, &sub, &e.session_id) => {
                    remux_map::manifest_ready(&e.manifest_path, later)
                }
                Some(secs) => {
                    remux_map::manifest_ready(&e.manifest_path, START_SEGMENTS)
                        && remux_map::listed_seconds(&e.manifest_path) >= secs
                }
                None if holds => remux_map::manifest_ready(&e.manifest_path, 1),
                None => remux_map::manifest_ready(&e.manifest_path, START_SEGMENTS),
            }
    };
    while !ready(&entry) && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
        if !owns() {
            return json_error(StatusCode::GONE, "session_gone");
        }
        // A copy session that found non-H.264 input kills itself; re-ensure so
        // it respawns as a re-encode within this request. None = cooldown.
        // A poll that joined a running session resolved no siblings: do it now
        // that the session is gone, or the redial goes back to the same feed.
        if candidates.is_empty() && live.get_active(&id, &sub).is_none() {
            candidates = match feeds_of().await {
                Ok(c) => c,
                Err(r) => return r,
            };
        }
        match ensure(&candidates) {
            Ok(Some(e)) => entry = e,
            Ok(None) => break,
            Err(e) => return internal(&e),
        }
        live.remux.heartbeat(&entry.session_id);
    }
    // A slow channel serves what it has; only a missing manifest is a retry,
    // and the session is left running (forgetting it feeds respawn churn).
    let text = match tokio::fs::read_to_string(&entry.manifest_path).await {
        Ok(t) if live.remux.is_settled(&entry.session_id) => t,
        _ => return remux_unavailable(live, &candidates),
    };
    if !owns() {
        return json_error(StatusCode::GONE, "session_gone");
    }
    // The wait may have outlived the token.
    if let Err(r) = check_token(&s, &claims, token, StreamKind::Remux, Some(&id)) {
        return r;
    }
    let body = live.rewrite(&text, &id, &entry.session_id, &sub);
    with_headers(
        Response::new(Body::from(body)),
        &[
            (header::CONTENT_TYPE, "application/vnd.apple.mpegurl"),
            (header::CACHE_CONTROL, "no-store"),
        ],
    )
}

/// One remux segment, bound by its token to a session of this viewer.
pub(crate) async fn remux_seg(
    State(s): State<AppState>,
    claims: Claims,
    Path(id): Path<String>,
    Query(q): Params,
) -> Response {
    if !is_digits(&id) {
        return json_error(StatusCode::BAD_REQUEST, "invalid_id");
    }
    let (sub, rid) = match check_token(
        &s,
        &claims,
        param(&q, "t").unwrap_or(""),
        StreamKind::Remux,
        None,
    ) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let Some((session_id, seg)) = remux_map::segment_resource(&rid) else {
        return json_error(StatusCode::BAD_REQUEST, "bad_resource");
    };
    if !s
        .streams
        .tracker
        .heartbeat_by_resource(&sub, Kind::Remux, &id)
    {
        return json_error(StatusCode::GONE, "session_gone");
    }
    let live = &s.streams.live;
    let Some(entry) = live
        .get_active(&id, &sub)
        .filter(|e| e.session_id == session_id)
    else {
        return json_error(StatusCode::GONE, "session_gone");
    };
    let Ok(file) = tokio::fs::File::open(entry.dir.join(seg)).await else {
        return json_error(StatusCode::NOT_FOUND, "segment_gone");
    };
    live.remux.heartbeat(&entry.session_id);
    with_headers(
        Response::new(Body::from_stream(tokio_util::io::ReaderStream::new(file))),
        &[
            (header::CONTENT_TYPE, "video/mp2t"),
            (header::CACHE_CONTROL, "no-store"),
        ],
    )
}

fn rewrite<'a>(s: &'a AppState, sub: &'a str) -> Rewrite<'a> {
    Rewrite {
        http: &s.streams.http,
        secret: &s.config.stream_token_secret,
        sub,
        // Segment URLs are fetched for the whole runtime: playback TTL.
        ttl: s.config.iptv_ondemand_token_ttl_secs as i64,
        timeout: Duration::from_millis(s.config.iptv_manifest_fetch_timeout_ms),
        max_bytes: s.config.iptv_manifest_max_bytes,
    }
}

/// A signed on-demand HLS segment or sub-playlist. The rid comes from
/// provider-controlled manifest lines, so every hop must be public.
pub(crate) async fn segment(
    State(s): State<AppState>,
    claims: Claims,
    headers: HeaderMap,
    Query(q): Params,
) -> Response {
    let c = match playlist::verify(&s.config.stream_token_secret, param(&q, "u").unwrap_or("")) {
        Ok(c) if c.k == StreamKind::Segment => c,
        Ok(_) => {
            return unauthorized(json!({ "error": "invalid_token", "detail": "kind_mismatch" }));
        }
        Err(d) => return unauthorized(json!({ "error": "invalid_token", "detail": d })),
    };
    let sub = match member_sub(&claims, &c.sub) {
        Ok(sub) => sub,
        Err(r) => return r,
    };
    // For HLS VOD/series this route IS the playback: keep the grant's slot.
    let owner = hls::parse_owner(param(&q, "ok"), param(&q, "oid"));
    if let Some(o) = &owner {
        let kind = if o.kind == "vod" {
            Kind::Vod
        } else {
            Kind::Series
        };
        if let Some(r) = hold_slot(&s, &headers, &sub, kind, &o.id).await {
            return r;
        }
    }
    let target = match url(&c.rid) {
        Ok(u) => u,
        Err(r) => return r,
    };
    if target.path().to_lowercase().ends_with(".m3u8") {
        return hls::fetch_and_rewrite(&rewrite(&s, &sub), &c.rid, owner.as_ref()).await;
    }
    let range = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
    match fetch_guarded(&s.streams.http, target, range, true).await {
        Ok(res) if res.status().is_success() => {
            let ct = res
                .headers()
                .get(header::CONTENT_TYPE)
                .cloned()
                .unwrap_or(HeaderValue::from_static("application/octet-stream"));
            proxied(res, ct, Watch::default())
        }
        Ok(res) => upstream_status(res.status()),
        Err(e) if e.is_blocked() => json_error(StatusCode::BAD_REQUEST, "bad_upstream"),
        Err(e) => internal(&format!("{e:?}")),
    }
}

/// Fuzz entry: the path/query/header decoders of the stream routes.
#[doc(hidden)]
pub fn fuzz_decoders(data: &[u8]) {
    let text = String::from_utf8_lossy(data);
    if let Some(n) = positive_int(&text) {
        assert!(n > 0);
    }
    let enc = encode_uri_component(&text);
    assert!(
        enc.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.!~*'()%".contains(&b))
    );
    // A viewer's place survives its URL, and adds no parameter of its own.
    let uri = format!("/x?t=1{}", viewer_query(&text));
    // Longer than a request line may be.
    if let Ok(uri) = uri.parse::<axum::http::Uri>() {
        let Query(q) = Query::<Vec<(String, String)>>::try_from_uri(&uri).unwrap();
        assert_eq!(q.len(), 2);
        assert_eq!(param(&q, "v"), Some(&*text));
    }
    let _ = is_digits(&text);
    let _ = mime(&text, data.len().is_multiple_of(2));
    let mut headers = HeaderMap::new();
    let mut lines = data.split(|&b| b == b'\n');
    for name in ["cf-connecting-ip", "x-forwarded-for"] {
        if let Some(v) = lines.next().and_then(|l| HeaderValue::from_bytes(l).ok()) {
            headers.insert(name, v);
        }
    }
    if let Some(ip) = client_ip(&headers) {
        assert!(!ip.is_empty() && ip.trim() == ip);
    }
}

#[cfg(test)]
mod tests;
