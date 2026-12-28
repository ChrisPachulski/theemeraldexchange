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
mod tests {
    use super::*;
    use crate::args::HwEncoder;
    use crate::concurrency::{Caps, Limiter};
    use axum::body::Body;
    use axum::http::Request as HttpRequest;
    use media_core::models::MediaFileRow;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use tower::ServiceExt;

    #[test]
    fn parses_ffprobe_audio_start_times() {
        // Captured from Howl's Moving Castle (2004) on the NAS.
        let out = br#"{"programs":[],"streams":[{"index":1,"codec_name":"eac3","start_time":"0.000000"},{"index":2,"codec_name":"dts","start_time":"5.400000"},{"index":3,"codec_name":"ac3","start_time":"5.400000"}]}"#;
        let starts = parse_stream_start_secs(out);
        assert_eq!(starts.len(), 3);
        assert_eq!(starts[&1], 0.0);
        assert_eq!(starts[&3], 5.4);
    }

    #[test]
    fn parses_ffprobe_stream_ends() {
        // Matroska (rig fixture a-audio-shorter-mkv): per-stream DURATION tags.
        let mkv = br#"{"programs":[],"streams":[{"index":0,"codec_type":"video","tags":{"DURATION":"00:00:08.000000000"}},{"index":1,"codec_type":"audio","tags":{"DURATION":"00:00:03.021000000"}},{"index":2,"codec_type":"subtitle","tags":{"DURATION":"00:00:07.000000000"}}]}"#;
        let ends = parse_stream_ends(mkv);
        assert_eq!(ends.video, Some(8.0));
        assert_eq!(ends.audio.len(), 1);
        assert!((ends.audio[&1] - 3.021).abs() < 1e-9);
        // MP4: a numeric duration; a stream with none is left out.
        let mp4 = br#"{"streams":[{"index":0,"codec_type":"video","duration":"5400.500000"},{"index":1,"codec_type":"audio","duration":"1:30:00.25"},{"index":2,"codec_type":"audio","duration":"N/A"}]}"#;
        let ends = parse_stream_ends(mp4);
        assert_eq!(ends.video, Some(5400.5));
        assert_eq!(ends.audio.len(), 1);
        assert_eq!(ends.audio[&1], 5400.25);
        assert_eq!(parse_stream_ends(b"not json"), StreamEnds::default());
    }

    #[test]
    fn only_packets_past_the_claimed_end_prove_a_stale_header() {
        // The seek lands before the interval: 2.987 is the track's real last
        // packet (rig fixture a-audio-shorter-mkv, claimed end 3.021).
        assert!(!any_packet_after(b"2.987000\n", 3.521));
        assert!(!any_packet_after(b"", 3.521));
        assert!(!any_packet_after(b"N/A\n", 3.521));
        assert!(any_packet_after(b"2.987000\n3.541000,\n3.563000\n", 3.521));
    }

    #[test]
    fn unparseable_probe_output_is_empty() {
        assert!(parse_stream_start_secs(b"not json").is_empty());
        assert!(
            parse_stream_start_secs(br#"{"streams":[{"index":1,"start_time":"N/A"}]}"#).is_empty()
        );
    }

    fn write_stub(dir: &std::path::Path) -> std::path::PathBuf {
        write_stub_with_sidecar_delay(dir, 0)
    }

    /// True once the MAIN stub has written its playlist and its segment's
    /// bytes. Existence alone is not enough: the file exists (empty) between
    /// the shell's open and its write, and the thumbnail pass — the same stub
    /// — writes a `seg_00000.ts` of its own before the main playlist is there.
    fn stub_wrote(seg: &std::path::Path) -> bool {
        let non_empty = |p: &std::path::Path| std::fs::metadata(p).is_ok_and(|m| m.len() > 0);
        non_empty(seg) && non_empty(&seg.with_file_name("index.m3u8"))
    }

    /// The route stub, with the sidecar subtitle extraction taking
    /// `sidecar_delay_secs` before it writes `subtitles.vtt` (a large remux
    /// demuxes end to end: 42 s for a 7.4 GB UHD WEB-DL on the NAS).
    /// The stub stands in for EVERY ffmpeg a session starts: the main child
    /// and the one-shot passes (trick-play thumbnails, audio renditions,
    /// subtitles), which `start` spawns BEFORE the main child. Only the main
    /// invocation (last argument `…/index.m3u8`) writes `seg_00000.ts`, and
    /// only after its playlist, so a test that waits for that segment knows
    /// the main playlist is there too. (It used to be written for any
    /// invocation: the thumbnail pass could satisfy the wait while the main
    /// child had not started, and the manifest request then answered 503.)
    fn write_stub_with_sidecar_delay(
        dir: &std::path::Path,
        sidecar_delay_secs: u32,
    ) -> std::path::PathBuf {
        let path = dir.join("ffmpeg_stub.sh");
        let mut f = std::fs::File::create(&path).unwrap();
        let script = format!(
            "#!/bin/sh\n\
             for a in \"$@\"; do last=\"$a\"; done\n\
             d=$(dirname \"$last\")\n\
             mkdir -p \"$d\"\n\
             case \"$last\" in *subtitles.vtt.partial)\n\
               sleep {sidecar_delay_secs}; printf 'WEBVTT\\n' > \"$last\"; exit 0;; esac\n\
             case \"$last\" in *.jpg.*.partial)\n\
               printf 'JPEG' > \"$last\"; exit 0;; esac\n\
             printf '#EXTM3U\\n' > \"$last\"\n\
             case \"$last\" in */index.m3u8) printf 'seg' > \"$d/seg_00000.ts\";; esac\n\
             sleep 30\n"
        );
        f.write_all(script.as_bytes()).unwrap();
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).unwrap();
        path
    }

    fn state_with(tmp: &tempfile::TempDir, caps: Caps, mode: PrincipalMode) -> AppState {
        let stub = write_stub(tmp.path());
        let mgr = SessionManager::new(
            Limiter::new(caps),
            stub.to_string_lossy().into_owned(),
            tmp.path().join("sessions"),
            HwEncoder::VideoToolbox,
        );
        AppState {
            sessions: mgr,
            principal_mode: mode,
            internal_principal_secret: None,
            langid: LangId::default(),
            subtext: Subtext::new("ffmpeg", f64::INFINITY),
            subtitle_tools: SubtitleTools::default(),
        }
    }

    fn h264_file() -> MediaFileRow {
        MediaFileRow {
            id: 1,
            path: "/lib/m.mkv".into(),
            size_bytes: 1,
            mtime: "0".into(),
            container: Some("mkv".into()),
            duration_secs: Some(100),
            video_codec: Some("hevc".into()),
            video_height: Some(1080),
            video_profile: Some("main".into()),
            video_codec_tag: None,
            hdr_format: None,
            audio_tracks_json: "[{\"index\":1,\"codec\":\"aac\"}]".into(),
            subtitle_tracks_json: "[]".into(),
            scanned_at: "0".into(),
        }
    }

    fn grant_body(file: &MediaFileRow) -> String {
        grant_body_id(file, 7)
    }

