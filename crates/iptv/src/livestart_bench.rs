//! Live channel start benchmark. Drives the real engine end to end: the real
//! router (`remux_manifest`, `remux_seg`, the grant and release routes), the
//! real ffmpeg through the egress proxy, and a client that behaves like a
//! player, against an upstream on 127.0.0.1. Nothing here changes the engine.
//!
//! Definitions:
//!
//! - Time to picture (engine-side): from the client sending its first playlist
//!   request for a channel to the client holding a complete first media
//!   segment that starts with a decodable video keyframe. Reported together
//!   with its parts: time until the playlist request is answered
//!   (`manifest_ms`), and time until that first segment is fully fetched
//!   (`picture_ms`).
//! - Cold start: the engine process is running but holds no session and no
//!   upstream connection for that channel; the request must dial the source,
//!   probe it and build the first segment.
//! - Warm start: the engine already holds a running session for that channel
//!   with at least one segment written when the request arrives (viewer
//!   returns to a channel, or the channel was kept ready).
//! - Stall: in the player model, any moment after playback has started when
//!   the playhead reaches the end of buffered media and must wait. Reported as
//!   stalls per viewing hour and total stalled seconds.
//! - Source pacing profiles: `realtime` (bytes arrive at exactly 1x from the
//!   moment of connect, worst case), `burst3` (the source sends the most
//!   recent 3 s immediately, then 1x). Both are reported; neither is the
//!   production score (that comes from the NAS's `remux_runs` rows).
//!
//! Run it (needs ffmpeg on PATH; about 25 minutes with the defaults):
//!
//! ```text
//! LIVESTART_BENCH=1 LIVESTART_OUT=/path/result.json \
//!   cargo test -p iptv --lib livestart_bench::bench -- --ignored --exact --nocapture
//! ```
//!
//! Environment (all optional):
//!
//! - `LIVESTART_OUT`: the JSON result file (default `livestart.json` in the
//!   system temp dir); a Markdown table is written beside it as `.md`.
//! - `LIVESTART_PROFILES` (`realtime,burst3`), `LIVESTART_GOPS` (`1,2`; seconds
//!   or `irregular`): the built-in synthetic origin's matrix.
//! - `LIVESTART_ORIGIN=http://127.0.0.1:PORT`: use an external origin instead.
//!   It must answer `GET /live/<user>/<pass>/<id>.ts` with an endless MPEG-TS
//!   (`LIVESTART_USER` / `LIVESTART_PASS`, default `benchuser` / `benchpass`).
//!   `LIVESTART_STREAM_IDS=11,12` names the ids to dial (cycled) and
//!   `LIVESTART_LABEL` the scenario. The origin owns the pacing; connect time
//!   and keyframe wait are then unknown to the bench and reported as null.
//! - `LIVESTART_RUNS` (5) cold runs and `LIVESTART_WARM_RUNS` (5) warm runs
//!   per scenario; `LIVESTART_WATCH_S` (60) seconds watched per cold run.
//! - `LIVESTART_START_BEHIND_S`, `LIVESTART_NEEDS_SEGMENTS`: an extra player
//!   rule (`custom`) beside the built-in `first` (start at the first listed
//!   segment once it is in hand) and `edge3` (start three target durations
//!   behind the live edge, the AVPlayer and hls.js default).
//! - `LIVESTART_START=1`: ask for the playlist at its first segment, as the web
//!   player does; unset waits for the native players' starting window.
//! - `LIVESTART_PROVEN=1`: the engine has already watched the channel deliver
//!   evenly for ten minutes, so it starts early. Unset, every run is
//!   an unproven channel (until a run sees it pause: that is remembered).
//!   `serve` honours it too.
//! - `LIVESTART_EARLY=0` runs the engine as shipped, with `IPTV_EARLY_START`
//!   unset: every start is a full one.
//! - `LIVESTART_FEED_CHECK=0` turns the engine's picture checks off (the
//!   production default, on, is the bench default).
//! - `LIVESTART_CATALOG` (5000): filler channels, so the sibling scan a dial
//!   makes has a catalog to walk. `LIVESTART_CACHE`: where the encoded
//!   synthetic sources are kept between invocations.
//!
//! A cold run's timeline (all ms from the first playlist request): `dial_ms`
//! the origin saw the connection, `input_ms` ffmpeg finished probing,
//! `seg_open_ms[n]` ffmpeg opened segment n (so segment n-1 is complete),
//! `manifest_ms` and `picture_ms` as defined above. `engine_first_segment_ms`
//! is the `remux_runs.first_segment_ms` the engine saved for the same launch.
//! Percentiles interpolate linearly between ranks.

