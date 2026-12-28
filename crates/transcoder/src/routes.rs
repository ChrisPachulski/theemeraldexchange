//! HTTP surface (axum 0.8). `/health` + `/version` are public; everything
//! under `/api/transcode/*` sits behind the same internal-principal posture
//! media-core uses (§4 Hybrid D). The grant endpoint computes a transcode plan
//! and starts a session, returning a 503 `transcoder_busy` when a concurrency
//! cap is hit (§4.4/§4.5 phase 6).
//!
//! Media metadata (the `MediaFileRow`) is supplied by the caller in the grant
//! body. In the wired deployment media-core's `play_grant` proxies to
//! `POST /api/transcode/grant` (env `TRANSCODER_URL`): the route at
//! `routes.rs:417` flips from "503 transcoder required" to "proxy to the
//! transcoder when online, 503 when not". This crate exposes the surface that
//! turns that seam real.

use std::collections::HashMap;
use std::sync::Arc;

use std::time::Duration;

use axum::extract::{DefaultBodyLimit, Path, Query, Request, State};
use axum::http::HeaderMap;
use axum::http::StatusCode;
use axum::http::header::{AUTHORIZATION, USER_AGENT};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodFilter, MethodRouter, on};
use axum::{Extension, Json, Router, middleware};
use emerald_contracts::internal_principal::InternalClaims;
use emerald_contracts::routes::{Route, TRANSCODE_ROUTES, TranscodeRoute};
use media_core::auth::verify_principal;
use media_core::capability::ClientCaps;
use media_core::config::PrincipalMode;
use media_core::launch::{self, Tool};
use media_core::models::MediaFileRow;
use media_core::moments::{SubtextReply, SubtextRequest};
use media_core::room::{PlayableRoom, RoomMatrix, RoomWire};
use media_core::route_table::mount;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::concurrency::Busy;
use crate::langid::{LangId, LangIdRequest};
use crate::plan::{
    ShortAudio, StreamEnds, TranscodePlan, apply_room, may_copy_dolby_vision,
    needs_audio_start_probe, pad_short_audio, plan_sidecar_subtitle, plan_transcode_forced_with,
    plan_transcode_with, reencode_late_packet_configured_audio, short_primary_audio,
};
use crate::session::{
    PictureReadOutcome, SIDECAR_SUBTITLE_NAME, SessionManager, StartError, StartOpts, segment_index,
};
use crate::subs::prepare::{PrepareEnv, PrepareError, PrepareRequest, Tools as SubtitleTools};
use crate::subtext::Subtext;

/// Transcoder app state — the session manager + principal posture.
#[derive(Clone)]
pub struct AppState {
    pub sessions: SessionManager,
    pub principal_mode: PrincipalMode,
    pub internal_principal_secret: Option<Arc<String>>,
    /// Spoken-language identification for media-core's language gate.
    pub langid: LangId,
    /// Embedded subtitle text for media-core's moments index.
    pub subtext: Subtext,
    /// What subtitle preparation may use (`crate::subs::prepare`).
    pub subtitle_tools: SubtitleTools,
}

impl AppState {
    /// Build state from the environment, mirroring media-core's knobs:
    /// `MEDIA_INTERNAL_PRINCIPAL_MODE` / `RECOMMENDER_INTERNAL_PRINCIPAL_MODE`
    /// and `INTERNAL_PRINCIPAL_SECRET`.
    ///
    /// This uses the RAW `TRANSCODER_HW_ENCODER` (no boot detection). Prefer
    /// [`AppState::from_env_with_encoder`] from `main.rs` so the session manager
    /// runs the encoder ffmpeg actually supports — see the doc on
    /// [`SessionManager::from_env`].
    pub fn from_env() -> Result<Self, String> {
        Self::build_from_env(SessionManager::from_env())
    }

    /// Build state with an already-resolved (boot-detected) hardware encoder.
    /// `main.rs` calls `encoders::detect().resolve(...)` first and passes the
    /// result here so the running encoder matches the binary's capabilities.
    pub fn from_env_with_encoder(encoder: crate::args::HwEncoder) -> Result<Self, String> {
        Self::build_from_env(SessionManager::from_env_with_encoder(encoder))
    }

    /// Shared posture parsing for the two `from_env*` constructors.
    fn build_from_env(sessions: SessionManager) -> Result<Self, String> {
        let mode_str = std::env::var("MEDIA_INTERNAL_PRINCIPAL_MODE")
            .or_else(|_| std::env::var("RECOMMENDER_INTERNAL_PRINCIPAL_MODE"))
            .unwrap_or_default();
        let principal_mode = PrincipalMode::parse(&mode_str)?;
        let secret = std::env::var("INTERNAL_PRINCIPAL_SECRET")
            .ok()
            .filter(|s| !s.is_empty())
            .map(Arc::new);
        if principal_mode == PrincipalMode::Enforce && secret.is_none() {
            return Err(
                "principal_mode=enforce requires INTERNAL_PRINCIPAL_SECRET to be set".into(),
            );
        }
        require_media_root(
            principal_mode.clone(),
            sessions.media_roots().is_empty(),
            std::env::var("TRANSCODER_ALLOW_ANY_PATH").as_deref() == Ok("1"),
        )?;
        let langid = LangId::from_env(sessions.ffmpeg_bin());
        let subtitle_tools = SubtitleTools::from_env(sessions.ffmpeg_bin());
        if !langid.available() {
            tracing::info!(
                "language identification unavailable (TRANSCODER_WHISPER_BIN / TRANSCODER_WHISPER_MODEL)"
            );
        }
        let subtext = Subtext::from_env(sessions.ffmpeg_bin());
        Ok(AppState {
            sessions,
            principal_mode,
            internal_principal_secret: secret,
            langid,
            subtext,
            subtitle_tools,
        })
    }
}

/// Boot gate for source-path confinement. Any production posture (principal
/// mode log/enforce) must name the media root(s) ffmpeg may read; an unset
/// `TRANSCODER_MEDIA_ROOT` used to fail OPEN and let any member point ffmpeg
/// at arbitrary container paths or URLs. `TRANSCODER_ALLOW_ANY_PATH=1` is the
/// explicit dev opt-out.
pub fn require_media_root(
    mode: PrincipalMode,
    media_roots_empty: bool,
    allow_any: bool,
) -> Result<(), String> {
    if mode != PrincipalMode::Off && media_roots_empty && !allow_any {
        return Err(
            "TRANSCODER_MEDIA_ROOT must list the media root(s) ffmpeg may read \
             (set TRANSCODER_ALLOW_ANY_PATH=1 to run unconfined)"
                .into(),
        );
    }
    Ok(())
}

/// A grant carries a room-correction profile's filters: at most 64 filters of
/// 32768 samples, 11.2 MB as base64.
const GRANT_BODY_LIMIT: usize = 12 * 1024 * 1024;

/// Build the router. Public health/version; authed `/api/transcode/*`. The
/// routes are data ([`TRANSCODE_ROUTES`], which the gateway also allow-lists
/// from): a new route needs an entry there, an arm in `handler` and a
/// gateway policy, or the build fails.
pub fn router(state: AppState) -> Router {
    let public = |r: &&'static Route<TranscodeRoute>| {
        matches!(r.id, TranscodeRoute::Health | TranscodeRoute::Version)
    };
    let api = mount(TRANSCODE_ROUTES.iter().filter(|r| !public(r)), handler).layer(
        middleware::from_fn_with_state(state.clone(), principal_layer),
    );
    mount(TRANSCODE_ROUTES.iter().filter(public), handler)
        .merge(api)
        .with_state(state)
}

/// The handler behind each route of [`TRANSCODE_ROUTES`].
fn handler(id: TranscodeRoute, m: MethodFilter) -> MethodRouter<AppState> {
    match id {
        TranscodeRoute::Health => on(m, health),
        TranscodeRoute::Version => on(m, version),
        TranscodeRoute::Grant => on(m, grant).layer(DefaultBodyLimit::max(GRANT_BODY_LIMIT)),
        TranscodeRoute::Warm => on(m, warm),
        TranscodeRoute::LangId => on(m, langid),
        TranscodeRoute::Subtext => on(m, subtext),
        TranscodeRoute::SubtitlesPrepare => on(m, subtitles_prepare),
        TranscodeRoute::SubtitlesTracks => on(m, subtitles_tracks),
        TranscodeRoute::SubtitlesTrack => on(m, subtitles_track),
        TranscodeRoute::SessionManifest => on(m, session_manifest),
        TranscodeRoute::SessionSubtitles => on(m, session_subtitles),
        TranscodeRoute::SessionSubtitleTrack => on(m, session_subtitle_track),
        TranscodeRoute::SessionSegment => on(m, session_segment),
        TranscodeRoute::SessionHeartbeat => on(m, session_heartbeat),
        TranscodeRoute::SessionSeek => on(m, session_seek),
        TranscodeRoute::SessionStop => on(m, session_stop),
        TranscodeRoute::ListSessions => on(m, list_sessions),
    }
}

/// Internal-principal gate. Off → skip; Log → warn+allow; Enforce → reject.
/// Self-contained (no DB) so the transcoder doesn't depend on media-core's
/// `AppState`. Verified claims are inserted into request extensions (mirroring
/// media-core's layer) so handlers can bind sessions to — and authorize
/// per-session operations against — the acting principal.
async fn principal_layer(State(state): State<AppState>, mut req: Request, next: Next) -> Response {
    if state.principal_mode == PrincipalMode::Off {
        return next.run(req).await;
    }

    let token = req
        .headers()
        .get(AUTHORIZATION)
        .and_then(|h| h.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .map(str::to_string);

    let unauthorized =
        |msg: &str| (StatusCode::UNAUTHORIZED, Json(json!({ "error": msg }))).into_response();

    match (token, state.internal_principal_secret.as_deref()) {
        (Some(tok), Some(sec)) => {
            let now = chrono_now();
            match verify_principal(sec, &tok, now) {
                Ok(claims) => {
                    req.extensions_mut().insert(claims);
                    next.run(req).await
                }
                Err(e) => {
                    if state.principal_mode == PrincipalMode::Enforce {
                        unauthorized(&format!("internal-principal verify failed: {e}"))
                    } else {
                        tracing::warn!("internal-principal verify failed (log mode): {e}");
                        next.run(req).await
                    }
                }
            }
        }
        _ => {
            if state.principal_mode == PrincipalMode::Enforce {
                unauthorized("internal-principal required")
            } else {
                tracing::warn!("internal-principal missing or secret unset (log mode)");
                next.run(req).await
            }
        }
    }
}

/// Owner-or-admin authorization for per-session operations (stop/seek/
/// heartbeat), mirroring the IPTV precedent in `server/routes/iptv.ts`. No
/// verified principal (Off mode, or log mode with a missing/bad token) means
/// there is no identity to enforce against — the principal layer already chose
/// to admit the request. With a verified principal, admins may touch any
/// session; everyone else only sessions owned by their own sub. A session with
/// no recorded owner is admin-only to a verified caller (fail closed).
fn session_authorized(claims: &Option<InternalClaims>, owner: Option<&str>) -> bool {
    match claims {
        None => true,
        Some(c) => c.role == "admin" || (owner.is_some() && owner == Some(c.sub.as_str())),
    }
}

fn forbidden() -> Response {
    (StatusCode::FORBIDDEN, Json(json!({ "error": "forbidden" }))).into_response()
}

fn session_not_found() -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({ "error": "no such session" })),
    )
        .into_response()
}

