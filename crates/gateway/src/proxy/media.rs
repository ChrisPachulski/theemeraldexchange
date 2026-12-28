//! /api/media (routes/media.ts): the playback grant and the proxy to
//! media-core's library, metadata and direct-play bytes.
//!
//! Who may use each route, and why, is `super::policy`. The bytes at
//! `/stream/<kind>/<id>` take a `vod` media token bound to that title
//! (`?t=`, cookieless: a cross-origin `<video>` sends no cookie), whose rating
//! cap was applied when the grant minted it, or else the session under the
//! cap, so a capped profile cannot skip the grant.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use axum::Json;
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, post};
use emerald_contracts::routes::MediaRoute;
use futures_util::TryStreamExt as _;
use media_core::playback_budget::ROOM_TTFB;
use media_core::routes::CAPTURE_BODY_LIMIT;
use serde_json::{Map, Value, json};

use super::gate::{self, Gated, Who};
use super::path::{Target, resolve};
use super::policy::{Cleared, PlaybackRoute};
use super::{
    MEDIA_TTFB, Proxy, copy, encode_uri_component, principal, principal_headers,
    query_without_token, token_caller,
};
use crate::AppState;
use crate::arr::shared::{query_first, query_pairs};
use crate::media_token;
use crate::parental::Title;
use crate::routes::{err, js_number, truthy};
use crate::upstream::LAN_TIMEOUT;

/// Range, seeking and revalidation work end to end through the proxy.
const FORWARD_REQUEST: &[&str] = &["range", "if-range", "if-none-match", "if-modified-since"];
/// 206s, seeking, caching, and X-Accel-Buffering so cloudflared does not
/// accumulate a range response before the player sees byte one.
pub(super) const FORWARD_RESPONSE: &[&str] = &[
    "content-type",
    "content-length",
    "accept-ranges",
    "content-range",
    "etag",
    "last-modified",
    "cache-control",
    "x-accel-buffering",
];

/// A phone's recording for room correction: megabytes of WAV, exempt from the
/// control-body limit. The same match [`proxy`] forwards by.
pub(crate) fn is_room_capture(method: &Method, path: &str) -> bool {
    resolve::<MediaRoute>(method, path).is_ok_and(|t| t.id() == MediaRoute::AddRoomCapture)
}

/// The calls that measure a room and keep its profiles.
fn is_room_call(id: MediaRoute) -> bool {
    use MediaRoute::*;
    matches!(
        id,
        ListRoomSessions
            | CreateRoomSession
            | DeleteRoomSession
            | RoomSignal
            | AddRoomCapture
            | SolveRoomSession
            | ListRoomProfiles
            | DeleteRoomProfile
    )
}

fn too_large() -> Response {
    err(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large")
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/media/playback/{kind}/{id}", post(playback))
        .route("/api/media", any(proxy))
        .route("/api/media/{*rest}", any(proxy))
}

impl Gated for PlaybackRoute {}

impl Gated for MediaRoute {
    async fn token(
        st: &AppState,
        target: &Target<Self>,
        query: &[(String, String)],
    ) -> Result<Option<Who>, Response> {
        let Some(token) = query_first(query, "t").filter(|t| !t.is_empty()) else {
            return Ok(None);
        };
        let rid = media_token::resource_id(target.capture("kind"), target.capture("id"));
        match media_token::verify(
            &st.config.auth.stream_token_secret,
            token,
            &[media_token::DIRECT],
            Some(&rid),
        ) {
            Ok(sub) => gate::holder(st, sub).await.map(Some),
            Err(r) => {
                let refusal = err(StatusCode::UNAUTHORIZED, r.as_str());
                Ok(Some(gate::invalid(refusal)))
            }
        }
    }
}

/// The catch-all: media-core's JSON routes and the `/stream` bytes.
async fn proxy(State(st): State<AppState>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let (target, cleared) = match gate::gate::<MediaRoute>(&st, &parts).await {
        Ok(ok) => ok,
        Err(res) => return res,
    };
    if is_room_call(target.id()) && !st.config.room_correction() {
        return err(StatusCode::NOT_FOUND, "not_found");
    }
    let session = &cleared.actor().session;
    let mut headers = match principal_headers(&st, &cleared, &parts.headers).await {
        Ok(h) => h,
        Err(res) => return res,
    };
    copy(&parts.headers, &mut headers, FORWARD_REQUEST);

    // Encoding the test programme or a solve takes longer than a library call.
    let ttfb = match target.id() {
        MediaRoute::AddRoomCapture => {
            return forward_recording(&st, &cleared, &parts, headers, body).await;
        }
        MediaRoute::RoomSignal | MediaRoute::SolveRoomSession => ROOM_TTFB,
        _ => MEDIA_TTFB,
    };

    let has_body = !matches!(parts.method, Method::GET | Method::HEAD);
    let mut forwarded = None;
    let mut watched = None;
    if has_body {
        // The edge already buffered this body under the 1 MiB control limit.
        let bytes = axum::body::to_bytes(body, usize::MAX)
            .await
            .unwrap_or_default();
        let ct = parts.headers.get(header::CONTENT_TYPE).cloned();
        if target.id() == MediaRoute::PostWatch
            && ct
                .as_ref()
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.contains("application/json"))
        {
            watched = watch_signal(&st, &session.sub, &bytes).await;
        }
        if let Some(ct) = ct {
            headers.insert(header::CONTENT_TYPE, ct);
        }
        forwarded = Some(bytes);
    }

    let query = query_without_token(&parts.uri);
    let sent = st
        .proxy
        .send(&st, &cleared, &query, headers, forwarded, ttfb);
    let res = match sent.await {
        Ok(res) => res,
        Err(res) => return res,
    };
    // A media-core 401 is about this server's principal, never the browser's.
    if res.status() == StatusCode::UNAUTHORIZED {
        return err(StatusCode::BAD_GATEWAY, "media_core_auth_failed");
    }
    // Ordered saves that already lost to another sample return 202.
    // Only a committed watch update earns a recommendation event.
    if res.status() == StatusCode::OK
        && let Some((kind, tmdb_id)) = watched
        && st.config.use_local_recommender
    {
        let principal = auth::Principal {
            session: session.clone(),
            device: None,
            login_id: None,
        };
        let caller = crate::recommender::Caller::new(&principal, &parts.headers);
        crate::recommender::post_feedback(
            &st,
            &session.sub,
            kind,
            tmdb_id,
            "watched",
            None,
            Some(&caller),
        );
    }
    // A direct-play title's subtitle list, asked for with the stream token:
    // every track URL gets that token back (they sit under the same
    // `/stream/<kind>/<id>` the token is bound to).
    if target.id() == MediaRoute::StreamSubtitles
        && res.status().is_success()
        && let Some(token) = query_first(&query_pairs(&parts.uri), "t").filter(|t| !t.is_empty())
    {
        let status = res.status();
        let bytes = res.bytes().await.unwrap_or_default();
        return match tokened_subtitle_list(&bytes, token) {
            Some(body) => subtitle_list_response(status, body),
            None => err(StatusCode::BAD_GATEWAY, "bad_subtitle_list"),
        };
    }
    super::respond(res, Some(FORWARD_RESPONSE))
}