mod origin;
mod player;
mod serve;

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use emerald_contracts::internal_principal::{self, InternalClaims};
use emerald_contracts::stream_token::StreamKind;
use serde_json::{Value, json};

use crate::api::{AppState, router};
use crate::concurrency::{Acquire, Kind};
use crate::remux_map::manifest_ready;
use crate::streams::{MANIFEST_WAIT, START_SEGMENTS};
use origin::{Origin, Pacing, Source};
use player::{Held, Playlist, Rule, parse_playlist, play, starts_with_keyframe};

const PRINCIPAL_SECRET: &str = "pppppppppppppppppppppppppppppppppppppppp";
const SUB: &str = "plex:42";

/// The engine's remux log lines (ffmpeg's stderr), stamped as they arrive.
static LOG: Mutex<Vec<(Instant, String)>> = Mutex::new(Vec::new());

struct Capture;

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Capture {
    fn on_event(&self, e: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        struct Message(String);
        impl tracing::field::Visit for Message {
            fn record_debug(&mut self, f: &tracing::field::Field, v: &dyn std::fmt::Debug) {
                if f.name() == "message" {
                    self.0 = format!("{v:?}");
                }
            }
        }
        if e.metadata().target().starts_with("iptv::remux") {
            let mut m = Message(String::new());
            e.record(&mut m);
            LOG.lock().unwrap().push((Instant::now(), m.0));
        }
    }
}

fn env(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.trim().is_empty())
}

fn env_or<T: std::str::FromStr>(key: &str, default: T) -> T {
    env(key)
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(default)
}