/// `chrono`-free unix timestamp (media-core uses chrono; we avoid the dep).
fn chrono_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

async fn health(State(state): State<AppState>) -> impl IntoResponse {
    let (total, cpu) = state.sessions.limiter().active();
    let caps = state.sessions.limiter().caps();
    let mut body = json!({
        "ok": true,
        "service": "transcoder",
        "active": total,
        "active_cpu": cpu,
        "max_total": caps.max_total,
        "max_cpu": caps.max_cpu,
    });
    // Only with the pre-encode store on: its size and the play counters that
    // say whether it is earning its disk.
    if let Some(handle) = state.sessions.preencode() {
        body["preencode"] = json!({
            "store": handle.store.stats(),
            "plays": state.sessions.play_metrics().json(),
        });
    }
    Json(body)
}

async fn version() -> impl IntoResponse {
    Json(json!({
        "service": "transcoder",
        "version": env!("CARGO_PKG_VERSION"),
    }))
}

/// The subset of a media-core `MediaFileRow` the planner needs, in a
/// deserializable form. `MediaFileRow` is `Serialize`-only in media-core (it is
/// a DB row, never deserialized there), so the wire body carries this DTO and
/// we rebuild a `MediaFileRow` from it. Field names match media-core's JSON.
#[derive(Debug, Default, Clone, Deserialize, serde::Serialize)]
pub struct GrantFile {
    /// media-core's `media_files.id`, when the caller sends it. Not used for
    /// planning; carried into the pre-encode play log and queue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<i64>,
    pub path: String,
    #[serde(default)]
    pub container: Option<String>,
    /// File size in bytes; with `duration_secs` it derives the source's
    /// whole-container average bitrate, which caps the re-encode ladder.
    #[serde(default)]
    pub size_bytes: i64,
    #[serde(default)]
    pub duration_secs: Option<i64>,
    #[serde(default)]
    pub video_codec: Option<String>,
    #[serde(default)]
    pub video_height: Option<i64>,
    #[serde(default)]
    pub video_profile: Option<String>,
    /// The video sample-entry tag ("hev1"/"hvc1"/...). decide() denies direct
    /// play for hev1 HEVC; without it here the planner would answer DirectPlay
    /// to a grant media-core already routed to the transcoder. Absent from an
    /// older media-core: None, the pre-tag decision.
    #[serde(default)]
    pub video_codec_tag: Option<String>,
    #[serde(default)]
    pub hdr_format: Option<String>,
    /// Audio/subtitle tracks as JSON arrays, exactly as media-core stores them.
    #[serde(default = "empty_json_array")]
    pub audio_tracks_json: String,
    #[serde(default = "empty_json_array")]
    pub subtitle_tracks_json: String,
}

fn empty_json_array() -> String {
    "[]".to_string()
}

impl GrantFile {
    pub(crate) fn into_row(self) -> MediaFileRow {
        MediaFileRow {
            id: 0,
            path: self.path,
            size_bytes: self.size_bytes,
            mtime: String::new(),
            container: self.container,
            duration_secs: self.duration_secs,
            video_codec: self.video_codec,
            video_height: self.video_height,
            video_profile: self.video_profile,
            video_codec_tag: self.video_codec_tag,
            hdr_format: self.hdr_format,
            audio_tracks_json: self.audio_tracks_json,
            subtitle_tracks_json: self.subtitle_tracks_json,
            scanned_at: String::new(),
        }
    }
}

/// Grant body: the file's probe metadata (from media-core) + the client's caps.
#[derive(Debug, Deserialize)]
pub struct GrantRequest {
    pub file: GrantFile,
    #[serde(default)]
    pub caps: ClientCaps,
    pub media_kind: String,
    pub media_id: i64,
    #[serde(default)]
    pub sub: String,
    #[serde(default)]
    pub start_secs: u64,
    /// Client asked for buffered (HLS) delivery: skip the DirectPlay
    /// short-circuit and plan a session even for direct-play-eligible files
    /// (resolves to a lossless copy-remux). Lives on the request, not on
    /// `ClientCaps` — it's a per-grant mode, not a capability.
    #[serde(default)]
    pub force_transcode: bool,
    /// Explicit recovery after the player could not decode a stream copy.
    #[serde(default)]
    pub force_reencode: bool,
    /// Room-correction filters to play the audio through; they need a session
    /// even for a file that could direct-play. Absent = the original sound.
    #[serde(default)]
    pub room: Option<RoomWire>,
}

/// Browse-time keyframe prewarm. media-core fires this (fire-and-forget) when a
/// show's detail page opens, for the episode the user is most likely to play (the
/// resume/continue episode) — and for the NEXT episode on a grant, so autoplay-
/// next scrubs too. Running the ~17s keyframe probe DURING browsing means the
/// cache is hot by the time Play is pressed, so the copy-remux manifest is a
/// finite VOD (real scrubber) from the first play instead of the ENDLIST-less
/// EVENT playlist AVPlayer renders as a LIVE stream — WITHOUT adding any latency
/// to the play path itself. Deduped against in-flight probes inside
/// `spawn_keyframe_warm`; a no-op for an already-cached file. Returns 202 at once.
#[derive(Debug, Deserialize)]
pub struct WarmRequest {
    pub path: String,
}

async fn warm(
    State(state): State<AppState>,
    _claims: Option<Extension<InternalClaims>>,
    Json(req): Json<WarmRequest>,
) -> Response {
    if req.path.trim().is_empty() {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({ "error": "empty_path" })),
        )
            .into_response();
    }
    if !state.sessions.is_source_path_allowed(&req.path) {
        return source_path_forbidden();
    }
    state.sessions.spawn_keyframe_warm(req.path);
    StatusCode::ACCEPTED.into_response()
}

/// Spoken-language identification for media-core's language gate (see
/// `crate::langid`). Answers when all windows are done, tens of seconds on the
/// NAS; one request at a time, 503 `langid_busy` for a second. 503
/// `langid_unavailable` when whisper or its model is not installed.
async fn langid(State(state): State<AppState>, Json(req): Json<LangIdRequest>) -> Response {
    if req.path.trim().is_empty() {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({ "error": "empty_path" })),
        )
            .into_response();
    }
    if !state.sessions.is_source_path_allowed(&req.path) {
        return source_path_forbidden();
    }
    let unavailable = |error: &str| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": error })),
        )
            .into_response()
    };
    if !state.langid.available() {
        return unavailable("langid_unavailable");
    }
    let Some(_slot) = state.langid.try_slot() else {
        return unavailable("langid_busy");
    };
    Json(state.langid.identify(&req.path).await).into_response()
}

/// The text of some embedded subtitle streams, for media-core's moments index
/// (see `crate::subtext`). For services only: the text is a title's dialogue,
/// and no rating cap is applied here. Answers when the whole file is read,
/// seconds to minutes; 503 with a reason while something matters more.
async fn subtext(
    State(state): State<AppState>,
    claims: Option<Extension<InternalClaims>>,
    Json(req): Json<SubtextRequest>,
) -> Response {
    let service = claims.is_some_and(|Extension(c)| c.role == "service");
    if state.principal_mode != PrincipalMode::Off && !service {
        return (StatusCode::NOT_FOUND, Json(json!({ "error": "not_found" }))).into_response();
    }
    if req.path.trim().is_empty()
        || !(1..=crate::subtext::MAX_STREAMS).contains(&req.streams.len())
        || req.streams.iter().any(|s| *s < 0)
    {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({ "error": "bad_request" })),
        )
            .into_response();
    }
    if !state.sessions.is_source_path_allowed(&req.path) {
        return source_path_forbidden();
    }
    let sessions = state.sessions.limiter();
    match state.subtext.copy(&req.path, &req.streams, sessions).await {
        Ok(texts) => Json(SubtextReply { texts }).into_response(),
        Err(reason) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": reason })),
        )
            .into_response(),
    }
}

/// 403 for a source path outside the media root(s); never echoes the path.
fn source_path_forbidden() -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(json!({ "error": "source_path_forbidden" })),
    )
        .into_response()
}

/// Derive the `ffprobe` path from the configured ffmpeg path (same install
/// prefix); falls back to a bare `ffprobe` on `PATH`.
pub(crate) fn ffprobe_bin(ffmpeg_bin: &str) -> String {
    match ffmpeg_bin.strip_suffix("ffmpeg") {
        Some(prefix) => format!("{prefix}ffprobe"),
        None => "ffprobe".to_string(),
    }
}

pub(crate) fn dolby_args(path: &str) -> Vec<String> {
    let mut a: Vec<String> = [
        "-v",
        "error",
        "-select_streams",
        "v:0",
        "-read_intervals",
        "%+#1",
        "-show_frames",
        "-show_streams",
        "-print_format",
        "json",
    ]
    .map(String::from)
    .into();
    a.extend(media_core::local_input::LOCAL_INPUT.map(String::from));
    a.extend(["-i".into(), launch::file_arg(path)]);
    a
}

/// Best-effort Dolby Vision probe of `path`'s first video frame + streams.
/// Returns true when the source carries DV (RPU side-data or a DOVI config
/// record). Bounded by a timeout; ANY failure returns false (worst case is the
/// prior copy behavior, never a panic). See the grant-time back-fill for why
/// this is needed beyond media-core's stream-only scan probe.
async fn probe_dolby_vision(ffmpeg_bin: &str, path: &str) -> bool {
    let Ok(mut cmd) = launch::command(Tool::Ffprobe, ffprobe_bin(ffmpeg_bin), &dolby_args(path))
    else {
        return false;
    };
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::null());
    let output = match crate::keyframes::output_within(&mut cmd, Duration::from_secs(10)).await {
        Some(o) if o.status.success() => o,
        _ => return false,
    };
    let text = String::from_utf8_lossy(&output.stdout);
    text.contains("Dolby Vision") || text.contains("DOVI configuration")
}