/// Stream a room recording to media-core, up to [`CAPTURE_BODY_LIMIT`]. The
/// caller has been authenticated before the first body byte is read.
async fn forward_recording(
    st: &AppState,
    cleared: &Cleared,
    request: &Parts,
    mut headers: HeaderMap,
    body: Body,
) -> Response {
    let declared = request
        .headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok()?.parse::<usize>().ok());
    if declared.is_some_and(|n| n > CAPTURE_BODY_LIMIT) {
        return too_large();
    }
    copy(&request.headers, &mut headers, &["content-type"]);
    let over = Arc::new(AtomicBool::new(false));
    let seen = over.clone();
    let stream = Body::new(http_body_util::Limited::new(body, CAPTURE_BODY_LIMIT))
        .into_data_stream()
        .inspect_err(move |e| {
            let limit = std::error::Error::source(e)
                .is_some_and(|e| e.is::<http_body_util::LengthLimitError>());
            seen.fetch_or(limit, Ordering::Relaxed);
        });
    let sent = st
        .proxy
        .send_waiting(
            st,
            cleared,
            &query_without_token(&request.uri),
            headers,
            reqwest::Body::wrap_stream(stream),
            ROOM_TTFB,
        )
        .await;
    match sent {
        _ if over.load(Ordering::Relaxed) => too_large(),
        Ok(res) if res.status() == StatusCode::UNAUTHORIZED => {
            err(StatusCode::BAD_GATEWAY, "media_core_auth_failed")
        }
        Ok(res) => super::respond(res, Some(FORWARD_RESPONSE)),
        Err(res) => res,
    }
}

// --- the watched signal (services/localMediaWatchSignal.ts, watchSignal.ts) ---

/// 40% of a feature is a real commitment: strong enough to count as taste,
/// low enough to catch "watched most of it then stopped".
pub const WATCH_QUALIFY_FRACTION: f64 = 0.4;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WatchPoint {
    pub position_secs: f64,
    pub duration_secs: Option<f64>,
    pub completed: bool,
}

pub fn watch_qualified(p: &WatchPoint) -> bool {
    p.completed
        || p.duration_secs
            .is_some_and(|d| d > 0.0 && p.position_secs / d >= WATCH_QUALIFY_FRACTION)
}

/// Fire once, on the report that first crosses into qualified (a missing
/// prior row counts as not qualified).
pub fn crossed_watch_threshold(prior: Option<&WatchPoint>, now: &WatchPoint) -> bool {
    watch_qualified(now) && !prior.is_some_and(watch_qualified)
}

/// The recommender signal a successful watch upsert earns, read from media.db
/// BEFORE the write so the 40% transition is observable. Any doubt (bad body,
/// no identity, no media.db) is no signal; media-core still validates.
async fn watch_signal(
    st: &AppState,
    sub: &str,
    body: &Bytes,
) -> Option<(crate::stores::Kind, u64)> {
    let db = st
        .suggestions
        .media_db
        .get(&st.config.media_db_path)
        .await?;
    let body: Value = serde_json::from_slice(body).ok()?;
    resolve_watched(&db, sub, &body).await
}