    /// State whose session manager confines source paths to `roots`, with an
    /// `ffmpeg` stub whose sibling `ffprobe` records every invocation to
    /// `<tmp>/probe_called` — so a test can prove a probe did NOT run.
    fn state_confined(tmp: &tempfile::TempDir, roots: Vec<std::path::PathBuf>) -> AppState {
        let bin = tmp.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let stub = write_stub(tmp.path());
        std::fs::copy(&stub, bin.join("ffmpeg")).unwrap();
        let probe = bin.join("ffprobe");
        std::fs::write(
            &probe,
            format!(
                "#!/bin/sh\ntouch {}\nexit 1\n",
                tmp.path().join("probe_called").display()
            ),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&probe).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&probe, perms).unwrap();
        let mgr = SessionManager::new(
            Limiter::new(Caps {
                max_total: 2,
                max_cpu: 1,
            }),
            bin.join("ffmpeg").to_string_lossy().into_owned(),
            tmp.path().join("sessions"),
            HwEncoder::VideoToolbox,
        )
        .with_media_roots(roots);
        AppState {
            sessions: mgr,
            principal_mode: PrincipalMode::Off,
            internal_principal_secret: None,
            langid: LangId::default(),
            subtext: Subtext::new("ffmpeg", f64::INFINITY),
            subtitle_tools: SubtitleTools::default(),
        }
    }

    #[tokio::test]
    async fn warm_rejects_path_outside_media_roots() {
        let tmp = tempfile::tempdir().unwrap();
        let media = tmp.path().join("media");
        std::fs::create_dir_all(&media).unwrap();
        let app = router(state_confined(&tmp, vec![media]));
        let resp = app
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/transcode/warm")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"path":"/etc/passwd"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn langid_rejects_path_outside_media_roots() {
        let tmp = tempfile::tempdir().unwrap();
        let media = tmp.path().join("media");
        std::fs::create_dir_all(&media).unwrap();
        let app = router(state_confined(&tmp, vec![media]));
        let resp = app
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/transcode/langid")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"path":"/etc/passwd"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert!(!tmp.path().join("probe_called").exists());
    }

    #[tokio::test]
    async fn subtext_is_for_services_and_stays_inside_the_media_roots() {
        let tmp = tempfile::tempdir().unwrap();
        let media = tmp.path().join("media");
        std::fs::create_dir_all(&media).unwrap();
        let secret = "subtext-test-secret-0123456789abcdef";
        let bearer = |role: &str| {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs() as i64;
            emerald_contracts::internal_principal::encrypt_with_secret(
                secret.as_bytes(),
                &InternalClaims {
                    iss: "eex".into(),
                    sub: "x".into(),
                    role: role.into(),
                    auth_mode: "x".into(),
                    server_id: "s".into(),
                    device_id: None,
                    req_id: "r".into(),
                    iat: now,
                    exp: now + 60,
                },
            )
        };
        let app = router(AppState {
            principal_mode: PrincipalMode::Enforce,
            internal_principal_secret: Some(Arc::new(secret.into())),
            ..state_confined(&tmp, vec![media.clone()])
        });
        let ask = async |role: &str, body: Value| {
            let req = HttpRequest::builder()
                .method("POST")
                .uri("/api/transcode/subtext")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {}", bearer(role)))
                .body(Body::from(body.to_string()))
                .unwrap();
            app.clone().oneshot(req).await.unwrap().status()
        };
        let inside = media.join("a.mkv");
        std::fs::write(&inside, b"x").unwrap();
        let good = json!({ "path": inside, "streams": [2] });
        assert_eq!(ask("admin", good.clone()).await, StatusCode::NOT_FOUND);
        assert_eq!(ask("user", good).await, StatusCode::NOT_FOUND);
        let outside = json!({ "path": "/etc/passwd", "streams": [2] });
        assert_eq!(ask("service", outside).await, StatusCode::FORBIDDEN);
        let none = json!({ "path": inside, "streams": [] });
        assert_eq!(ask("service", none).await, StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[tokio::test]
    async fn langid_without_whisper_is_unavailable_and_probes_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let media = tmp.path().join("media");
        std::fs::create_dir_all(&media).unwrap();
        let inside = media.join("a.mkv");
        std::fs::write(&inside, b"x").unwrap();
        let app = router(state_confined(&tmp, vec![media]));
        let resp = app
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/transcode/langid")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({ "path": inside }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(!tmp.path().join("probe_called").exists());
    }

    #[tokio::test]
    async fn grant_rejects_path_outside_media_roots_before_any_probe() {
        // The Dolby Vision pre-probe used to run ffprobe on the caller's raw
        // path BEFORE start() applied confinement — a blind SSRF/file oracle.
        let tmp = tempfile::tempdir().unwrap();
        let media = tmp.path().join("media");
        std::fs::create_dir_all(&media).unwrap();
        let app = router(state_confined(&tmp, vec![media]));
        let mut file = h264_file();
        file.path = "https://attacker.example/beacon".into();
        file.video_codec = Some("hevc".into());
        file.hdr_format = None;
        let resp = app
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/transcode/grant")
                    .header("content-type", "application/json")
                    .body(Body::from(grant_body(&file)))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert!(
            !tmp.path().join("probe_called").exists(),
            "ffprobe must not touch an unconfined path"
        );
    }

    #[test]
    fn enforce_posture_requires_a_media_root() {
        use crate::routes::require_media_root;
        assert!(require_media_root(PrincipalMode::Enforce, true, false).is_err());
        assert!(require_media_root(PrincipalMode::Log, true, false).is_err());
        assert!(require_media_root(PrincipalMode::Enforce, false, false).is_ok());
        assert!(require_media_root(PrincipalMode::Off, true, false).is_ok());
        // Explicit opt-out for dev boxes that run the binary against ad-hoc paths.
        assert!(require_media_root(PrincipalMode::Enforce, true, true).is_ok());
    }

    /// Grant body for a specific `media_id` — lets a test request a SECOND,
    /// genuinely distinct title (grants are now coalesced by identity, so two
    /// byte-identical grants reuse one session instead of racing for a slot).
    fn grant_body_id(file: &MediaFileRow, media_id: i64) -> String {
        json!({
            "file": file,
            "caps": { "containers": ["mp4"], "video_codecs": ["h264"], "max_height": 1080, "hdr": false },
            "media_kind": "movie",
            "media_id": media_id,
            "sub": "plex:42",
            "start_secs": 0
        })
        .to_string()
    }

    #[tokio::test]
    async fn health_reports_caps() {
        let tmp = tempfile::tempdir().unwrap();
        let app = router(state_with(
            &tmp,
            Caps {
                max_total: 4,
                max_cpu: 1,
            },
            PrincipalMode::Off,
        ));
        let resp = app
            .oneshot(
                HttpRequest::builder()
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["service"], "transcoder");
        assert_eq!(v["max_total"], 4);
        assert_eq!(v["max_cpu"], 1);
    }

    #[tokio::test]
    async fn grant_direct_play_returns_no_session() {
        let tmp = tempfile::tempdir().unwrap();
        let app = router(state_with(
            &tmp,
            Caps {
                max_total: 4,
                max_cpu: 4,
            },
            PrincipalMode::Off,
        ));
        // A file that direct-plays: h264/aac/mp4/1080p SDR to an h264 client.
        let mut file = h264_file();
        file.container = Some("mp4".into());
        file.video_codec = Some("h264".into());
        let resp = app
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/transcode/grant")
                    .header("content-type", "application/json")
                    .body(Body::from(grant_body(&file)))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["directPlay"], true);
        assert_eq!(v["transcode"], false);
    }

    #[tokio::test]
    async fn grant_hev1_mp4_to_apple_caps_starts_session_not_direct_play() {
        // media-core denies direct play for an hev1 HEVC mp4 and hands it
        // here; the grant must carry the tag through GrantFile so the planner
        // agrees (a DirectPlay answer would make media-core 503 the grant).
        let tmp = tempfile::tempdir().unwrap();
        let app = router(state_with(
            &tmp,
            Caps {
                max_total: 4,
                max_cpu: 4,
            },
            PrincipalMode::Off,
        ));
        let mut file = h264_file();
        file.container = Some("mov".into());
        file.video_codec = Some("hevc".into());
        file.video_codec_tag = Some("hev1".into());
        let body = json!({
            "file": file,
            "caps": {
                "containers": ["mp4"],
                "video_codecs": ["h264", "hevc"],
                "hdr": false,
                "audio_codecs": ["aac"],
                "hls_fmp4_hevc": true,
                "native_hls": true
            },
            "media_kind": "movie",
            "media_id": 986,
            "sub": "plex:42",
            "start_secs": 0
        })
        .to_string();
        let resp = app
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/transcode/grant")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["directPlay"], false, "{v}");
        assert_eq!(v["transcode"], true, "{v}");
        assert!(v["manifestUrl"].as_str().unwrap().ends_with("/index.m3u8"));
    }

    #[tokio::test]
    async fn grant_transcode_starts_session() {
        let tmp = tempfile::tempdir().unwrap();
        let app = router(state_with(
            &tmp,
            Caps {
                max_total: 4,
                max_cpu: 4,
            },
            PrincipalMode::Off,
        ));
        let resp = app
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/transcode/grant")
                    .header("content-type", "application/json")
                    .body(Body::from(grant_body(&h264_file())))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["transcode"], true);
        assert!(v["sessionId"].as_str().unwrap().starts_with("tx:"));
        assert!(v["manifestUrl"].as_str().unwrap().ends_with("/index.m3u8"));
        // No text subtitle on this file → no sidecar advertised.
        assert!(v["subtitle"].is_null(), "no subtitle track ⇒ null sidecar");
    }

    #[tokio::test]
    async fn grant_with_text_subtitle_advertises_sidecar() {
        // A transcode grant for a file carrying a text subtitle returns a
        // `subtitle` object pointing at the session's subtitles.vtt asset, with
        // the track's language + forced flag for the player's <track>.
        let tmp = tempfile::tempdir().unwrap();
        let app = router(state_with(
            &tmp,
            Caps {
                max_total: 4,
                max_cpu: 4,
            },
            PrincipalMode::Off,
        ));
        let mut file = h264_file();
        file.subtitle_tracks_json =
            "[{\"index\":2,\"codec\":\"subrip\",\"language\":\"eng\",\"forced\":false}]".into();
        let resp = app
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/transcode/grant")
                    .header("content-type", "application/json")
                    .body(Body::from(grant_body(&file)))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["transcode"], true);
        let sub = &v["subtitle"];
        assert!(
            !sub.is_null(),
            "text subtitle ⇒ a sidecar must be advertised"
        );
        let session_id = v["sessionId"].as_str().unwrap();
        assert_eq!(
            sub["url"].as_str().unwrap(),
            format!("/api/transcode/session/{session_id}/subtitles.vtt")
        );
        assert_eq!(sub["language"], "eng");
        assert_eq!(sub["forced"], false);
    }

    #[tokio::test]
    async fn native_manifest_advertises_subtitle_rendition() {
        // A native (AppleCoreMedia) client on a re-encode session with a text
        // subtitle gets a MASTER at index.m3u8 advertising the sidecar as an
        // HLS SUBTITLES rendition, and subs.m3u8 resolves to a whole-file VOD
        // playlist over subtitles.vtt — that is what makes the tvOS/iOS
        // subtitle picker populate at all.
        let tmp = tempfile::tempdir().unwrap();
        let app = router(state_with(
            &tmp,
            Caps {
                max_total: 4,
                max_cpu: 4,
            },
            PrincipalMode::Off,
        ));
        let mut file = h264_file();
        file.subtitle_tracks_json =
            "[{\"index\":2,\"codec\":\"subrip\",\"language\":\"eng\",\"forced\":false}]".into();
        let resp = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/transcode/grant")
                    .header("content-type", "application/json")
                    .body(Body::from(grant_body(&file)))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        let v: Value = serde_json::from_slice(&body).unwrap();
        let session_id = v["sessionId"].as_str().unwrap();

        let resp = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .uri(format!("/api/transcode/session/{session_id}/index.m3u8"))
                    .header("user-agent", "AppleCoreMedia/1.0.0 (Apple TV)")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let master = String::from_utf8(
            axum::body::to_bytes(resp.into_body(), 64 * 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(
            master.contains("#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\""),
            "master must advertise the subs rendition: {master}"
        );
        assert!(master.contains("SUBTITLES=\"subs\""), "{master}");
        assert!(master.contains("media.m3u8"), "{master}");

        let resp = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .uri(format!("/api/transcode/session/{session_id}/subs.m3u8"))
                    .header("user-agent", "AppleCoreMedia/1.0.0 (Apple TV)")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let subs = String::from_utf8(
            axum::body::to_bytes(resp.into_body(), 64 * 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(subs.contains("subtitles.vtt\n"), "{subs}");
        assert!(subs.ends_with("#EXT-X-ENDLIST\n"), "{subs}");
    }

    // 2026-11-22: The Polar Express (7.4 GB UHD WEB-DL, English SubRip) never
    // started on the Apple TV. The master advertised the subtitle rendition at
    // once, tvOS auto-selected it, and AVPlayer will not start an item while a
    // selected rendition is unavailable: subtitles.vtt took 42 s to extract,
    // the gateway answered 504 at 15 s, and the player sat at 0:00 until the
    // app's 25 s load timeout. A rendition is advertised only once it exists.
    #[tokio::test]
    async fn native_master_omits_subtitle_rendition_until_sidecar_exists() {
        let tmp = tempfile::tempdir().unwrap();
        let stub = write_stub_with_sidecar_delay(tmp.path(), 30);
        let app = router(AppState {
            sessions: SessionManager::new(
                Limiter::new(Caps {
                    max_total: 4,
                    max_cpu: 4,
                }),
                stub.to_string_lossy().into_owned(),
                tmp.path().join("sessions"),
                HwEncoder::VideoToolbox,
            ),
            principal_mode: PrincipalMode::Off,
            internal_principal_secret: None,
            langid: LangId::default(),
            subtext: Subtext::new("ffmpeg", f64::INFINITY),
            subtitle_tools: SubtitleTools::default(),
        });
        let mut file = h264_file();
        file.subtitle_tracks_json =
            "[{\"index\":2,\"codec\":\"subrip\",\"language\":\"eng\",\"forced\":false}]".into();
        let resp = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/transcode/grant")
                    .header("content-type", "application/json")
                    .body(Body::from(grant_body(&file)))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        let v: Value = serde_json::from_slice(&body).unwrap();
        let session_id = v["sessionId"].as_str().unwrap();

        let resp = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .uri(format!("/api/transcode/session/{session_id}/index.m3u8"))
                    .header("user-agent", "AppleCoreMedia/1.0.0 (Apple TV)")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let master = String::from_utf8(
            axum::body::to_bytes(resp.into_body(), 64 * 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(
            !master.contains("TYPE=SUBTITLES"),
            "a rendition whose subtitles.vtt is not written yet blocks AVPlayer at 0:00: {master}"
        );
        assert!(!master.contains("SUBTITLES=\"subs\""), "{master}");
        assert!(
            master.contains("media.m3u8"),
            "the video variant is still served: {master}"
        );
    }

    #[tokio::test]
    async fn web_manifest_untouched_by_subtitle_rendition() {
        // hls.js (no native UA) must keep the on-disk EVENT playlist path
        // byte-for-byte — the master is a native-only affordance.
        let tmp = tempfile::tempdir().unwrap();
        let app = router(state_with(
            &tmp,
            Caps {
                max_total: 4,
                max_cpu: 4,
            },
            PrincipalMode::Off,
        ));
        let mut file = h264_file();
        file.subtitle_tracks_json =
            "[{\"index\":2,\"codec\":\"subrip\",\"language\":\"eng\",\"forced\":false}]".into();
        let resp = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/transcode/grant")
                    .header("content-type", "application/json")
                    .body(Body::from(grant_body(&file)))
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        let v: Value = serde_json::from_slice(&body).unwrap();
        let session_id = v["sessionId"].as_str().unwrap();

        let resp = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .uri(format!("/api/transcode/session/{session_id}/index.m3u8"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        if resp.status() == StatusCode::OK {
            let body = String::from_utf8(
                axum::body::to_bytes(resp.into_body(), 64 * 1024)
                    .await
                    .unwrap()
                    .to_vec(),
            )
            .unwrap();
            assert!(
                !body.contains("#EXT-X-MEDIA:TYPE=SUBTITLES"),
                "web must never see the master: {body}"
            );
        }
        // (Non-200 = ffmpeg stub hasn't written the on-disk playlist yet —
        // equally proves the master was not served.)
    }

    async fn get(app: &Router, uri: String) -> (StatusCode, String, String) {
        let resp = app
            .clone()
            .oneshot(HttpRequest::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let ctype = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let body = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        (status, ctype, String::from_utf8_lossy(&body).into_owned())
    }

    async fn grant_json(app: &Router, body: Value) -> Value {
        let resp = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/transcode/grant")
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        serde_json::from_slice(
            &axum::body::to_bytes(resp.into_body(), 64 * 1024)
                .await
                .unwrap(),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn alt_audio_grant_serves_a_master_and_flag_absent_is_unchanged() {
        let tmp = tempfile::tempdir().unwrap();
        let app = router(state_with(
            &tmp,
            Caps {
                max_total: 4,
                max_cpu: 4,
            },
            PrincipalMode::Off,
        ));
        let mut file = h264_file();
        file.size_bytes = 62_500_000; // 5 Mbps over the 100 s title
        file.audio_tracks_json =
            "[{\"index\":1,\"codec\":\"aac\",\"channels\":2,\"language\":\"eng\"},\
             {\"index\":2,\"codec\":\"ac3\",\"channels\":6,\"language\":\"spa\"}]"
                .into();
        let body = |media_id: i64, alt_audio: bool| {
            json!({
                "file": file,
                "caps": { "containers": ["mp4"], "video_codecs": ["h264"], "alt_audio": alt_audio },
                "media_kind": "movie", "media_id": media_id, "sub": "plex:42", "start_secs": 0
            })
        };

        // Flag absent: no master, the web keeps the plain on-disk playlist.
        let v = grant_json(&app, body(7, false)).await;
        let plain = v["sessionId"].as_str().unwrap().to_string();
        assert!(v["masterUrl"].is_null(), "{v}");
        assert_eq!(
            v["manifestUrl"],
            format!("/api/transcode/session/{plain}/index.m3u8")
        );
        let (status, ..) = get(&app, format!("/api/transcode/session/{plain}/master.m3u8")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Flag set: a master over the same index.m3u8, the Spanish track as a
        // separate rendition the web pass writes.
        let v = grant_json(&app, body(8, true)).await;
        let sid = v["sessionId"].as_str().unwrap().to_string();
        assert_eq!(
            v["masterUrl"],
            format!("/api/transcode/session/{sid}/master.m3u8")
        );
        let (status, ctype, master) =
            get(&app, format!("/api/transcode/session/{sid}/master.m3u8")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(ctype, "application/vnd.apple.mpegurl");
        assert_eq!(
            master,
            "#EXTM3U\n#EXT-X-VERSION:4\n\
             #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"eng\",LANGUAGE=\"eng\",AUTOSELECT=YES,DEFAULT=YES\n\
             #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"spa\",LANGUAGE=\"spa\",AUTOSELECT=YES,DEFAULT=NO,URI=\"audio_1.m3u8\"\n\
             #EXT-X-STREAM-INF:BANDWIDTH=5000000,AUDIO=\"aud\"\nindex.m3u8\n"
        );
        // The rendition playlist is fetchable by hls.js (no native UA): the
        // brief wait covers the pass racing the first request.
        let (status, ctype, _) =
            get(&app, format!("/api/transcode/session/{sid}/audio_1.m3u8")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(ctype, "application/vnd.apple.mpegurl");

        // index.m3u8 is the same on-disk playlist with or without the flag.
        let (s1, _, plain_index) =
            get(&app, format!("/api/transcode/session/{plain}/index.m3u8")).await;
        let (s2, _, alt_index) =
            get(&app, format!("/api/transcode/session/{sid}/index.m3u8")).await;
        assert_eq!((s1, s2), (StatusCode::OK, StatusCode::OK));
        assert_eq!(plain_index, alt_index);
    }

    #[tokio::test]
    async fn thumbnail_jpeg_is_converted_from_the_trickplay_segment() {
        let tmp = tempfile::tempdir().unwrap();
        let state = state_with(
            &tmp,
            Caps {
                max_total: 4,
                max_cpu: 4,
            },
            PrincipalMode::Off,
        );
        let app = router(state.clone());
        let v = grant_json(
            &app,
            serde_json::from_str(&grant_body(&h264_file())).unwrap(),
        )
        .await;
        let sid = v["sessionId"].as_str().unwrap().to_string();
        // Stand in for the sampler's single-I-frame segment.
        let ts = state
            .sessions
            .asset_path(&sid, "thumb_00001.ts")
            .await
            .unwrap();
        std::fs::write(&ts, b"ts").unwrap();

        let (status, ctype, body) = get(
            &app,
            format!("/api/transcode/session/{sid}/thumb_00001.jpg"),
        )
        .await;
        assert_eq!(
            (status, ctype.as_str(), body.as_str()),
            (StatusCode::OK, "image/jpeg", "JPEG")
        );
        // Cached: served again without its .ts.
        std::fs::remove_file(&ts).unwrap();
        let (status, ..) = get(
            &app,
            format!("/api/transcode/session/{sid}/thumb_00001.jpg"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        // Not sampled yet (or a copy-remux session): no thumbnail.
        let (status, ..) = get(
            &app,
            format!("/api/transcode/session/{sid}/thumb_00009.jpg"),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn grant_slow_duration_probe_keeps_the_copy_and_starts_just_one_session() {
        let tmp = tempfile::tempdir().unwrap();
        let state = state_confined(&tmp, vec![]);
        std::fs::write(
            tmp.path().join("bin/ffprobe"),
            r#"#!/bin/sh
case "$*" in
  *stream=index,codec_type,duration:stream_tags=DURATION*)
    touch "$(dirname "$0")/duration"
    exec sleep 6 ;;
esac
exit 1
"#,
        )
        .unwrap();
        let app = router(state.clone());
        let file = MediaFileRow {
            video_codec: Some("h264".into()),
            ..h264_file()
        };
        let request = serde_json::from_str(&grant_body(&file)).unwrap();
        let (status, grant) = tokio::time::timeout(
            Duration::from_secs(4),
            post_json(&app, "/api/transcode/grant", request),
        )
        .await
        .expect("a slow duration probe must not consume the five-second handoff");
        assert!(tmp.path().join("bin/duration").exists());
        assert_eq!(status, StatusCode::OK, "{grant}");
        assert_eq!(grant["plan"]["video"], "Copy");
        let sid = grant["sessionId"].as_str().unwrap();
        assert_eq!(state.sessions.limiter().active(), (1, 0));
        let segment = tmp
            .path()
            .join("sessions")
            .join(dir_name(sid))
            .join("seg_00000.ts");
        for _ in 0..100 {
            if stub_wrote(&segment) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let (status, _, body) =
            get(&app, format!("/api/transcode/session/{sid}/seg_00000.ts")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "seg");
        state.sessions.stop(sid).await;
        assert!(state.sessions.is_empty().await);
        assert_eq!(state.sessions.limiter().active(), (0, 0));
    }

    #[tokio::test]
    async fn grant_slow_first_probe_leaves_no_time_for_later_probes() {
        let tmp = tempfile::tempdir().unwrap();
        let state = state_confined(&tmp, vec![]);
        std::fs::write(
            tmp.path().join("bin/ffprobe"),
            "#!/bin/sh\necho \"$*\" >> \"$(dirname \"$0\")/probes\"\nexec sleep 6\n",
        )
        .unwrap();
        // An unlabelled HEVC re-encode normally probes for DV, duration and size.
        let app = router(state.clone());
        let request = serde_json::from_str(&grant_body(&h264_file())).unwrap();
        let (status, grant) = tokio::time::timeout(
            Duration::from_secs(4),
            post_json(&app, "/api/transcode/grant", request),
        )
        .await
        .expect("the optional probes must all share a deadline");
        assert_eq!(status, StatusCode::OK, "{grant}");
        assert!(grant["plan"]["video"]["EncodeH264"].is_object(), "{grant}");
        let calls = std::fs::read_to_string(tmp.path().join("bin/probes")).unwrap();
        assert!(calls.contains("-show_frames"));
        assert_eq!(calls.lines().count(), 1, "{calls}");
        state
            .sessions
            .stop(grant["sessionId"].as_str().unwrap())
            .await;
        assert!(state.sessions.is_empty().await);
    }

    fn recovery_request() -> Value {
        json!({
            "file": {
                "path": "/lib/recovery.mkv",
                "container": "mkv",
                "video_codec": "h264",
                "video_profile": "High",
                "video_height": 1080,
                "audio_tracks_json": r#"[{"index":1,"codec":"aac","channels":2}]"#,
                "duration_secs": 180
            },
            "caps": {
                "containers": ["mp4"], "video_codecs": ["h264", "hevc"],
                "hls_fmp4_hevc": true
            },
            "media_kind": "movie", "media_id": 41,
            "start_secs": 95, "force_transcode": true,
        })
    }

    #[tokio::test]
    async fn grant_recovery_supersedes_a_copy_and_preserves_the_title_position() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = state_confined(&tmp, vec![]);
        state
            .sessions
            .set_reencode_policy(crate::plan::ReencodePolicy {
                codecs: vec![crate::plan::VideoCodec::Hevc],
            });
        let app = router(state.clone());
        let mut request = recovery_request();
        let first = grant_json(&app, request.clone()).await;
        assert_eq!(first["plan"]["video"], "Copy");
        assert_eq!(first["plan"]["audio"], "Copy");
        request["force_reencode"] = json!(true);
        let repair = grant_json(&app, request).await;
        assert_ne!(first["sessionId"], repair["sessionId"]);
        assert!(
            repair["plan"]["video"]["EncodeH264"].is_object(),
            "{repair}"
        );
        assert!(repair["plan"]["audio"]["EncodeAac"].is_object(), "{repair}");
        assert_eq!(repair["startSecs"], 94.0, "actual two-second grid position");
        assert!(
            !state
                .sessions
                .heartbeat(first["sessionId"].as_str().unwrap())
                .await
        );
        assert_eq!(state.sessions.limiter().active(), (1, 1));
        state
            .sessions
            .stop(repair["sessionId"].as_str().unwrap())
            .await;
        assert!(state.sessions.is_empty().await);
    }

    #[tokio::test]
    async fn grant_dolby_vision_rejects_a_missing_device_once_but_still_copies_profile_8() {
        let tmp = tempfile::tempdir().unwrap();
        let state = state_confined(&tmp, vec![]);
        let bin = tmp.path().join("bin");
        std::fs::write(
            bin.join("ffmpeg"),
            r#"#!/bin/sh
dir=$(dirname "$0")
case "$*" in
  *-init_hw_device*vulkan*lavfi*libplacebo*apply_dolbyvision*)
    echo probe >> "$dir/probes"
    echo 'Unable to open the libvulkan library!' >&2
    exit 1 ;;
  *) echo session >> "$dir/started"; exec "$dir/../ffmpeg_stub.sh" "$@" ;;
esac
"#,
        )
        .unwrap();
        let app = router(state.clone());
        let file = MediaFileRow {
            hdr_format: Some("Dolby Vision P5".into()),
            ..h264_file()
        };
        let mut body: Value = serde_json::from_str(&grant_body(&file)).unwrap();
        for _ in 0..2 {
            let (status, reply) = post_json(&app, "/api/transcode/grant", body.clone()).await;
            assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{reply}");
            assert_eq!(reply, json!({"error": "dolby_vision_unsupported"}));
        }
        assert_eq!(
            std::fs::read_to_string(bin.join("probes")).unwrap(),
            "probe\n"
        );
        assert!(!bin.join("started").exists());
        assert!(state.sessions.is_empty().await);
        assert_eq!(state.sessions.limiter().active(), (0, 0));

        // A validated HDR-compatible P8 copy never needs a tone mapper.
        std::fs::write(
            bin.join("ffprobe"),
            r#"#!/bin/sh
echo '{"streams":[{"side_data_list":[{"dv_profile":8,"dv_level":6,"rpu_present_flag":1,"el_present_flag":0,"bl_present_flag":1,"dv_bl_signal_compatibility_id":1}]}]}'
"#,
        )
        .unwrap();
        body["file"]["hdr_format"] = json!("Dolby Vision P8");
        body["caps"]["hdr"] = json!(true);
        body["caps"]["hls_fmp4_hevc"] = json!(true);
        let grant = grant_json(&app, body).await;
        assert_eq!(grant["plan"]["video"]["CopyDolbyVision"]["base"], 1);
        state
            .sessions
            .stop(grant["sessionId"].as_str().unwrap())
            .await;
        assert!(state.sessions.is_empty().await);
    }

    #[tokio::test]
    async fn grant_dolby_vision_retries_a_timed_out_probe_without_leaking_a_session() {
        let tmp = tempfile::tempdir().unwrap();
        let state = state_confined(&tmp, vec![]);
        std::fs::write(
            tmp.path().join("bin/ffmpeg"),
            r#"#!/bin/sh
dir=$(dirname "$0")
case "$*" in
  *lavfi*)
    if [ ! -e "$dir/checked" ]; then
      touch "$dir/checked"
      exec sleep 6
    fi
    exit 0 ;;
  *) exec "$dir/../ffmpeg_stub.sh" "$@" ;;
esac
"#,
        )
        .unwrap();
        let app = router(state.clone());
        let file = MediaFileRow {
            hdr_format: Some("Dolby Vision P5".into()),
            ..h264_file()
        };
        let body: Value = serde_json::from_str(&grant_body(&file)).unwrap();
        let (status, reply) = tokio::time::timeout(
            Duration::from_secs(4),
            post_json(&app, "/api/transcode/grant", body.clone()),
        )
        .await
        .expect("a stalled device probe must finish inside the handoff");
        assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
        assert_eq!(reply, json!({"error":"transcode_planning_timeout"}));
        assert!(state.sessions.is_empty().await);
        assert_eq!(state.sessions.limiter().active(), (0, 0));
        let grant = grant_json(&app, body).await;
        assert!(grant["plan"]["video"]["EncodeDolbyVision"].is_object());
        state
            .sessions
            .stop(grant["sessionId"].as_str().unwrap())
            .await;
        assert!(state.sessions.is_empty().await);
    }

    #[tokio::test]
    async fn grant_dolby_vision_does_not_respawn_when_the_device_disappears() {
        let tmp = tempfile::tempdir().unwrap();
        let state = state_confined(&tmp, vec![]);
        let bin = tmp.path().join("bin");
        std::fs::write(
            bin.join("ffmpeg"),
            r#"#!/bin/sh
case "$*" in
  */index.m3u8)
    echo attempted >> "$(dirname "$0")/starts"
    echo "Failed to set value 'vulkan' for option 'init_hw_device': Unknown error occurred" >&2
    exit 171 ;;
  *) exit 0 ;;
esac
"#,
        )
        .unwrap();
        let file = MediaFileRow {
            hdr_format: Some("Dolby Vision P5".into()),
            ..h264_file()
        };
        let grant = grant_json(
            &router(state.clone()),
            serde_json::from_str(&grant_body(&file)).unwrap(),
        )
        .await;
        assert!(grant["plan"]["video"]["EncodeDolbyVision"].is_object());
        for _ in 0..200 {
            if state.sessions.is_empty().await {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(state.sessions.is_empty().await);
        assert_eq!(
            std::fs::read_to_string(bin.join("starts")).unwrap(),
            "attempted\n"
        );
        assert_eq!(state.sessions.limiter().active(), (0, 0));
        let (status, reply) = post_json(
            &router(state.clone()),
            "/api/transcode/grant",
            serde_json::from_str(&grant_body(&file)).unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
        assert_eq!(reply, json!({"error": "dolby_vision_unsupported"}));
        assert!(state.sessions.is_empty().await);
    }

    #[tokio::test]
    async fn grant_without_video_stream_is_rejected_with_typed_error() {
        // Regression: a grant for a file with no video stream (video_codec
        // empty/absent) spawned ffmpeg with the mandatory `-map 0:v:0`, which
        // matches no streams — a guaranteed crash-loop to the restart cap and
        // an opaque late failure. It must be rejected up front, with no
        // session started or slot consumed.
        let tmp = tempfile::tempdir().unwrap();
        let state = state_with(
            &tmp,
            Caps {
                max_total: 4,
                max_cpu: 4,
            },
            PrincipalMode::Off,
        );
        for codec in [None, Some(""), Some("  ")] {
            let mut file = h264_file();
            file.video_codec = codec.map(str::to_string);
            let resp = router(state.clone())
                .oneshot(
                    HttpRequest::builder()
                        .method("POST")
                        .uri("/api/transcode/grant")
                        .header("content-type", "application/json")
                        .body(Body::from(grant_body(&file)))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::UNPROCESSABLE_ENTITY,
                "codec {codec:?}"
            );
            let body = axum::body::to_bytes(resp.into_body(), 64 * 1024)
                .await
                .unwrap();
            let v: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(v["error"], "no_video_stream", "codec {codec:?}");
        }
        assert!(
            state.sessions.is_empty().await,
            "rejected grant must not start a session"
        );
        assert_eq!(
            state.sessions.limiter().active(),
            (0, 0),
            "rejected grant must not consume a slot"
        );
    }

    #[tokio::test]
    async fn grant_returns_503_transcoder_busy_at_cap() {
        let tmp = tempfile::tempdir().unwrap();
        // 1 total slot: the first transcode grant consumes it; a second grant
        // for a DIFFERENT title 503s. (Two grants for the SAME title coalesce —
        // covered in session::tests — so the cap is only reached by distinct
        // titles, exactly as in production where (kind,id) maps to one file.)
        let state = state_with(
            &tmp,
            Caps {
                max_total: 1,
                max_cpu: 1,
            },
            PrincipalMode::Off,
        );
        // Pre-fill the single slot via the manager directly.
        let app = router(state.clone());
        let first = app
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/transcode/grant")
                    .header("content-type", "application/json")
                    .body(Body::from(grant_body(&h264_file())))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(first.status(), StatusCode::OK);

        // Re-build a router over the SAME state (oneshot consumes the router).
        // A distinct title (different media_id + path) so it cannot coalesce.
        let other = MediaFileRow {
            id: 2,
            path: "/lib/m2.mkv".into(),
            ..h264_file()
        };
        let app2 = router(state.clone());
        let second = app2
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/transcode/grant")
                    .header("content-type", "application/json")
                    .body(Body::from(grant_body_id(&other, 8)))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(second.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = axum::body::to_bytes(second.into_body(), 64 * 1024)
            .await
            .unwrap();
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["error"], "transcoder_busy");
    }

    #[tokio::test]
    async fn segment_fetch_counts_as_a_heartbeat() {
        // An iOS offline download keeps pulling segments while the app is
        // suspended and cannot POST heartbeats; serving it must keep the session
        // out of the 30s idle reap.
        let tmp = tempfile::tempdir().unwrap();
        let state = state_with(
            &tmp,
            Caps {
                max_total: 4,
                max_cpu: 4,
            },
            PrincipalMode::Off,
        );
        let resp = router(state.clone())
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/transcode/grant")
                    .header("content-type", "application/json")
                    .body(Body::from(grant_body(&h264_file())))
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        let v: Value = serde_json::from_slice(&body).unwrap();
        let session_id = v["sessionId"].as_str().unwrap().to_string();
        let seg = state
            .sessions
            .asset_path(&session_id, "seg_00000.ts")
            .await
            .unwrap();
        for _ in 0..1000 {
            if stub_wrote(&seg) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        state.sessions.age_for_test(&session_id, 100).await;
        let stale = state.sessions.list().await[0].last_seen;
        let resp = router(state.clone())
            .oneshot(
                HttpRequest::builder()
                    .uri(format!("/api/transcode/session/{session_id}/seg_00000.ts"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(state.sessions.list().await[0].last_seen >= stale + 100);
        state.sessions.stop(&session_id).await;
    }

    #[tokio::test]
    async fn segment_route_serves_ts_bytes() {
        // The stub writes seg_00000.ts beside the playlist. After a grant,
        // GET …/session/{id}/seg_00000.ts must return the segment bytes with a
        // video/mp2t content type — proving the manifest's segments are
        // reachable (the end-to-end playback gap).
        let tmp = tempfile::tempdir().unwrap();
        let state = state_with(
            &tmp,
            Caps {
                max_total: 4,
                max_cpu: 4,
            },
            PrincipalMode::Off,
        );
        let app = router(state.clone());
        let resp = app
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/transcode/grant")
                    .header("content-type", "application/json")
                    .body(Body::from(grant_body(&h264_file())))
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        let v: Value = serde_json::from_slice(&body).unwrap();
        let session_id = v["sessionId"].as_str().unwrap().to_string();

        // The stub writes seg_00000.ts; poll until present, then fetch it.
        let seg = state
            .sessions
            .asset_path(&session_id, "seg_00000.ts")
            .await
            .unwrap();
        for _ in 0..1000 {
            if stub_wrote(&seg) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        let app2 = router(state.clone());
        let resp = app2
            .oneshot(
                HttpRequest::builder()
                    .uri(format!("/api/transcode/session/{session_id}/seg_00000.ts"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(axum::http::header::CONTENT_TYPE)
                .unwrap(),
            "video/mp2t"
        );
        // Segments are immutable (monotonic numbering — a name is never
        // reused for different bytes) and must defeat the tunnel edge buffer.
        assert_eq!(
            resp.headers()
                .get(axum::http::header::CACHE_CONTROL)
                .unwrap(),
            "public, max-age=31536000, immutable"
        );
        assert_eq!(resp.headers().get("x-accel-buffering").unwrap(), "no");
        let body = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        assert_eq!(&body[..], b"seg", "segment bytes served verbatim");

        // index.m3u8 still routes to the manifest handler (static wins over
        // the {segment} capture), returning the HLS content type.
        let app3 = router(state.clone());
        let resp = app3
            .oneshot(
                HttpRequest::builder()
                    .uri(format!("/api/transcode/session/{session_id}/index.m3u8"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(axum::http::header::CONTENT_TYPE)
                .unwrap(),
            "application/vnd.apple.mpegurl"
        );

        state.sessions.stop(&session_id).await;
    }

    #[tokio::test]
    async fn audio_rendition_playlist_served_as_uncached_hls() {
        // audio_{n}.m3u8 is a live-until-ENDLIST playlist ffmpeg grows in place;
        // it must be served application/vnd.apple.mpegurl + no-store, NOT with
        // the generic segment path's video/mp2t + immutable headers (which would
        // let an intermediary freeze a truncated partial list). The rendition
        // SEGMENTS stay on the immutable path.
        let tmp = tempfile::tempdir().unwrap();
        let state = state_with(
            &tmp,
            Caps {
                max_total: 4,
                max_cpu: 4,
            },
            PrincipalMode::Off,
        );
        let app = router(state.clone());
        let resp = app
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/transcode/grant")
                    .header("content-type", "application/json")
                    .body(Body::from(grant_body(&h264_file())))
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        let v: Value = serde_json::from_slice(&body).unwrap();
        let session_id = v["sessionId"].as_str().unwrap().to_string();

        // Pre-write a growing (no ENDLIST) rendition playlist so the fetch does
        // not enter the 20s frontier wait and 404 slowly.
        let pl = state
            .sessions
            .asset_path(&session_id, "audio_1.m3u8")
            .await
            .unwrap();
        std::fs::write(&pl, "#EXTM3U\n#EXT-X-PLAYLIST-TYPE:VOD\n").unwrap();

        let app2 = router(state.clone());
        let resp = app2
            .oneshot(
                HttpRequest::builder()
                    .uri(format!("/api/transcode/session/{session_id}/audio_1.m3u8"))
                    .header("user-agent", "AppleCoreMedia/1.0.0 (Apple TV)")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(axum::http::header::CONTENT_TYPE)
                .unwrap(),
            "application/vnd.apple.mpegurl",
            "rendition playlist must carry the HLS MIME, not video/mp2t"
        );
        assert_eq!(
            resp.headers()
                .get(axum::http::header::CACHE_CONTROL)
                .unwrap(),
            "no-store",
            "a growing playlist must never be cached"
        );
        let body = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        assert_eq!(&body[..], b"#EXTM3U\n#EXT-X-PLAYLIST-TYPE:VOD\n");

        // The rendition SEGMENTS remain on the immutable segment path.
        let seg = state
            .sessions
            .asset_path(&session_id, "audio_1_00000.ts")
            .await
            .unwrap();
        std::fs::write(&seg, "seg").unwrap();
        let app3 = router(state.clone());
        let resp = app3
            .oneshot(
                HttpRequest::builder()
                    .uri(format!(
                        "/api/transcode/session/{session_id}/audio_1_00000.ts"
                    ))
                    .header("user-agent", "AppleCoreMedia/1.0.0 (Apple TV)")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(axum::http::header::CACHE_CONTROL)
                .unwrap(),
            "public, max-age=31536000, immutable",
            "written-once rendition segments stay immutable"
        );

        state.sessions.stop(&session_id).await;
    }

    #[tokio::test]
    async fn native_init_segment_waits_for_ffmpeg_to_write_it() {
        // AVPlayer asked for init.mp4 0.7s into a resumed Wonka session, got an
        // instant 404, never asked again, and retried an undecodable segment
        // 25 times a second.
        let tmp = tempfile::tempdir().unwrap();
        let state = state_with(
            &tmp,
            Caps {
                max_total: 4,
                max_cpu: 4,
            },
            PrincipalMode::Off,
        );
        let resp = router(state.clone())
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/transcode/grant")
                    .header("content-type", "application/json")
                    .body(Body::from(grant_body(&h264_file())))
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        let v: Value = serde_json::from_slice(&body).unwrap();
        let session_id = v["sessionId"].as_str().unwrap().to_string();
        let init = state
            .sessions
            .asset_path(&session_id, "init.mp4")
            .await
            .unwrap();
        let _ = std::fs::remove_file(&init);
        let writer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(600)).await;
            std::fs::write(&init, "init").unwrap();
        });

        let resp = router(state.clone())
            .oneshot(
                HttpRequest::builder()
                    .uri(format!("/api/transcode/session/{session_id}/init.mp4"))
                    .header("user-agent", "AppleCoreMedia/1.0.0 (Apple TV)")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        writer.await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        assert_eq!(&body[..], b"init");

        state.sessions.stop(&session_id).await;
    }

    #[tokio::test]
    async fn an_empty_segment_is_not_served_as_media() {
        // What ffmpeg leaves on a full scratch disk. A 200 carries a one-year
        // immutable cache header, so the browser would keep the empty body.
        let tmp = tempfile::tempdir().unwrap();
        let caps = Caps {
            max_total: 4,
            max_cpu: 4,
        };
        let state = state_with(&tmp, caps, PrincipalMode::Off);
        let app = router(state.clone());
        let body = serde_json::from_str(&grant_body(&h264_file())).unwrap();
        let grant = grant_json(&app, body).await;
        let id = grant["sessionId"].as_str().unwrap();
        let segment = state.sessions.asset_path(id, "seg_00007.ts").await.unwrap();
        std::fs::write(&segment, "").unwrap();
        let uri = format!("/api/transcode/session/{id}/seg_00007.ts");
        assert_eq!(get(&app, uri.clone()).await.0, StatusCode::NOT_FOUND);
        std::fs::write(&segment, "seg").unwrap();
        assert_eq!(get(&app, uri).await.0, StatusCode::OK);
    }

    #[tokio::test]
    async fn segment_route_rejects_traversal() {
        let tmp = tempfile::tempdir().unwrap();
        let state = state_with(
            &tmp,
            Caps {
                max_total: 4,
                max_cpu: 4,
            },
            PrincipalMode::Off,
        );
        let app = router(state.clone());
        let resp = app
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/transcode/grant")
                    .header("content-type", "application/json")
                    .body(Body::from(grant_body(&h264_file())))
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        let v: Value = serde_json::from_slice(&body).unwrap();
        let session_id = v["sessionId"].as_str().unwrap().to_string();

        // A %2e%2e%2f-decoded traversal name must 404, never escape the dir.
        let app2 = router(state.clone());
        let resp = app2
            .oneshot(
                HttpRequest::builder()
                    .uri(format!(
                        "/api/transcode/session/{session_id}/..%2f..%2fetc%2fpasswd"
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        state.sessions.stop(&session_id).await;
    }

    #[tokio::test]
    async fn heartbeat_is_200_for_live_session_404_for_dead() {
        let tmp = tempfile::tempdir().unwrap();
        let state = state_with(
            &tmp,
            Caps {
                max_total: 4,
                max_cpu: 4,
            },
            PrincipalMode::Off,
        );
        let app = router(state.clone());
        let resp = app
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/transcode/grant")
                    .header("content-type", "application/json")
                    .body(Body::from(grant_body(&h264_file())))
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        let v: Value = serde_json::from_slice(&body).unwrap();
        let session_id = v["sessionId"].as_str().unwrap().to_string();

        let heartbeat = |sid: String| {
            let state = state.clone();
            async move {
                router(state)
                    .oneshot(
                        HttpRequest::builder()
                            .method("POST")
                            .uri(format!("/api/transcode/session/{sid}/heartbeat"))
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap()
            }
        };

        let live = heartbeat(session_id.clone()).await;
        assert_eq!(live.status(), StatusCode::OK);

        // Once the session is gone, heartbeat must say so — a 200 here left
        // the client heart-beating a reaped session forever.
        state.sessions.stop(&session_id).await;
        let dead = heartbeat(session_id).await;
        assert_eq!(dead.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn a_stop_from_one_of_two_devices_leaves_the_session_for_the_other() {
        // 2026-12-26: a second device of one account was granted a film an
        // Apple TV was already playing. Identical grants share a session, so
        // both held the same id, and the second device's stop ended the film
        // on the TV. A stop gives up one device's hold; the last one ends it.
        let tmp = tempfile::tempdir().unwrap();
        let state = state_with(
            &tmp,
            Caps {
                max_total: 4,
                max_cpu: 4,
            },
            PrincipalMode::Off,
        );
        let post = |uri: String, body: Body| {
            let state = state.clone();
            async move {
                let resp = router(state)
                    .oneshot(
                        HttpRequest::builder()
                            .method("POST")
                            .uri(uri)
                            .header("content-type", "application/json")
                            .body(body)
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                let status = resp.status();
                let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024)
                    .await
                    .unwrap();
                let v: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
                (status, v)
            }
        };
        let grant = || {
            post(
                "/api/transcode/grant".into(),
                Body::from(grant_body(&h264_file())),
            )
        };
        let (_, tv) = grant().await;
        let (_, phone) = grant().await;
        let sid = tv["sessionId"].as_str().unwrap().to_string();
        assert_eq!(
            phone["sessionId"], tv["sessionId"],
            "identical grants share one session"
        );
        let stop = format!("/api/transcode/session/{sid}/stop");

        let (status, _) = post(stop.clone(), Body::empty()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            state.sessions.len().await,
            1,
            "the other device is still playing it"
        );
        assert_eq!(state.sessions.limiter().active().0, 1);
        let (status, _) = post(
            format!("/api/transcode/session/{sid}/heartbeat"),
            Body::empty(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "its heartbeat still lands");

        let (status, _) = post(stop, Body::empty()).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            state.sessions.is_empty().await,
            "the last device's stop ends the session"
        );
        assert_eq!(
            state.sessions.limiter().active(),
            (0, 0),
            "and frees its slot at once"
        );
    }

    /// Mint a verifiable internal-principal Bearer for `sub`/`role` — the same
    /// shape media-core's `mint_transcoder_principal` produces.
    fn mint(secret: &str, sub: &str, role: &str) -> String {
        let now = chrono_now();
        let claims = InternalClaims {
            iss: "eex".into(),
            sub: sub.into(),
            role: role.into(),
            auth_mode: "plex".into(),
            server_id: "srv".into(),
            device_id: None,
            req_id: "req-test".into(),
            iat: now,
            exp: now + 60,
        };
        emerald_contracts::internal_principal::encrypt_with_secret(secret.as_bytes(), &claims)
    }

    const TEST_SECRET: &str = "a-secret";

    fn enforce_state(tmp: &tempfile::TempDir) -> AppState {
        let mut state = state_with(
            tmp,
            Caps {
                max_total: 4,
                max_cpu: 4,
            },
            PrincipalMode::Enforce,
        );
        state.internal_principal_secret = Some(Arc::new(TEST_SECRET.into()));
        state
    }

    async fn authed(state: &AppState, method: &str, uri: &str, bearer: &str) -> Response {
        let mut builder = HttpRequest::builder()
            .method(method)
            .uri(uri)
            .header("authorization", format!("Bearer {bearer}"));
        let body = if method == "POST" && uri.ends_with("/grant") {
            builder = builder.header("content-type", "application/json");
            Body::from(grant_body(&h264_file()))
        } else {
            Body::empty()
        };
        router(state.clone())
            .oneshot(builder.body(body).unwrap())
            .await
            .unwrap()
    }

    /// [`mint`] for a user whose request came from the paired device `device`:
    /// the gateway puts the device token's id in the principal and media-core
    /// re-mints it unchanged.
    fn mint_on_device(sub: &str, device: &str) -> String {
        let now = chrono_now();
        let claims = InternalClaims {
            iss: "eex".into(),
            sub: sub.into(),
            role: "user".into(),
            auth_mode: "plex".into(),
            server_id: "srv".into(),
            device_id: Some(device.into()),
            req_id: "req-test".into(),
            iat: now,
            exp: now + 60,
        };
        emerald_contracts::internal_principal::encrypt_with_secret(TEST_SECRET.as_bytes(), &claims)
    }

    /// POST `uri` as `bearer`; a grant asks for the test film from `start_secs`.
    async fn post_as(
        state: &AppState,
        uri: &str,
        bearer: &str,
        start_secs: Option<u64>,
    ) -> (StatusCode, Value) {
        let body = start_secs.map_or_else(Body::empty, |start_secs| {
            let mut grant: Value = serde_json::from_str(&grant_body(&h264_file())).unwrap();
            grant["start_secs"] = json!(start_secs);
            Body::from(grant.to_string())
        });
        post_body_as(state, uri, bearer, body).await
    }

    async fn post_body_as(
        state: &AppState,
        uri: &str,
        bearer: &str,
        body: Body,
    ) -> (StatusCode, Value) {
        let req = HttpRequest::builder()
            .method("POST")
            .uri(uri)
            .header("authorization", format!("Bearer {bearer}"))
            .header("content-type", "application/json")
            .body(body)
            .unwrap();
        let resp = router(state.clone()).oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    #[tokio::test]
    async fn a_phone_repair_cannot_replace_the_tv_copy_on_the_same_account() {
        let tmp = tempfile::tempdir().unwrap();
        let state = enforce_state(&tmp);
        let tv = mint_on_device("plex:42", "01TV");
        let phone = mint_on_device("plex:42", "01PHONE");
        let play = async |device: &str, repair: bool| {
            let mut request = recovery_request();
            if repair {
                request["force_reencode"] = json!(true);
            }
            let (status, grant) = post_body_as(
                &state,
                "/api/transcode/grant",
                device,
                Body::from(request.to_string()),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{grant}");
            if repair {
                assert!(grant["plan"]["video"]["EncodeH264"].is_object());
            } else {
                assert_eq!(grant["plan"]["video"], "Copy");
            }
            grant["sessionId"].as_str().unwrap().to_owned()
        };
        let tv_copy = play(&tv, false).await;
        let phone_copy = play(&phone, false).await;
        assert_ne!(tv_copy, phone_copy);
        let fixed = play(&phone, true).await;
        assert_ne!(fixed, phone_copy);
        assert!(!state.sessions.heartbeat(&phone_copy).await);
        assert!(state.sessions.heartbeat(&tv_copy).await);
        assert_eq!(state.sessions.limiter().active(), (2, 1));
        state.sessions.stop(&fixed).await;
        assert!(state.sessions.heartbeat(&tv_copy).await);
        state.sessions.stop(&tv_copy).await;
        assert!(state.sessions.is_empty().await);
    }

    #[tokio::test]
    async fn another_device_of_the_account_is_granted_a_session_of_its_own() {
        // 2026-12-26: a phone granted the film an Apple TV was playing either
        // shared the TV's session (same offset and caps) or replaced it
        // (anything else), which ended the film on the TV. The principal
        // names the paired device, and reuse and supersede stay within it.
        let tmp = tempfile::tempdir().unwrap();
        let state = enforce_state(&tmp);
        let tv = mint_on_device("plex:42", "01TV");
        let phone = mint_on_device("plex:42", "01PHONE");
        let grant = "/api/transcode/grant";
        let sid = |v: &Value| v["sessionId"].as_str().unwrap().to_string();
        let heartbeat = |sid: &str| format!("/api/transcode/session/{sid}/heartbeat");

        let (status, on_tv) = post_as(&state, grant, &tv, Some(0)).await;
        assert_eq!(status, StatusCode::OK);
        let (status, on_phone) = post_as(&state, grant, &phone, Some(0)).await;
        assert_eq!(status, StatusCode::OK);
        assert_ne!(
            sid(&on_phone),
            sid(&on_tv),
            "an identical grant is not shared"
        );

        // The phone resumes elsewhere: that replaces the phone's session only.
        let (status, resumed) = post_as(&state, grant, &phone, Some(40)).await;
        assert_eq!(status, StatusCode::OK);
        assert_ne!(sid(&resumed), sid(&on_tv));
        assert_eq!(state.sessions.len().await, 2, "one session per device");
        let (status, _) = post_as(&state, &heartbeat(&sid(&on_tv)), &tv, None).await;
        assert_eq!(status, StatusCode::OK, "the TV's session plays on");
        let (status, _) = post_as(&state, &heartbeat(&sid(&on_phone)), &phone, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "the phone's old one is gone");

        // The same device asking again is still handed its own session.
        let (_, again) = post_as(&state, grant, &tv, Some(0)).await;
        assert_eq!(sid(&again), sid(&on_tv));

        // The phone's stop ends the phone's session and nothing else.
        let stop = format!("/api/transcode/session/{}/stop", sid(&resumed));
        let (status, _) = post_as(&state, &stop, &phone, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(state.sessions.len().await, 1);
        let (status, _) = post_as(&state, &heartbeat(&sid(&on_tv)), &tv, None).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn a_second_device_with_no_slot_free_is_told_busy_and_the_first_plays_on() {
        // One slot in the house. The second device's grant used to take it by
        // superseding the first device's session; it now gets the ordinary
        // 503 transcoder_busy and the first device keeps its film.
        let tmp = tempfile::tempdir().unwrap();
        let mut state = state_with(
            &tmp,
            Caps {
                max_total: 1,
                max_cpu: 1,
            },
            PrincipalMode::Enforce,
        );
        state.internal_principal_secret = Some(Arc::new(TEST_SECRET.into()));
        let tv = mint_on_device("plex:42", "01TV");
        let phone = mint_on_device("plex:42", "01PHONE");
        let grant = "/api/transcode/grant";

        let (status, on_tv) = post_as(&state, grant, &tv, Some(0)).await;
        assert_eq!(status, StatusCode::OK);
        let sid = on_tv["sessionId"].as_str().unwrap();
        let (status, refused) = post_as(&state, grant, &phone, Some(40)).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(refused["error"], "transcoder_busy");
        assert_eq!(state.sessions.len().await, 1);
        let heartbeat = format!("/api/transcode/session/{sid}/heartbeat");
        let (status, _) = post_as(&state, &heartbeat, &tv, None).await;
        assert_eq!(status, StatusCode::OK, "the TV's session plays on");

        // The TV itself resuming elsewhere still takes over its own slot.
        let (status, resumed) = post_as(&state, grant, &tv, Some(40)).await;
        assert_eq!(status, StatusCode::OK);
        assert_ne!(resumed["sessionId"], on_tv["sessionId"]);
        assert_eq!(state.sessions.len().await, 1);
    }

    #[tokio::test]
    async fn session_ops_enforce_owner_or_admin() {
        // Sessions are bound to the VERIFIED principal at grant time; stop/
        // seek/heartbeat from a different non-admin sub must 403, the owner and
        // an admin must succeed. (Regression: the layer used to discard the
        // verified claims, so any authenticated caller could stop anyone's
        // playback by id.)
        let tmp = tempfile::tempdir().unwrap();
        let state = enforce_state(&tmp);
        let owner_tok = mint(TEST_SECRET, "plex:42", "user");
        let intruder_tok = mint(TEST_SECRET, "plex:99", "user");
        let admin_tok = mint(TEST_SECRET, "plex:1", "admin");

        let resp = authed(&state, "POST", "/api/transcode/grant", &owner_tok).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        let v: Value = serde_json::from_slice(&body).unwrap();
        let sid = v["sessionId"].as_str().unwrap().to_string();

        // A different (non-admin) sub is locked out of every session op.
        for (method, uri) in [
            ("POST", format!("/api/transcode/session/{sid}/heartbeat")),
            ("POST", format!("/api/transcode/session/{sid}/seek?to=30")),
            ("POST", format!("/api/transcode/session/{sid}/stop")),
        ] {
            let resp = authed(&state, method, &uri, &intruder_tok).await;
            assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{uri}");
        }
        assert_eq!(
            state.sessions.len().await,
            1,
            "intruder stop must be a no-op"
        );

        // The owner can heartbeat and seek their own session.
        let resp = authed(
            &state,
            "POST",
            &format!("/api/transcode/session/{sid}/heartbeat"),
            &owner_tok,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let resp = authed(
            &state,
            "POST",
            &format!("/api/transcode/session/{sid}/seek?to=30"),
            &owner_tok,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);

        // An admin may stop anyone's session.
        let resp = authed(
            &state,
            "POST",
            &format!("/api/transcode/session/{sid}/stop"),
            &admin_tok,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(state.sessions.is_empty().await);
    }

    #[tokio::test]
    async fn an_admin_stop_of_someone_elses_session_ends_it_for_every_device() {
        // The owner's own stop gives up one device's hold. An admin stopping
        // another member's session means to end it, however many devices of
        // that member are on it.
        let tmp = tempfile::tempdir().unwrap();
        let state = enforce_state(&tmp);
        let owner_tok = mint(TEST_SECRET, "plex:42", "user");
        let admin_tok = mint(TEST_SECRET, "plex:1", "admin");
        let mut sid = String::new();
        for _ in 0..2 {
            let resp = authed(&state, "POST", "/api/transcode/grant", &owner_tok).await;
            let body = axum::body::to_bytes(resp.into_body(), 64 * 1024)
                .await
                .unwrap();
            let v: Value = serde_json::from_slice(&body).unwrap();
            sid = v["sessionId"].as_str().unwrap().to_string();
        }
        assert_eq!(state.sessions.len().await, 1, "both grants share a session");
        let stop = format!("/api/transcode/session/{sid}/stop");

        let resp = authed(&state, "POST", &stop, &owner_tok).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(state.sessions.len().await, 1, "one device left, one plays");
        // The second device comes back, so two hold it again.
        authed(&state, "POST", "/api/transcode/grant", &owner_tok).await;
        assert_eq!(state.sessions.len().await, 1);

        let resp = authed(&state, "POST", &stop, &admin_tok).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(state.sessions.is_empty().await);
    }

    #[tokio::test]
    async fn manifest_and_segment_reads_enforce_owner_or_admin() {
        // Regression: stop/seek/heartbeat were owner-bound but the manifest
        // and segment GETs were not — any authenticated principal who knew a
        // session id could read someone else's library-derived media bytes.
        // Same fail-closed posture as the other session ops: wrong sub 403,
        // owner 200, admin 200.
        let tmp = tempfile::tempdir().unwrap();
        let state = enforce_state(&tmp);
        let owner_tok = mint(TEST_SECRET, "plex:42", "user");
        let intruder_tok = mint(TEST_SECRET, "plex:99", "user");
        let admin_tok = mint(TEST_SECRET, "plex:1", "admin");

        let resp = authed(&state, "POST", "/api/transcode/grant", &owner_tok).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        let v: Value = serde_json::from_slice(&body).unwrap();
        let sid = v["sessionId"].as_str().unwrap().to_string();

        // Wait for the stub to have written the playlist + first segment.
        let seg = state
            .sessions
            .asset_path(&sid, "seg_00000.ts")
            .await
            .unwrap();
        // Generous bound: under a full-workspace `cargo test` the stub shell can
        // take >2s to start, which used to surface as a spurious authz 404.
        for _ in 0..1000 {
            if stub_wrote(&seg) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(seg.exists(), "stub never wrote seg_00000.ts");

        let manifest_uri = format!("/api/transcode/session/{sid}/index.m3u8");
        let segment_uri = format!("/api/transcode/session/{sid}/seg_00000.ts");

        // A different (non-admin) sub must not read the media.
        for uri in [&manifest_uri, &segment_uri] {
            let resp = authed(&state, "GET", uri, &intruder_tok).await;
            assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{uri}");
        }
        // The owner streams their own session.
        for uri in [&manifest_uri, &segment_uri] {
            let resp = authed(&state, "GET", uri, &owner_tok).await;
            assert_eq!(resp.status(), StatusCode::OK, "{uri}");
        }
        // Admins may read any session.
        for uri in [&manifest_uri, &segment_uri] {
            let resp = authed(&state, "GET", uri, &admin_tok).await;
            assert_eq!(resp.status(), StatusCode::OK, "{uri}");
        }

        state.sessions.stop(&sid).await;
    }

    #[tokio::test]
    async fn session_list_is_scoped_to_owner_for_non_admins() {
        let tmp = tempfile::tempdir().unwrap();
        let state = enforce_state(&tmp);
        let owner_tok = mint(TEST_SECRET, "plex:42", "user");
        let other_tok = mint(TEST_SECRET, "plex:99", "user");
        let admin_tok = mint(TEST_SECRET, "plex:1", "admin");

        let resp = authed(&state, "POST", "/api/transcode/grant", &owner_tok).await;
        assert_eq!(resp.status(), StatusCode::OK);

        let count = |tok: String| {
            let state = state.clone();
            async move {
                let resp = authed(&state, "GET", "/api/transcode/sessions", &tok).await;
                assert_eq!(resp.status(), StatusCode::OK);
                let body = axum::body::to_bytes(resp.into_body(), 64 * 1024)
                    .await
                    .unwrap();
                let v: Value = serde_json::from_slice(&body).unwrap();
                v["sessions"].as_array().unwrap().len()
            }
        };

        assert_eq!(count(owner_tok).await, 1, "owner sees their session");
        assert_eq!(count(other_tok).await, 0, "stranger sees nothing");
        assert_eq!(count(admin_tok).await, 1, "admin sees everything");
    }

    #[tokio::test]
    async fn session_list_redacts_server_paths_for_non_admin_owners() {
        // Regression: the owner-scoped inventory serialized the full
        // SessionInfo, leaking the server-container filesystem path
        // (manifest_path) and operator telemetry to any authenticated user.
        // Owners get id/kind/media_id/position only; admins keep full detail.
        let tmp = tempfile::tempdir().unwrap();
        let state = enforce_state(&tmp);
        let owner_tok = mint(TEST_SECRET, "plex:42", "user");
        let admin_tok = mint(TEST_SECRET, "plex:1", "admin");

        let resp = authed(&state, "POST", "/api/transcode/grant", &owner_tok).await;
        assert_eq!(resp.status(), StatusCode::OK);

        let list = |tok: String| {
            let state = state.clone();
            async move {
                let resp = authed(&state, "GET", "/api/transcode/sessions", &tok).await;
                assert_eq!(resp.status(), StatusCode::OK);
                let body = axum::body::to_bytes(resp.into_body(), 64 * 1024)
                    .await
                    .unwrap();
                let v: Value = serde_json::from_slice(&body).unwrap();
                v["sessions"].as_array().unwrap().clone()
            }
        };

        let own = list(owner_tok).await;
        assert_eq!(own.len(), 1);
        let entry = own[0].as_object().unwrap();
        // The sanitized projection: exactly these fields, nothing else.
        for key in ["session_id", "media_kind", "media_id", "position_secs"] {
            assert!(entry.contains_key(key), "owner view must keep {key}");
        }
        for key in ["manifest_path", "sub", "owner", "restarts"] {
            assert!(
                !entry.contains_key(key),
                "owner view must NOT leak {key}: {entry:?}"
            );
        }
        assert_eq!(entry["media_kind"], "movie");
        assert_eq!(entry["media_id"], 7);

        // Admins keep the full operational detail, paths included.
        let admin = list(admin_tok).await;
        let entry = admin[0].as_object().unwrap();
        assert!(entry.contains_key("manifest_path"), "{entry:?}");
        assert!(entry.contains_key("owner"), "{entry:?}");
    }

    #[tokio::test]
    async fn enforce_mode_rejects_missing_principal() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = state_with(
            &tmp,
            Caps {
                max_total: 4,
                max_cpu: 4,
            },
            PrincipalMode::Enforce,
        );
        state.internal_principal_secret = Some(Arc::new("a-secret".into()));
        let app = router(state);
        let resp = app
            .oneshot(
                HttpRequest::builder()
                    .uri("/api/transcode/sessions")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn sessions_inventory_lists_active() {
        let tmp = tempfile::tempdir().unwrap();
        let state = state_with(
            &tmp,
            Caps {
                max_total: 4,
                max_cpu: 4,
            },
            PrincipalMode::Off,
        );
        // Start one via grant.
        let app = router(state.clone());
        let _ = app
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/transcode/grant")
                    .header("content-type", "application/json")
                    .body(Body::from(grant_body(&h264_file())))
                    .unwrap(),
            )
            .await
            .unwrap();

        let app2 = router(state.clone());
        let resp = app2
            .oneshot(
                HttpRequest::builder()
                    .uri("/api/transcode/sessions")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["active"], 1);
        assert_eq!(v["sessions"].as_array().unwrap().len(), 1);
    }

    // ── every subtitle track of a title ─────────────────────────────────────

    /// A stub for the multi-track tests. A pass whose outputs are WebVTT
    /// files is the subtitle extraction: after `extract_delay_secs` every
    /// output gets one cue naming the stream mapped before it, and the call is
    /// counted in `<dir>/sub_calls`. Anything else is the live pipeline.
    fn write_multi_subtitle_stub(dir: &std::path::Path, extract_delay_secs: u32) -> String {
        let path = dir.join("ffmpeg_multi_stub.sh");
        let script = format!(
            "#!/bin/sh\n\
             for a in \"$@\"; do last=\"$a\"; done\n\
             case \"$last\" in *.vtt|*.vtt.partial)\n\
               echo \"$@\" >> '{calls}'\n\
               sleep {extract_delay_secs}\n\
               map=''; prev=''\n\
               for a in \"$@\"; do\n\
                 if [ \"$prev\" = '-map' ]; then map=\"$a\"; fi\n\
                 case \"$a\" in *.vtt|*.vtt.partial)\n\
                   printf 'WEBVTT\\n\\n00:00:01.000 --> 00:00:02.000\\nstream %s\\n' \"$map\" > \"$a\";;\n\
                 esac\n\
                 prev=\"$a\"\n\
               done\n\
               exit 0;;\n\
             esac\n\
             d=$(dirname \"$last\")\n\
             mkdir -p \"$d\"\n\
             printf '#EXTM3U\\n' > \"$last\"\n\
             printf 'seg' > \"$d/seg_00000.ts\"\n\
             sleep 30\n",
            calls = dir.join("sub_calls").display(),
        );
        std::fs::write(&path, script).unwrap();
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).unwrap();
        path.to_string_lossy().into_owned()
    }

    fn subtitle_passes(dir: &std::path::Path) -> usize {
        std::fs::read_to_string(dir.join("sub_calls"))
            .map(|s| s.lines().count())
            .unwrap_or(0)
    }

    /// State over [`write_multi_subtitle_stub`], and a real (tiny) source file
    /// so the subtitle cache can key on it.
    fn multi_subtitle_state(tmp: &tempfile::TempDir, extract_delay_secs: u32) -> AppState {
        std::fs::write(tmp.path().join("movie.mkv"), b"source bytes").unwrap();
        AppState {
            sessions: SessionManager::new(
                Limiter::new(Caps {
                    max_total: 4,
                    max_cpu: 4,
                }),
                write_multi_subtitle_stub(tmp.path(), extract_delay_secs),
                tmp.path().join("sessions"),
                HwEncoder::VideoToolbox,
            ),
            principal_mode: PrincipalMode::Off,
            internal_principal_secret: None,
            langid: LangId::default(),
            subtext: Subtext::new("ffmpeg", f64::INFINITY),
            subtitle_tools: SubtitleTools::default(),
        }
    }

    /// Three text streams (one forced, one SDH) and an image stream.
    const MULTI_TRACKS: &str = r#"[
        {"index":2,"codec":"subrip","language":"eng","forced":false},
        {"index":3,"codec":"subrip","language":"spa","forced":true},
        {"index":4,"codec":"hdmv_pgs_subtitle","language":"eng","forced":false},
        {"index":5,"codec":"ass","language":"eng","title":"English SDH","forced":false}
    ]"#;

    fn multi_subtitle_file(tmp: &tempfile::TempDir) -> MediaFileRow {
        let mut file = h264_file();
        file.path = tmp.path().join("movie.mkv").to_string_lossy().into_owned();
        file.subtitle_tracks_json = MULTI_TRACKS.into();
        file
    }

    async fn native_get(app: &Router, uri: String) -> (StatusCode, String) {
        let resp = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .uri(uri)
                    .header("user-agent", "AppleCoreMedia/1.0.0 (Apple TV)")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status();
        let body = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    async fn post_json(app: &Router, uri: &str, body: Value) -> (StatusCode, Value) {
        let resp = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri(uri)
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 256 * 1024)
            .await
            .unwrap();
        let value = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
        (status, value)
    }

    /// Poll the session's track list until its extraction has finished.
    async fn settled_subtitles(app: &Router, sid: &str) -> Value {
        for _ in 0..1000 {
            let (status, _, body) =
                get(app, format!("/api/transcode/session/{sid}/subtitles")).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            let list: Value = serde_json::from_str(&body).unwrap();
            if list["pending"] == false {
                return list;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("the subtitle extraction never finished");
    }

    // The history this guards: subtitles muxed into the live output held the
    // first video segment open (13 s against 4.5 s), and a native player will
    // not start while a rendition it selected is missing (1264e248).
    #[tokio::test]
    async fn first_play_does_not_wait_for_extraction_and_advertises_no_missing_track() {
        let tmp = tempfile::tempdir().unwrap();
        // The extraction takes far longer than the test: nothing below may
        // depend on it.
        let state = multi_subtitle_state(&tmp, 30);
        let app = router(state.clone());

        let asked = std::time::Instant::now();
        let v = grant_json(
            &app,
            serde_json::from_str(&grant_body(&multi_subtitle_file(&tmp))).unwrap(),
        )
        .await;
        let grant_took = asked.elapsed();
        let sid = v["sessionId"].as_str().unwrap().to_string();

        assert!(
            grant_took < std::time::Duration::from_secs(5),
            "the grant waited on the 30 s extraction: {grant_took:?}"
        );
        assert_eq!(v["subtitles"], json!([]), "nothing is ready yet");
        assert_eq!(
            v["subtitlesUrl"],
            format!("/api/transcode/session/{sid}/subtitles")
        );
        // Older clients still get their one track, exactly as before.
        assert_eq!(
            v["subtitle"],
            json!({
                "url": format!("/api/transcode/session/{sid}/subtitles.vtt"),
                "language": "spa",
                "forced": true,
            })
        );

        // The live pipeline is up while the extraction is still running.
        let seg = state
            .sessions
            .asset_path(&sid, "seg_00000.ts")
            .await
            .unwrap();
        for _ in 0..1000 {
            if seg.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(seg.exists(), "the first segment did not wait for subtitles");

        let (status, _, body) = get(&app, format!("/api/transcode/session/{sid}/subtitles")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap(),
            json!({ "subtitles": [], "pending": true })
        );
        for missing in ["subs/emb-2.vtt", "subs/emb-3.vtt", "subs_emb-2.m3u8"] {
            let (status, _, _) = get(&app, format!("/api/transcode/session/{sid}/{missing}")).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{missing}");
        }

        let (status, master) =
            native_get(&app, format!("/api/transcode/session/{sid}/index.m3u8")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            !master.contains("TYPE=SUBTITLES") && !master.contains("SUBTITLES=\"subs\""),
            "a rendition that is not written yet blocks AVPlayer at 0:00: {master}"
        );
        assert!(master.contains("media.m3u8"), "{master}");

        state.sessions.stop(&sid).await;
    }

    #[tokio::test]
    async fn tracks_extracted_after_the_grant_are_listed_served_and_advertised() {
        let tmp = tempfile::tempdir().unwrap();
        let state = multi_subtitle_state(&tmp, 0);
        let app = router(state.clone());
        let v = grant_json(
            &app,
            serde_json::from_str(&grant_body(&multi_subtitle_file(&tmp))).unwrap(),
        )
        .await;
        let sid = v["sessionId"].as_str().unwrap().to_string();

        let list = settled_subtitles(&app, &sid).await;

        assert_eq!(subtitle_passes(tmp.path()), 1, "one pass for all streams");
        let url = |key: &str| format!("/api/transcode/session/{sid}/subs/{key}.vtt");
        assert_eq!(
            list["subtitles"],
            json!([
                { "key": "emb-2", "url": url("emb-2"), "language": "eng", "title": null,
                  "forced": false, "sdh": false, "source": "embedded", "shifted": false },
                { "key": "emb-5", "url": url("emb-5"), "language": "eng", "title": "English SDH",
                  "forced": false, "sdh": true, "source": "embedded", "shifted": false },
                { "key": "emb-3", "url": url("emb-3"), "language": "spa", "title": null,
                  "forced": true, "sdh": false, "source": "embedded", "shifted": false },
            ]),
            "the image stream (index 4) is not a text track"
        );

        for index in [2, 3, 5] {
            let (status, ctype, body) = get(&app, url(&format!("emb-{index}"))).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(ctype, "text/vtt");
            assert!(body.contains(&format!("stream 0:{index}")), "{body}");
        }
        // The single-track file is the forced stream, as the grant said.
        let (status, _, body) =
            get(&app, format!("/api/transcode/session/{sid}/subtitles.vtt")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("stream 0:3"), "{body}");

        let (status, master) =
            native_get(&app, format!("/api/transcode/session/{sid}/index.m3u8")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            master.matches("#EXT-X-MEDIA:TYPE=SUBTITLES").count(),
            3,
            "{master}"
        );
        assert_eq!(master.matches("DEFAULT=NO").count(), 3, "{master}");
        for line in [
            "NAME=\"English\",LANGUAGE=\"eng\",AUTOSELECT=YES,DEFAULT=NO,FORCED=NO,URI=\"subs_emb-2.m3u8\"",
            "NAME=\"Spanish (Forced)\",LANGUAGE=\"spa\",AUTOSELECT=YES,DEFAULT=NO,FORCED=YES,URI=\"subs_emb-3.m3u8\"",
            "NAME=\"English SDH\",LANGUAGE=\"eng\",AUTOSELECT=YES,DEFAULT=NO,FORCED=NO,CHARACTERISTICS=\"public.accessibility.describes-music-and-sound\",URI=\"subs_emb-5.m3u8\"",
        ] {
            assert!(master.contains(line), "{line}\n{master}");
        }
        assert!(master.contains("SUBTITLES=\"subs\""), "{master}");
        for key in ["emb-2", "emb-3", "emb-5"] {
            let (status, playlist) = native_get(
                &app,
                format!("/api/transcode/session/{sid}/subs_{key}.m3u8"),
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            assert!(
                playlist.contains(&format!("\nsubs/{key}.vtt\n")),
                "{playlist}"
            );
            assert!(playlist.ends_with("#EXT-X-ENDLIST\n"), "{playlist}");
        }

        state.sessions.stop(&sid).await;
    }

    #[tokio::test]
    async fn a_prepared_file_has_every_track_in_place_when_the_grant_returns() {
        let tmp = tempfile::tempdir().unwrap();
        let state = multi_subtitle_state(&tmp, 0);
        let app = router(state.clone());
        let file = multi_subtitle_file(&tmp);

        // The nightly pass.
        let (status, summary) = post_json(
            &app,
            "/api/transcode/subtitles/prepare",
            json!({
                "path": file.path,
                "subtitle_tracks": serde_json::from_str::<Value>(MULTI_TRACKS).unwrap(),
                "generate": false,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{summary}");
        let keys: Vec<&str> = summary["tracks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["key"].as_str().unwrap())
            .collect();
        assert_eq!(keys, ["emb-2", "emb-3", "emb-5"]);
        assert_eq!(summary["tracks"][1]["source"], "embedded");
        assert_eq!(summary["tracks"][1]["language"], "spa");
        assert_eq!(summary["tracks"][1]["cues"], 1);
        assert_eq!(summary["tracks"][1]["sync"]["status"], "unchecked");
        assert!(summary["seconds"].is_number());
        assert!(!summary.to_string().contains("WEBVTT"), "no cue bodies");
        assert_eq!(subtitle_passes(tmp.path()), 1);

        // Playback: everything is there the moment the grant answers.
        let v = grant_json(&app, serde_json::from_str(&grant_body(&file)).unwrap()).await;
        let sid = v["sessionId"].as_str().unwrap().to_string();
        let listed: Vec<&str> = v["subtitles"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["key"].as_str().unwrap())
            .collect();
        assert_eq!(listed, ["emb-2", "emb-5", "emb-3"]);
        for track in v["subtitles"].as_array().unwrap() {
            let (status, _, body) = get(&app, track["url"].as_str().unwrap().to_string()).await;
            assert_eq!(status, StatusCode::OK, "{track}");
            assert!(body.starts_with("WEBVTT"), "{body}");
        }
        let (status, _, legacy) =
            get(&app, format!("/api/transcode/session/{sid}/subtitles.vtt")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(legacy.contains("stream 0:3"), "{legacy}");
        assert!(
            !legacy.contains("X-TIMESTAMP-MAP"),
            "web <track> must not get MPEGTS timestamp map: {legacy}"
        );
        // Native AppleCoreMedia clients on MPEG-TS sessions get the 1.4 s
        // X-TIMESTAMP-MAP header on both prepared tracks and legacy sidecar.
        let (st_native_track, native_track) =
            native_get(&app, format!("/api/transcode/session/{sid}/subs/emb-2.vtt")).await;
        assert_eq!(st_native_track, StatusCode::OK);
        assert!(
            native_track.contains("X-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:126000"),
            "{native_track}"
        );
        let (st_native_legacy, native_legacy) =
            native_get(&app, format!("/api/transcode/session/{sid}/subtitles.vtt")).await;
        assert_eq!(st_native_legacy, StatusCode::OK);
        assert!(
            native_legacy.contains("X-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:126000"),
            "{native_legacy}"
        );
        let (_, _, list) = get(&app, format!("/api/transcode/session/{sid}/subtitles")).await;
        assert_eq!(
            serde_json::from_str::<Value>(&list).unwrap()["pending"],
            false
        );

        let asked = std::time::Instant::now();
        let (_, master) =
            native_get(&app, format!("/api/transcode/session/{sid}/index.m3u8")).await;
        assert_eq!(master.matches("TYPE=SUBTITLES").count(), 3, "{master}");
        assert!(
            asked.elapsed() < std::time::Duration::from_secs(2),
            "a master with ready tracks does not wait"
        );
        assert_eq!(
            subtitle_passes(tmp.path()),
            1,
            "a prepared file is not extracted again"
        );

        state.sessions.stop(&sid).await;
    }

    #[tokio::test]
    async fn the_track_route_serves_only_keys_the_session_published() {
        let tmp = tempfile::tempdir().unwrap();
        let state = multi_subtitle_state(&tmp, 0);
        let app = router(state.clone());
        let v = grant_json(
            &app,
            serde_json::from_str(&grant_body(&multi_subtitle_file(&tmp))).unwrap(),
        )
        .await;
        let sid = v["sessionId"].as_str().unwrap().to_string();
        settled_subtitles(&app, &sid).await;
        // Files that exist in the session dir but are not tracks.
        let seg = state
            .sessions
            .asset_path(&sid, "seg_00000.ts")
            .await
            .unwrap();
        for _ in 0..1000 {
            if seg.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        std::fs::write(seg.with_file_name("sub_emb-9.vtt"), "WEBVTT\n").unwrap();

        for bad in [
            "emb-2",
            "emb-2.srt",
            "EMB-2.vtt",
            "emb_2.vtt",
            "emb-9.vtt",
            "emb-4.vtt",
            "-.vtt",
            ".vtt",
            "..%2Findex.m3u8",
            "..%2Fsubtitles.vtt",
            "%2E%2E%2Fseg_00000.ts.vtt",
            "seg_00000.ts",
            "emb-2.vtt%00",
            "emb-2%2F..%2Femb-3.vtt",
        ] {
            let (status, _, body) =
                get(&app, format!("/api/transcode/session/{sid}/subs/{bad}")).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{bad}: {body}");
        }
        let (status, _, _) =
            get(&app, "/api/transcode/session/tx:nope/subs/emb-2.vtt".into()).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _, _) = get(&app, "/api/transcode/session/tx:nope/subtitles".into()).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        state.sessions.stop(&sid).await;
    }

    #[tokio::test]
    async fn subtitle_list_and_tracks_enforce_owner_or_admin() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = multi_subtitle_state(&tmp, 0);
        state.principal_mode = PrincipalMode::Enforce;
        state.internal_principal_secret = Some(Arc::new(TEST_SECRET.into()));
        let app = router(state.clone());
        let owner = mint(TEST_SECRET, "plex:42", "user");
        let intruder = mint(TEST_SECRET, "plex:99", "user");
        let admin = mint(TEST_SECRET, "plex:1", "admin");
        let call =
            |method: &'static str, uri: String, bearer: Option<String>, body: Option<String>| {
                let app = app.clone();
                async move {
                    let mut req = HttpRequest::builder().method(method).uri(uri);
                    if let Some(bearer) = bearer {
                        req = req.header("authorization", format!("Bearer {bearer}"));
                    }
                    let req = match body {
                        Some(body) => req
                            .header("content-type", "application/json")
                            .body(Body::from(body))
                            .unwrap(),
                        None => req.body(Body::empty()).unwrap(),
                    };
                    let resp = app.oneshot(req).await.unwrap();
                    let status = resp.status();
                    let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024)
                        .await
                        .unwrap();
                    (status, String::from_utf8_lossy(&bytes).into_owned())
                }
            };

        let (status, body) = call(
            "POST",
            "/api/transcode/grant".into(),
            Some(owner.clone()),
            Some(grant_body(&multi_subtitle_file(&tmp))),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let sid = serde_json::from_str::<Value>(&body).unwrap()["sessionId"]
            .as_str()
            .unwrap()
            .to_string();
        let list_uri = format!("/api/transcode/session/{sid}/subtitles");
        for _ in 0..1000 {
            let (_, body) = call("GET", list_uri.clone(), Some(owner.clone()), None).await;
            if serde_json::from_str::<Value>(&body).unwrap()["pending"] == false {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let uris = [
            list_uri,
            format!("/api/transcode/session/{sid}/subs/emb-2.vtt"),
            format!("/api/transcode/session/{sid}/subs_emb-2.m3u8"),
        ];

        for uri in &uris {
            let (status, _) = call("GET", uri.clone(), None, None).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri}");
            let (status, _) = call("GET", uri.clone(), Some(intruder.clone()), None).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{uri}");
            let (status, _) = call("GET", uri.clone(), Some(owner.clone()), None).await;
            assert_eq!(status, StatusCode::OK, "{uri}");
            let (status, _) = call("GET", uri.clone(), Some(admin.clone()), None).await;
            assert_eq!(status, StatusCode::OK, "{uri}");
        }
        // The internal routes sit behind the same principal gate.
        for uri in ["prepare", "tracks", "track"] {
            let (status, _) = call(
                "POST",
                format!("/api/transcode/subtitles/{uri}"),
                None,
                Some(json!({ "path": "/x", "key": "emb-2" }).to_string()),
            )
            .await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri}");
        }

        state.sessions.stop(&sid).await;
    }

    #[tokio::test]
    async fn prepare_runs_one_file_at_a_time_and_only_inside_the_media_roots() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = tmp.path().join("lib");
        std::fs::create_dir_all(&lib).unwrap();
        let mut state = multi_subtitle_state(&tmp, 0);
        state.sessions = state.sessions.with_media_roots(vec![lib.clone()]);
        let app = router(state.clone());
        std::fs::write(lib.join("in.mkv"), b"x").unwrap();
        let body = |path: &std::path::Path| {
            json!({
                "path": path,
                "subtitle_tracks": [{ "index": 2, "codec": "subrip", "language": "eng" }],
                "audio_index": 1,
                "generate": true,
                "language": "eng",
            })
        };
        let uri = "/api/transcode/subtitles/prepare";

        let (status, v) = post_json(&app, uri, body(&tmp.path().join("movie.mkv"))).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(v["error"], "source_path_forbidden");
        let (status, v) = post_json(&app, uri, json!({ "path": " " })).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(v["error"], "empty_path");
        let (status, v) = post_json(&app, uri, body(&lib.join("gone.mkv"))).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(v["error"], "source_missing");
        assert_eq!(subtitle_passes(tmp.path()), 0, "none of those ran ffmpeg");

        let held = state.sessions.try_subprep_slot().expect("free slot");
        let (status, v) = post_json(&app, uri, body(&lib.join("in.mkv"))).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(v["error"], "subprep_busy");
        drop(held);

        let (status, v) = post_json(&app, uri, body(&lib.join("in.mkv"))).await;
        assert_eq!(status, StatusCode::OK, "{v}");
        assert_eq!(v["tracks"][0]["key"], "emb-2");
        let (status, _) = post_json(&app, uri, body(&lib.join("in.mkv"))).await;
        assert_eq!(status, StatusCode::OK, "the slot is released after a run");
    }

    #[tokio::test]
    async fn a_direct_play_title_gets_its_cached_tracks_and_a_quick_pass_on_a_miss() {
        let tmp = tempfile::tempdir().unwrap();
        let state = multi_subtitle_state(&tmp, 0);
        let app = router(state.clone());
        let mut file = multi_subtitle_file(&tmp);
        file.container = Some("mp4".into());
        file.video_codec = Some("h264".into());
        let tracks: Value = serde_json::from_str(MULTI_TRACKS).unwrap();
        let ask = |extract: bool| json!({ "path": file.path, "subtitle_tracks": tracks, "extract": extract });
        let uri = "/api/transcode/subtitles/tracks";

        // Never prepared: an empty list, and nothing is started unasked.
        let (status, v) = post_json(&app, uri, ask(false)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            v,
            json!({ "tracks": [], "complete": false, "pending": false })
        );
        let v = grant_json(&app, serde_json::from_str(&grant_body(&file)).unwrap()).await;
        assert_eq!(v["directPlay"], true);
        assert_eq!(v["subtitles"], json!([]));
        assert_eq!(subtitle_passes(tmp.path()), 0);

        // Asked to extract: answers at once, the pass runs detached.
        let (_, v) = post_json(&app, uri, ask(true)).await;
        assert_eq!(v["pending"], true);
        let mut listed = Value::Null;
        for _ in 0..1000 {
            (_, listed) = post_json(&app, uri, ask(true)).await;
            if listed["pending"] == false {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(subtitle_passes(tmp.path()), 1, "one pass, never repeated");
        assert_eq!(listed["complete"], false);
        let keys: Vec<&str> = listed["tracks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["key"].as_str().unwrap())
            .collect();
        assert_eq!(keys, ["emb-2", "emb-5", "emb-3"]);
        assert_eq!(listed["tracks"][1]["sdh"], true);
        assert!(listed["tracks"][0].get("vtt").is_none());

        // The cue text, by key.
        let track = "/api/transcode/subtitles/track";
        let (status, v) =
            post_json(&app, track, json!({ "path": file.path, "key": "emb-3" })).await;
        assert_eq!(status, StatusCode::OK);
        assert!(v.as_str().unwrap().contains("stream 0:3"), "{v}");
        for bad in ["emb-9", "../x", "EMB-3", ""] {
            let (status, _) =
                post_json(&app, track, json!({ "path": file.path, "key": bad })).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{bad}");
        }

        // And the direct-play grant now lists them, beside the media bytes.
        let v = grant_json(&app, serde_json::from_str(&grant_body(&file)).unwrap()).await;
        assert_eq!(v["directPlay"], true);
        assert_eq!(v["subtitles"].as_array().unwrap().len(), 3);
        assert_eq!(
            v["subtitles"][2],
            json!({
                "key": "emb-3", "url": "/api/media/stream/movie/7/subs/emb-3.vtt",
                "language": "spa", "title": null, "forced": true, "sdh": false,
                "source": "embedded", "shifted": false,
            })
        );
    }

    #[tokio::test]
    async fn direct_play_subtitle_lookups_stay_inside_the_media_roots() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = tmp.path().join("lib");
        std::fs::create_dir_all(&lib).unwrap();
        let mut state = multi_subtitle_state(&tmp, 0);
        state.sessions = state.sessions.with_media_roots(vec![lib]);
        let app = router(state);
        let outside = tmp.path().join("movie.mkv");

        for (uri, body) in [
            (
                "/api/transcode/subtitles/tracks",
                json!({ "path": outside, "extract": true,
                        "subtitle_tracks": [{ "index": 2, "codec": "subrip" }] }),
            ),
            (
                "/api/transcode/subtitles/track",
                json!({ "path": outside, "key": "emb-2" }),
            ),
        ] {
            let (status, v) = post_json(&app, uri, body).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{uri}");
            assert_eq!(v["error"], "source_path_forbidden");
        }
        assert_eq!(subtitle_passes(tmp.path()), 0);
    }

    #[tokio::test]
    async fn subtitles_tracks_request_ocr_gates_route_status_and_direct_polling() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = tmp.path().join("lib");
        std::fs::create_dir_all(&lib).unwrap();
        let film = lib.join("feature.mkv");
        std::fs::File::create(&film)
            .unwrap()
            .set_len(33 * 1024 * 1024)
            .unwrap();
        let ffmpeg = tmp.path().join("ocr_ffmpeg.sh");
        let tesseract = tmp.path().join("ocr_tesseract.sh");
        std::fs::write(&ffmpeg, "#!/bin/sh\nexec sleep 10\n").unwrap();
        std::fs::write(
            &tesseract,
            "#!/bin/sh\ncase \" $* \" in *\" --list-langs \"*) printf 'List of available languages (1):\\neng\\n'; exit 0;; esac\nexit 1\n",
        )
        .unwrap();
        for bin in [&ffmpeg, &tesseract] {
            let mut perms = std::fs::metadata(bin).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(bin, perms).unwrap();
        }
        let mut state = multi_subtitle_state(&tmp, 0);
        state.sessions = state
            .sessions
            .with_media_roots(vec![lib])
            .with_quick_play_ocr_for_test();
        state.subtitle_tools.ocr = Some(crate::subs::ocr::OcrTools {
            ffmpeg_bin: ffmpeg.to_string_lossy().into_owned(),
            tesseract_bin: Some(tesseract.to_string_lossy().into_owned()),
            threads: 1,
            background: None,
        });
        let app = router(state.clone());
        let uri = "/api/transcode/subtitles/tracks";
        let pgs = json!([{ "index": 2, "codec": "hdmv_pgs_subtitle", "language": "eng", "forced": true }]);

        // Outside root stays forbidden.
        let (status, v) = post_json(
            &app,
            uri,
            json!({ "path": tmp.path().join("outside.mkv"), "subtitle_tracks": pgs, "request_ocr": true }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(v["error"], "source_path_forbidden");

        // Inactive playback returns 409 and never marks a fake direct viewer.
        let req_ocr =
            json!({ "path": film, "subtitle_tracks": pgs, "extract": false, "request_ocr": true });
        for _ in 0..2 {
            let (status, v) = post_json(&app, uri, req_ocr.clone()).await;
            assert_eq!(status, StatusCode::CONFLICT);
            assert_eq!(v["error"], "playback_inactive");
        }

        // Direct-play poll records viewer, refuses >32 MiB auto quick OCR.
        let poll = json!({ "path": film, "subtitle_tracks": pgs, "extract": true });
        let (status, v) = post_json(&app, uri, poll.clone()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(v["pending"], false);

        // Explicit on-demand starts once; direct poll now reports pending: true.
        let (status, v) = post_json(&app, uri, req_ocr.clone()).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(v, json!({ "pending": true, "picture_read": "pending" }));
        let (status, v) = post_json(&app, uri, req_ocr.clone()).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(v, json!({ "pending": true, "picture_read": "pending" }));
        let (status, v) = post_json(&app, uri, poll).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(v["pending"], true);

        // Explicit server off returns 409 picture_read_disabled.
        let mut off_state = state.clone();
        off_state.sessions = off_state.sessions.with_play_ocr(None);
        let (status, v) = post_json(&router(off_state), uri, req_ocr.clone()).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(v["error"], "picture_read_disabled");

        // Enforced principals keep direct-play watchers isolated per member,
        // including admins, and never mix with unverified entries.
        let film2 = film.with_file_name("feature2.mkv");
        std::fs::File::create(&film2)
            .unwrap()
            .set_len(33 * 1024 * 1024)
            .unwrap();
        let mut enforced = state;
        enforced.principal_mode = PrincipalMode::Enforce;
        enforced.internal_principal_secret = Some(Arc::new(TEST_SECRET.into()));
        let auth_app = router(enforced);
        let alice = mint(TEST_SECRET, "plex:alice", "user");
        let bob = mint(TEST_SECRET, "plex:bob", "user");
        let admin = mint(TEST_SECRET, "plex:admin", "admin");
        let post_as = |token: &str, body: Value| {
            let app = auth_app.clone();
            let token = token.to_string();
            async move {
                let resp = app
                    .oneshot(
                        HttpRequest::builder()
                            .method("POST")
                            .uri(uri)
                            .header("content-type", "application/json")
                            .header("authorization", format!("Bearer {token}"))
                            .body(Body::from(body.to_string()))
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                let st = resp.status();
                let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024)
                    .await
                    .unwrap();
                (st, serde_json::from_slice::<Value>(&bytes).unwrap())
            }
        };
        let poll2 = json!({ "path": film2, "subtitle_tracks": pgs, "extract": true });
        let req2 =
            json!({ "path": film2, "subtitle_tracks": pgs, "extract": false, "request_ocr": true });
        for verified in [&alice, &admin] {
            let (st, v) = post_as(verified, req_ocr.clone()).await;
            assert_eq!(st, StatusCode::CONFLICT);
            assert_eq!(v["error"], "playback_inactive");
        }
        let (st, v) = post_as(&alice, poll2).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(v["pending"], false);
        for other in [&bob, &admin] {
            let (st, v) = post_as(other, req2.clone()).await;
            assert_eq!(st, StatusCode::CONFLICT);
            assert_eq!(v["error"], "playback_inactive");
        }
        let (st, v) = post_as(&alice, req2).await;
        assert_eq!(st, StatusCode::ACCEPTED);
        assert_eq!(v, json!({ "pending": true, "picture_read": "pending" }));
    }

    /// Real-media coverage of the short-audio decision (ffprobe + ffmpeg, and
    /// mkvpropedit to forge a stale header). `cargo test -p transcoder
    /// --features requires-ffmpeg`; skips when a tool is missing.
    #[cfg(feature = "requires-ffmpeg")]
    mod short_audio_real_media {
        use super::*;
        use crate::args::{HwEncoder, ffmpeg_args};
        use crate::plan::{AudioOp, plan_transcode};
        use media_core::models::AudioTrack;
        use std::path::{Path as FsPath, PathBuf};
        use std::process::Command;

        fn runnable(bin: &str, arg: &str) -> bool {
            Command::new(bin)
                .arg(arg)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
        }

        /// 6 s of H.264 (a keyframe every second) with `audio_secs` of AAC.
        fn fixture(dir: &FsPath, name: &str, audio_secs: u32) -> PathBuf {
            let out = dir.join(name);
            let status = Command::new("ffmpeg")
                .args([
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                ])
                .arg("testsrc=size=320x240:rate=24:duration=6")
                .args(["-f", "lavfi", "-i"])
                .arg(format!("sine=frequency=440:duration={audio_secs}"))
                .args([
                    "-c:v",
                    "libx264",
                    "-preset",
                    "ultrafast",
                    "-pix_fmt",
                    "yuv420p",
                ])
                .args(["-g", "24", "-c:a", "aac"])
                .arg(&out)
                .status()
                .expect("spawn ffmpeg to build the fixture");
            assert!(status.success(), "ffmpeg failed to build the fixture");
            out
        }

        /// Overwrite the audio track's DURATION statistics tag, as a remux
        /// that does not recompute it leaves behind.
        fn claim_audio_duration(file: &FsPath, duration: &str) {
            let xml = file.with_extension("tags.xml");
            std::fs::write(
                &xml,
                format!(
                    "<?xml version=\"1.0\"?>\n<Tags><Tag><Simple><Name>DURATION</Name>\
                     <String>{duration}</String></Simple></Tag></Tags>\n"
                ),
            )
            .unwrap();
            let status = Command::new("mkvpropedit")
                .arg(file)
                .arg("--tags")
                .arg(format!("track:a1:{}", xml.display()))
                .stdout(std::process::Stdio::null())
                .status()
                .expect("spawn mkvpropedit");
            assert!(status.success(), "mkvpropedit failed to write the tag");
        }

        fn row(path: &FsPath) -> MediaFileRow {
            let audio = vec![AudioTrack {
                index: 1,
                codec: Some("aac".into()),
                channels: Some(1),
                language: Some("eng".into()),
                title: None,
            }];
            MediaFileRow {
                id: 1,
                path: path.to_string_lossy().into_owned(),
                size_bytes: 1_000_000,
                mtime: "0".into(),
                container: Some("matroska".into()),
                duration_secs: Some(6),
                video_codec: Some("h264".into()),
                video_height: Some(240),
                video_profile: Some("high".into()),
                video_codec_tag: None,
                hdr_format: None,
                audio_tracks_json: serde_json::to_string(&audio).unwrap(),
                subtitle_tracks_json: "[]".into(),
                scanned_at: "0".into(),
            }
        }

        fn web_caps() -> ClientCaps {
            ClientCaps {
                containers: vec!["mp4".into()],
                video_codecs: vec!["h264".into()],
                max_height: Some(1080),
                ..ClientCaps::default()
            }
        }

        /// Run the production argv for `plan` from `start_secs` and return the
        /// audio packet count of each segment it wrote.
        fn audio_packets_per_segment(
            plan: &TranscodePlan,
            input: &FsPath,
            dir: &FsPath,
            start_secs: u64,
        ) -> Vec<usize> {
            std::fs::create_dir_all(dir).unwrap();
            let argv = ffmpeg_args(
                plan,
                &input.to_string_lossy(),
                &dir.to_string_lossy(),
                start_secs,
                HwEncoder::Cpu,
            );
            let out = Command::new("ffmpeg").args(&argv).output().unwrap();
            assert!(
                out.status.success(),
                "ffmpeg rejected the argv: {argv:?}\n{}",
                String::from_utf8_lossy(&out.stderr)
            );
            let mut segs: Vec<PathBuf> = std::fs::read_dir(dir)
                .unwrap()
                .filter_map(|e| Some(e.ok()?.path()))
                .filter(|p| p.extension().is_some_and(|x| x == "ts"))
                .collect();
            segs.sort();
            assert!(!segs.is_empty(), "no segment was written");
            segs.iter()
                .map(|seg| {
                    let out = Command::new("ffprobe")
                        .args(["-v", "error", "-select_streams", "a"])
                        .args(["-show_entries", "packet=pts_time", "-of", "csv=p=0"])
                        .arg(seg)
                        .output()
                        .unwrap();
                    String::from_utf8_lossy(&out.stdout)
                        .lines()
                        .filter(|l| !l.trim().is_empty())
                        .count()
                })
                .collect()
        }

        fn tools_missing(test: &str, need_mkvpropedit: bool) -> bool {
            let ok = runnable("ffmpeg", "-version")
                && runnable("ffprobe", "-version")
                && (!need_mkvpropedit || runnable("mkvpropedit", "--version"));
            if !ok {
                eprintln!("SKIP {test}: ffmpeg/ffprobe/mkvpropedit not runnable");
            }
            !ok
        }

        /// Rig case `a-audio-shorter-mkv`, through the real probes: the header
        /// is right, no packet follows, the plan is padded.
        #[tokio::test]
        async fn really_short_audio_is_confirmed_and_padded() {
            if tools_missing("really_short_audio_is_confirmed_and_padded", false) {
                return;
            }
            let tmp = tempfile::tempdir().unwrap();
            let file = fixture(tmp.path(), "short.mkv", 2);
            let (row, caps) = (row(&file), web_caps());
            let mut plan = plan_transcode(&row, &caps);
            let short = pad_confirmed_short_audio(
                "ffmpeg",
                &file.to_string_lossy(),
                &mut plan,
                &row,
                &caps,
            )
            .await
            .expect("2 s of audio under 6 s of video must be padded");
            assert_eq!(short.stream_index, 1);
            // Not exact seconds: where a stream "ends" depends on the muxer
            // that wrote the file. ffmpeg 5.1 (production) tags this fixture
            // 6.023 s / 2.023 s, ffmpeg 6.1 6.000 s / 2.0xx s. What matters
            // is what comes out.
            let TranscodePlan::Transcode {
                audio:
                    AudioOp::EncodeAacPadded {
                        audio_end_secs,
                        pad_to_secs,
                        ..
                    },
                ..
            } = &plan
            else {
                panic!("expected a padded AAC re-encode, got {plan:?}");
            };
            assert_eq!(*audio_end_secs, 2, "{short:?}");
            assert_eq!(*pad_to_secs, 6, "{short:?}");

            let out = tmp.path().join("s");
            let counts = audio_packets_per_segment(&plan, &file, &out, 0);
            // Sound in every segment (2 s of 48 kHz AAC is ~94 frames)...
            assert!(counts.iter().all(|n| *n >= 60), "{counts:?}");
            // ...ending within a second of the picture.
            let playlist = out.join("index.m3u8");
            let audio_end = last_packet_secs(&playlist, "a:0");
            let video_end = last_packet_secs(&playlist, "v:0");
            assert!(
                (audio_end - video_end).abs() <= 1.0,
                "audio ends at {audio_end}, video at {video_end}"
            );
        }

        /// Largest packet pts (seconds) of one stream of `file`.
        fn last_packet_secs(file: &FsPath, stream: &str) -> f64 {
            let out = Command::new("ffprobe")
                .args(["-v", "error", "-select_streams", stream])
                .args(["-show_entries", "packet=pts_time", "-of", "csv=p=0"])
                .arg(file)
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .filter_map(|l| l.trim().trim_end_matches(',').parse::<f64>().ok())
                .fold(f64::MIN, f64::max)
        }

        /// A DURATION tag left stale (2 s claimed, 6 s real). Acting on the
        /// tag alone would re-encode the track and, on a resume past 2 s, drop
        /// it. The packet read must overrule the tag: today's plan, with audio.
        #[tokio::test]
        async fn stale_short_duration_tag_keeps_the_plan_and_the_audio() {
            if tools_missing(
                "stale_short_duration_tag_keeps_the_plan_and_the_audio",
                true,
            ) {
                return;
            }
            let tmp = tempfile::tempdir().unwrap();
            let file = fixture(tmp.path(), "stale.mkv", 6);
            claim_audio_duration(&file, "00:00:02.000000000");
            let path = file.to_string_lossy().into_owned();
            // The forged header really does claim a short track.
            let ends = probe_stream_ends("ffmpeg", &path).await;
            assert_eq!(ends.audio.get(&1).copied(), Some(2.0), "{ends:?}");

            let (row, caps) = (row(&file), web_caps());
            let today = plan_transcode(&row, &caps);
            assert!(short_primary_audio(&today, &row, &ends).is_some());
            let mut plan = today.clone();
            assert_eq!(
                pad_confirmed_short_audio("ffmpeg", &path, &mut plan, &row, &caps).await,
                None
            );
            assert_eq!(plan, today, "a stale tag must not change the plan");

            // From the start, and resumed after the claimed end: audio in
            // every segment either way.
            for start in [0, 4] {
                let dir = tmp.path().join(format!("s{start}"));
                let counts = audio_packets_per_segment(&plan, &file, &dir, start);
                assert!(
                    counts.iter().all(|n| *n > 0),
                    "start {start}: audio packets per segment {counts:?}"
                );
            }
        }
    }

    mod reencode_grants {
        use super::*;

        // ── Opt-in HEVC re-encode (TRANSCODER_REENCODE_CODECS) through the grant ──

        /// 4K H.264 in mkv: over every test client's 1080p `max_height`, so the
        /// video is RE-ENCODED whatever the client decodes.
        fn four_k_grant(caps: Value, media_id: i64) -> String {
            let mut file = h264_file();
            file.video_codec = Some("h264".into());
            file.video_height = Some(2160);
            json!({
                "file": file,
                "caps": caps,
                "media_kind": "movie",
                "media_id": media_id,
                "sub": "plex:42",
                "start_secs": 0
            })
            .to_string()
        }

        async fn post_grant(app: axum::Router, body: String) -> Value {
            let resp = app
                .oneshot(
                    HttpRequest::builder()
                        .method("POST")
                        .uri("/api/transcode/grant")
                        .header("content-type", "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let body = axum::body::to_bytes(resp.into_body(), 64 * 1024)
                .await
                .unwrap();
            serde_json::from_slice(&body).unwrap()
        }

        async fn native_get(app: axum::Router, uri: String) -> String {
            let resp = app
                .oneshot(
                    HttpRequest::builder()
                        .uri(uri)
                        .header("user-agent", "AppleCoreMedia/1.0.0 (Apple TV)")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let body = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
                .await
                .unwrap();
            String::from_utf8(body.to_vec()).unwrap()
        }

        fn hevc_fmp4_caps() -> Value {
            json!({
                "containers": ["mp4"],
                "video_codecs": ["h264", "hevc"],
                "max_height": 1080,
                "hls_fmp4_hevc": true,
                "native_hls": true
            })
        }

        #[tokio::test]
        async fn grant_reencodes_to_h264_mpegts_while_the_flag_is_off() {
            // The default policy: even a client advertising fMP4 HEVC gets the
            // H.264 MPEG-TS re-encode it always got.
            let tmp = tempfile::tempdir().unwrap();
            let state = state_with(
                &tmp,
                Caps {
                    max_total: 4,
                    max_cpu: 4,
                },
                PrincipalMode::Off,
            );
            assert!(state.sessions.reencode_policy().codecs.is_empty());
            let v = post_grant(router(state), four_k_grant(hevc_fmp4_caps(), 11)).await;
            assert_eq!(v["plan"]["segment_format"], "mpeg_ts", "{v}");
            assert_eq!(
                v["plan"]["video"]["EncodeH264"]["scale_to_height"], 1080,
                "{v}"
            );
        }

        #[tokio::test]
        async fn grant_reencodes_to_hevc_fmp4_when_enabled_and_the_client_decodes_it() {
            let tmp = tempfile::tempdir().unwrap();
            let mut state = state_with(
                &tmp,
                Caps {
                    max_total: 4,
                    max_cpu: 4,
                },
                PrincipalMode::Off,
            );
            state
                .sessions
                .set_reencode_policy(crate::plan::ReencodePolicy {
                    codecs: vec![crate::plan::VideoCodec::Hevc],
                });
            let app = router(state);

            // A client WITHOUT the fMP4 HEVC bit: unchanged H.264.
            let plain = post_grant(
                app.clone(),
                four_k_grant(
                    json!({ "containers": ["mp4"], "video_codecs": ["h264"], "max_height": 1080 }),
                    12,
                ),
            )
            .await;
            assert_eq!(plain["plan"]["segment_format"], "mpeg_ts", "{plain}");
            assert!(plain["plan"]["video"]["EncodeH264"].is_object(), "{plain}");

            // A client WITH it: HEVC in fMP4.
            let v = post_grant(app.clone(), four_k_grant(hevc_fmp4_caps(), 13)).await;
            assert_eq!(v["plan"]["segment_format"], "fmp4", "{v}");
            assert_eq!(v["plan"]["video"]["Encode"]["codec"], "hevc", "{v}");
            assert_eq!(v["plan"]["video"]["Encode"]["scale_to_height"], 1080, "{v}");

            // The native client's playlists describe that stream: a master that
            // names the codec, and a finite fMP4 VOD media playlist with the init
            // segment map (the title is 100 s: 50 uniform 2 s segments).
            let id = v["sessionId"].as_str().unwrap();
            let base = format!("/api/transcode/session/{id}");
            let media = native_get(app.clone(), format!("{base}/media.m3u8")).await;
            assert!(
                media.starts_with(
                    "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n\
                 #EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-MAP:URI=\"init.mp4\"\n\
                 #EXTINF:2.000000,\nseg_00000.m4s\n"
                ),
                "{media}"
            );
            assert_eq!(media.matches("#EXTINF:2.000000,").count(), 50, "{media}");
            assert!(
                media.ends_with("seg_00049.m4s\n#EXT-X-ENDLIST\n"),
                "{media}"
            );
            let index = native_get(app, format!("{base}/index.m3u8")).await;
            if index.contains("#EXT-X-STREAM-INF") {
                // Trick-play master (TRANSCODER_TRICKPLAY, default on).
                assert!(
                    index.contains("CODECS=\"hvc1.1.6.L123.90,mp4a.40.2\"\nmedia.m3u8\n"),
                    "{index}"
                );
            } else {
                assert_eq!(
                    index, media,
                    "without trick-play the index IS the media list"
                );
            }
        }
    }

    #[tokio::test]
    async fn room_and_original_sessions_never_share_and_each_keeps_its_filters() {
        use media_core::room::{FirGain, FirProbe};
        let tmp = tempfile::tempdir().unwrap();
        let limits = Caps {
            max_total: 4,
            max_cpu: 4,
        };
        let mut unmeasured = state_with(&tmp, limits, PrincipalMode::Off);
        unmeasured.sessions = unmeasured
            .sessions
            .with_fir_probe(FirProbe::new("/nonexistent/ffmpeg"));
        let mut measured = unmeasured.clone();
        measured.sessions = measured
            .sessions
            .with_fir_probe(FirProbe::known(FirGain::new(1.0).unwrap()));
        let app = router(measured);
        let mut file = h264_file();
        file.audio_tracks_json = "[{\"index\":1,\"codec\":\"ac3\",\"channels\":6}]".into();
        // The full size a grant may have: 64 filters of 16384 samples.
        let taps = 16_384;
        let mut filters = vec![0u8; 64 * taps * 4];
        for f in filters.chunks_exact_mut(taps * 4) {
            f[..4].copy_from_slice(&0.01f32.to_le_bytes());
        }
        let pairs: Vec<[usize; 2]> = (0..8).flat_map(|i| (0..8).map(move |o| [i, o])).collect();
        let room = json!({
            "layout": "7.1", "taps": taps, "latency_samples": 100, "pairs": pairs,
            "filters": base64::Engine::encode(
                &base64::engine::general_purpose::STANDARD, &filters),
        });
        let body = |room: Option<&Value>| {
            let mut b = json!({
                "file": file,
                "caps": { "containers": ["mp4"], "video_codecs": ["h264"], "native_hls": true },
                "media_kind": "movie", "media_id": 7, "sub": "u"
            });
            if let Some(room) = room {
                b["room"] = room.clone();
            }
            b
        };
        let dir = |v: &Value| {
            let id = v["sessionId"].as_str().unwrap();
            tmp.path().join("sessions").join(dir_name(id))
        };

        let plain = grant_json(&app, body(None)).await;
        assert!(!dir(&plain).join("room.wav").exists());
        let corrected = grant_json(&app, body(Some(&room))).await;
        assert_ne!(plain["sessionId"], corrected["sessionId"]);
        assert!(corrected["plan"]["audio"]["RoomCorrected"].is_object());
        assert_eq!(corrected["roomCorrected"], true);
        assert!(plain.get("roomCorrected").is_none());
        let wav = std::fs::metadata(dir(&corrected).join("room.wav")).unwrap();
        assert_eq!(wav.len(), 58 + 64 * taps as u64 * 4);
        // The same request again is the same playback; without the profile it
        // is not.
        let again = grant_json(&app, body(Some(&room))).await;
        assert_eq!(again["sessionId"], corrected["sessionId"]);
        let back = grant_json(&app, body(None)).await;
        assert_ne!(back["sessionId"], corrected["sessionId"]);
        assert_eq!(back["plan"], plain["plan"]);

        // Filters that make no sense play the original sound.
        let mut bad = room.clone();
        bad["filters"] = json!("AAAA");
        let v = grant_json(&app, body(Some(&bad))).await;
        for op in ["audio", "video"] {
            assert_eq!(v["plan"][op], plain["plan"][op]);
        }
        assert_eq!(v["roomCorrected"], false);

        // So does an ffmpeg whose afir cannot be measured.
        let v = grant_json(&router(unmeasured), body(Some(&room))).await;
        assert_eq!(v["roomCorrected"], false);
        for op in ["audio", "video"] {
            assert_eq!(v["plan"][op], plain["plan"][op]);
        }
    }

    fn dir_name(id: &str) -> String {
        id.replace(':', "_")
    }
}