pub(crate) fn audio_start_args(path: &str) -> Vec<String> {
    let mut a: Vec<String> = [
        "-v",
        "error",
        "-analyzeduration",
        "20000000",
        "-probesize",
        "20000000",
        "-select_streams",
        "a",
        "-show_entries",
        "stream=index,start_time",
        "-print_format",
        "json",
    ]
    .map(String::from)
    .into();
    a.extend(media_core::local_input::LOCAL_INPUT.map(String::from));
    a.extend(["-i".into(), launch::file_arg(path)]);
    a
}

/// Start time (seconds) of every audio stream in `path`, keyed by absolute
/// stream index. The probe window matches Plex's (20 s / 20 MB): ffmpeg's
/// default 5 s window misses a track that starts at 5.4 s. Bounded by a
/// timeout; ANY failure returns an empty map, which leaves the plan unchanged.
async fn probe_audio_start_secs(ffmpeg_bin: &str, path: &str) -> HashMap<i64, f64> {
    let Ok(mut cmd) = launch::command(
        Tool::Ffprobe,
        ffprobe_bin(ffmpeg_bin),
        &audio_start_args(path),
    ) else {
        return HashMap::new();
    };
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::null());
    match crate::keyframes::output_within(&mut cmd, Duration::from_secs(10)).await {
        Some(o) if o.status.success() => parse_stream_start_secs(&o.stdout),
        _ => HashMap::new(),
    }
}

/// Parse ffprobe's `-show_entries stream=index,start_time -print_format json`
/// output. ffprobe prints `start_time` as a string; a stream without one
/// (or with "N/A") is left out.
pub(crate) fn parse_stream_start_secs(stdout: &[u8]) -> HashMap<i64, f64> {
    let Ok(doc) = serde_json::from_slice::<Value>(stdout) else {
        return HashMap::new();
    };
    doc.get("streams")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|s| {
            let index = s.get("index")?.as_i64()?;
            let start = s.get("start_time")?.as_str()?.parse::<f64>().ok()?;
            Some((index, start))
        })
        .collect()
}

pub(crate) fn stream_ends_args(path: &str) -> Vec<String> {
    let mut a: Vec<String> = [
        "-v",
        "error",
        "-show_entries",
        "stream=index,codec_type,duration:stream_tags=DURATION",
        "-print_format",
        "json",
    ]
    .map(String::from)
    .into();
    a.extend(media_core::local_input::LOCAL_INPUT.map(String::from));
    a.extend(["-i".into(), launch::file_arg(path)]);
    a
}

/// End time (seconds from the file start) of the first video stream and of
/// every audio stream in `path`. A header-only read (~40 ms): MP4 carries a
/// per-stream `duration`, Matroska a per-stream `DURATION` tag. Bounded by a
/// timeout; ANY failure returns empty ends, which leaves the plan unchanged.
async fn probe_stream_ends(ffmpeg_bin: &str, path: &str) -> StreamEnds {
    let args = stream_ends_args(path);
    let Ok(mut cmd) = launch::command(Tool::Ffprobe, ffprobe_bin(ffmpeg_bin), &args) else {
        return StreamEnds::default();
    };
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::null());
    match crate::keyframes::output_within(&mut cmd, Duration::from_secs(10)).await {
        Some(o) if o.status.success() => parse_stream_ends(&o.stdout),
        _ => StreamEnds::default(),
    }
}

/// Seconds from ffprobe's `duration` ("8.000000") or a Matroska `DURATION`
/// tag ("00:00:03.021000000").
fn parse_duration_secs(text: &str) -> Option<f64> {
    let mut secs = 0.0;
    for part in text.trim().split(':') {
        secs = secs * 60.0 + part.parse::<f64>().ok().filter(|v| *v >= 0.0)?;
    }
    (secs.is_finite() && secs > 0.0).then_some(secs)
}

/// Parse [`probe_stream_ends`]' ffprobe output. A stream with neither a
/// `duration` nor a `DURATION` tag is left out.
fn parse_stream_ends(stdout: &[u8]) -> StreamEnds {
    let mut ends = StreamEnds::default();
    let Ok(doc) = serde_json::from_slice::<Value>(stdout) else {
        return ends;
    };
    for s in doc
        .get("streams")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let end = s
            .get("duration")
            .and_then(Value::as_str)
            .and_then(parse_duration_secs)
            .or_else(|| {
                s.get("tags")?
                    .get("DURATION")?
                    .as_str()
                    .and_then(parse_duration_secs)
            });
        let (Some(end), Some(index)) = (end, s.get("index").and_then(Value::as_i64)) else {
            continue;
        };
        match s.get("codec_type").and_then(Value::as_str) {
            Some("video") if ends.video.is_none() => ends.video = Some(end),
            Some("audio") => {
                ends.audio.insert(index, end);
            }
            _ => {}
        }
    }
    ends
}

/// How long a stretch [`audio_packet_after`] reads at each of its two spots.
const SHORT_AUDIO_CONFIRM_WINDOW_SECS: f64 = 10.0;
/// A packet this far past the claimed end proves the claim wrong (one AAC
/// frame is ~21 ms, so a correct header leaves nothing here).
const SHORT_AUDIO_CONFIRM_MARGIN_SECS: f64 = 0.5;

/// ffprobe's arguments for the packets of stream `index` in two windows of
/// [`SHORT_AUDIO_CONFIRM_WINDOW_SECS`], from `threshold` and from `tail`.
pub(crate) fn audio_packet_args(path: &str, index: i64, threshold: f64, tail: f64) -> Vec<String> {
    let w = SHORT_AUDIO_CONFIRM_WINDOW_SECS;
    let mut a: Vec<String> = [
        "-v",
        "error",
        "-select_streams",
        &index.to_string(),
        "-read_intervals",
        &format!("{threshold:.3}%+{w},{tail:.3}%+{w}"),
        "-show_entries",
        "packet=pts_time",
        "-of",
        "csv=p=0",
    ]
    .map(String::from)
    .into();
    a.extend(media_core::local_input::LOCAL_INPUT.map(String::from));
    a.extend(["-i".into(), launch::file_arg(path)]);
    a
}

/// Whether audio stream `short.stream_index` has a packet after the end its
/// header claims: `Some(true)` = the claim is stale, `Some(false)` = two
/// bounded reads (right after the claimed end, and the last seconds of the
/// file) found none, `None` = the probe failed. Each read is a seek plus
/// [`SHORT_AUDIO_CONFIRM_WINDOW_SECS`] of packets, never the whole file.
async fn audio_packet_after(ffmpeg_bin: &str, path: &str, short: &ShortAudio) -> Option<bool> {
    let threshold = short.audio_end + SHORT_AUDIO_CONFIRM_MARGIN_SECS;
    let tail = (short.video_end - SHORT_AUDIO_CONFIRM_WINDOW_SECS).max(threshold);
    let args = audio_packet_args(path, short.stream_index, threshold, tail);
    let mut cmd = launch::command(Tool::Ffprobe, ffprobe_bin(ffmpeg_bin), &args).ok()?;
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::null());
    match crate::keyframes::output_within(&mut cmd, Duration::from_secs(10)).await {
        Some(o) if o.status.success() => Some(any_packet_after(&o.stdout, threshold)),
        _ => None,
    }
}

/// True when ffprobe's `packet=pts_time` csv lists a packet later than
/// `threshold`. A seek lands on the keyframe BEFORE the interval, so earlier
/// packets are in the output too and must not count.
fn any_packet_after(stdout: &[u8], threshold: f64) -> bool {
    String::from_utf8_lossy(stdout)
        .lines()
        .filter_map(|l| l.trim().trim_end_matches(',').parse::<f64>().ok())
        .any(|pts| pts > threshold)
}

/// Pad the plan's primary audio with trailing silence when it really ends
/// well before the video (see [`pad_short_audio`]). The header's claim is
/// acted on only after a packet read found nothing past the claimed end; a
/// stale tag, a failed probe or any other doubt leaves `plan` untouched.
/// Returns what was confirmed when the plan changed.
pub(crate) async fn pad_confirmed_short_audio(
    ffmpeg_bin: &str,
    path: &str,
    plan: &mut TranscodePlan,
    row: &MediaFileRow,
    caps: &ClientCaps,
) -> Option<ShortAudio> {
    let ends = probe_stream_ends(ffmpeg_bin, path).await;
    let short = short_primary_audio(plan, row, &ends)?;
    match audio_packet_after(ffmpeg_bin, path, &short).await {
        Some(false) => pad_short_audio(plan, row, caps, &short).then_some(short),
        Some(true) => {
            tracing::info!(
                path,
                stream = short.stream_index,
                claimed_end = short.audio_end,
                "audio DURATION in the header is stale (packets exist past it); plan kept"
            );
            None
        }
        None => None,
    }
}

/// Everything the grant resolves about HOW to transcode one file for one
/// client: the plan plus the per-file inputs of the ffmpeg argv.
pub(crate) struct ResolvedPlan {
    pub row: MediaFileRow,
    pub plan: TranscodePlan,
    pub source_codec: Option<String>,
    pub source_profile: Option<String>,
    pub source_odd_size: bool,
    pub source_avg_kbps: Option<u32>,
    pub client_max_kbps: Option<u32>,
}

/// Why [`resolve_plan`] produced no plan.
pub(crate) enum PlanReject {
    /// The file has no video stream; nothing can make such a grant playable.
    NoVideoStream,
}

struct PlanOptions {
    force_transcode: bool,
    force_reencode: bool,
    /// One cutoff for the whole live grant, including compound probes.
    /// The overnight worker keeps the individual probes' longer limits.
    probe_deadline: Option<tokio::time::Instant>,
}

impl PlanOptions {
    /// All of these probes already treat a failed read as no information.
    /// Dropping their futures also stops the child (kill_on_drop). Check the
    /// clock before polling so no later tool starts once the budget is gone.
    async fn probe<T: Default>(&self, name: &'static str, work: impl Future<Output = T>) -> T {
        let Some(deadline) = self.probe_deadline else {
            return work.await;
        };
        if tokio::time::Instant::now() >= deadline {
            return T::default();
        }
        match tokio::time::timeout_at(deadline, work).await {
            Ok(value) => value,
            Err(_) => {
                tracing::warn!(
                    probe = name,
                    "grant probe budget exhausted; keeping the current plan"
                );
                T::default()
            }
        }
    }
}