pub async fn resolve_watched(
    db: &sqlx::SqlitePool,
    sub: &str,
    body: &Value,
) -> Option<(crate::stores::Kind, u64)> {
    let body = body.as_object()?;
    let media_id = body
        .get("media_id")?
        .as_f64()
        .and_then(crate::routes::safe_positive)?;
    let kind = body.get("media_kind")?.as_str()?;
    if kind != "movie" && kind != "episode" {
        return None;
    }
    let num = |k: &str| match body.get(k) {
        None | Some(Value::Null) => None,
        v => Some(js_number(v)),
    };
    let position = num("position_secs").unwrap_or(0.0);
    let duration = num("duration_secs");
    if !position.is_finite() || duration.is_some_and(|d| !d.is_finite()) {
        return None;
    }
    let now = WatchPoint {
        position_secs: position.floor().max(0.0),
        duration_secs: duration.map(|d| d.floor().max(0.0)),
        completed: body.get("completed").is_some_and(truthy),
    };
    let sql = if kind == "movie" {
        "SELECT m.tmdb_id, w.position_secs, w.duration_secs, w.completed FROM movies m \
         LEFT JOIN media_watch_state w ON w.sub = ? AND w.media_kind = 'movie' AND w.media_id = m.id \
         WHERE m.id = ?"
    } else {
        "SELECT s.tmdb_id, w.position_secs, w.duration_secs, w.completed FROM episodes e \
         JOIN shows s ON s.id = e.show_id \
         LEFT JOIN media_watch_state w ON w.sub = ? AND w.media_kind = 'episode' AND w.media_id = e.id \
         WHERE e.id = ?"
    };
    // All INTEGER columns in media-core's schema.
    type Row = (Option<i64>, Option<i64>, Option<i64>, Option<i64>);
    let (tmdb_id, pos, dur, completed): Row = sqlx::query_as(sql)
        .bind(sub)
        .bind(media_id as i64)
        .fetch_optional(db)
        .await
        .ok()??;
    let tmdb_id = tmdb_id.and_then(|id| crate::routes::safe_positive(id as f64))?;
    let prior = pos.map(|p| WatchPoint {
        position_secs: p as f64,
        duration_secs: dur.map(|d| d as f64),
        completed: completed == Some(1),
    });
    crossed_watch_threshold(prior.as_ref(), &now).then_some((
        if kind == "movie" {
            crate::stores::Kind::Movie
        } else {
            crate::stores::Kind::Tv
        },
        tmdb_id,
    ))
}

// --- the playback grant --------------------------------------------------------------

/// What the client can play. Defaults: the web-safe mp4 + h264 + AAC stereo
/// profile, so anything else goes to the transcoder rather than a `<video>`
/// that cannot decode it.
struct Caps {
    containers: Vec<Value>,
    video_codecs: Vec<Value>,
    max_height: Value,
    hdr: bool,
    audio_codecs: Vec<Value>,
    aac_max_channels: f64,
    hls_fmp4_hevc: bool,
    hls_fmp4_av1: bool,
    native_hls: bool,
    alt_audio: bool,
    dolby_vision: bool,
    /// The client plays the original file itself (see media-core's
    /// `ClientCaps::original_file`). Part of the grant only, never of the
    /// transcoder handoff.
    original_file: bool,
    ordered_progress: bool,
    max_bitrate: Option<f64>,
    room_profile: Option<String>,
}

impl Caps {
    fn from_request(r: &Map<String, Value>) -> Caps {
        let list = |k: &str, default: &str| match r.get(k) {
            Some(Value::Array(a)) if !a.is_empty() => a.clone(),
            _ => vec![Value::from(default)],
        };
        let flag = |k: &str| r.get(k).is_some_and(truthy);
        let number = |k: &str| r.get(k).and_then(Value::as_f64);
        Caps {
            ordered_progress: r.get("ordered_progress").and_then(Value::as_bool) == Some(true),
            containers: list("containers", "mp4"),
            video_codecs: list("video_codecs", "h264"),
            max_height: match r.get("max_height") {
                Some(v @ Value::Number(_)) => v.clone(),
                _ => Value::from(2160),
            },
            hdr: flag("hdr"),
            audio_codecs: list("audio_codecs", "aac"),
            aac_max_channels: number("aac_max_channels")
                .filter(|n| *n >= 2.0)
                .map_or(2.0, f64::floor),
            hls_fmp4_hevc: flag("hls_fmp4_hevc"),
            hls_fmp4_av1: flag("hls_fmp4_av1"),
            native_hls: flag("native_hls"),
            alt_audio: flag("alt_audio"),
            dolby_vision: flag("dolby_vision"),
            original_file: flag("original_file"),
            max_bitrate: number("max_bitrate")
                .filter(|n| n.is_finite() && *n > 0.0)
                .map(f64::floor),
            // Any id media-core does not know is answered as unknown.
            room_profile: r
                .get("room_profile")
                .filter(|v| !v.is_null())
                .map(crate::tmdb::js_string),
        }
    }

    fn grant_body(&self) -> Value {
        let mut b = json!({
            "containers": self.containers,
            "video_codecs": self.video_codecs,
            "max_height": self.max_height,
            "hdr": self.hdr,
            "audio_codecs": self.audio_codecs,
            "aac_max_channels": num(self.aac_max_channels),
            "hls_fmp4_hevc": self.hls_fmp4_hevc,
            "dolby_vision": self.dolby_vision,
        });
        if self.ordered_progress {
            b["ordered_progress"] = Value::Bool(true);
        }
        if self.original_file {
            b["original_file"] = Value::Bool(true);
        }
        if let Some(m) = self.max_bitrate {
            b["max_bitrate"] = num(m);
        }
        if self.hls_fmp4_av1 {
            b["hls_fmp4_av1"] = Value::Bool(true);
        }
        if self.alt_audio && !self.native_hls {
            b["alt_audio"] = Value::Bool(true);
        }
        if let Some(id) = &self.room_profile {
            b["room_profile"] = json!(id);
            // Whether a surround profile fits depends on the player.
            b["native_hls"] = json!(self.native_hls);
        }
        b
    }