fn list(key: &str, default: &str) -> Vec<String> {
    let raw = env(key).unwrap_or_else(|| default.to_string());
    raw.split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

fn ms(from: Instant, to: Instant) -> f64 {
    (to.saturating_duration_since(from).as_micros() as f64 / 100.0).round() / 10.0
}

/// One engine (router, state, ffmpeg egress) wired to one upstream.
struct Engine {
    state: AppState,
    base: String,
    http: emerald_fetch::InternalFetcher,
    origin: Option<Origin>,
    _dirs: (tempfile::TempDir, tempfile::TempDir),
}

impl Engine {
    async fn start(upstream: &str, origin: Option<Origin>) -> Engine {
        crate::xtream::test_public(upstream);
        let (pool, dir) = crate::catalog::tests::pool().await;
        let sql = format!(
            "INSERT INTO categories (category_id, kind, name, parent_id) VALUES (1, 'live', 'Bench', 0);
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {})
             INSERT INTO channels (stream_id, num, name, category_id, tv_archive, tv_archive_duration, fetched_at)
             SELECT 1000000 + i, 1000000 + i, 'Filler ' || i, 1, 0, 0, '2026-01-01T00:00:00Z' FROM n;",
            env_or("LIVESTART_CATALOG", 5000usize).max(1)
        );
        crate::catalog::tests::exec(&pool, &sql).await;
        let tmp = tempfile::tempdir().unwrap();
        let (user, pass) = creds();
        let config = crate::config::test_config(&[
            ("MEDIA_INTERNAL_PRINCIPAL_MODE", "enforce"),
            ("INTERNAL_PRINCIPAL_SECRET", PRINCIPAL_SECRET),
            ("XTREAM_HOST", upstream),
            ("XTREAM_USERNAME", &user),
            ("XTREAM_PASSWORD", &pass),
            ("IPTV_REMUX_TMP_DIR", tmp.path().to_str().unwrap()),
            (
                "IPTV_FEED_CHECK",
                &env_or("LIVESTART_FEED_CHECK", "1".to_string()),
            ),
            (
                "IPTV_EARLY_START",
                &env_or("LIVESTART_EARLY", "1".to_string()),
            ),
        ]);
        let state = AppState::new(pool, std::sync::Arc::new(config));
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        let app = router(state.clone());
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        Engine {
            state,
            http: emerald_fetch::InternalFetcher::builder()
                .origin(&base)
                .build()
                .unwrap(),
            base,
            origin,
            _dirs: (dir, tmp),
        }
    }

    fn bearer() -> String {
        let now = chrono::Utc::now().timestamp();
        let claims = InternalClaims {
            iss: "eex".into(),
            sub: SUB.into(),
            role: "admin".into(),
            auth_mode: "plex".into(),
            server_id: "srv".into(),
            device_id: None,
            req_id: "bench".into(),
            iat: now,
            exp: now + 60,
        };
        let jwe = internal_principal::encrypt_with_secret(PRINCIPAL_SECRET.as_bytes(), &claims);
        format!("Bearer {jwe}")
    }

    async fn send(&self, method: emerald_fetch::Method, path: &str) -> (StatusCode, Vec<u8>) {
        let res = self
            .http
            .request(method, format!("{}{path}", self.base))
            .header("authorization", Self::bearer())
            .send()
            .await
            .expect("the engine answers");
        let status = StatusCode::from_u16(res.status().as_u16()).unwrap();
        (
            status,
            res.bytes().await.map(|b| b.to_vec()).unwrap_or_default(),
        )
    }

    /// The watch grant the app makes before its first playlist request:
    /// (playlist path, slot id). An origin with no account page (a replay
    /// rig) gets the same slot and token minted directly.
    async fn grant(&self, id: &str) -> (String, String, &'static str) {
        let start = env("LIVESTART_START").map_or(String::new(), |v| format!("&start={v}"));
        let path = format!("/api/iptv/stream/live/{id}/grant?client=avplayer");
        let (status, body) = self.send(emerald_fetch::Method::POST, &path).await;
        if status == StatusCode::OK {
            let v: Value = serde_json::from_slice(&body).unwrap();
            let (url, slot) = (v["url"].as_str().unwrap(), v["sessionId"].as_str().unwrap());
            return (format!("{url}{start}"), slot.to_string(), "route");
        }
        let slot = format!("live:{id}:{SUB}:bench-{}", uuid::Uuid::new_v4());
        let seeded = self.state.streams.tracker.try_acquire(Acquire {
            sub: SUB.into(),
            session_id: slot.clone(),
            kind: Kind::Remux,
            resource_id: id.into(),
            ip: None,
            title: None,
            kind_cap: None,
            replace_live: true,
        });
        assert!(seeded.is_ok(), "no slot for the bench viewer");
        let secret = &self.state.config.stream_token_secret;
        let t = crate::playlist::sign(secret, StreamKind::Remux, id, SUB, 3600, None);
        let url = format!("/api/iptv/stream/live/{id}/remux/index.m3u8?t={t}{start}");
        (url, slot, "seeded")
    }

    /// The playlist as a player gets it: a 503 `remux_warming` is retried
    /// after its Retry-After. (text, tries), or the last status on giving up.
    async fn playlist(&self, url: &str) -> Result<(String, u32), u16> {
        let give_up = Instant::now() + Duration::from_secs(60);
        let mut tries = 0;
        loop {
            tries += 1;
            let (status, body) = self.send(emerald_fetch::Method::GET, url).await;
            if status == StatusCode::OK {
                return Ok((String::from_utf8_lossy(&body).into_owned(), tries));
            }
            if status != StatusCode::SERVICE_UNAVAILABLE || Instant::now() > give_up {
                return Err(status.as_u16());
            }
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
    }

    /// Release the slot like the app's channel exit, then wait until the
    /// provider connection is closed and the launch summary is saved.
    async fn release(&self, slot: &str, rows_before: i64) -> Value {
        let path = format!("/api/iptv/sessions/{slot}");
        self.send(emerald_fetch::Method::DELETE, &path).await;
        let until = Instant::now() + Duration::from_secs(15);
        let mut rows = Vec::new();
        while Instant::now() < until {
            rows = sqlx::query_as::<_, (i64, Option<i64>, i64, i64, String)>(
                "SELECT lived_ms, first_segment_ms, segments, resumed, outcome FROM remux_runs WHERE id > ? ORDER BY id",
            )
            .bind(rows_before)
            .fetch_all(&self.state.pool)
            .await
            .unwrap();
            if !rows.is_empty() && self.state.streams.live_upstream_count() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let rows: Vec<Value> = rows
            .into_iter()
            .map(|(lived, first, segments, resumed, outcome)| {
                json!({"lived_ms": lived, "first_segment_ms": first, "segments": segments,
                       "resumed": resumed, "outcome": outcome})
            })
            .collect();
        json!(rows)
    }

    /// `LIVESTART_PROVEN`: the channel has delivered steadily for long enough.
    fn prove(&self, id: &str) {
        if env("LIVESTART_PROVEN").is_some() {
            let remux = &self.state.streams.live.remux;
            for _ in 0..200 {
                remux.note_gap(id, Duration::from_secs(4));
            }
        }
    }

    async fn last_run_id(&self) -> i64 {
        sqlx::query_scalar("SELECT COALESCE(MAX(id), 0) FROM remux_runs")
            .fetch_one(&self.state.pool)
            .await
            .unwrap()
    }

    /// Fetch every listed segment not yet in hand, in order.
    async fn fetch_new(&self, p: &Playlist, held: &mut Vec<Held>, t0: Instant) -> Option<bool> {
        let mut first_is_key = None;
        for s in &p.segments {
            if held.last().is_some_and(|h| h.seq >= s.seq) {
                continue;
            }
            let (status, body) = self.send(emerald_fetch::Method::GET, &s.uri).await;
            if status != StatusCode::OK {
                break;
            }
            if held.is_empty() {
                first_is_key = Some(starts_with_keyframe(&body));
            }
            held.push(Held {
                seq: s.seq,
                dur_s: s.dur_s,
                ready_ms: ms(t0, Instant::now()),
            });
        }
        first_is_key
    }
}

fn creds() -> (String, String) {
    let user = env("LIVESTART_USER").unwrap_or_else(|| "benchuser".into());
    (
        user,
        env("LIVESTART_PASS").unwrap_or_else(|| "benchpass".into()),
    )
}

fn rules() -> Vec<Rule> {
    let rule = |name: &str, behind, needs| Rule {
        name: name.into(),
        start_behind_s: behind,
        needs_segments: needs,
    };
    let mut all = vec![rule("first", None, 1), rule("edge3", Some(-3.0), 1)];
    let behind = env("LIVESTART_START_BEHIND_S").and_then(|v| v.parse().ok());
    let needs = env("LIVESTART_NEEDS_SEGMENTS").and_then(|v| v.parse().ok());
    if behind.is_some() || needs.is_some() {
        all.push(rule("custom", behind, needs.unwrap_or(1)));
    }
    all
}

/// Evaluate every player rule on what the client held; a negative
/// `start_behind_s` counts target durations.
fn playbacks(held: &[Held], first: &Playlist, watch_s: f64) -> Value {
    let mut out = serde_json::Map::new();
    for mut r in rules() {
        r.start_behind_s = r
            .start_behind_s
            .map(|b| if b < 0.0 { -b * first.target_s } else { b });
        let v = match play(held, first, &r, watch_s) {
            Some(p) => json!({
                "start_seq": p.start_seq, "start_ms": p.start_ms, "watched_s": p.watched_s,
                "stalls": p.stalls, "stalled_s": p.stalled_s,
                "start_behind_s": r.start_behind_s, "needs_segments": r.needs_segments,
            }),
            None => Value::Null,
        };
        out.insert(r.name, v);
    }
    Value::Object(out)
}

/// The engine's log lines since `t0`, as marks on the run's timeline.
fn marks(t0: Instant) -> Value {
    let log = std::mem::take(&mut *LOG.lock().unwrap());
    let at = |needle: &str| {
        log.iter()
            .find(|(_, m)| m.contains(needle))
            .map(|(t, _)| ms(t0, *t))
    };
    let opens: Vec<f64> = (0..=START_SEGMENTS)
        .filter_map(|n| at(&format!("seg_{n:05}.ts' for writing")))
        .collect();
    let count = |needle: &str| log.iter().filter(|(_, m)| m.contains(needle)).count();
    json!({
        "input_ms": at("Input #0"),
        "seg_open_ms": opens,
        "relaunches": count("relaunching ffmpeg in place"),
        "segment_stalls": count("no new segment"),
        "clock_warnings": count("watching segment progress"),
    })
}

struct Plan<'a> {
    id: &'a str,
    /// Where in the source loop the channel's live clock starts.
    phase_ms: i64,
    watch_s: f64,
}

/// One cold start and the watch that follows it.
async fn cold(e: &Engine, plan: &Plan<'_>) -> Value {
    e.prove(plan.id);
    let rows_before = e.last_run_id().await;
    if let Some(o) = &e.origin {
        o.arm(plan.id, plan.phase_ms);
    }
    let (url, slot, grant) = e.grant(plan.id).await;
    assert!(e.state.streams.live.get_active(plan.id, SUB).is_none());
    // A picture check's capture may still be closing its connection.
    let idle_by = Instant::now() + Duration::from_secs(30);
    while e.state.streams.live_upstream_count() > 0 && Instant::now() < idle_by {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        e.state.streams.live_upstream_count(),
        0,
        "not a cold engine"
    );
    LOG.lock().unwrap().clear();
    let t0 = Instant::now();
    let first = match e.playlist(&url).await {
        Ok((text, tries)) => (parse_playlist(&text), tries),
        Err(status) => {
            let summary = e.release(&slot, rows_before).await;
            return json!({"failed": format!("playlist HTTP {status}"), "remux_runs": summary});
        }
    };
    let manifest_ms = ms(t0, Instant::now());
    let (first, tries) = first;
    let mut held = Vec::new();
    let keyframe = e.fetch_new(&first, &mut held, t0).await;
    let picture_ms = held.first().map(|h| h.ready_ms);
    let mut run = marks(t0);
    // Reload once per target duration, like a player, until the watch is over.
    let end =
        t0 + Duration::from_secs_f64(picture_ms.unwrap_or(manifest_ms) / 1000.0 + plan.watch_s);
    let mut reload_errors = 0;
    while Instant::now() < end {
        tokio::time::sleep(Duration::from_secs_f64(first.target_s.max(0.5))).await;
        match e.playlist(&url).await {
            Ok((text, _)) => {
                e.fetch_new(&parse_playlist(&text), &mut held, t0).await;
            }
            Err(_) => reload_errors += 1,
        }
    }
    let watch = marks(t0);
    let dial = e
        .origin
        .as_ref()
        .and_then(|o| o.dials(plan.id).into_iter().next());
    let saved = e.release(&slot, rows_before).await;
    let r = run.as_object_mut().unwrap();
    r.insert("stream_id".into(), json!(plan.id));
    r.insert("phase_ms".into(), json!(plan.phase_ms));
    r.insert("grant".into(), json!(grant));
    r.insert(
        "dial_ms".into(),
        json!(dial.as_ref().map(|d| ms(t0, d.at.into_std()))),
    );
    r.insert(
        "keyframe_wait_ms".into(),
        json!(dial.as_ref().map(|d| d.keyframe_wait_ms)),
    );
    r.insert("manifest_ms".into(), json!(manifest_ms));
    r.insert("manifest_tries".into(), json!(tries));
    r.insert(
        "first_playlist_segments".into(),
        json!(first.segments.len()),
    );
    r.insert("picture_ms".into(), json!(picture_ms));
    r.insert("first_segment_is_keyframe".into(), json!(keyframe));
    r.insert(
        "engine_first_segment_ms".into(),
        saved[0]["first_segment_ms"].clone(),
    );
    r.insert("segments_held".into(), json!(held.len()));
    r.insert("reload_errors".into(), json!(reload_errors));
    r.insert("watch_relaunches".into(), watch["relaunches"].clone());
    r.insert(
        "watch_segment_stalls".into(),
        watch["segment_stalls"].clone(),
    );
    r.insert("players".into(), playbacks(&held, &first, plan.watch_s));
    r.insert("remux_runs".into(), saved);
    run
}

/// One warm start: a first client starts the session; once it is `age`, a
/// second client with no state asks for the playlist and its first segment.
/// `gated` arrives when the first segment exists (the starting gate is still
/// closed), `steady` after the session has run `steady_s` past its gate.
async fn warm(e: &Engine, plan: &Plan<'_>, age: &str, steady_s: f64) -> Value {
    let rows_before = e.last_run_id().await;
    if let Some(o) = &e.origin {
        o.arm(plan.id, plan.phase_ms);
    }
    let (url, slot, _) = e.grant(plan.id).await;
    let opener = e.playlist(&url);
    let wait = async {
        let need = if age == "gated" { 1 } else { START_SEGMENTS };
        let until = Instant::now() + MANIFEST_WAIT + Duration::from_secs(15);
        loop {
            let entry = e.state.streams.live.get_active(plan.id, SUB);
            if entry.is_some_and(|x| manifest_ready(&x.manifest_path, need)) {
                break true;
            }
            if Instant::now() > until {
                break false;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    let timed = async {
        if !wait.await {
            return json!({"failed": "the session never reached its age"});
        }
        if age != "gated" {
            tokio::time::sleep(Duration::from_secs_f64(steady_s)).await;
        }
        let entry = e.state.streams.live.get_active(plan.id, SUB);
        let on_disk = entry
            .and_then(|x| std::fs::read_to_string(x.manifest_path).ok())
            .map(|t| t.lines().filter(|l| l.ends_with(".ts")).count());
        let t0 = Instant::now();
        let Ok((text, tries)) = e.playlist(&url).await else {
            return json!({"failed": "playlist"});
        };
        let manifest_ms = ms(t0, Instant::now());
        let first = parse_playlist(&text);
        let mut held = Vec::new();
        let keyframe = e.fetch_new(&first, &mut held, t0).await;
        json!({
            "stream_id": plan.id, "phase_ms": plan.phase_ms, "segments_on_disk_at_request": on_disk,
            "manifest_ms": manifest_ms, "manifest_tries": tries,
            "first_playlist_segments": first.segments.len(),
            "picture_ms": held.first().map(|h| h.ready_ms),
            "first_segment_is_keyframe": keyframe,
            "players": playbacks(&held, &first, 0.0),
        })
    };
    let (_, run) = tokio::join!(opener, timed);
    e.release(&slot, rows_before).await;
    run
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    let rank = p * (sorted.len() - 1) as f64;
    let (lo, hi) = (rank.floor() as usize, rank.ceil() as usize);
    sorted[lo] + (sorted[hi] - sorted[lo]) * (rank - lo as f64)
}

fn stats(values: impl Iterator<Item = f64>) -> Value {
    let mut v: Vec<f64> = values.collect();
    if v.is_empty() {
        return Value::Null;
    }
    v.sort_by(f64::total_cmp);
    let r = |x: f64| (x * 10.0).round() / 10.0;
    json!({"n": v.len(), "min": r(v[0]), "p50": r(percentile(&v, 0.5)),
           "p95": r(percentile(&v, 0.95)), "max": r(v[v.len() - 1])})
}

/// min/p50/p95/max of each timing over `runs`, the cold path's parts, and
/// each player rule's stalls.
fn summarize(runs: &[Value]) -> Value {
    let ok: Vec<&Value> = runs.iter().filter(|r| r.get("failed").is_none()).collect();
    let of = |f: &dyn Fn(&Value) -> Option<f64>| stats(ok.iter().filter_map(|r| f(r)));
    let num = |key: &'static str| move |r: &Value| r[key].as_f64();
    let open = |n: usize| move |r: &Value| r["seg_open_ms"][n].as_f64();
    let diff = |a: Option<f64>, b: Option<f64>| Some(a? - b?);
    let mut s = json!({
        "runs": runs.len(),
        "failed": runs.len() - ok.len(),
        "manifest_ms": of(&num("manifest_ms")),
        "picture_ms": of(&num("picture_ms")),
        "input_ms": of(&num("input_ms")),
        "engine_first_segment_ms": of(&num("engine_first_segment_ms")),
        "keyframe_wait_ms": of(&num("keyframe_wait_ms")),
        "parts_ms": {
            "connect": of(&num("dial_ms")),
            "probe": of(&|r| diff(r["input_ms"].as_f64(), r["dial_ms"].as_f64())),
            "open_first_segment": of(&|r| diff(open(0)(r), r["input_ms"].as_f64())),
            "first_segment": of(&|r| diff(open(1)(r), open(0)(r))),
            "gate": of(&|r| diff(r["manifest_ms"].as_f64(), open(1)(r))),
            "fetch_first_segment": of(&|r| diff(r["picture_ms"].as_f64(), r["manifest_ms"].as_f64())),
        },
        "keyframe_first": ok.iter().filter(|r| r["first_segment_is_keyframe"] == json!(true)).count(),
    });
    let mut players = serde_json::Map::new();
    for rule in rules() {
        let p: Vec<&Value> = ok
            .iter()
            .map(|r| &r["players"][&rule.name])
            .filter(|p| !p.is_null())
            .collect();
        let sum = |key: &str| p.iter().filter_map(|x| x[key].as_f64()).sum::<f64>();
        let hours = sum("watched_s") / 3600.0;
        let per_hour = (hours > 0.0).then(|| (sum("stalls") / hours * 100.0).round() / 100.0);
        players.insert(
            rule.name,
            json!({
                "start_ms": stats(p.iter().filter_map(|x| x["start_ms"].as_f64())),
                "watched_s": (sum("watched_s") * 10.0).round() / 10.0,
                "stalls": sum("stalls"),
                "stalled_s": (sum("stalled_s") * 1000.0).round() / 1000.0,
                "stalls_per_hour": per_hour,
            }),
        );
    }
    s["players"] = Value::Object(players);
    s
}

fn table(result: &Value) -> String {
    let mut out = String::from(
        "| scenario | runs | manifest_ms min/p50/p95/max | picture_ms min/p50/p95/max | stalls (first) | stalled s | stalls/h |\n|---|---|---|---|---|---|---|\n",
    );
    let four = |s: &Value| match s.as_object() {
        Some(_) => format!("{} / {} / {} / {}", s["min"], s["p50"], s["p95"], s["max"]),
        None => "-".to_string(),
    };
    for sc in result["scenarios"].as_array().unwrap() {
        let s = &sc["summary"];
        let p = &s["players"]["first"];
        let _ = writeln!(
            out,
            "| {} {} gop={} | {} ({} failed) | {} | {} | {} | {} | {} |",
            sc["kind"].as_str().unwrap(),
            sc["profile"].as_str().unwrap(),
            sc["gop"].as_str().unwrap(),
            s["runs"],
            s["failed"],
            four(&s["manifest_ms"]),
            four(&s["picture_ms"]),
            p["stalls"],
            p["stalled_s"],
            p["stalls_per_hour"],
        );
    }
    out.push_str("\n| cold scenario | connect | probe | open first segment | first segment | gate | fetch | keyframe wait | engine first_segment_ms |\n|---|---|---|---|---|---|---|---|---|\n");
    for sc in result["scenarios"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s["kind"] == "cold")
    {
        let (s, p) = (&sc["summary"], &sc["summary"]["parts_ms"]);
        let mid = |v: &Value| v.get("p50").map_or("-".to_string(), |x| x.to_string());
        let _ = writeln!(
            out,
            "| {} gop={} (p50 ms) | {} | {} | {} | {} | {} | {} | {} | {} |",
            sc["profile"].as_str().unwrap(),
            sc["gop"].as_str().unwrap(),
            mid(&p["connect"]),
            mid(&p["probe"]),
            mid(&p["open_first_segment"]),
            mid(&p["first_segment"]),
            mid(&p["gate"]),
            mid(&p["fetch_first_segment"]),
            mid(&s["keyframe_wait_ms"]),
            mid(&s["engine_first_segment_ms"]),
        );
    }
    out
}

/// Every scenario against one upstream, each run on a channel id of its own.
async fn scenario(
    e: &Engine,
    profile: &str,
    gop: &str,
    ids: &mut dyn Iterator<Item = String>,
) -> Vec<Value> {
    let runs = env_or("LIVESTART_RUNS", 5usize);
    let warm_runs = env_or("LIVESTART_WARM_RUNS", 5usize);
    let watch_s = env_or("LIVESTART_WATCH_S", 60.0f64);
    // Spread the joins evenly over one keyframe interval: reproducible, and
    // no run count can land every join on a keyframe.
    let span_ms = gop.parse::<f64>().map_or(4000.0, |s| s * 1000.0);
    let phase = |i: usize, n: usize| 4000 + ((i as f64 + 0.5) / n as f64 * span_ms) as i64;
    let mut out = Vec::new();
    let mut cold_runs = Vec::new();
    for i in 0..runs {
        let id = ids.next().unwrap();
        let plan = Plan {
            id: &id,
            phase_ms: phase(i, runs),
            watch_s,
        };
        let run = cold(e, &plan).await;
        eprintln!(
            "cold {profile} gop={gop} run {}: manifest_ms={} picture_ms={} first-rule stalls={}",
            i + 1,
            run["manifest_ms"],
            run["picture_ms"],
            run["players"]["first"]["stalls"]
        );
        cold_runs.push(run);
    }
    if runs > 0 {
        out.push(json!({"kind": "cold", "profile": profile, "gop": gop,
                        "summary": summarize(&cold_runs), "runs": cold_runs}));
    }
    for age in ["gated", "steady"] {
        let mut warm_out = Vec::new();
        for i in 0..warm_runs {
            let id = ids.next().unwrap();
            let plan = Plan {
                id: &id,
                phase_ms: phase(i, warm_runs),
                watch_s: 0.0,
            };
            let run = warm(e, &plan, age, env_or("LIVESTART_WARM_AGE_S", 6.0)).await;
            eprintln!(
                "warm-{age} {profile} gop={gop} run {}: manifest_ms={} picture_ms={}",
                i + 1,
                run["manifest_ms"],
                run["picture_ms"]
            );
            warm_out.push(run);
        }
        if warm_runs > 0 {
            out.push(
                json!({"kind": format!("warm-{age}"), "profile": profile, "gop": gop,
                            "summary": summarize(&warm_out), "runs": warm_out}),
            );
        }
    }
    out
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "benchmark: needs ffmpeg and LIVESTART_BENCH=1; see the module docs"]
async fn bench() {
    if env("LIVESTART_BENCH").is_none() {
        eprintln!("livestart bench skipped: set LIVESTART_BENCH=1");
        return;
    }
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;
    tracing_subscriber::registry()
        .with(Capture)
        .try_init()
        .expect("the bench owns the log");
    let started = Instant::now();
    let mut scenarios = Vec::new();
    let mut next_id = 9000u64;
    let mut fresh = std::iter::from_fn(move || {
        next_id += 1;
        Some(next_id.to_string())
    });
    if let Some(external) = env("LIVESTART_ORIGIN") {
        let named = list("LIVESTART_STREAM_IDS", "");
        let mut cycled = named.clone().into_iter().cycle();
        let ids: &mut dyn Iterator<Item = String> = if named.is_empty() {
            &mut fresh
        } else {
            &mut cycled
        };
        let e = Engine::start(external.trim_end_matches('/'), None).await;
        let label = env("LIVESTART_LABEL").unwrap_or_else(|| "external".into());
        scenarios.extend(scenario(&e, &label, "external", ids).await);
    } else {
        let cache = env("LIVESTART_CACHE").map_or_else(
            || std::env::temp_dir().join("livestart-bench-cache"),
            Into::into,
        );
        for gop in list("LIVESTART_GOPS", "1,2") {
            let source = Source::encode(&gop, &cache).await;
            for profile in list("LIVESTART_PROFILES", "realtime,burst3") {
                let pacing = Pacing::parse(&profile).expect("profile: realtime or burst<seconds>");
                let o = Origin::start(source.clone(), pacing).await;
                let e = Engine::start(&o.base.clone(), Some(o)).await;
                scenarios.extend(scenario(&e, &profile, &gop, &mut fresh).await);
            }
        }
    }
    let rule_list: HashMap<String, Value> = rules()
        .into_iter()
        .map(|r| {
            (
                r.name,
                json!({"start_behind_s": r.start_behind_s, "needs_segments": r.needs_segments}),
            )
        })
        .collect();
    let result = json!({
        "bench": "livestart",
        "label": env("LIVESTART_LABEL"),
        "unix_time": chrono::Utc::now().timestamp(),
        "took_s": started.elapsed().as_secs(),
        "engine": {"start_segments": START_SEGMENTS, "manifest_wait_s": MANIFEST_WAIT.as_secs(),
                   "feed_check": env_or("LIVESTART_FEED_CHECK", "1".to_string()) != "0"},
        "settings": {"runs": env_or("LIVESTART_RUNS", 5usize), "warm_runs": env_or("LIVESTART_WARM_RUNS", 5usize),
                     "watch_s": env_or("LIVESTART_WATCH_S", 60.0f64), "external_origin": env("LIVESTART_ORIGIN").is_some(),
                     "player_rules": rule_list, "percentiles": "linear interpolation between ranks"},
        "scenarios": scenarios,
    });
    let out = env("LIVESTART_OUT").map_or_else(
        || std::env::temp_dir().join("livestart.json"),
        std::path::PathBuf::from,
    );
    if let Some(dir) = out.parent() {
        std::fs::create_dir_all(dir).unwrap();
    }
    std::fs::write(&out, serde_json::to_string_pretty(&result).unwrap()).unwrap();
    let md = table(&result);
    std::fs::write(out.with_extension("md"), &md).unwrap();
    println!("{md}\nresult: {}", out.display());
}

#[test]
fn percentiles_interpolate_between_ranks() {
    let s = stats([40.0, 10.0, 20.0, 30.0, 50.0].into_iter());
    assert_eq!(
        s,
        json!({"n": 5, "min": 10.0, "p50": 30.0, "p95": 48.0, "max": 50.0})
    );
    assert_eq!(stats(std::iter::empty()), Value::Null);
}