/// Resolve the transcode plan for `file` and `caps` — the planning half of
/// [`grant`], shared with the pre-encode worker so a title encoded ahead of
/// time is planned by the very code that plans it at Play. The caller has
/// already confined `file.path` to the media roots. `room` is the grant's room
/// profile: it needs a session even for a file that could direct-play.
pub(crate) async fn resolve_plan(
    sessions: &SessionManager,
    file: GrantFile,
    caps: &ClientCaps,
    force_transcode: bool,
    media_kind: &str,
    media_id: i64,
    room: Option<RoomWire>,
) -> Result<ResolvedPlan, PlanReject> {
    resolve_plan_with(
        sessions,
        file,
        caps,
        PlanOptions {
            force_transcode,
            force_reencode: false,
            probe_deadline: None,
        },
        media_kind,
        media_id,
        room,
    )
    .await
}

async fn resolve_plan_with(
    sessions: &SessionManager,
    file: GrantFile,
    caps: &ClientCaps,
    options: PlanOptions,
    media_kind: &str,
    media_id: i64,
    room: Option<RoomWire>,
) -> Result<ResolvedPlan, PlanReject> {
    let force_transcode = options.force_transcode;
    let input_path = file.path.clone();
    let mut row = file.into_row();

    // A file with NO video stream (audio-only, or a probe that found none —
    // either way `video_codec` is empty) can never satisfy the mandatory
    // `-map 0:v:0` in the ffmpeg invocation: ffmpeg exits immediately with
    // "Stream map '0:v:0' matches no streams", the supervisor burns its whole
    // restart budget on the guaranteed-fatal respawn loop, and the caller sees
    // an opaque late 503. Reject it up front with a typed, client-readable
    // error instead — nothing downstream can ever make such a grant playable.
    if row
        .video_codec
        .as_deref()
        .map(str::trim)
        .unwrap_or("")
        .is_empty()
    {
        return Err(PlanReject::NoVideoStream);
    }

    // Back-fill Dolby Vision that media-core's scan-time probe missed. That probe
    // reads only STREAM side-data, which misses Profile 5 in Matroska (DV RPU is
    // in-band per-frame, with no stream box and no PQ color transfer) — so such a
    // file arrives with an empty `hdr_format` and, without this, would be
    // stream-copied into an HLS that AVPlayer can't decode (CoreMediaErrorDomain
    // -4). A one-frame probe (only for HEVC with no HDR label — the ambiguous
    // case) catches it; the plan then routes DV to the libplacebo RPU re-encode.
    let is_hevc_src = row
        .video_codec
        .as_deref()
        .map(|c| {
            let c = c.trim().to_ascii_lowercase();
            c == "hevc" || c == "h265"
        })
        .unwrap_or(false);
    let hdr_unlabeled = row
        .hdr_format
        .as_deref()
        .map(|h| h.trim().is_empty())
        .unwrap_or(true);
    if is_hevc_src
        && hdr_unlabeled
        && options
            .probe(
                "dolby_vision",
                probe_dolby_vision(sessions.ffmpeg_bin(), &input_path),
            )
            .await
    {
        row.hdr_format = Some("Dolby Vision".to_string());
    }

    // Source codec/profile gate the full-hardware VAAPI decode path (see
    // SessionManager::spawn_child); carry it through to StartOpts.
    let source_codec = row.video_codec.clone();
    let source_profile = row.video_profile.clone();
    // Whole-container average bitrate (kbps) caps the re-encode ladder so a
    // low-bitrate source is never inflated past its own quality.
    let source_avg_kbps = match (row.size_bytes, row.duration_secs) {
        (size, Some(dur)) if size > 0 && dur > 0 => {
            u32::try_from(size.saturating_mul(8) / dur / 1000).ok()
        }
        _ => None,
    };
    // The client's Quality pick (bits/s on the wire), capping the re-encode's
    // peak. Absent for every client that doesn't send one (AVPlayer caps
    // itself client-side), which leaves the encode untouched.
    let client_max_kbps = caps
        .max_bitrate
        .filter(|bps| *bps > 0)
        .and_then(|bps| u32::try_from(bps / 1000).ok());
    // The re-encode codec policy is H.264-only unless the operator opted in
    // (TRANSCODER_REENCODE_CODECS) AND the boot probe proved the encoder.
    let policy = sessions.reencode_policy();
    let mut plan = if options.force_reencode {
        crate::plan::plan_recovery(&row, caps)
    } else if force_transcode || room.is_some() {
        plan_transcode_forced_with(&row, caps, policy)
    } else {
        plan_transcode_with(&row, caps, policy)
    };
    // A profile 8 Dolby Vision title goes out untouched instead of as 1080p
    // SDR. Not when forced: that is the app's Retry after the copy failed.
    if !force_transcode
        && !options.force_reencode
        && may_copy_dolby_vision(&row, caps)
        && let Some(dv) = options
            .probe(
                "dolby_vision_p8",
                crate::dovi::probe_p8(sessions.ffmpeg_bin(), &input_path),
            )
            .await
    {
        plan.copy_dolby_vision(dv);
    }
    if let Some(wire) = room {
        match RoomMatrix::from_wire(&wire) {
            // Without a measured gain (logged there) the original plays.
            Ok(matrix) => {
                if let Some(gain) = options
                    .probe("room_gain", sessions.fir_probe().gain())
                    .await
                {
                    let room = Arc::new(PlayableRoom::new(matrix, gain));
                    apply_room(&mut plan, &row, caps, &room);
                }
            }
            Err(e) => {
                tracing::warn!(error = %e, "unusable room filters; playing the original sound");
            }
        }
    }

    // A copied AC-3/E-AC-3 track that starts late breaks the fMP4 init segment
    // (see reencode_late_packet_configured_audio). Only plans that copy one
    // into fMP4 pay for the start-time probe (~50 ms); a failed probe keeps
    // the plan as it was.
    if needs_audio_start_probe(&plan, &row) {
        let starts = options
            .probe(
                "audio_start",
                probe_audio_start_secs(sessions.ffmpeg_bin(), &input_path),
            )
            .await;
        let changed = reencode_late_packet_configured_audio(&mut plan, &row, &starts);
        if !changed.is_empty() {
            tracing::info!(
                media_kind = %media_kind,
                media_id = %media_id,
                streams = ?changed,
                "late-starting AC-3/E-AC-3 re-encoded to AAC for the fMP4 init segment"
            );
        }
    }

    // A primary audio track that ends well before the video freezes an MSE
    // player where the audio stops (see pad_short_audio). A header-only probe
    // (~40 ms) on every finite transcode grant, and a packet read to confirm
    // only when the header claims a short track; any doubt keeps the plan.
    if matches!(plan, TranscodePlan::Transcode { .. })
        && row.duration_secs.is_some()
        && let Some(short) = options
            .probe(
                "short_audio",
                pad_confirmed_short_audio(
                    sessions.ffmpeg_bin(),
                    &input_path,
                    &mut plan,
                    &row,
                    caps,
                ),
            )
            .await
    {
        tracing::info!(
            media_kind = %media_kind,
            media_id = %media_id,
            audio_end = short.audio_end,
            video_end = short.video_end,
            "audio ends before the video; re-encoding it with trailing silence"
        );
    }

    // A 4:2:0 encoder cannot take an odd width or height. Only a video
    // re-encode pays for the size probe (~40 ms next to an encoder start); a
    // copy never asks, and a failed probe reads as "even", which leaves the
    // ffmpeg argv exactly as it always was.
    let source_odd_size = plan.reencodes_video()
        && options
            .probe(
                "picture_size",
                crate::session::probe_odd_picture_size(sessions.ffmpeg_bin(), &input_path),
            )
            .await;

    Ok(ResolvedPlan {
        row,
        plan,
        source_codec,
        source_profile,
        source_odd_size,
        source_avg_kbps,
        client_max_kbps,
    })
}