    /// The handoff query, in URLSearchParams#set order.
    fn query(&self, start_secs: Option<f64>, force_transcode: bool) -> String {
        let join = |v: &[Value]| {
            v.iter()
                .map(|x| match x {
                    Value::Null => String::new(),
                    other => crate::tmdb::js_string(other),
                })
                .collect::<Vec<_>>()
                .join(",")
        };
        let mut url = reqwest::Url::parse("http://q/").expect("static url");
        {
            let mut q = url.query_pairs_mut();
            q.append_pair("containers", &join(&self.containers));
            q.append_pair("video_codecs", &join(&self.video_codecs));
            if self.max_height.is_number() {
                q.append_pair("max_height", &crate::tmdb::js_string(&self.max_height));
            }
            q.append_pair("hdr", &self.hdr.to_string());
            q.append_pair("audio_codecs", &join(&self.audio_codecs));
            q.append_pair("aac_max_channels", &num(self.aac_max_channels).to_string());
            q.append_pair("hls_fmp4_hevc", &self.hls_fmp4_hevc.to_string());
            if self.native_hls {
                q.append_pair("native_hls", "true");
            }
            if self.alt_audio {
                q.append_pair("alt_audio", "true");
            }
            if self.dolby_vision {
                q.append_pair("dolby_vision", "true");
            }
            // Appended only when set, so every existing client's handoff
            // query is byte-for-byte what it was.
            if self.hls_fmp4_av1 {
                q.append_pair("hls_fmp4_av1", "true");
            }
            if let Some(m) = self.max_bitrate {
                q.append_pair("max_bitrate", &num(m).to_string());
            }
            if let Some(s) = start_secs {
                q.append_pair("start_secs", &num(s).to_string());
            }
            if force_transcode {
                q.append_pair("force_transcode", "true");
            }
            if let Some(id) = &self.room_profile {
                q.append_pair("room_profile", id);
            }
        }
        url.query().unwrap_or_default().to_string()
    }
}

fn num(n: f64) -> Value {
    Value::Number(crate::app::js_number(n))
}

/// A string field when present and non-empty (JS truthiness of a string).
fn text<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str).filter(|s| !s.is_empty())
}

/// What a subtitle track's `source` may say.
const SUBTITLE_SOURCES: &[&str] = &["embedded", "external", "ocr", "generated"];

/// The grant's `subtitles` array, rebuilt field by field from what the
/// upstream listed: an entry needs a track key (`[a-z0-9-]+`) and a relative
/// URL, which gets the stream token; anything else it carries is dropped, as
/// is an entry without them. Never null: no tracks is an empty array.
fn subtitle_tracks(listed: Option<&Value>, with_token: impl Fn(&str) -> String) -> Value {
    let key_ok = |k: &&str| {
        k.len() <= 64
            && k.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    };
    let string = |t: &Value, k: &str| text(t, k).map_or(Value::Null, |s| Value::String(s.into()));
    let flag = |t: &Value, k: &str| Value::Bool(t.get(k).is_some_and(|v| v == &Value::Bool(true)));
    let tracks = listed
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|t| {
            let key = text(t, "key").filter(key_ok)?;
            let url = text(t, "url").filter(|u| u.starts_with('/') && !u.starts_with("//"))?;
            Some(json!({
                "key": key,
                "url": with_token(url),
                "language": string(t, "language"),
                "title": string(t, "title"),
                "forced": flag(t, "forced"),
                "sdh": flag(t, "sdh"),
                "source": text(t, "source")
                    .filter(|s| SUBTITLE_SOURCES.contains(s))
                    .unwrap_or("embedded"),
                "shifted": flag(t, "shifted"),
            }))
        })
        .collect();
    Value::Array(tracks)
}

/// A subtitle list (`{subtitles, pending}`) answered to a request that
/// carried a stream token: the same list with that token on every track URL,
/// so a cookieless player can fetch what it was just told about. `None` when
/// the upstream body is not such a list.
pub(super) fn tokened_subtitle_list(body: &[u8], token: &str) -> Option<String> {
    let listed: Value = serde_json::from_slice(body).ok()?;
    listed.get("subtitles")?.as_array()?;
    let with_token = |u: &str| {
        let sep = if u.contains('?') { '&' } else { '?' };
        format!("{u}{sep}t={token}")
    };
    Some(
        json!({
            "subtitles": subtitle_tracks(listed.get("subtitles"), with_token),
            "pending": listed.get("pending").is_some_and(|v| v == &Value::Bool(true)),
        })
        .to_string(),
    )
}

/// The rewritten list as a response: uncached, with the upstream's status.
pub(super) fn subtitle_list_response(status: StatusCode, body: String) -> Response {
    (
        status,
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        body,
    )
        .into_response()
}