/// `POST /api/transcode/grant` — plan + start. Direct-play files return a plan
/// with no session (the caller streams directly from media-core); transcode
/// files start a session and return its `index.m3u8` URL. A cap hit yields
/// `503 transcoder_busy`.
async fn grant(
    State(state): State<AppState>,
    claims: Option<Extension<InternalClaims>>,
    Json(req): Json<GrantRequest>,
) -> Response {
    let requested_at = std::time::Instant::now();
    // Bind the session to the VERIFIED principal (not the body's free-text
    // `sub`), so per-session ops can enforce owner-or-admin.
    let owner = claims.as_ref().map(|Extension(c)| c.sub.clone());
    // The device that principal names: a paired device's id, or `login:<id>`
    // for a browser's cookie session (one per sign-in; a cookie minted before
    // sign-ins had ids names none). Its grant never joins or supersedes the
    // session of another device of the same account.
    let device = claims
        .as_ref()
        .and_then(|Extension(c)| c.device_id.clone())
        .filter(|d| !d.is_empty());
    let GrantRequest {
        file,
        caps,
        media_kind,
        media_id,
        sub,
        start_secs,
        force_transcode,
        force_reencode,
        room,
    } = req;
    let room_requested = room.is_some();
    let input_path = file.path.clone();
    // Confinement runs BEFORE anything touches the path (the Dolby Vision
    // pre-probe below used to reach ffprobe first). start() re-checks.
    if !state.sessions.is_source_path_allowed(&input_path) {
        return source_path_forbidden();
    }
    // Only the pre-encode play log needs the request as sent; `None` (feature
    // off) costs nothing. A play through a room profile is never served from
    // the store, so it must not make the worker encode its title either.
    let play =
        (state.sessions.preencode().is_some() && !room_requested && !force_reencode).then(|| {
            crate::preencode::telemetry::PlayRequest::new(
                &file,
                &caps,
                force_transcode,
                &media_kind,
                media_id,
                start_secs,
            )
        });
    let ResolvedPlan {
        row,
        plan,
        source_codec,
        source_profile,
        source_odd_size,
        source_avg_kbps,
        client_max_kbps,
    } = match resolve_plan_with(
        &state.sessions,
        file,
        &caps,
        PlanOptions {
            force_transcode,
            force_reencode,
            probe_deadline: Some((requested_at + media_core::playback_budget::GRANT_PROBES).into()),
        },
        &media_kind,
        media_id,
        room,
    )
    .await
    {
        Ok(resolved) => resolved,
        Err(PlanReject::NoVideoStream) => {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({ "error": "no_video_stream" })),
            )
                .into_response();
        }
    };

    if let TranscodePlan::DirectPlay { reason } = &plan {
        // A direct-play file is streamed by media-core, not by a session
        // here, so its subtitles are the cached manifest's tracks, served
        // beside the media bytes (`…/stream/{kind}/{id}/subs/<key>.vtt`, see
        // `subtitles_tracks`). Listed here when already prepared.
        let subtitles: Vec<Value> = state
            .sessions
            .cached_subtitles(&input_path)
            .await
            .map(|m| crate::subs::offer::offers(&m))
            .unwrap_or_default()
            .iter()
            .map(|o| {
                o.descriptor(format!(
                    "/api/media/stream/{media_kind}/{media_id}/subs/{}.vtt",
                    o.key
                ))
            })
            .collect();
        return Json(json!({
            "directPlay": true,
            "transcode": false,
            "reason": reason,
            "subtitles": subtitles,
        }))
        .into_response();
    }

    // Sidecar subtitle: pick a TEXT track to pre-extract to subtitles.vtt (a
    // decoupled one-shot at session start; see plan_sidecar_subtitle). `None`
    // when the title has no text subtitle. Only meaningful on the transcode
    // path — a direct-play file streams the original, whose embedded subs the
    // native player renders itself.
    let sidecar = plan_sidecar_subtitle(&row);
    // Every text stream is offered, not only that one: `sidecar` stays the
    // single track older clients read from the grant's `subtitle` field.
    let probed_subtitles = row.subtitle_tracks();
    let subtitle_tracks = crate::subs::embedded::text_streams(&probed_subtitles);
    let source_path = row.path.clone();

    let opts = StartOpts {
        media_kind,
        media_id,
        sub,
        input_path,
        plan: plan.clone(),
        start_secs,
        source_codec,
        source_profile,
        source_odd_size,
        source_hdr: crate::plan::is_hdr(row.hdr_format.as_deref()),
        source_avg_kbps,
        client_max_kbps,
        duration_secs: row.duration_secs,
        owner,
        device,
        subtitle: sidecar.clone(),
        subtitle_tracks,
        // Source audio tracks (probe order) — the plan's `extra_audio` carries
        // only indices; the native master reads language/title from here to NAME
        // each alternate-audio rendition (Spec S4).
        audio_tracks: row.audio_tracks(),
    };

    // Leave time for the response on the wire. A request queued behind a
    // slow same-title start must not create an unused session later.
    let until =
        requested_at + media_core::playback_budget::TRANSCODE_GRANT - Duration::from_millis(500);
    match state
        .sessions
        .start_grant(opts, force_reencode, Some(until.into()))
        .await
    {
        Ok(session_id) => {
            let native_picture = if caps.native_hls && start_secs == 0 {
                crate::subs::prepare::image_streams_at_play(&probed_subtitles)
                    .into_iter()
                    .find(|track| track.forced)
            } else {
                None
            };
            if let Some(track) = native_picture {
                let installed = state
                    .sessions
                    .enable_native_picture(&session_id, &track)
                    .await;
                let outcome = state
                    .sessions
                    .request_image_subtitles(
                        &source_path,
                        &probed_subtitles,
                        state.subtitle_tools.ocr.as_ref(),
                        claims.as_ref().map(|Extension(c)| c),
                    )
                    .await;
                if installed
                    && !matches!(
                        outcome,
                        PictureReadOutcome::Started | PictureReadOutcome::AlreadyRunning
                    )
                {
                    state.sessions.clear_native_picture(&session_id).await;
                }
            } else {
                state
                    .sessions
                    .spawn_image_subtitles(
                        &source_path,
                        &probed_subtitles,
                        state.subtitle_tools.ocr.as_ref(),
                    )
                    .await;
            }
            // Served from the pre-encode store (no ffmpeg, no slot)? Counted
            // either way so the share of pre-encoded plays is measurable.
            let preencoded = state.sessions.is_preencoded(&session_id).await;
            state
                .sessions
                .play_metrics()
                .note_started(&session_id, requested_at, preencoded);
            if let (Some(play), Some(handle)) = (play, state.sessions.preencode()) {
                handle.play_log.append(&play.into_record(preencoded)).await;
            }
            // Advertise the sidecar so the player can attach a <track>. The file
            // is written best-effort by the detached extraction; the URL is the
            // same asset route the segments use.
            let subtitle = sidecar.as_ref().map(|s| {
                json!({
                    "url": format!("/api/transcode/session/{session_id}/{SIDECAR_SUBTITLE_NAME}"),
                    "language": s.language,
                    "forced": s.forced,
                })
            });
            // Every track that is ready NOW (all of them when the file was
            // prepared before). One still being extracted is not listed: the
            // client finds it later at `subtitlesUrl`.
            let subtitles = session_subtitle_list(&state, &session_id)
                .await
                .map_or_else(Vec::new, |(list, _)| list);
            // An alt_audio session with extra tracks plays from its audio
            // master (a reused session always shares this grant's plan).
            let master_url = state.sessions.web_master(&session_id).await.map(|_| {
                format!(
                    "/api/transcode/session/{session_id}/{}",
                    crate::trickplay::AUDIO_MASTER_NAME
                )
            });
            let mut answer = json!({
                "directPlay": false,
                "transcode": true,
                "startSecs": state.sessions.media_start_secs(&session_id).await,
                "sessionId": session_id,
                "plan": plan,
                "manifestUrl": format!("/api/transcode/session/{session_id}/index.m3u8"),
                "masterUrl": master_url,
                "heartbeatUrl": format!("/api/transcode/session/{session_id}/heartbeat"),
                "subtitle": subtitle,
                "subtitles": subtitles,
                "subtitlesUrl": format!("/api/transcode/session/{session_id}/subtitles"),
                "preencoded": preencoded,
            });
            if room_requested {
                answer["roomCorrected"] = json!(plan.plays_corrected());
            }
            Json(answer).into_response()
        }
        Err(StartError::Busy(Busy { cpu_cap })) => {
            state.sessions.play_metrics().note_busy(cpu_cap);
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({
                    "error": "transcoder_busy",
                    "cpuCap": cpu_cap,
                })),
            )
                .into_response()
        }
        // Source path outside the configured media root(s) — refuse without
        // echoing the attempted path back to the caller (§ audit 1-3).
        Err(StartError::Forbidden(_)) => source_path_forbidden(),
        Err(e @ StartError::DolbyVisionUnsupported) => (
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
        Err(e @ StartError::PlanningTimeout) => (
            StatusCode::GATEWAY_TIMEOUT,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

/// `GET …/session/{id}/index.m3u8` — the session's live playlist. Owner-bound
/// exactly like stop/seek/heartbeat: the manifest (and the segments it lists)
/// is the actual library-derived MEDIA, so it must not be readable by any
/// authenticated principal who merely knows/guesses a session id. The deployed
/// path is unaffected: the backend proxy mints the internal principal from the
/// stream token's sub on every forwarded request, so the player always arrives
/// as the session's owner. Fail-closed: an ownerless session under a verified
/// principal is admin-only (same posture as `session_authorized`).
/// Longest a native segment request waits for the on-demand encoder to produce
/// a not-yet-written segment before giving up with 404. Generous enough to cover
/// the faster-than-realtime encoder reaching a freshly-requested frontier
/// segment; bounded so a request for a segment that will never exist (e.g. a
/// far-forward seek past where the encoder will reach in time) can't hang.
/// Shared with the gateway, whose transcode timeout is derived from it.
const NATIVE_SEGMENT_WAIT: Duration = media_core::playback_budget::NATIVE_ASSET_WAIT;
const NATIVE_SEGMENT_POLL: Duration = Duration::from_millis(500);

/// True for native Apple HLS clients (AVPlayer / AVKit on iOS, tvOS, Safari),
/// which set a `AppleCoreMedia`/`CoreMedia` User-Agent. The backend proxy now
/// forwards User-Agent to the transcoder (see server/routes/transcode.ts), so
/// this distinguishes native players — which need a finite VOD playlist — from
/// hls.js in a browser, which keeps the proven growing EVENT playlist.
pub(crate) fn is_native_hls_client(headers: &HeaderMap) -> bool {
    headers
        .get(USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(|ua| ua.contains("AppleCoreMedia") || ua.contains("CoreMedia"))
        .unwrap_or(false)
}

/// Serve an HLS playlist document (master, media, or I-frame) with the same
/// no-cache / no-edge-buffer headers a live media playlist gets. Playlists are
/// small, live-until-ENDLIST documents; never cache them, never let the tunnel
/// edge hold them.
fn m3u8_response(body: String) -> Response {
    (
        StatusCode::OK,
        [
            (
                axum::http::header::CONTENT_TYPE,
                "application/vnd.apple.mpegurl",
            ),
            (axum::http::header::CACHE_CONTROL, "no-store"),
            (
                axum::http::HeaderName::from_static("x-accel-buffering"),
                "no",
            ),
        ],
        body,
    )
        .into_response()
}

async fn session_manifest(
    State(state): State<AppState>,
    claims: Option<Extension<InternalClaims>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let claims = claims.map(|Extension(c)| c);
    let Some(owner) = state.sessions.session_owner(&id).await else {
        return session_not_found();
    };
    if !session_authorized(&claims, owner.as_deref()) {
        return forbidden();
    }

    // Trick-play (TRANSCODER_TRICKPLAY, default ON since S5): a native re-encode session
    // gets a MASTER playlist here instead of the media playlist, advertising an
    // I-frame rendition (iframe.m3u8) for AVPlayer's scrubbing thumbnails plus
    // the synthesized VOD media playlist (media.m3u8) as its video variant —
    // both served by `session_segment`. Web (no AppleCoreMedia UA) and copy-remux
    // never reach this and keep the proven media playlist below byte-for-byte.
    if crate::trickplay::enabled()
        && is_native_hls_client(&headers)
        && let Some(master) = state.sessions.trickplay_master(&id).await
    {
        return m3u8_response(master);
    }

    // Sidecar-subtitle sessions: native players only render subtitles they
    // discover INSIDE the manifest (the grant's sidecar URL feeds the web
    // <track>, which AVPlayer ignores), so serve a MASTER advertising the
    // extracted WebVTT as a SUBTITLES rendition over the same VOD media
    // playlist (media.m3u8 → vod_manifest, subs.m3u8 → the whole sidecar).
    // None (no subtitle / no finite media playlist) falls through unchanged.
    if is_native_hls_client(&headers)
        && let Some(master) = state.sessions.native_master(&id).await
    {
        return m3u8_response(master);
    }

    // Native players (AVKit) read the playlist directly and render an
    // ENDLIST-less EVENT playlist as a LIVE stream (no scrubber). For RE-ENCODE
    // sessions, serve them a complete VOD playlist synthesized from the known
    // duration instead (segments are keyframe-forced and uniform, so the
    // synthesized list matches what ffmpeg writes). COPY-remux sessions return
    // None from `vod_manifest` (ragged, unpredictable segments — a synthesized
    // uniform manifest would mismatch the real files and fail AVPlayer with
    // CoreMediaErrorDomain -4) and fall through to the on-disk playlist below,
    // exactly like web (hls.js).
    if is_native_hls_client(&headers)
        && let Some(body) = state.sessions.vod_manifest(&id).await
    {
        return m3u8_response(body);
    }

    // A pre-encoded session: its finished playlist, from the resume point for
    // this (web) client. `None` for every other session.
    if let Some(body) = state.sessions.preencoded_manifest(&id, false).await {
        return m3u8_response(body);
    }

    // The on-disk playlist, with #EXT-X-ENDLIST only once the title has
    // really finished (a dying ffmpeg writes one too; see media_playlist).
    let Some(playlist) = state.sessions.media_playlist(&id).await else {
        return session_not_found(); // reaped between the owner check and here
    };
    match playlist {
        // The manifest is a small, live document (EVENT playlist grows until
        // ENDLIST): never cache it, and never let the tunnel edge hold it.
        Ok(bytes) => (
            StatusCode::OK,
            [
                (
                    axum::http::header::CONTENT_TYPE,
                    "application/vnd.apple.mpegurl",
                ),
                (axum::http::header::CACHE_CONTROL, "no-store"),
                (
                    axum::http::HeaderName::from_static("x-accel-buffering"),
                    "no",
                ),
            ],
            bytes,
        )
            .into_response(),
        // The session exists but ffmpeg hasn't written the first playlist yet.
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "manifest not ready" })),
        )
            .into_response(),
    }
}

/// Serve one HLS asset (a `.ts` segment) from a session's dir. The HLS
/// playlist references segments by bare filename, so the player fetches them
/// relative to the manifest URL (`…/session/{id}/seg_00000.ts`). Gated by the
/// internal-principal layer AND owner-bound like the manifest above — segments
/// are the library-derived bytes themselves, the most valuable thing on this
/// surface, so they get the same owner-or-admin posture as stop/seek/heartbeat.
///
/// The `index.m3u8` route is registered separately and is matched first by
/// axum (static segment wins over the `{segment}` capture), so this handler
/// only ever sees segment names.
async fn session_segment(
    State(state): State<AppState>,
    claims: Option<Extension<InternalClaims>>,
    headers: HeaderMap,
    Path((id, segment)): Path<(String, String)>,
) -> Response {
    let claims = claims.map(|Extension(c)| c);
    let Some(owner) = state.sessions.session_owner(&id).await else {
        return session_not_found();
    };
    if !session_authorized(&claims, owner.as_deref()) {
        return forbidden();
    }

    // Trick-play sub-playlists (TRANSCODER_TRICKPLAY): the MASTER served at
    // index.m3u8 references these two siblings. Neither is a file on disk — both
    // are synthesized in-memory here (the video variant is the same VOD media
    // playlist the native index.m3u8 serves; the I-frame playlist indexes the
    // thumbnail segments the detached sampler writes). Gated on the flag so with
    // it off these names fall through to the normal on-disk asset read (404).
    // media.m3u8 is referenced by BOTH masters (trick-play and the subtitle
    // one in `session_manifest`), so it resolves regardless of the trick-play
    // flag; the I-frame rendition stays flag-gated with the master that
    // advertises it.
    if segment == crate::trickplay::MEDIA_PLAYLIST_NAME {
        if let Some(body) = state.sessions.vod_manifest(&id).await {
            return m3u8_response(body);
        }
        if state.sessions.native_picture_rendition(&id).await.is_some()
            && let Some(Ok(bytes)) = state.sessions.media_playlist(&id).await
            && let Ok(body) = String::from_utf8(bytes)
        {
            return m3u8_response(body.replacen(
                "#EXTM3U\n",
                "#EXTM3U\n#EXT-X-START:TIME-OFFSET=0,PRECISE=YES\n",
                1,
            ));
        }
        return session_not_found();
    }
    if segment == crate::subs_manifest::NATIVE_PICTURE_PLAYLIST {
        return match state.sessions.native_picture_playlist(&id).await {
            Some(body) => m3u8_response(body),
            None => subtitle_not_found(),
        };
    }
    if let Some(index) = crate::subs_manifest::native_picture_segment(&segment) {
        return match state.sessions.native_picture_segment(&id, index).await {
            Some(body) => vtt_response(body, "private, max-age=31536000, immutable"),
            None => subtitle_not_found(),
        };
    }
    // The subtitle media playlist referenced by the masters' subs group.
    if segment == crate::subs_manifest::SUBS_PLAYLIST_NAME {
        return match state.sessions.subs_playlist(&id).await {
            Some(body) => m3u8_response(body),
            None => session_not_found(),
        };
    }
    // One prepared track's media playlist, referenced by the masters' subs
    // group. Resolves only for a track this session has ready.
    if let Some(key) = crate::subs_manifest::track_playlist_key(&segment) {
        return match state.sessions.subtitle_track_playlist(&id, key).await {
            Some(body) => m3u8_response(body),
            None => session_not_found(),
        };
    }
    if crate::trickplay::enabled() && segment == crate::trickplay::IFRAME_PLAYLIST_NAME {
        return match state.sessions.trickplay_iframe(&id).await {
            Some(body) => m3u8_response(body),
            None => session_not_found(),
        };
    }
    // The alternate-audio master an `alt_audio` (hls.js) grant points at; any
    // other session falls through to the plain asset 404, as before.
    if segment == crate::trickplay::AUDIO_MASTER_NAME
        && let Some(body) = state.sessions.web_master(&id).await
    {
        return m3u8_response(body);
    }
    // Browser scrub previews: a trick-play thumbnail as JPEG, converted from
    // its `.ts` on first request and then served like any other asset below.
    if segment.starts_with("thumb_")
        && segment.ends_with(".jpg")
        && !state.sessions.thumb_jpeg(&id, &segment).await
    {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "thumbnail not available" })),
        )
            .into_response();
    }

    // `asset_path` rejects unknown sessions and any traversal-unsafe name.
    let Some(path) = state.sessions.asset_path(&id, &segment).await else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "no such session or segment" })),
        )
            .into_response();
    };
    // A client pulling assets is alive even when it cannot heartbeat: an iOS
    // offline download (AVAssetDownloadTask) keeps fetching segments while the
    // app is suspended, and without this the 30s idle reap killed it mid-title.
    state.sessions.heartbeat(&id).await;

    // Native players walk a COMPLETE VOD playlist (see `session_manifest`) whose
    // tail segments may not be encoded yet — the on-demand encoder is producing
    // them. Briefly wait for the requested segment to appear instead of 404ing a
    // segment the manifest legitimately lists, then fall through to the normal
    // read (which 404s if it never arrives within the bound). Web (hls.js) only
    // ever requests already-listed segments, so it never enters this wait.
    // The sidecar VTT gets the same brief wait as frontier segments: AVPlayer
    // fetches it as soon as the master advertises the subs rendition, which can
    // race the detached one-shot extraction on session start. Alternate-audio
    // rendition assets (audio_{n}.m3u8 + its segments) race their own detached
    // pass the same way, so they get the same brief wait — for hls.js too,
    // whose alt_audio master can name a rendition its pass hasn't written yet.
    // `init.mp4` waits too: the synthesized fMP4 manifest names it before
    // ffmpeg writes it (with the first segment), and AVPlayer fetches it once;
    // a 404 there leaves every segment undecodable.
    // A native request for a segment the running encoder will never write (a
    // scrub back past the resume point, or a jump far ahead) re-encodes from
    // there first; the wait below then picks it up.
    if is_native_hls_client(&headers)
        && let Some(index) = segment_index(&segment)
        && !tokio::fs::try_exists(&path).await.unwrap_or(false)
    {
        state.sessions.backfill(&id, index).await;
    }
    if ((is_native_hls_client(&headers)
        && (segment_index(&segment).is_some()
            || segment == SIDECAR_SUBTITLE_NAME
            || segment == "init.mp4"))
        || crate::session::is_audio_rendition_asset(&segment))
        && !tokio::fs::try_exists(&path).await.unwrap_or(false)
    {
        let mut waited = Duration::ZERO;
        while waited < NATIVE_SEGMENT_WAIT {
            tokio::time::sleep(NATIVE_SEGMENT_POLL).await;
            waited += NATIVE_SEGMENT_POLL;
            // Stop waiting if the session was reaped out from under us.
            if state.sessions.session_owner(&id).await.is_none() {
                return session_not_found();
            }
            if state.sessions.segment_exists(&id, &segment).await {
                break;
            }
        }
    }
    // Alternate-audio rendition PLAYLISTS (`audio_{n}.m3u8`) are, like every
    // other HLS playlist, live-until-ENDLIST documents that ffmpeg grows in
    // place (`append_list`): a mid-pass fetch sees a truncated TYPE:VOD list
    // with no ENDLIST yet. They must NOT ride the segment path below, which
    // would stamp them `video/mp2t` + `immutable, max-age=1y` — a cached
    // partial list freezes the alternate track minutes into the title. Serve
    // the on-disk file through `m3u8_response()` (application/vnd.apple.mpegurl
    // + no-store), the same headers the media/subs/iframe playlists get. The
    // rendition SEGMENTS (`audio_{n}_%05d.ts`) are written-once and stay on the
    // immutable segment path below.
    if segment.ends_with(".m3u8") && crate::session::is_audio_rendition_asset(&segment) {
        return match tokio::fs::read_to_string(&path).await {
            // (A no-op unless this is a resumed pre-encoded web play.)
            Ok(body) => m3u8_response(
                state
                    .sessions
                    .preencoded_rendition_view(&id, is_native_hls_client(&headers), body)
                    .await,
            ),
            Err(_) => (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": "segment not available" })),
            )
                .into_response(),
        };
    }
    // fMP4 sessions (HEVC copy) serve `init.mp4` + `seg_*.m4s`; everything
    // else is MPEG-TS. hls.js fetches as arraybuffer regardless, but native
    // HLS (Safari) and intermediaries deserve a truthful content type.
    let content_type = if segment.ends_with(".m4s") {
        "video/iso.segment"
    } else if segment.ends_with(".mp4") {
        "video/mp4"
    } else if segment.ends_with(".vtt") {
        // The pre-extracted sidecar subtitle, loaded by the player as a <track>.
        "text/vtt"
    } else if segment.ends_with(".jpg") {
        "image/jpeg"
    } else {
        "video/mp2t"
    };
    // Legacy sidecar WebVTT for native HLS on MPEG-TS sessions needs the 1.4 s
    // MPEG-TS initial PTS timestamp map so AVPlayer does not show cues early.
    if segment == SIDECAR_SUBTITLE_NAME
        && is_native_hls_client(&headers)
        && state.sessions.is_mpegts(&id).await
        && let Ok(body) = tokio::fs::read(&path).await
        && !body.is_empty()
    {
        state.sessions.note_segment_served(&id, &segment).await;
        return vtt_response_vary_ua(
            crate::subs_manifest::with_mpegts_timestamp_map(body),
            "public, max-age=31536000, immutable",
        );
    }
    // A copied Dolby Vision title gets its record in the init segment here;
    // ffmpeg leaves it out (see crate::dovi).
    if segment == "init.mp4"
        && let Some(dv) = state.sessions.copied_dolby_vision(&id).await
        && let Ok(init) = tokio::fs::read(&path).await
        && let Some(tagged) = crate::dovi::tag_init(&init, dv)
    {
        return (
            [
                (axum::http::header::CONTENT_TYPE, content_type),
                (
                    axum::http::header::CACHE_CONTROL,
                    "public, max-age=31536000, immutable",
                ),
            ],
            tagged,
        )
            .into_response();
    }
    // STREAM the segment instead of buffering it whole: ffmpeg has finished
    // writing a segment before the playlist lists it, so the read is racing
    // nothing — but a 10-20 MB fMP4 copy segment buffered in memory is also
    // accumulated AGAIN by cloudflared (tunnel responses are edge-buffered by
    // default) before the player sees byte one. A chunked body + the
    // `X-Accel-Buffering: no` hint (honored on the tunnel path — proven by
    // the live IPTV .ts proxy) keeps bytes flowing client-ward immediately.
    // Segments are IMMUTABLE once written: names are monotonic across
    // supervisor respawns (never reused for different bytes), so the browser
    // may cache them forever — a seek-back/replay stops re-crossing the
    // tunnel entirely.
    let opened = match tokio::fs::File::open(&path).await {
        // An empty segment is one the disk had no room for. Served as a 200 it
        // would sit in the browser's cache for good under this name.
        Ok(file) if file.metadata().await.is_ok_and(|m| m.len() == 0) => {
            Err(std::io::ErrorKind::NotFound.into())
        }
        opened => opened,
    };
    match opened {
        Ok(file) => {
            // From here the client holds these bytes (and may cache them for
            // good): a damage repair must not put other media under the name.
            state.sessions.note_segment_served(&id, &segment).await;
            if segment_index(&segment).is_some() {
                state.sessions.play_metrics().note_segment(&id);
            }
            let stream = tokio_util::io::ReaderStream::new(file);
            (
                StatusCode::OK,
                [
                    (axum::http::header::CONTENT_TYPE, content_type),
                    (
                        axum::http::header::CACHE_CONTROL,
                        "public, max-age=31536000, immutable",
                    ),
                    (
                        axum::http::HeaderName::from_static("x-accel-buffering"),
                        "no",
                    ),
                ],
                axum::body::Body::from_stream(stream),
            )
                .into_response()
        }
        // The session exists but ffmpeg has not written (or has rotated out)
        // this segment yet. delete_segments means old segments vanish; the
        // player should only ask for segments the live playlist still lists.
        Err(_) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "segment not available" })),
        )
            .into_response(),
    }
}