/// POST /api/media/playback/{kind}/{id}: the media-core capability grant,
/// then either a direct-play token or a transcoder session whose first
/// segment exists before the client gets the URL (hls.js fetches a manifest
/// once and never retries its 503). Mirrors the IPTV grant shape.
async fn playback(State(st): State<AppState>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let target = match gate::route::<PlaybackRoute>(&parts) {
        Ok(t) => t,
        Err(res) => return res,
    };
    let who = match gate::identify(&st, &parts, &target).await {
        Ok(who) => who,
        Err(res) => return res,
    };
    let title = Title::parse(target.capture("kind"));
    if title.is_none() && matches!(who, Who::Member(_)) {
        return err(StatusCode::BAD_REQUEST, "unknown media kind");
    }
    let cleared = match gate::admit(&st, &target, who).await {
        Ok(c) => c,
        Err(res) => return res,
    };
    let sub = &cleared.actor().session.sub;
    let kind = target.capture("kind");
    let id = target.capture("id");
    // A title's place in a URL: the one encoding of the decoded captures.
    let place = format!("{kind}/{}", encode_uri_component(id));

    let bytes = axum::body::to_bytes(body, usize::MAX)
        .await
        .unwrap_or_default();
    let mut request: Map<String, Value> = serde_json::from_slice::<Value>(&bytes)
        .ok()
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    if !st.config.room_correction() {
        request.remove("room_profile");
    }
    let caps = Caps::from_request(&request);
    let start_secs = request
        .get("start_secs")
        .and_then(Value::as_f64)
        .filter(|n| n.is_finite() && *n > 0.0)
        .map(f64::floor);
    // Audio is always direct play, so HLS is never forced for a track.
    // A viewer may opt into re-encoding a damaged video after copy playback fails.
    // Keep this separate from force_hls, which still allows inexpensive remuxing.
    let repair = matches!(title, Some(Title::Movie | Title::Episode | Title::Video))
        && request.get("force_reencode").and_then(Value::as_bool) == Some(true);
    let force_hls =
        repair || (title != Some(Title::Track) && request.get("force_hls").is_some_and(truthy));

    let auth = match principal_headers(&st, &cleared, &parts.headers).await {
        Ok(h) => h,
        Err(res) => return res,
    };

    // 1. The capability decision (and the file's duration): a small JSON
    // control call with a whole-transfer deadline.
    let mc = &st.config.media_core_url;
    let req = st
        .upstream
        .client()
        .post(format!("{mc}/api/media/play/{place}/grant"))
        .headers(auth.clone())
        .header(header::CONTENT_TYPE, "application/json")
        .body(caps.grant_body().to_string());
    let reply = st.upstream.fetch(req, LAN_TIMEOUT, "media-core").await;
    if reply.status == StatusCode::NOT_FOUND {
        return err(StatusCode::NOT_FOUND, "not_found");
    }
    if !reply.is_success() {
        return playback_error(reply.status, &reply.body, "grant_failed");
    }
    let Ok(grant) = serde_json::from_slice::<Value>(&reply.body) else {
        return err(StatusCode::BAD_GATEWAY, "media_core_unreachable");
    };
    let duration_secs = match grant.get("file").and_then(|f| f.get("duration_secs")) {
        None | Some(Value::Null) => Value::Null,
        Some(v) => v.clone(),
    };
    let secret = &st.config.auth.stream_token_secret;
    let ttl = st.config.media_stream_token_ttl_secs;

    // 2a. Direct play: a vod token on the proxied stream URL, unless the
    // client forced buffered delivery.
    let progressive = || {
        let rid = media_token::resource_id(kind, id);
        let token = media_token::sign(secret, sub, &rid, media_token::DIRECT, ttl);
        crate::tonight::playback_started(&st, sub, kind, id);
        // The title's prepared subtitle tracks ride the same token: they are
        // served under the stream's own path, so the gate treats them exactly
        // like the bytes. The grant only says where to ask, so looking them up
        // never holds playback. Audio has none.
        let subtitles_url = (title != Some(Title::Track))
            .then(|| format!("/api/media/stream/{place}/subtitles?t={token}"));
        played(
            &caps,
            &grant,
            None,
            json!({
                "delivery": "progressive",
                "url": format!("/api/media/stream/{place}?t={token}"),
                "durationSecs": duration_secs,
                "subtitles": [],
                "subtitlesUrl": subtitles_url,
            }),
        )
    };
    if grant.get("directPlay").is_some_and(truthy) && !force_hls {
        return progressive();
    }

    // 2b. A transcoder session, started by media-core's handoff.
    let mut query = caps.query(start_secs, force_hls);
    if repair {
        query.push_str("&force_reencode=true");
    }
    let req = st
        .upstream
        .client()
        .get(format!("{mc}/api/media/stream/{place}?{query}"))
        .headers(auth.clone());
    let reply = st.upstream.fetch(req, LAN_TIMEOUT, "media-core").await;
    if reply.status == StatusCode::SERVICE_UNAVAILABLE {
        // A compatible file can still play with its default audio when the
        // optional rendition worker is busy or offline. Required conversion
        // and explicit HLS recovery must keep their existing error behavior.
        if !force_hls && text(&grant, "reason") == Some(media_core::capability::ALT_AUDIO_REASON) {
            return progressive();
        }
        return err(StatusCode::SERVICE_UNAVAILABLE, "transcoder_unavailable");
    }
    if !reply.is_success() {
        return playback_error(reply.status, &reply.body, "transcode_start_failed");
    }
    let Ok(handoff) = serde_json::from_slice::<Value>(&reply.body) else {
        return err(StatusCode::BAD_GATEWAY, "transcoder_unreachable");
    };
    let (Some(sid), Some(manifest)) = (text(&handoff, "sessionId"), text(&handoff, "manifestUrl"))
    else {
        return err(StatusCode::SERVICE_UNAVAILABLE, "transcoder_unavailable");
    };

    let tc = &st.config.transcoder_url;
    let deadline = Instant::now() + st.proxy.timings.ready_deadline;
    let ready = wait_ready(&st, &format!("{tc}{manifest}"), &auth, deadline).await;
    if !ready {
        // The player can still retry the granted session. Report this even
        // though the grant itself returns 200. URLs and session IDs are private.
        tracing::warn!(event = "manifest_not_ready", "HLS startup deadline reached");
    }

    let token = media_token::sign(
        secret,
        sub,
        &media_token::session_resource_id(sid),
        media_token::HLS,
        ttl,
    );
    let with_token = |u: &str| {
        let sep = if u.contains('?') { '&' } else { '?' };
        format!("{u}{sep}t={token}")
    };
    // The client POSTs stop on close, so the transcoder frees its slot now
    // instead of after the idle reaper.
    let stop = match manifest.strip_suffix("/index.m3u8") {
        Some(base) => format!("{base}/stop"),
        None => manifest.to_string(),
    };
    let subtitle = handoff
        .get("subtitle")
        .filter(|s| text(s, "url").is_some())
        .map_or(Value::Null, |s| {
            json!({
                "url": with_token(text(s, "url").unwrap_or_default()),
                "language": s.get("language").filter(|v| !v.is_null()).cloned().unwrap_or(Value::Null),
                "forced": s.get("forced").filter(|v| !v.is_null()).cloned().unwrap_or(Value::Bool(false)),
            })
        });

    // Every track the session has ready, each URL tokened like the single
    // one above; `subtitlesUrl` lists those that become ready later.
    let subtitles = subtitle_tracks(handoff.get("subtitles"), with_token);
    let subtitles_url =
        text(&handoff, "subtitlesUrl").map_or(Value::Null, |u| Value::String(with_token(u)));

    // Trick-play: one probe proves the I-frame rendition exists (it 404s for
    // copy-remux or no-duration sessions); a failure is just no previews.
    let mut trickplay = Value::Null;
    // Optional previews get at most a second of the *remaining* startup time.
    let preview_budget = deadline
        .saturating_duration_since(Instant::now())
        .min(Duration::from_secs(1));
    if ready
        && !preview_budget.is_zero()
        && let Some(base) = manifest.strip_suffix("/index.m3u8")
    {
        let iframe = format!("{base}/iframe.m3u8");
        let req = st
            .upstream
            .client()
            .get(format!("{tc}{iframe}"))
            .headers(auth.clone());
        let reply = st.upstream.fetch(req, preview_budget, "transcoder").await;
        if reply.is_success()
            && String::from_utf8_lossy(&reply.body).contains("#EXT-X-I-FRAMES-ONLY")
        {
            trickplay = Value::String(with_token(&iframe));
        }
    }

    crate::tonight::playback_started(&st, sub, kind, id);
    let mut answer = json!({
        "delivery": "hls",
        "url": with_token(text(&handoff, "masterUrl").unwrap_or(manifest)),
        "heartbeatUrl": text(&handoff, "heartbeatUrl").map_or(Value::Null, |h| Value::String(with_token(h))),
        "stopUrl": with_token(&stop),
        "sessionId": sid,
        "durationSecs": duration_secs,
        "subtitle": subtitle,
        "subtitles": subtitles,
        "subtitlesUrl": subtitles_url,
        "startSecs": handoff.get("startSecs").and_then(Value::as_f64),
        "trickplayUrl": trickplay,
    });
    if !repair && handoff.get("videoCopied").and_then(Value::as_bool) == Some(true) {
        answer["videoCopied"] = Value::Bool(true);
    }
    played(&caps, &grant, Some(&handoff), answer)
}