/// The session's ready subtitle tracks as grant entries, and whether more are
/// still being extracted. `None` for an unknown session.
async fn session_subtitle_list(state: &AppState, id: &str) -> Option<(Vec<Value>, bool)> {
    let (offers, pending) = state.sessions.subtitles(id).await?;
    let list = offers
        .iter()
        .map(|o| o.descriptor(format!("/api/transcode/session/{id}/subs/{}.vtt", o.key)))
        .collect();
    Some((list, pending))
}

/// `GET …/session/{id}/subtitles` — the tracks the session can serve NOW, in
/// the grant's `subtitles` shape. A track extracted after the grant was issued
/// appears here; `pending` says whether to look again. Owner-bound like the
/// manifest: the list names the title's languages and track titles.
async fn session_subtitles(
    State(state): State<AppState>,
    claims: Option<Extension<InternalClaims>>,
    Path(id): Path<String>,
) -> Response {
    let claims = claims.map(|Extension(c)| c);
    let Some(owner) = state.sessions.session_owner(&id).await else {
        return session_not_found();
    };
    if !session_authorized(&claims, owner.as_deref()) {
        return forbidden();
    }
    let Some((subtitles, pending)) = session_subtitle_list(&state, &id).await else {
        return session_not_found();
    };
    (
        StatusCode::OK,
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        Json(json!({ "subtitles": subtitles, "pending": pending })),
    )
        .into_response()
}

fn vtt_response(body: Vec<u8>, cache_control: &'static str) -> Response {
    (
        StatusCode::OK,
        [
            (axum::http::header::CONTENT_TYPE, "text/vtt"),
            (axum::http::header::CACHE_CONTROL, cache_control),
        ],
        body,
    )
        .into_response()
}

fn vtt_response_vary_ua(body: Vec<u8>, cache_control: &'static str) -> Response {
    (
        StatusCode::OK,
        [
            (axum::http::header::CONTENT_TYPE, "text/vtt"),
            (axum::http::header::CACHE_CONTROL, cache_control),
            (axum::http::header::VARY, "User-Agent"),
        ],
        body,
    )
        .into_response()
}

fn subtitle_not_found() -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({ "error": "no such subtitle track" })),
    )
        .into_response()
}

/// `GET …/session/{id}/subs/{key}.vtt` — one prepared track. Same auth and
/// ownership as the sidecar `subtitles.vtt` (dialogue is the title's content).
/// The key is validated (`[a-z0-9-]+`) and must name a track this session has
/// published; nothing else under the session dir is reachable from here.
async fn session_subtitle_track(
    State(state): State<AppState>,
    claims: Option<Extension<InternalClaims>>,
    headers: HeaderMap,
    Path((id, file)): Path<(String, String)>,
) -> Response {
    let claims = claims.map(|Extension(c)| c);
    let Some(owner) = state.sessions.session_owner(&id).await else {
        return session_not_found();
    };
    if !session_authorized(&claims, owner.as_deref()) {
        return forbidden();
    }
    let Some(key) = file.strip_suffix(".vtt") else {
        return subtitle_not_found();
    };
    let Some(path) = state.sessions.subtitle_track_path(&id, key).await else {
        return subtitle_not_found();
    };
    // A client reading subtitles is alive (see `session_segment`).
    state.sessions.heartbeat(&id).await;
    match tokio::fs::read(&path).await {
        // Published complete by one rename and never rewritten, and the URL is
        // per session: as cacheable as a segment. Native clients on MPEG-TS
        // sessions receive the 1.4 s MPEG-TS initial-PTS timestamp map so
        // AVPlayer aligns cues with ffmpeg's TS clock.
        Ok(body) => {
            let native_mpegts =
                is_native_hls_client(&headers) && state.sessions.is_mpegts(&id).await;
            if native_mpegts {
                vtt_response_vary_ua(
                    crate::subs_manifest::with_mpegts_timestamp_map(body),
                    "public, max-age=31536000, immutable",
                )
            } else {
                vtt_response_vary_ua(body, "public, max-age=31536000, immutable")
            }
        }
        Err(_) => subtitle_not_found(),
    }
}

/// Nightly preparation of one file's subtitles (see `crate::subs::prepare`),
/// called by media-core. Answers when the file is done; one request at a
/// time, 503 `subprep_busy` for a second. The summary carries no cue text.
async fn subtitles_prepare(
    State(state): State<AppState>,
    Json(req): Json<PrepareRequest>,
) -> Response {
    if req.path.trim().is_empty() {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({ "error": "empty_path" })),
        )
            .into_response();
    }
    if !state.sessions.is_source_path_allowed(&req.path) {
        return source_path_forbidden();
    }
    let Some(slot) = state.sessions.try_subprep_slot() else {
        return subprep_unavailable("subprep_busy");
    };
    // The stages keep to the budget where they can; this ends what cannot.
    let limit = req.budget_secs.map_or(Duration::MAX, |b| {
        Duration::from_secs(b).saturating_add(SUBPREP_GRACE)
    });
    let work = SubprepWork(state.sessions.subtitle_work_dir());
    // On its own task, so a panic over one strange file is an answer about that
    // file. Aborted when this handler is dropped: a caller that has gone must
    // not leave the work, and the slot, running.
    let mut task = tokio::task::JoinSet::new();
    task.spawn(async move {
        let _slot = slot;
        let cache_root = state.sessions.subtitle_cache_root();
        let env = PrepareEnv {
            ffmpeg_bin: state.sessions.ffmpeg_bin(),
            tools: &state.subtitle_tools,
            cache_root: &cache_root,
            work_dir: &work.0,
        };
        crate::subs::prepare::prepare(env, &req).await
    });
    let result = match tokio::time::timeout(limit, task.join_next()).await {
        Err(_) | Ok(None) => return subprep_unavailable("subprep_deadline"),
        Ok(Some(Ok(result))) => result,
        Ok(Some(Err(e))) => {
            tracing::error!(error = %e, "subtitle preparation died");
            return subprep_failed(StatusCode::INTERNAL_SERVER_ERROR, "subprep_failed");
        }
    };
    match result {
        Ok(summary) => Json(summary).into_response(),
        Err(PrepareError::SourceMissing) => subprep_failed(StatusCode::NOT_FOUND, "source_missing"),
        Err(PrepareError::SourceChanged) => subprep_failed(StatusCode::CONFLICT, "source_changed"),
        Err(e) => {
            tracing::warn!(error = %e, "subtitle preparation failed");
            subprep_failed(StatusCode::INTERNAL_SERVER_ERROR, "subprep_failed")
        }
    }
}

/// How far past its budget a preparation may run before it is cut off.
const SUBPREP_GRACE: Duration = Duration::from_secs(120);

/// A preparation's scratch directory, removed however the preparation ends.
struct SubprepWork(std::path::PathBuf);

impl Drop for SubprepWork {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn subprep_failed(status: StatusCode, error: &str) -> Response {
    (status, Json(json!({ "error": error }))).into_response()
}

fn subprep_unavailable(error: &str) -> Response {
    subprep_failed(StatusCode::SERVICE_UNAVAILABLE, error)
}

/// `POST /api/transcode/subtitles/tracks` body: which prepared tracks does a
/// source file have? Asked by media-core for a title that direct-plays (no
/// session here to ask).
#[derive(Debug, Deserialize)]
pub struct SubtitleTracksRequest {
    pub path: String,
    /// The file's probed subtitle streams. With `extract`, a file that has
    /// never been prepared gets its quick extraction started from these.
    #[serde(default)]
    pub subtitle_tracks: Vec<media_core::models::SubtitleTrack>,
    #[serde(default)]
    pub extract: bool,
    /// Explicit member request to read eligible picture subtitles on demand.
    #[serde(default)]
    pub request_ocr: bool,
}

async fn request_picture_ocr(
    state: &AppState,
    caller: Option<&InternalClaims>,
    req: &SubtitleTracksRequest,
) -> Response {
    let ocr = state.subtitle_tools.ocr.as_ref();
    match state
        .sessions
        .request_image_subtitles(&req.path, &req.subtitle_tracks, ocr, caller)
        .await
    {
        PictureReadOutcome::Started | PictureReadOutcome::AlreadyRunning => (
            StatusCode::ACCEPTED,
            Json(json!({ "pending": true, "picture_read": "pending" })),
        )
            .into_response(),
        PictureReadOutcome::Ready => (
            StatusCode::OK,
            Json(json!({ "pending": false, "picture_read": "ready" })),
        )
            .into_response(),
        PictureReadOutcome::Disabled => (
            StatusCode::CONFLICT,
            Json(json!({ "error": "picture_read_disabled" })),
        )
            .into_response(),
        PictureReadOutcome::PlaybackInactive => (
            StatusCode::CONFLICT,
            Json(json!({ "error": "playback_inactive" })),
        )
            .into_response(),
        PictureReadOutcome::Busy => (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({ "error": "picture_read_busy" })),
        )
            .into_response(),
        PictureReadOutcome::Unavailable => (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({ "error": "picture_read_unavailable" })),
        )
            .into_response(),
        PictureReadOutcome::WorkerUnavailable => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "picture_read_worker_unavailable" })),
        )
            .into_response(),
    }
}

/// The cached tracks of a source file, without URLs (the caller knows where it
/// serves them) or cue text. Never waits for ffmpeg: on a miss with `extract`
/// the detached quick pass is started and `pending` is true. With
/// `request_ocr`, starts an explicit on-demand picture-subtitle read for an
/// active watcher without mutating direct-viewer presence.
async fn subtitles_tracks(
    State(state): State<AppState>,
    claims: Option<Extension<InternalClaims>>,
    Json(req): Json<SubtitleTracksRequest>,
) -> Response {
    if req.path.trim().is_empty() {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({ "error": "empty_path" })),
        )
            .into_response();
    }
    if !state.sessions.is_source_path_allowed(&req.path) {
        return source_path_forbidden();
    }
    if req.request_ocr {
        let caller = claims.as_ref().map(|Extension(c)| c);
        return request_picture_ocr(&state, caller, &req).await;
    }
    let manifest = state.sessions.cached_subtitles(&req.path).await;
    let streams = crate::subs::embedded::text_streams(&req.subtitle_tracks);
    let covered = manifest.as_ref().is_some_and(|m| {
        m.complete
            || streams
                .iter()
                .all(|s| m.tracks.iter().any(|t| t.key == s.key()))
    });
    let pending = if covered {
        false
    } else if req.extract {
        state.sessions.spawn_quick_subtitles(&req.path, streams)
    } else {
        state.sessions.quick_subtitles_running(&req.path)
    };
    let reading = if req.extract {
        let caller_sub = claims.as_ref().map(|Extension(c)| c.sub.as_str());
        state.sessions.direct_viewer_asked_by(&req.path, caller_sub);
        let ocr = state.subtitle_tools.ocr.as_ref();
        let sessions = &state.sessions;
        sessions
            .spawn_image_subtitles(&req.path, &req.subtitle_tracks, ocr)
            .await
    } else {
        state.sessions.image_subtitles_running(&req.path)
    };
    let pending = pending || reading;
    // Read again: a track may have been cached since, by a reading that is
    // over now and so no longer counts as pending.
    let manifest = match pending {
        true => manifest,
        false => state.sessions.cached_subtitles(&req.path).await,
    };
    let manifest = manifest.unwrap_or_default();
    Json(json!({
        "tracks": crate::subs::offer::offers(&manifest),
        "complete": manifest.complete,
        "pending": pending,
    }))
    .into_response()
}

/// `POST /api/transcode/subtitles/track` body.
#[derive(Debug, Deserialize)]
pub struct SubtitleTrackRequest {
    pub path: String,
    pub key: String,
}

/// One cached track's WebVTT, for media-core to serve beside a direct-play
/// title. Only a track the manifest offers is returned.
async fn subtitles_track(
    State(state): State<AppState>,
    Json(req): Json<SubtitleTrackRequest>,
) -> Response {
    if !state.sessions.is_source_path_allowed(&req.path) {
        return source_path_forbidden();
    }
    if !crate::subs::offer::is_valid_key(&req.key) {
        return subtitle_not_found();
    }
    let track = state
        .sessions
        .cached_subtitles(&req.path)
        .await
        .and_then(|m| m.offered().find(|t| t.key == req.key).cloned());
    match track {
        // The cues can change when the file is prepared again.
        Some(track) => vtt_response(track.vtt.into_bytes(), "private, max-age=300"),
        None => subtitle_not_found(),
    }
}

async fn session_heartbeat(
    State(state): State<AppState>,
    claims: Option<Extension<InternalClaims>>,
    Path(id): Path<String>,
) -> Response {
    let claims = claims.map(|Extension(c)| c);
    // 404 for an unknown/reaped session so the client can detect the session
    // died (idle-reaped, crashed past the restart cap) instead of receiving an
    // eternal 200 for a ghost. The SPA treats heartbeat as fire-and-forget, so
    // this is non-breaking for it today.
    let Some(owner) = state.sessions.session_owner(&id).await else {
        return session_not_found();
    };
    if !session_authorized(&claims, owner.as_deref()) {
        return forbidden();
    }
    if state.sessions.heartbeat(&id).await {
        Json(json!({ "ok": true })).into_response()
    } else {
        session_not_found() // reaped between the owner check and the beat
    }
}

#[derive(Debug, Deserialize)]
pub struct SeekQuery {
    pub to: u64,
}

async fn session_seek(
    State(state): State<AppState>,
    claims: Option<Extension<InternalClaims>>,
    Path(id): Path<String>,
    Query(q): Query<SeekQuery>,
) -> Response {
    let claims = claims.map(|Extension(c)| c);
    let Some(owner) = state.sessions.session_owner(&id).await else {
        return session_not_found();
    };
    if !session_authorized(&claims, owner.as_deref()) {
        return forbidden();
    }
    if state.sessions.seek(&id, q.to).await {
        Json(json!({ "ok": true, "to": q.to })).into_response()
    } else if state.sessions.session_owner(&id).await.is_some() {
        // Still registered but the respawn failed — the supervisor retries
        // under its restart cap; surface a retryable error, not a 404.
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "seek_respawn_failed" })),
        )
            .into_response()
    } else {
        session_not_found() // torn down while we seeked
    }
}

async fn session_stop(
    State(state): State<AppState>,
    claims: Option<Extension<InternalClaims>>,
    Path(id): Path<String>,
) -> Response {
    let claims = claims.map(|Extension(c)| c);
    // Unknown id stays 200 ok (stop is idempotent); a live session requires
    // owner-or-admin.
    if let Some(owner) = state.sessions.session_owner(&id).await {
        if !session_authorized(&claims, owner.as_deref()) {
            return forbidden();
        }
        // The owner's stop is one device closing its player: it gives up that
        // device's hold, and the session ends when no device holds it any
        // more. An admin stopping someone else's session ends it outright.
        let own = claims
            .as_ref()
            .is_none_or(|c| owner.as_deref() == Some(c.sub.as_str()));
        if own {
            state.sessions.release(&id).await;
        } else {
            state.sessions.stop(&id).await;
        }
    }
    Json(json!({ "ok": true })).into_response()
}

/// The owner-facing projection of a [`crate::session::SessionInfo`]: just
/// enough for a client to render "what am I playing and where" — id, kind,
/// media id, and position. Everything else is REDACTED for non-admins:
/// `manifest_path` is a server-container filesystem path (internal layout /
/// scratch-mount disclosure), and `sub`/`owner`/`restarts` are operator
/// telemetry, not player state. Admins keep the full struct.
#[derive(serde::Serialize)]
struct OwnerSessionView {
    session_id: String,
    media_kind: String,
    media_id: i64,
    /// The session's current play offset in seconds (the `-ss` of the live
    /// ffmpeg child — grant/seek/crash-resume position).
    position_secs: u64,
}

/// Session inventory (§4.5 phase 7). Admins (and the unverified Off/log
/// postures) see everything; any other verified principal sees only their own
/// sessions — and only a SANITIZED view of those: the full `SessionInfo`
/// carries server filesystem paths that must not leave the admin surface.
async fn list_sessions(
    State(state): State<AppState>,
    claims: Option<Extension<InternalClaims>>,
) -> Json<Value> {
    let claims = claims.map(|Extension(c)| c);
    let sessions = state.sessions.list().await;
    let (total, cpu) = state.sessions.limiter().active();
    let sessions_json = match &claims {
        Some(c) if c.role != "admin" => {
            let own: Vec<OwnerSessionView> = sessions
                .into_iter()
                .filter(|s| s.owner.as_deref() == Some(c.sub.as_str()))
                .map(|s| OwnerSessionView {
                    session_id: s.session_id,
                    media_kind: s.media_kind,
                    media_id: s.media_id,
                    position_secs: s.start_secs,
                })
                .collect();
            json!(own)
        }
        // Admins — and the Off/log postures with no verified identity, which
        // are operator-internal deployments by definition — keep full detail.
        _ => json!(sessions),
    };
    Json(json!({
        "sessions": sessions_json,
        "active": total,
        "active_cpu": cpu,
    }))
}

#[cfg(test)]
mod tests;