/// A deadline can expire here or downstream while media-core is waiting
/// for the transcoder. Keep the same retry guidance in both cases. Never
/// forward internal messages, service names or unrecognized error bodies.
fn playback_error(status: StatusCode, body: &[u8], fallback: &str) -> Response {
    if matches!(
        status,
        StatusCode::GATEWAY_TIMEOUT | StatusCode::UNSUPPORTED_MEDIA_TYPE
    ) && let Ok(payload) = serde_json::from_slice::<Value>(body)
    {
        match (status, text(&payload, "error")) {
            (
                StatusCode::GATEWAY_TIMEOUT,
                Some("upstream_timeout" | "transcode_planning_timeout"),
            ) => {
                return err(status, "transcode_planning_timeout");
            }
            (StatusCode::UNSUPPORTED_MEDIA_TYPE, Some("dolby_vision_unsupported")) => {
                return err(status, "dolby_vision_unsupported");
            }
            _ => {}
        }
    }
    err(StatusCode::BAD_GATEWAY, fallback)
}

/// The playback answer. A client that named a room profile also learns what
/// became of it, from the media-core reply that decided the delivery.
fn played(caps: &Caps, grant: &Value, handoff: Option<&Value>, mut answer: Value) -> Response {
    add_grant_details(caps, grant, &mut answer);
    if caps.room_profile.is_some() {
        let decided = handoff.unwrap_or(grant);
        answer["room_correction"] = decided
            .get("room_correction")
            .cloned()
            .unwrap_or_else(|| json!("unavailable"));
    }
    Json(answer).into_response()
}

const MAX_FORCED_PICTURE_SUBTITLE_LANGUAGES: usize = 32;

fn is_picture_subtitle_track(track: &Value) -> bool {
    matches!(
        text(track, "codec"),
        Some(
            "hdmv_pgs_subtitle"
                | "pgssub"
                | "pgs"
                | "dvd_subtitle"
                | "dvdsub"
                | "vobsub"
                | "dvb_subtitle"
                | "dvbsub"
        )
    )
}

/// Canonicalize a subtitle track's language to a lowercase ISO-ish tag
/// (`[a-z]{2,3}(-[a-z0-9]{2,8}){0,3}`), or `None` for missing, `und`, or
/// invalid values.
fn canonical_subtitle_language(raw: Option<&Value>) -> Option<String> {
    let trimmed = raw.and_then(Value::as_str)?.trim();
    if trimmed.is_empty() || trimmed.len() > 32 || !trimmed.is_ascii() {
        return None;
    }
    let lowered = trimmed.to_ascii_lowercase();
    let mut parts = lowered.split('-');
    let primary = parts.next()?;
    if !(2..=3).contains(&primary.len())
        || !primary.bytes().all(|b| b.is_ascii_lowercase())
        || primary == "und"
    {
        return None;
    }
    let mut subtags = 0usize;
    for part in parts {
        subtags += 1;
        if subtags > 3
            || !(2..=8).contains(&part.len())
            || !part
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        {
            return None;
        }
    }
    Some(lowered)
}

/// Only the library knows the watch cursor and the tracks present before
/// subtitle preparation. Carry those facts through both delivery paths.
fn add_grant_details(caps: &Caps, grant: &Value, answer: &mut Value) {
    if caps.ordered_progress
        && let Some(epoch) = grant
            .get("watchEpoch")
            .and_then(Value::as_u64)
            .filter(|e| *e > 0)
    {
        answer["watchEpoch"] = json!(epoch);
    }
    let mut pictures = 0usize;
    let mut forced_picture_langs: Vec<Option<String>> = Vec::new();
    for track in grant
        .pointer("/file/subtitle_tracks")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if !is_picture_subtitle_track(track) {
            continue;
        }
        pictures += 1;
        if track.get("forced").and_then(Value::as_bool) != Some(true)
            || forced_picture_langs.len() >= MAX_FORCED_PICTURE_SUBTITLE_LANGUAGES
        {
            continue;
        }
        let lang = canonical_subtitle_language(track.get("language"));
        if !forced_picture_langs.contains(&lang) {
            forced_picture_langs.push(lang);
        }
    }
    if pictures > 0 {
        answer["pictureSubtitleCount"] = json!(pictures);
    }
    if !forced_picture_langs.is_empty() {
        answer["forcedPictureSubtitleLanguages"] = json!(forced_picture_langs);
    }
}

/// Poll the manifest until it lists a segment (`.ts` or fMP4 `.m4s`), within
/// a wall-clock deadline. A failed probe is transient.
async fn wait_ready(st: &AppState, url: &str, auth: &HeaderMap, deadline: Instant) -> bool {
    static SEGMENT: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let segment = SEGMENT
        .get_or_init(|| regex::Regex::new(r"(?m)\.(?:ts|m4s)(\?|\s|$)").expect("static regex"));
    let Proxy { timings, .. } = &*st.proxy;
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        let req = st.upstream.client().get(url).headers(auth.clone());
        let reply = st
            .upstream
            .fetch(req, remaining.min(LAN_TIMEOUT), "transcoder")
            .await;
        if reply.is_success() && segment.is_match(&String::from_utf8_lossy(&reply.body)) {
            return true;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        tokio::time::sleep(timings.ready_poll.min(left)).await;
    }
    false
}

/// Purge one member's media-core watch state (account deletion). Best
/// effort by contract: a non-2xx is a failed erasure step. In the dev
/// posture media-core takes the member from `?sub=`.
pub async fn erase_watch_state(st: &AppState, sub: &str) -> Result<(), String> {
    let query = if st.config.auth.internal_principal_secret.is_some() {
        String::new()
    } else {
        format!("?sub={}", super::encode_uri_component(sub))
    };
    let mut req = st.upstream.client().delete(format!(
        "{}/api/media/watch{query}",
        st.config.media_core_url
    ));
    if let Some(bearer) = principal(st, &token_caller(sub), None)
        .await
        .map_err(|_| "failed to mint internal-principal".to_string())?
    {
        req = req.header(header::AUTHORIZATION, bearer);
    }
    let status = tokio::time::timeout(std::time::Duration::from_secs(10), req.send())
        .await
        .map_err(|_| "The operation was aborted due to timeout".to_string())?
        .map_err(|e| e.without_url().to_string())?
        .status();
    if !status.is_success() {
        return Err(format!(
            "media-core DELETE /api/media/watch answered {}",
            status.as_u16()
        ));
    }
    Ok(())
}

#[cfg(test)]
mod original_file_tests {
    use super::*;

    fn caps(body: &str) -> Caps {
        let v: Value = serde_json::from_str(body).expect("json");
        Caps::from_request(v.as_object().expect("object"))
    }

    /// Reaches the grant, and only when asked for: media-core predating the field
    /// must see the same body as before.
    #[test]
    fn original_file_is_forwarded_to_the_grant_only() {
        let on = caps(r#"{"original_file":true}"#);
        assert_eq!(on.grant_body()["original_file"], Value::Bool(true));
        assert!(!on.query(None, true).contains("original_file"));
        assert!(caps("{}").grant_body().get("original_file").is_none());
    }
}

#[cfg(test)]
mod caps_tests {
    use super::*;

    fn caps(body: Value) -> Caps {
        Caps::from_request(body.as_object().expect("object"))
    }

    #[test]
    fn progress_is_opt_in_and_only_picture_tracks_need_conversion() {
        let legacy = caps(json!({"ordered_progress": "false"}));
        assert!(legacy.grant_body().get("ordered_progress").is_none());
        let opted = caps(json!({"ordered_progress": true}));
        assert_eq!(opted.grant_body()["ordered_progress"], true);
        assert!(!opted.query(None, true).contains("ordered_progress"));
        let grant = json!({"watchEpoch": 71, "file": {"subtitle_tracks": [
            {"codec":"subrip"}, {"codec":"hdmv_pgs_subtitle","forced":true},
            {"codec":"dvd_subtitle"}, {"codec":"dvb_subtitle"}, {"codec":null}
        ]}});
        let mut answer = json!({});
        add_grant_details(&opted, &grant, &mut answer);
        assert_eq!(
            answer,
            json!({
                "watchEpoch": 71,
                "pictureSubtitleCount": 3,
                "forcedPictureSubtitleLanguages": [null]
            })
        );
        let mut answer = json!({});
        add_grant_details(&legacy, &json!({"watchEpoch": 12}), &mut answer);
        assert_eq!(answer, json!({}));
    }

    #[test]
    fn forced_picture_subtitle_languages_are_strict_canonical_deduped_and_capped() {
        let plain = caps(json!({}));
        let grant = json!({"file": {"subtitle_tracks": [
            {"codec": "subrip", "forced": true, "language": "eng"},
            {"codec": "hdmv_pgs_subtitle", "forced": "true", "language": "fra"},
            {"codec": "pgssub", "forced": 1, "language": "deu"},
            {"codec": "pgs", "forced": false, "language": "ita"},
            {"codec": "hdmv_pgs_subtitle", "forced": true, "language": " ENG "},
            {"codec": "dvd_subtitle", "forced": true, "language": "pt-BR"},
            {"codec": "dvdsub", "forced": true, "language": "eng"},
            {"codec": "vobsub", "forced": true, "language": "UND"},
            {"codec": "dvb_subtitle", "forced": true},
            {"codec": "dvbsub", "forced": true, "language": "/secret/path"},
            {"codec": "pgs", "forced": true, "language": "es-419"},
            {"codec": "pgs", "forced": true, "language": "zh-Hans-CN"},
            {"codec": "pgs", "forced": true, "language": "pt-br"}
        ]}});
        let mut answer = json!({});
        add_grant_details(&plain, &grant, &mut answer);
        assert_eq!(
            answer,
            json!({
                "pictureSubtitleCount": 12,
                "forcedPictureSubtitleLanguages": ["eng", "pt-br", null, "es-419", "zh-hans-cn"]
            })
        );

        // Non-forced picture tracks keep pictureSubtitleCount but omit forcedPictureSubtitleLanguages.
        let unforced = json!({"file": {"subtitle_tracks": [
            {"codec": "dvd_subtitle", "forced": false, "language": "eng"},
            {"codec": "dvb_subtitle", "forced": "true", "language": "spa"}
        ]}});
        let mut answer = json!({});
        add_grant_details(&plain, &unforced, &mut answer);
        assert_eq!(answer, json!({"pictureSubtitleCount": 2}));

        // Distinct languages cap at 32 while pictureSubtitleCount keeps the full total.
        let many: Vec<Value> = (0..35)
            .map(|i| {
                let code = format!(
                    "{}{}",
                    (b'a' + (i / 26) as u8) as char,
                    (b'a' + (i % 26) as u8) as char
                );
                json!({"codec": "hdmv_pgs_subtitle", "forced": true, "language": code})
            })
            .collect();
        let mut answer = json!({});
        add_grant_details(
            &plain,
            &json!({"file": {"subtitle_tracks": many}}),
            &mut answer,
        );
        assert_eq!(answer["pictureSubtitleCount"], json!(35));
        let langs = answer["forcedPictureSubtitleLanguages"]
            .as_array()
            .expect("array");
        assert_eq!(langs.len(), 32);
        assert_eq!(langs[0], json!("aa"));
        assert_eq!(langs[31], json!("bf"));
    }

    #[test]
    fn hls_fmp4_av1_is_forwarded_only_when_advertised() {
        // Absent (every client today): neither the grant body nor the handoff
        // query mentions it, so both stay byte-for-byte what they were.
        let plain = caps(json!({ "hls_fmp4_hevc": true }));
        assert!(plain.grant_body().get("hls_fmp4_av1").is_none());
        assert!(!plain.query(None, false).contains("hls_fmp4_av1"));

        let av1 = caps(json!({ "hls_fmp4_hevc": true, "hls_fmp4_av1": true }));
        assert_eq!(av1.grant_body()["hls_fmp4_av1"], json!(true));
        let query = av1.query(None, false);
        assert!(query.contains("hls_fmp4_hevc=true"), "{query}");
        assert!(query.contains("hls_fmp4_av1=true"), "{query}");
    }
}
