//! Process-wide HTTP client for the outbound transcoder handoff. Built once
//! and reused so each request does not spin up a fresh connection pool.

use super::library::prewarm_next_episode;
use super::room::{RoomStatus, playable_room};
use super::*;
use crate::room::RoomWire;

/// Scoped to the configured transcoder.
pub(super) fn transcoder_http(transcoder_url: &str) -> emerald_fetch::InternalFetcher {
    static CLIENT: std::sync::OnceLock<emerald_fetch::InternalFetcher> = std::sync::OnceLock::new();
    CLIENT
        .get_or_init(|| {
            emerald_fetch::InternalFetcher::builder()
                .timeout(crate::playback_budget::TRANSCODE_GRANT)
                // Never take the principal to wherever a redirect points.
                .no_redirects()
                .build()
                .expect("HTTP client (TLS init)")
        })
        .for_origin(transcoder_url)
}
// ── Playback ────────────────────────────────────────────────────────────

/// Resolve the backing `media_files` row for a `(kind, id)` pair. `movie`
/// and `episode` both carry a `file_id` foreign key into `media_files`.
pub(super) async fn resolve_media_file(
    state: &AppState,
    kind: &str,
    id: i64,
) -> AppResult<MediaFileRow> {
    let file_id: i64 = match kind {
        "movie" => sqlx::query_scalar("SELECT file_id FROM movies WHERE id = ?")
            .bind(id)
            .fetch_optional(&state.db.pool)
            .await?
            .ok_or(AppError::NotFound)?,
        "episode" => sqlx::query_scalar("SELECT file_id FROM episodes WHERE id = ?")
            .bind(id)
            .fetch_optional(&state.db.pool)
            .await?
            .ok_or(AppError::NotFound)?,
        // A track's backing file lives in `tracks.media_file_id`; from here on
        // it flows through the identical media_files → ServeFile range path.
        "track" => sqlx::query_scalar("SELECT media_file_id FROM tracks WHERE id = ?")
            .bind(id)
            .fetch_optional(&state.db.pool)
            .await?
            .ok_or(AppError::NotFound)?,
        // Audiobooks are keyed the same way (same probe, same range path).
        "audiobook" => sqlx::query_scalar("SELECT media_file_id FROM audiobooks WHERE id = ?")
            .bind(id)
            .fetch_optional(&state.db.pool)
            .await?
            .ok_or(AppError::NotFound)?,
        // A YouTube video (ytdl-sub) — the same media_files row and range path.
        "video" => sqlx::query_scalar("SELECT media_file_id FROM youtube_videos WHERE id = ?")
            .bind(id)
            .fetch_optional(&state.db.pool)
            .await?
            .ok_or(AppError::NotFound)?,
        _ => return Err(AppError::BadRequest(format!("unknown media kind: {kind}"))),
    };

    sqlx::query_as::<_, MediaFileRow>(
        "SELECT id, path, size_bytes, mtime, container, duration_secs, video_codec, \
         video_height, video_profile, video_codec_tag, hdr_format, audio_tracks_json, \
         subtitle_tracks_json, scanned_at FROM media_files WHERE id = ?",
    )
    .bind(file_id)
    .fetch_optional(&state.db.pool)
    .await?
    .ok_or(AppError::NotFound)
}

/// Audio (tracks, audiobooks) always direct-plays; video may need ffmpeg.
fn can_transcode(kind: &str) -> bool {
    kind != "track" && kind != "audiobook"
}

const ROOM_REASON: &str = "room correction";

/// The grant body: the client's caps, and a room profile to play through.
#[derive(Debug, Default, Deserialize)]
pub(super) struct GrantBody {
    #[serde(flatten)]
    caps: ClientCaps,
    #[serde(default)]
    room_profile: Option<String>,
    #[serde(default)]
    ordered_progress: bool,
}

pub(super) async fn play_grant(
    State(state): State<AppState>,
    claims: Option<Extension<InternalClaims>>,
    Path((kind, id)): Path<(String, i64)>,
    Query(query): Query<WatchQuery>,
    body: Option<Json<GrantBody>>,
) -> AppResult<Json<Value>> {
    let file = resolve_media_file(&state, &kind, id).await?;
    let GrantBody {
        mut caps,
        room_profile,
        ordered_progress,
    } = body.map(|Json(b)| b).unwrap_or_default();
    let claims = claims.map(|Extension(c)| c);
    // Keep compatible direct playback when no worker can package renditions.
    caps.alt_audio &= state.config.transcoder_url.is_some();
    // Audio always direct-plays (never transcoded); video runs the capability
    // decision against the advertised client caps.
    let (mut direct_play, mut reason) = if !can_transcode(&kind) {
        (true, "audio direct play".to_string())
    } else {
        let decision = capability::decide(&file, &caps);
        (decision.direct_play, decision.reason)
    };
    let mut stream_url = format!("/api/media/stream/{kind}/{id}");
    let room_status = match &room_profile {
        Some(profile) => {
            let room = request_room(&state, &kind, profile, &file, &caps).await;
            if room.is_ok() {
                (direct_play, reason) = (false, ROOM_REASON.to_string());
                stream_url.push_str(&format!("?room_profile={profile}"));
            }
            Some(room.err().unwrap_or(RoomStatus::Applied))
        }
        None => None,
    };

    // Autoplay-next: warm the next episode's keyframes now so its first play scrubs
    // too (best-effort, fire-and-forget; no-op for movies / the last episode).
    if kind == "episode" {
        tokio::spawn(prewarm_next_episode(state.clone(), claims.clone(), id));
    }

    let mut answer = json!({
        "directPlay": direct_play,
        "transcoderRequired": !direct_play,
        "reason": reason,
        "file": {
            "container": file.container,
            "duration_secs": file.duration_secs,
            "video_codec": file.video_codec,
            "video_codec_tag": file.video_codec_tag,
            "video_height": file.video_height,
            "hdr_format": file.hdr_format,
            "audio_tracks": file.audio_tracks(),
            "subtitle_tracks": file.subtitle_tracks(),
        },
        "streamUrl": stream_url,
    });
    if ordered_progress && can_transcode(&kind) && (claims.is_some() || query.sub.is_some()) {
        let sub = acting_sub(&claims, query.sub, &state.config.principal_mode)?;
        answer["watchEpoch"] = json!(super::watch::reserve_epoch(&state, &sub, &kind, id).await?);
    }
    if let Some(status) = room_status {
        answer["room_correction"] = json!(status);
    }
    Ok(Json(answer))
}

/// [`playable_room`] for a title of any kind; music has no correction.
async fn request_room(
    state: &AppState,
    kind: &str,
    profile: &str,
    file: &MediaFileRow,
    caps: &ClientCaps,
) -> Result<RoomWire, RoomStatus> {
    if !can_transcode(kind) {
        return Err(RoomStatus::UnsuitableTrack);
    }
    playable_room(state, profile, file, caps).await
}

/// Optional client capabilities advertised on the stream request as query
/// params, so a GET can carry the same direct-play contract that `play_grant`
/// computes from a JSON body — including `max_bitrate` (bits/second) and the
/// audio/fmp4 fields. All fields are optional; absent caps mean "no
/// constraints advertised" and the file streams directly (back-compat).
/// Absent `audio_codecs`/`aac_max_channels` fall back to the browser-safe
/// defaults `ClientCaps` carries (AAC-only, ≤2ch).
#[derive(Debug, Deserialize, Default)]
pub(super) struct StreamCapsQuery {
    containers: Option<String>,
    video_codecs: Option<String>,
    max_height: Option<i64>,
    max_bitrate: Option<i64>,
    #[serde(default)]
    hdr: bool,
    audio_codecs: Option<String>,
    aac_max_channels: Option<i64>,
    #[serde(default)]
    hls_fmp4_hevc: bool,
    /// Hardware AV1 decode in fMP4 HLS (see [`ClientCaps::hls_fmp4_av1`]);
    /// forwarded to the transcoder grant, never part of the direct-play gate.
    #[serde(default)]
    hls_fmp4_av1: bool,
    /// Native HLS player (AVPlayer) — opt into multi-audio muxing for in-band
    /// language switching. Browser/MSE clients omit it (single English track).
    #[serde(default)]
    native_hls: bool,
    /// hls.js client that switches alternate-audio renditions (see
    /// [`ClientCaps::alt_audio`]); forwarded to the transcoder grant.
    #[serde(default)]
    alt_audio: bool,
    /// Client pipeline applies Dolby Vision RPUs itself — gates DV
    /// direct-play and the transcoder's DV copy passthrough.
    #[serde(default)]
    dolby_vision: bool,
    #[serde(default)]
    start_secs: Option<u64>,
    /// Client explicitly requested buffered (HLS) delivery: bypass the
    /// direct-play decision and hand off to the transcoder, which resolves a
    /// direct-play-eligible file to a lossless copy-remux session.
    #[serde(default)]
    force_transcode: bool,
    /// The player could not decode a copied stream and requested a fresh encode.
    #[serde(default)]
    force_reencode: bool,
    /// Play through this room-correction profile (see `room::playable_room`
    /// for when it is ignored).
    room_profile: Option<String>,
}

impl StreamCapsQuery {
    /// True when the client advertised any capability constraint at all.
    fn advertised(&self) -> bool {
        self.containers.is_some()
            || self.video_codecs.is_some()
            || self.max_height.is_some()
            || self.max_bitrate.is_some()
            || self.hdr
            || self.audio_codecs.is_some()
            || self.aac_max_channels.is_some()
            || self.hls_fmp4_hevc
            || self.dolby_vision
            || self.force_transcode
            || self.force_reencode
    }

    fn to_caps(&self) -> ClientCaps {
        let split = |s: &Option<String>| {
            s.as_deref()
                .map(|v| {
                    v.split(',')
                        .map(str::trim)
                        .filter(|t| !t.is_empty())
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default()
        };
        let defaults = ClientCaps::default();
        ClientCaps {
            containers: split(&self.containers),
            video_codecs: split(&self.video_codecs),
            max_height: self.max_height,
            hdr: self.hdr,
            max_bitrate: self.max_bitrate,
            audio_codecs: match split(&self.audio_codecs) {
                v if v.is_empty() => defaults.audio_codecs,
                v => v,
            },
            aac_max_channels: self.aac_max_channels.unwrap_or(defaults.aac_max_channels),
            hls_fmp4_hevc: self.hls_fmp4_hevc,
            hls_fmp4_av1: self.hls_fmp4_av1,
            native_hls: self.native_hls,
            alt_audio: self.alt_audio,
            dolby_vision: self.dolby_vision,
            // Settled by the grant. A request that reaches the handoff wants a
            // conversion, so the ordinary profile decides it.
            original_file: false,
        }
    }
}

/// Mint a fresh internal-principal Bearer for the media-core → transcoder hop.
///
/// We do NOT forward the caller's inbound token: it has a 60s TTL already partly
/// spent, and media-core only holds the *verified claims* (not a reusable raw
/// Bearer). Instead we re-mint from the verified claims using the same shared
/// `INTERNAL_PRINCIPAL_SECRET` both services hold, with a fresh time window — so
/// the transcoder verifies it identically. Returns `None` when there is no
/// secret or no verified claims (the `Off`-mode dev path, where the transcoder
/// is also `Off` and needs no Bearer).
pub(super) fn mint_transcoder_principal(
    state: &AppState,
    claims: &Option<InternalClaims>,
) -> Option<String> {
    let secret = state.config.internal_principal_secret.as_ref()?;
    let inbound = claims.as_ref()?;
    let now = chrono::Utc::now().timestamp();
    let fresh = InternalClaims {
        iss: inbound.iss.clone(),
        sub: inbound.sub.clone(),
        role: inbound.role.clone(),
        auth_mode: inbound.auth_mode.clone(),
        server_id: inbound.server_id.clone(),
        device_id: inbound.device_id.clone(),
        req_id: format!("mc-tx-{now}"),
        iat: now,
        exp: now + emerald_contracts::internal_principal::DEFAULT_TTL_SECS,
    };
    Some(emerald_contracts::internal_principal::encrypt_with_secret(
        secret.as_bytes(),
        &fresh,
    ))
}

/// Everything the transcoder handoff needs for one transcode-required request,
/// bundled so the call does not balloon into a positional-argument soup.
pub(super) struct TranscodeHandoff<'a> {
    file: &'a MediaFileRow,
    caps: &'a ClientCaps,
    kind: &'a str,
    id: i64,
    claims: &'a Option<InternalClaims>,
    start_secs: u64,
    /// The capability decision reason, echoed back in the grant for the client.
    reason: &'a str,
    /// Forward the client's explicit buffered-delivery request so the
    /// transcoder skips its own DirectPlay short-circuit.
    force_transcode: bool,
    force_reencode: bool,
    /// Room-correction filters to play the sound through, or why the profile
    /// the client named is not applied. `None` when it named none.
    room: Option<Result<RoomWire, RoomStatus>>,
}

impl TranscodeHandoff<'_> {
    /// Build the transcoder `POST /api/transcode/grant` body. The transcoder's
    /// `GrantRequest`/`GrantFile`/`ClientCaps` deserialize from these exact
    /// field names (verified against transcoder/src/routes.rs), so we serialize
    /// by hand — `ClientCaps`/`MediaFileRow` are not symmetrically
    /// `Serialize`/`Deserialize` on this side, but the JSON contract is fixed.
    fn grant_body(&self) -> Value {
        let sub = self
            .claims
            .as_ref()
            .map(|c| c.sub.as_str())
            .unwrap_or_default();
        let mut body = json!({
            "file": {
                // The transcoder's pre-encode play log keys titles on it.
                "id": self.file.id,
                "path": self.file.path,
                "container": self.file.container,
                // size powers the transcoder's source-relative bitrate cap
                // (avg bps = size_bytes * 8 / duration_secs).
                "size_bytes": self.file.size_bytes,
                "duration_secs": self.file.duration_secs,
                "video_codec": self.file.video_codec,
                "video_height": self.file.video_height,
                "video_profile": self.file.video_profile,
                // The transcoder re-runs decide() on this row: without the tag
                // it would call an hev1 file DirectPlay and media-core would
                // refuse that contradictory grant (503).
                "video_codec_tag": self.file.video_codec_tag,
                "hdr_format": self.file.hdr_format,
                "audio_tracks_json": self.file.audio_tracks_json,
                "subtitle_tracks_json": self.file.subtitle_tracks_json,
            },
            "caps": {
                "containers": self.caps.containers,
                "video_codecs": self.caps.video_codecs,
                "max_height": self.caps.max_height,
                "hdr": self.caps.hdr,
                "max_bitrate": self.caps.max_bitrate,
                "audio_codecs": self.caps.audio_codecs,
                "aac_max_channels": self.caps.aac_max_channels,
                "hls_fmp4_hevc": self.caps.hls_fmp4_hevc,
                "hls_fmp4_av1": self.caps.hls_fmp4_av1,
                "alt_audio": self.caps.alt_audio,
                "native_hls": self.caps.native_hls,
                "dolby_vision": self.caps.dolby_vision,
            },
            "media_kind": self.kind,
            "media_id": self.id,
            "sub": sub,
            "start_secs": self.start_secs,
            "force_transcode": self.force_transcode,
        });
        if self.force_reencode {
            body["force_reencode"] = json!(true);
        }
        if let Some(Ok(room)) = &self.room {
            body["room"] = json!(room);
        }
        body
    }
}

/// Hand a transcode-required file off to the M4 transcoder and translate its
/// response into the media-core handoff contract. Returns the JSON grant the
/// client (via the Hono proxy) consumes to start HLS playback.
///
/// A missed deadline (504) is distinct from an unreachable transcoder (503).
pub(super) async fn handoff_to_transcoder(
    state: &AppState,
    transcoder_url: &str,
    handoff: &TranscodeHandoff<'_>,
) -> Result<axum::response::Response, AppError> {
    let claims = handoff.claims;
    let reason = handoff.reason;
    let body = handoff.grant_body();
    let url = format!(
        "{}/api/transcode/grant",
        transcoder_url.trim_end_matches('/')
    );

    let mut request = transcoder_http(transcoder_url).post(&url).json(&body);
    if let Some(bearer) = mint_transcoder_principal(state, claims) {
        request = request.bearer_auth(bearer);
    }

    let resp = match request.send().await {
        Ok(r) => r,
        Err(e) if e.is_timeout() => {
            tracing::warn!(error = %e, "transcoder grant timed out");
            return Err(AppError::TranscodePlanningTimeout);
        }
        Err(e) => {
            tracing::warn!(error = %e, url = %url, "transcoder unreachable; treating as offline");
            return Err(AppError::TranscoderRequired);
        }
    };

    let status = resp.status();
    let payload: Value = match resp.json().await {
        Ok(payload) => payload,
        Err(e) if e.is_timeout() => {
            tracing::warn!(error = %e, "transcoder grant body timed out");
            return Err(AppError::TranscodePlanningTimeout);
        }
        Err(_) => json!({}),
    };

    if status.is_success() {
        // The transcoder echoes directPlay:true only if it somehow disagreed
        // with our decision; we only call it on !direct_play, so on that edge
        // fall back to the 503 path rather than shipping a contradictory grant.
        if payload.get("directPlay").and_then(Value::as_bool) == Some(true) {
            tracing::warn!("transcoder returned directPlay on a transcode-required file; refusing");
            return Err(AppError::TranscoderRequired);
        }
        let session_id = payload.get("sessionId").and_then(Value::as_str);
        let manifest_url = payload
            .get("manifestUrl")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| session_id.map(|s| format!("/api/transcode/session/{s}/index.m3u8")));
        let heartbeat_url = payload
            .get("heartbeatUrl")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| session_id.map(|s| format!("/api/transcode/session/{s}/heartbeat")));
        // Forward the transcoder's sidecar-subtitle descriptor verbatim
        // ({ url, language, forced } | null). Its `url` is a transcoder-relative
        // asset path; the Node grant layer stream-token-wraps it like the
        // manifest before the player loads it as a <track>.
        let subtitle = payload.get("subtitle").cloned().unwrap_or(Value::Null);
        // Every track the session has ready, and where the rest can be found
        // once extracted; forwarded verbatim. Absent from an older transcoder.
        let subtitles = payload
            .get("subtitles")
            .filter(|v| v.is_array())
            .cloned()
            .unwrap_or_else(|| json!([]));
        let subtitles_url = payload.get("subtitlesUrl").cloned().unwrap_or(Value::Null);
        // Title time of the session's first frame; null when unknown.
        let start_secs = payload.get("startSecs").cloned().unwrap_or(Value::Null);
        // The alternate-audio master (alt_audio clients with a multi-audio
        // title), forwarded verbatim; null otherwise.
        let master_url = payload.get("masterUrl").cloned().unwrap_or(Value::Null);

        let mut answer = json!({
            "transcode": true,
            "directPlay": false,
            "sessionId": session_id,
            "manifestUrl": manifest_url,
            "masterUrl": master_url,
            "heartbeatUrl": heartbeat_url,
            "subtitle": subtitle,
            "subtitles": subtitles,
            "subtitlesUrl": subtitles_url,
            "startSecs": start_secs,
            "reason": reason,
        });
        // Only an ordinary stream copy is eligible for the player's decode
        // recovery. Older transcoders may omit the plan entirely.
        if payload["plan"]["video"] == "Copy" {
            answer["videoCopied"] = json!(true);
        }
        if let Some(room) = &handoff.room {
            // The transcoder has the last word on what it plays.
            let status = match room {
                Err(status) => *status,
                Ok(_) if payload.get("roomCorrected") == Some(&json!(true)) => RoomStatus::Applied,
                Ok(_) => RoomStatus::Unavailable,
            };
            answer["room_correction"] = json!(status);
        }
        return Ok(Json(answer).into_response());
    }

    if status == StatusCode::GATEWAY_TIMEOUT && payload["error"] == "transcode_planning_timeout" {
        return Err(AppError::TranscodePlanningTimeout);
    }
    if status == StatusCode::UNSUPPORTED_MEDIA_TYPE
        && payload["error"] == "dolby_vision_unsupported"
    {
        return Err(AppError::DolbyVisionUnsupported);
    }
    // Surface a genuine "all transcode slots busy" as a 503 the client can
    // back off on. Never forward arbitrary upstream error bodies.
    if payload.get("error").and_then(Value::as_str) == Some("transcoder_busy") {
        tracing::info!("transcoder busy at capacity");
        return Ok((
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "transcoder_busy" })),
        )
            .into_response());
    }

    tracing::warn!(status = %status, ?payload, "transcoder grant failed; treating as offline");
    Err(AppError::TranscoderRequired)
}

/// The file behind a `/stream/{kind}/{id}/…` subtitle request, under exactly
/// the checks [`stream_file`] applies to the bytes: a known title, a kind that
/// has subtitles, and a path inside the library roots.
async fn subtitle_source(state: &AppState, kind: &str, id: i64) -> AppResult<MediaFileRow> {
    if !matches!(kind, "movie" | "episode" | "video") {
        return Err(AppError::NotFound);
    }
    let file = resolve_media_file(state, kind, id).await?;
    let allowed_roots = match kind {
        "video" => state.config.youtube_roots.clone(),
        _ => state.config.library_paths(),
    };
    if !path_within_roots(std::path::Path::new(&file.path), &allowed_roots).await {
        return Err(AppError::NotFound);
    }
    Ok(file)
}

/// A subtitle track key as the transcoder mints them: `[a-z0-9-]+`.
fn is_subtitle_key(key: &str) -> bool {
    (1..=64).contains(&key.len())
        && key
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Body size bound for `POST /api/media/subtitles/{kind}/{id}/prepare-picture`.
pub(super) const MAX_PREPARE_PICTURE_BODY_BYTES: usize = 1024;

fn is_json_content_type(headers: &axum::http::HeaderMap) -> bool {
    headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/json"))
}

fn picture_read_json(status: StatusCode, body: Value) -> axum::response::Response {
    (
        status,
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        Json(body),
    )
        .into_response()
}

fn picture_read_error(status: StatusCode, code: &'static str) -> axum::response::Response {
    picture_read_json(status, json!({ "error": code }))
}

fn map_picture_read_reply(status: StatusCode, payload: &Value) -> axum::response::Response {
    match (status, payload.get("error").and_then(Value::as_str)) {
        (StatusCode::ACCEPTED, None)
            if payload.get("pending").and_then(Value::as_bool) == Some(true) =>
        {
            picture_read_json(StatusCode::ACCEPTED, json!({ "pending": true }))
        }
        (StatusCode::OK, None)
            if payload.get("picture_read").and_then(Value::as_str) == Some("ready")
                && payload.get("pending").and_then(Value::as_bool) == Some(false) =>
        {
            picture_read_json(StatusCode::OK, json!({ "pending": false }))
        }
        (StatusCode::CONFLICT, Some("picture_read_disabled")) => {
            picture_read_error(StatusCode::CONFLICT, "picture_read_disabled")
        }
        (StatusCode::CONFLICT, Some("playback_inactive")) => {
            picture_read_error(StatusCode::CONFLICT, "playback_inactive")
        }
        (StatusCode::TOO_MANY_REQUESTS, Some("picture_read_busy")) => {
            picture_read_error(StatusCode::TOO_MANY_REQUESTS, "picture_read_busy")
        }
        (StatusCode::UNPROCESSABLE_ENTITY, Some("picture_read_unavailable")) => {
            picture_read_error(StatusCode::UNPROCESSABLE_ENTITY, "picture_read_unavailable")
        }
        _ => picture_read_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "picture_read_worker_unavailable",
        ),
    }
}

/// `POST /api/media/subtitles/{kind}/{id}/prepare-picture` — explicit member
/// request to read eligible picture subtitles for their active playback.
/// Accepts `{}` only; path and subtitle tracks come exclusively from the
/// resolved database row.
pub(super) async fn prepare_picture_subtitles(
    State(state): State<AppState>,
    Path((kind, id)): Path<(String, i64)>,
    claims: Option<Extension<InternalClaims>>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> AppResult<axum::response::Response> {
    if !is_json_content_type(&headers) {
        return Err(AppError::BadRequest(
            "content-type must be application/json".into(),
        ));
    }
    let Ok(Value::Object(map)) = serde_json::from_slice::<Value>(&body) else {
        return Err(AppError::BadRequest("request body must be {}".into()));
    };
    if !map.is_empty() {
        return Err(AppError::BadRequest("request body must be {}".into()));
    }
    let file = subtitle_source(&state, &kind, id).await?;
    let Some(transcoder_url) = state.config.transcoder_url.as_deref() else {
        return Ok(picture_read_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "picture_read_worker_unavailable",
        ));
    };
    let claims = claims.map(|Extension(c)| c);
    let mut request = transcoder_http(transcoder_url)
        .post(format!(
            "{}/api/transcode/subtitles/tracks",
            transcoder_url.trim_end_matches('/')
        ))
        .json(&json!({
            "path": file.path,
            "subtitle_tracks": file.subtitle_tracks(),
            "extract": false,
            "request_ocr": true,
        }));
    if let Some(bearer) = mint_transcoder_principal(&state, &claims) {
        request = request.bearer_auth(bearer);
    }
    let resp = match request.send().await {
        Ok(resp) => resp,
        Err(e) => {
            tracing::warn!(error = %e, "transcoder unreachable for picture subtitle read");
            return Ok(picture_read_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "picture_read_worker_unavailable",
            ));
        }
    };
    let status = resp.status();
    let Ok(payload) = resp.json::<Value>().await else {
        tracing::warn!(status = %status, "invalid json from transcoder picture subtitle read");
        return Ok(picture_read_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "picture_read_worker_unavailable",
        ));
    };
    Ok(map_picture_read_reply(status, &payload))
}

/// `GET /stream/{kind}/{id}/subtitles` — the prepared subtitle tracks of a
/// title that DIRECT-PLAYS. Such a title has no transcoder session to list its
/// tracks, so they come from the transcoder's subtitle cache, and are served
/// beside the media bytes (`…/subs/{key}.vtt`): the same route prefix, so the
/// gateway applies the same token, membership and rating checks as for the
/// stream itself.
///
/// A title that was never prepared gets its quick extraction started here
/// (detached, in the transcoder) and answers `pending: true` with what exists
/// so far. A transcoder that is absent, slow or failing is an empty list,
/// never an error: subtitles must not stand between a viewer and playback.
pub(super) async fn stream_subtitles(
    State(state): State<AppState>,
    Path((kind, id)): Path<(String, i64)>,
    claims: Option<Extension<InternalClaims>>,
) -> AppResult<Json<Value>> {
    let file = subtitle_source(&state, &kind, id).await?;
    let none = || Json(json!({ "subtitles": [], "pending": false }));
    let Some(transcoder_url) = state.config.transcoder_url.as_deref() else {
        return Ok(none());
    };
    let claims = claims.map(|Extension(c)| c);
    let mut request = transcoder_http(transcoder_url)
        .post(format!(
            "{}/api/transcode/subtitles/tracks",
            transcoder_url.trim_end_matches('/')
        ))
        .json(&json!({
            "path": file.path,
            "subtitle_tracks": file.subtitle_tracks(),
            "extract": true,
        }));
    if let Some(bearer) = mint_transcoder_principal(&state, &claims) {
        request = request.bearer_auth(bearer);
    }
    let listed: Value = match request.send().await {
        Ok(resp) if resp.status().is_success() => resp.json().await.unwrap_or(Value::Null),
        Ok(resp) => {
            tracing::warn!(status = %resp.status(), "transcoder subtitle lookup failed");
            return Ok(none());
        }
        Err(e) => {
            tracing::warn!(error = %e, "transcoder unreachable for subtitle lookup");
            return Ok(none());
        }
    };
    let subtitles: Vec<Value> = listed
        .get("tracks")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|track| {
            let key = track.get("key")?.as_str().filter(|k| is_subtitle_key(k))?;
            let mut entry = track.as_object()?.clone();
            entry.insert(
                "url".into(),
                json!(format!("/api/media/stream/{kind}/{id}/subs/{key}.vtt")),
            );
            Some(Value::Object(entry))
        })
        .collect();
    Ok(Json(json!({
        "subtitles": subtitles,
        "pending": listed.get("pending").and_then(Value::as_bool).unwrap_or(false),
    })))
}

/// `GET /stream/{kind}/{id}/subs/{key}.vtt` — one prepared track of a
/// direct-play title, fetched from the transcoder's cache by the file's path
/// (which never leaves the two services).
pub(super) async fn stream_subtitle_track(
    State(state): State<AppState>,
    Path((kind, id, file_name)): Path<(String, i64, String)>,
    claims: Option<Extension<InternalClaims>>,
) -> AppResult<axum::response::Response> {
    let key = file_name
        .strip_suffix(".vtt")
        .filter(|k| is_subtitle_key(k))
        .ok_or(AppError::NotFound)?;
    let file = subtitle_source(&state, &kind, id).await?;
    let transcoder_url = state
        .config
        .transcoder_url
        .as_deref()
        .ok_or(AppError::NotFound)?;
    let claims = claims.map(|Extension(c)| c);
    let mut request = transcoder_http(transcoder_url)
        .post(format!(
            "{}/api/transcode/subtitles/track",
            transcoder_url.trim_end_matches('/')
        ))
        .json(&json!({ "path": file.path, "key": key }));
    if let Some(bearer) = mint_transcoder_principal(&state, &claims) {
        request = request.bearer_auth(bearer);
    }
    let resp = request.send().await.map_err(|e| {
        tracing::warn!(error = %e, "transcoder unreachable for a subtitle track");
        AppError::NotFound
    })?;
    if !resp.status().is_success() {
        return Err(AppError::NotFound);
    }
    let body = resp.bytes().await.map_err(|_| AppError::NotFound)?;
    Ok((
        [
            (axum::http::header::CONTENT_TYPE, "text/vtt"),
            // The cues can change when the file is prepared again.
            (axum::http::header::CACHE_CONTROL, "private, max-age=300"),
        ],
        body,
    )
        .into_response())
}

pub(super) async fn stream_file(
    State(state): State<AppState>,
    Path((kind, id)): Path<(String, i64)>,
    Query(caps_q): Query<StreamCapsQuery>,
    claims: Option<Extension<InternalClaims>>,
    req: Request,
) -> Result<axum::response::Response, AppError> {
    let file = resolve_media_file(&state, &kind, id).await?;

    // Containment: never serve a file outside the configured roots. A track
    // lives under a MUSIC root, an audiobook under an AUDIOBOOK root;
    // movies/episodes under the video library roots.
    let allowed_roots: Vec<std::path::PathBuf> = match kind.as_str() {
        "track" => state.config.music_roots.clone(),
        "audiobook" => state.config.audiobook_roots.clone(),
        "video" => state.config.youtube_roots.clone(),
        _ => state.config.library_paths(),
    };
    if !path_within_roots(std::path::Path::new(&file.path), &allowed_roots).await {
        tracing::warn!(path = %file.path, "refusing to stream file outside library roots");
        return Err(AppError::NotFound);
    }

    // Honor the direct-play contract (§3.5): if the client advertised caps and
    // the file can't direct-play, hand off to the M4 transcoder when one is
    // configured (MEDIA_TRANSCODER_URL). Without a transcoder this is the
    // M3-only posture, so return 503 rather than shipping undecodable bytes.
    // Audio (`track`/`audiobook`) is ALWAYS direct play — never engage the
    // transcoder — so the capability/handoff branch is skipped entirely for it.
    let room = match &caps_q.room_profile {
        Some(profile) => Some(request_room(&state, &kind, profile, &file, &caps_q.to_caps()).await),
        None => None,
    };
    let corrected = matches!(room, Some(Ok(_)));
    if can_transcode(&kind) && (caps_q.advertised() || corrected) {
        let mut caps = caps_q.to_caps();
        caps.alt_audio &= state.config.transcoder_url.is_some();
        if !caps_q.advertised() {
            // A client with no constraints takes the video as it is.
            caps.video_codecs = file.video_codec.iter().cloned().collect();
            caps.max_height = None;
            caps.hdr = true;
            caps.hls_fmp4_hevc = true;
        }
        let decision = capability::decide(&file, &caps);
        // `force_transcode` bypasses the decision: decide() WILL say
        // direct_play for these files, but the client has asked for buffered
        // (HLS) delivery, so the handoff must be explicit.
        let force_transcode = caps_q.force_transcode || caps_q.force_reencode;
        if force_transcode || corrected || !decision.direct_play {
            let reason = if corrected {
                ROOM_REASON.to_string()
            } else if caps_q.force_reencode {
                "client could not decode copied video".to_string()
            } else if caps_q.force_transcode {
                "client requested buffered delivery".to_string()
            } else {
                decision.reason
            };
            let claims = claims.map(|Extension(c)| c);
            match state.config.transcoder_url.as_deref() {
                Some(transcoder_url) => {
                    tracing::info!(path = %file.path, reason = %reason, "transcode required; handing off to transcoder");
                    let handoff = TranscodeHandoff {
                        file: &file,
                        caps: &caps,
                        kind: &kind,
                        id,
                        claims: &claims,
                        start_secs: caps_q.start_secs.unwrap_or(0),
                        reason: &reason,
                        force_transcode,
                        force_reencode: caps_q.force_reencode,
                        room,
                    };
                    return handoff_to_transcoder(&state, transcoder_url, &handoff).await;
                }
                None => {
                    tracing::info!(path = %file.path, reason = %reason, "transcode required; no transcoder configured, returning 503");
                    return Err(AppError::TranscoderRequired);
                }
            }
        }
    }

    // §7-2: bound concurrent direct-play streams. We do NOT put a total-request
    // timeout on this path (it would truncate legitimate multi-hour playback);
    // instead we cap how many serves are in flight. Acquire an owned permit just
    // before serving so the transcoder-handoff and error paths above never
    // consume a slot. When the pool is exhausted, return 503 so a burst of
    // stalled reads against a degraded volume cannot exhaust tokio tasks.
    let permit = state
        .stream_semaphore
        .clone()
        .try_acquire_owned()
        .map_err(|_| AppError::StreamSlotsExhausted)?;

    let service = ServeFile::new(&file.path);
    let mut resp = service
        .oneshot(req)
        .await
        .map_err(|e| AppError::Internal(format!("stream serve failed: {e}")))?
        .into_response();
    // cloudflared buffers tunnel responses by default, which turns each range
    // request of a progressive direct-play into edge-accumulate-then-burst.
    // `X-Accel-Buffering: no` is honored on the tunnel path (proven by the
    // live IPTV .ts proxy) and keeps the bytes streaming client-ward.
    resp.headers_mut().insert(
        axum::http::HeaderName::from_static("x-accel-buffering"),
        axum::http::HeaderValue::from_static("no"),
    );
    // Hold the permit for the lifetime of the streaming body: it drops when the
    // body does, after the client finishes or disconnects, freeing the slot.
    // Not response extensions: hyper drops those with the head as soon as the
    // headers are written, which freed the slot while the file still streamed.
    Ok(resp.map(|body| {
        axum::body::Body::new(PermitBody {
            body,
            _permit: permit,
        })
    }))
}

/// A response body that holds its stream-concurrency permit until dropped.
struct PermitBody {
    body: axum::body::Body,
    _permit: tokio::sync::OwnedSemaphorePermit,
}

impl http_body::Body for PermitBody {
    type Data = <axum::body::Body as http_body::Body>::Data;
    type Error = <axum::body::Body as http_body::Body>::Error;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        std::pin::Pin::new(&mut self.body).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.body.size_hint()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::routes::testsupport::*;

    use axum::routing::post;
    use std::sync::Arc;
    use tower::ServiceExt;

    #[tokio::test]
    async fn the_transcoder_client_never_takes_its_principal_to_a_redirect() {
        let (url, caught) = redirect_trap().await;
        let resp = transcoder_http(&url)
            .post(&url)
            .bearer_auth("principal")
            .json(&json!({ "path": "/lib/a.mkv" }))
            .send()
            .await
            .unwrap();
        assert_eq!(*caught.lock().unwrap(), Vec::<String>::new());
        assert_eq!(resp.status(), StatusCode::TEMPORARY_REDIRECT);
    }

    #[tokio::test]
    async fn play_grant_track_is_always_direct_play() {
        // A track grant must report directPlay:true (audio is never transcoded),
        // regardless of container, and hand back the media stream URL.
        let state = test_state().await;
        let (_a, _al, track_id) =
            seed_track(&state, "Artist", "Album", "Song", 1, "/music/song.flac").await;
        let app = crate::build_router(state);
        let resp = app
            .oneshot(req(
                "POST",
                format!("/api/media/play/track/{track_id}/grant"),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let v = body_json(resp).await;
        assert_eq!(v["directPlay"], true);
        assert_eq!(v["transcoderRequired"], false);
        assert_eq!(
            v["streamUrl"],
            format!("/api/media/stream/track/{track_id}")
        );
    }

    #[tokio::test]
    async fn play_grant_unknown_track_is_404() {
        let state = test_state().await;
        let app = crate::build_router(state);
        let resp = app
            .oneshot(req("POST", "/api/media/play/track/9999/grant"))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn stream_returns_503_when_concurrency_exhausted() {
        // §7-2: with the stream pool exhausted, a new direct-play request must
        // get 503 rather than spawning another long-lived serve task. Build a
        // state whose semaphore has zero permits available and confirm the 503.
        let mut state = test_state().await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.mp4");
        std::fs::write(&path, b"bytes").unwrap();
        let file_id = seed_media_file(&state, path.to_str().unwrap()).await;
        let movie_id = seed_movie_for_file(&state, file_id).await;

        // Drain the pool: a 1-permit semaphore with its single permit forgotten.
        let sem = Arc::new(tokio::sync::Semaphore::new(1));
        sem.clone().try_acquire_owned().unwrap().forget();
        state.stream_semaphore = sem;

        let app = crate::build_router(state);
        let resp = app
            .oneshot(req("GET", format!("/api/media/stream/movie/{movie_id}")))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        // The body must carry the DISTINCT capacity code, not the misleading
        // "transcoder required (M4 offline)" outage message — ops/clients need
        // to tell "retry shortly, at capacity" from "transcoder is down".
        let v = body_json(resp).await;
        assert_eq!(v["error"], "stream_slots_exhausted");
    }

    #[tokio::test]
    async fn stream_permit_lives_until_the_body_is_dropped() {
        // 2026-10-16 review item 19: the permit rode in response extensions,
        // which hyper drops with the head once headers are written, so the
        // slot freed while the file was still streaming. Dropping the head
        // here (as hyper does) must not free it; dropping the body must.
        let mut state = test_state().await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.mp4");
        std::fs::write(&path, b"bytes").unwrap();
        let file_id = seed_media_file(&state, path.to_str().unwrap()).await;
        let movie_id = seed_movie_for_file(&state, file_id).await;
        let sem = Arc::new(tokio::sync::Semaphore::new(1));
        state.stream_semaphore = sem.clone();

        let resp = crate::build_router(state)
            .oneshot(req("GET", format!("/api/media/stream/movie/{movie_id}")))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let (head, body) = resp.into_parts();
        drop(head);
        assert_eq!(
            sem.available_permits(),
            0,
            "the slot is held while the body streams"
        );
        drop(body);
        assert_eq!(sem.available_permits(), 1, "the slot frees with the body");
    }

    #[tokio::test]
    async fn stream_refuses_when_client_caps_require_transcode() {
        // A file the advertised client cannot direct-play must 503, not stream.
        let state = test_state().await;
        let file_id = seed_media_file(&state, "/lib/hevc.mkv").await;
        // seed_media_file stores container=mp4, codec=h264, height=1080; ask
        // for an mp4/av1 client so codec mismatch forces transcode.
        sqlx::query("INSERT INTO movies (title, year, added_at, file_id) VALUES (?, ?, ?, ?)")
            .bind("Needs Transcode")
            .bind(2020_i64)
            .bind("2026-01-01T00:00:00Z")
            .bind(file_id)
            .execute(&state.db.pool)
            .await
            .unwrap();
        let movie_id: i64 = sqlx::query_scalar("SELECT id FROM movies WHERE file_id = ?")
            .bind(file_id)
            .fetch_one(&state.db.pool)
            .await
            .unwrap();

        let app = crate::build_router(state);
        let resp = app
            .oneshot(req(
                "GET",
                format!("/api/media/stream/movie/{movie_id}?containers=mp4&video_codecs=av1"),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn stream_refuses_when_bitrate_exceeds_client_max() {
        // The GET stream path must honor ?max_bitrate just like the JSON grant
        // body — previously the param could not be expressed and the cap was
        // silently ignored. 9GB/3600s ≈ 20 Mbps > a 10 Mbps client cap → 503.
        let state = test_state().await;
        sqlx::query(
            "INSERT INTO media_files \
             (path, size_bytes, mtime, container, duration_secs, video_codec, video_height, \
             video_profile, hdr_format, audio_tracks_json, subtitle_tracks_json, scanned_at) \
             VALUES (?, 9000000000, 't', 'mp4', 3600, 'h264', 1080, NULL, NULL, '[]', '[]', 't')",
        )
        .bind("/lib/huge.mp4")
        .execute(&state.db.pool)
        .await
        .unwrap();
        let file_id: i64 = sqlx::query_scalar("SELECT id FROM media_files WHERE path = ?")
            .bind("/lib/huge.mp4")
            .fetch_one(&state.db.pool)
            .await
            .unwrap();
        let movie_id = seed_movie_for_file(&state, file_id).await;

        let app = crate::build_router(state);
        let resp = app
            .oneshot(
                req(
                    "GET",
                    format!(
                        "/api/media/stream/movie/{movie_id}?containers=mp4&video_codecs=h264&max_bitrate=10000000"
                    ),
                ),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    /// Off-mode in-memory state with a transcoder URL wired in, so the
    /// transcode-required path hands off instead of returning 503. Roots are
    /// empty (containment skipped) so a seeded path need not exist on disk for
    /// the handoff path (which never opens the file — only the transcoder does).
    async fn test_state_with_transcoder(url: &str) -> AppState {
        unsafe {
            std::env::remove_var("MEDIA_INTERNAL_PRINCIPAL_MODE");
            std::env::remove_var("RECOMMENDER_INTERNAL_PRINCIPAL_MODE");
            std::env::remove_var("INTERNAL_PRINCIPAL_SECRET");
        }
        let db = crate::db::Db::connect_memory().await.unwrap();
        let mut config = Config::from_env().unwrap();
        config.transcoder_url = Some(url.to_string());
        config.tmdb_image_base = crate::routes::testsupport::DEAD_ORIGIN.into();
        AppState {
            db,
            artwork: Arc::new(crate::artwork::Store::open(
                config.images_dir.clone(),
                config.image_cache_bytes,
            )),
            config: Arc::new(config),
            tmdb: crate::tmdb::TmdbClient::new(None),
            scanning: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            stream_semaphore: Arc::new(tokio::sync::Semaphore::new(
                crate::DEFAULT_STREAM_CONCURRENCY,
            )),
            moments: None,
        }
    }

    /// Spawn a tiny one-route axum server standing in for the M4 transcoder's
    /// `POST /api/transcode/grant`. Returns `(base_url, JoinHandle)`. The mock
    /// echoes a successful grant so media-core's handoff translation can be
    /// asserted end-to-end without the real transcoder crate.
    async fn spawn_mock_transcoder(
        response: Value,
        status: StatusCode,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let app = Router::new().route(
            "/api/transcode/grant",
            post(move || {
                let response = response.clone();
                async move { (status, Json(response)) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (format!("http://{addr}"), handle)
    }

    async fn spawn_mock_transcoder_capture(
        response: Value,
        status: StatusCode,
        seen_body: Arc<tokio::sync::Mutex<Option<Value>>>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let app = Router::new().route(
            "/api/transcode/grant",
            post(move |Json(body): Json<Value>| {
                let response = response.clone();
                let seen_body = seen_body.clone();
                async move {
                    *seen_body.lock().await = Some(body);
                    (status, Json(response))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (format!("http://{addr}"), handle)
    }

    #[tokio::test]
    async fn stream_direct_play_serves_bytes_when_caps_match() {
        // A file the advertised client CAN direct-play must stream the bytes,
        // never touch the transcoder, and not 503 — even with a transcoder
        // configured. Guards against the handoff hijacking the direct path.
        let (base, handle) = spawn_mock_transcoder(json!({}), StatusCode::OK).await;
        let state = test_state_with_transcoder(&base).await;

        // Write a real file so ServeFile can stream it; roots are empty so the
        // containment check is skipped and any on-disk path is allowed.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.mp4");
        std::fs::write(&path, b"fake-mp4-bytes").unwrap();
        let file_id = seed_media_file(&state, path.to_str().unwrap()).await;
        let movie_id = seed_movie_for_file(&state, file_id).await;

        // seed_media_file stores container=mp4, codec=h264, height=1080 → caps
        // that match exactly direct-play.
        let app = crate::build_router(state);
        let resp = app
            .oneshot(
                req(
                    "GET",
                    format!(
                        "/api/media/stream/movie/{movie_id}?containers=mp4&video_codecs=h264&max_height=1080"
                    ),
                ),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(&bytes[..], b"fake-mp4-bytes");
        handle.abort();
    }

    #[tokio::test]
    async fn stream_hands_off_to_transcoder_when_configured() {
        // !direct_play + transcoder configured → media-core POSTs the grant and
        // returns the handoff JSON (manifestUrl) instead of 503.
        let grant = json!({
            "directPlay": false,
            "transcode": true,
            "sessionId": "sess-abc",
            "manifestUrl": "/api/transcode/session/sess-abc/index.m3u8",
            "heartbeatUrl": "/api/transcode/session/sess-abc/heartbeat",
            "subtitle": {
                "url": "/api/transcode/session/sess-abc/subtitles.vtt",
                "language": "eng",
                "forced": false,
            },
        });
        let (base, handle) = spawn_mock_transcoder(grant, StatusCode::OK).await;
        let state = test_state_with_transcoder(&base).await;
        let file_id = seed_media_file(&state, "/lib/needs-transcode.mkv").await;
        let movie_id = seed_movie_for_file(&state, file_id).await;

        let app = crate::build_router(state);
        let resp = app
            .oneshot(req(
                "GET",
                format!("/api/media/stream/movie/{movie_id}?containers=mp4&video_codecs=av1"),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let v = body_json(resp).await;
        assert_eq!(v["transcode"], true);
        assert_eq!(v["directPlay"], false);
        assert_eq!(v["sessionId"], "sess-abc");
        assert_eq!(
            v["manifestUrl"],
            "/api/transcode/session/sess-abc/index.m3u8"
        );
        // The sidecar-subtitle descriptor is forwarded verbatim for the Node
        // grant layer to stream-token-wrap and the player to load as a <track>.
        assert_eq!(
            v["subtitle"]["url"],
            "/api/transcode/session/sess-abc/subtitles.vtt"
        );
        assert_eq!(v["subtitle"]["language"], "eng");
        assert_eq!(v["subtitle"]["forced"], false);
        // An older transcoder sends no track list: an empty one, not null.
        assert_eq!(v["subtitles"], json!([]));
        assert_eq!(v["subtitlesUrl"], Value::Null);
        assert!(
            v["reason"].as_str().is_some(),
            "handoff must carry the decision reason"
        );
        handle.abort();
    }

    /// Seed The Intern's shape: HEVC Main 10 in mp4 (stored "mov") tagged `tag`.
    async fn seed_hevc_mov(state: &AppState, tag: Option<&str>) -> i64 {
        let file_id = seed_media_file(state, "/lib/intern.mp4").await;
        sqlx::query(
            "UPDATE media_files SET container = 'mov', video_codec = 'hevc', \
             video_profile = 'Main 10', video_codec_tag = ? WHERE id = ?",
        )
        .bind(tag)
        .bind(file_id)
        .execute(&state.db.pool)
        .await
        .unwrap();
        seed_movie_for_file(state, file_id).await
    }

    const APPLE_CAPS: &str = r#"{"containers":["mp4"],"video_codecs":["h264","hevc"],"hdr":false,"audio_codecs":["aac"],"aac_max_channels":6,"hls_fmp4_hevc":true,"native_hls":true}"#;

    #[tokio::test]
    async fn play_grant_denies_direct_play_for_hev1_and_allows_hvc1() {
        for (tag, direct) in [(Some("hev1"), false), (Some("hvc1"), true), (None, true)] {
            let state = test_state().await;
            let movie_id = seed_hevc_mov(&state, tag).await;
            let resp = crate::build_router(state)
                .oneshot(json_req(
                    "POST",
                    format!("/api/media/play/movie/{movie_id}/grant"),
                    APPLE_CAPS,
                ))
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let v = body_json(resp).await;
            assert_eq!(v["directPlay"], direct, "{tag:?}: {v}");
            assert_eq!(v["file"]["video_codec_tag"], json!(tag));
        }
    }

    #[tokio::test]
    async fn stream_handoff_forwards_video_codec_tag_for_hev1() {
        // The Apple caps on the GET stream path: an hev1 file must hand off
        // (not serve bytes) and the grant body must carry the tag, since the
        // transcoder re-runs decide() on it.
        let grant = json!({
            "directPlay": false,
            "transcode": true,
            "sessionId": "sess-hev1",
            "manifestUrl": "/api/transcode/session/sess-hev1/index.m3u8",
        });
        let seen = Arc::new(tokio::sync::Mutex::new(None));
        let (base, handle) =
            spawn_mock_transcoder_capture(grant, StatusCode::OK, seen.clone()).await;
        let state = test_state_with_transcoder(&base).await;
        let movie_id = seed_hevc_mov(&state, Some("hev1")).await;
        let resp = crate::build_router(state)
            .oneshot(req(
                "GET",
                format!(
                    "/api/media/stream/movie/{movie_id}?containers=mp4&video_codecs=h264,hevc&hls_fmp4_hevc=true&native_hls=true"
                ),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let v = body_json(resp).await;
        assert_eq!(v["transcode"], true);
        assert!(v["reason"].as_str().unwrap().contains("hev1"), "{v}");
        let body = seen.lock().await.clone().expect("transcoder grant body");
        assert_eq!(body["file"]["video_codec_tag"], "hev1");
        assert_eq!(body["caps"]["hls_fmp4_hevc"], true);
        handle.abort();
    }

    #[tokio::test]
    async fn stream_handoff_forwards_hls_fmp4_av1_only_when_advertised() {
        // The transcoder's opt-in AV1 re-encode keys on this bit, so the GET
        // stream path must carry it through; a client that does not send it
        // must keep the `false` default.
        for (suffix, expected) in [("&hls_fmp4_av1=true", true), ("", false)] {
            let grant = json!({
                "directPlay": false,
                "transcode": true,
                "sessionId": "sess-av1",
                "manifestUrl": "/api/transcode/session/sess-av1/index.m3u8",
            });
            let seen = Arc::new(tokio::sync::Mutex::new(None));
            let (base, handle) =
                spawn_mock_transcoder_capture(grant, StatusCode::OK, seen.clone()).await;
            let state = test_state_with_transcoder(&base).await;
            let movie_id = seed_hevc_mov(&state, Some("hev1")).await;
            let resp = crate::build_router(state)
                .oneshot(req(
                    "GET",
                    format!(
                        "/api/media/stream/movie/{movie_id}?containers=mp4&video_codecs=h264,hevc&hls_fmp4_hevc=true{suffix}"
                    ),
                ))
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let body = seen.lock().await.clone().expect("transcoder grant body");
            assert_eq!(body["caps"]["hls_fmp4_av1"], expected, "{suffix:?}");
            assert_eq!(body["caps"]["hls_fmp4_hevc"], true);
            handle.abort();
        }
    }

    #[tokio::test]
    async fn stream_handoff_forwards_resume_start_secs_to_transcoder() {
        let grant = json!({
            "directPlay": false,
            "transcode": true,
            "sessionId": "sess-resume",
            "manifestUrl": "/api/transcode/session/sess-resume/index.m3u8",
            "heartbeatUrl": "/api/transcode/session/sess-resume/heartbeat",
        });
        let seen = Arc::new(tokio::sync::Mutex::new(None));
        let (base, handle) =
            spawn_mock_transcoder_capture(grant, StatusCode::OK, seen.clone()).await;
        let state = test_state_with_transcoder(&base).await;
        let file_id = seed_media_file(&state, "/lib/resume.mkv").await;
        let movie_id = seed_movie_for_file(&state, file_id).await;

        let app = crate::build_router(state);
        let resp = app
            .oneshot(
                req(
                    "GET",
                    format!(
                        "/api/media/stream/movie/{movie_id}?containers=mp4&video_codecs=av1&start_secs=95"
                    ),
                ),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = seen.lock().await.clone().expect("transcoder grant body");
        assert_eq!(body["start_secs"], 95);
        handle.abort();
    }

    #[tokio::test]
    async fn stream_force_transcode_bypasses_direct_play() {
        // The stall-escalation contract: a file the caps WOULD direct-play
        // must, with ?force_transcode=true, hand off to the transcoder (which
        // resolves it to a lossless copy-remux) instead of serving bytes —
        // and the grant body must carry force_transcode so the transcoder
        // skips its own DirectPlay short-circuit.
        let grant = json!({
            "directPlay": false,
            "transcode": true,
            "sessionId": "sess-forced",
            "manifestUrl": "/api/transcode/session/sess-forced/index.m3u8",
            "heartbeatUrl": "/api/transcode/session/sess-forced/heartbeat",
        });
        let seen = Arc::new(tokio::sync::Mutex::new(None));
        let (base, handle) =
            spawn_mock_transcoder_capture(grant, StatusCode::OK, seen.clone()).await;
        let state = test_state_with_transcoder(&base).await;
        // seed_media_file stores container=mp4, codec=h264, height=1080 — the
        // caps below match exactly, so without the flag this direct-plays
        // (proven by stream_direct_play_serves_bytes_when_caps_match).
        let file_id = seed_media_file(&state, "/lib/direct-eligible.mp4").await;
        let movie_id = seed_movie_for_file(&state, file_id).await;

        let app = crate::build_router(state);
        let resp = app
            .oneshot(
                req(
                    "GET",
                    format!(
                        "/api/media/stream/movie/{movie_id}?containers=mp4&video_codecs=h264&max_height=1080&start_secs=42&force_transcode=true"
                    ),
                ),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let v = body_json(resp).await;
        assert_eq!(v["transcode"], true);
        assert_eq!(v["sessionId"], "sess-forced");
        assert_eq!(v["reason"], "client requested buffered delivery");
        let body = seen.lock().await.clone().expect("transcoder grant body");
        assert_eq!(body["force_transcode"], true);
        assert_eq!(body["start_secs"], 42);
        handle.abort();
    }

    #[tokio::test]
    async fn stream_handoff_recovery_requests_a_reencode_and_only_marks_actual_copies() {
        for (query, video, copied) in [
            ("force_transcode=true", json!("Copy"), true),
            ("force_reencode=true", json!({"EncodeH264": {}}), false),
        ] {
            let grant = json!({"sessionId": "hls", "plan": {"video": video}});
            let seen = Arc::new(tokio::sync::Mutex::new(None));
            let (base, handle) =
                spawn_mock_transcoder_capture(grant, StatusCode::OK, seen.clone()).await;
            let state = test_state_with_transcoder(&base).await;
            let file = seed_media_file(&state, "/lib/copy.mp4").await;
            let movie = seed_movie_for_file(&state, file).await;
            let resp = crate::build_router(state)
                .oneshot(req("GET", format!(
                    "/api/media/stream/movie/{movie}?containers=mp4&video_codecs=h264&start_secs=95&{query}"
                )))
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let answer = body_json(resp).await;
            assert_eq!(answer["videoCopied"] == true, copied, "{query}");
            let sent = seen.lock().await.clone().unwrap();
            assert_eq!(sent["force_transcode"], true);
            assert_eq!(sent["force_reencode"] == true, !copied, "{query}");
            assert_eq!(sent["start_secs"], 95);
            handle.abort();
        }
    }

    #[tokio::test]
    async fn stream_handoff_forwards_native_hls() {
        // 2026-10-16 review item 21: grant_body dropped native_hls, so the
        // transcoder never muxed the alternate audio tracks for AVPlayer.
        for (query, want_cap) in [("&native_hls=true", true), ("", false)] {
            let grant = json!({
                "directPlay": false,
                "transcode": true,
                "sessionId": "sess-native",
                "manifestUrl": "/api/transcode/session/sess-native/index.m3u8",
                "heartbeatUrl": "/api/transcode/session/sess-native/heartbeat",
            });
            let seen = Arc::new(tokio::sync::Mutex::new(None));
            let (base, handle) =
                spawn_mock_transcoder_capture(grant, StatusCode::OK, seen.clone()).await;
            let state = test_state_with_transcoder(&base).await;
            let file_id = seed_media_file(&state, "/lib/dual-audio.mkv").await;
            let movie_id = seed_movie_for_file(&state, file_id).await;
            let resp = crate::build_router(state)
                .oneshot(req(
                    "GET",
                    format!(
                        "/api/media/stream/movie/{movie_id}?containers=mp4&video_codecs=av1{query}"
                    ),
                ))
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let body = seen.lock().await.clone().expect("transcoder grant body");
            assert_eq!(body["caps"]["native_hls"], want_cap, "query {query:?}");
            handle.abort();
        }
    }

    #[tokio::test]
    async fn stream_handoff_forwards_alt_audio_and_master_url() {
        // The web opts into alternate-audio renditions with ?alt_audio=true:
        // the cap must reach the transcoder grant body, and the transcoder's
        // masterUrl must come back to the Node grant layer. Without the param
        // the cap stays false (every existing client) and masterUrl is null.
        for (query, want_cap) in [("&alt_audio=true", true), ("", false)] {
            let grant = json!({
                "directPlay": false,
                "transcode": true,
                "sessionId": "sess-alt",
                "manifestUrl": "/api/transcode/session/sess-alt/index.m3u8",
                "heartbeatUrl": "/api/transcode/session/sess-alt/heartbeat",
                "masterUrl": if want_cap { json!("/api/transcode/session/sess-alt/master.m3u8") } else { Value::Null },
            });
            let seen = Arc::new(tokio::sync::Mutex::new(None));
            let (base, handle) =
                spawn_mock_transcoder_capture(grant, StatusCode::OK, seen.clone()).await;
            let state = test_state_with_transcoder(&base).await;
            let file_id = seed_media_file(&state, "/lib/dual-audio.mkv").await;
            let movie_id = seed_movie_for_file(&state, file_id).await;

            let resp = crate::build_router(state)
                .oneshot(req(
                    "GET",
                    format!(
                        "/api/media/stream/movie/{movie_id}?containers=mp4&video_codecs=av1{query}"
                    ),
                ))
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let v = body_json(resp).await;
            let body = seen.lock().await.clone().expect("transcoder grant body");
            assert_eq!(body["caps"]["alt_audio"], want_cap, "query {query:?}");
            if want_cap {
                assert_eq!(
                    v["masterUrl"],
                    "/api/transcode/session/sess-alt/master.m3u8"
                );
            } else {
                assert!(v["masterUrl"].is_null(), "{v}");
            }
            handle.abort();
        }
    }

    #[tokio::test]
    async fn stream_503s_when_no_transcoder_configured() {
        // Regression guard: with MEDIA_TRANSCODER_URL unset, the transcode-
        // required path must keep the exact pre-M4 503 behavior.
        let state = test_state().await;
        assert!(
            state.config.transcoder_url.is_none(),
            "default test state must have no transcoder"
        );
        let file_id = seed_media_file(&state, "/lib/needs-transcode.mkv").await;
        let movie_id = seed_movie_for_file(&state, file_id).await;

        let app = crate::build_router(state);
        let resp = app
            .oneshot(req(
                "GET",
                format!("/api/media/stream/movie/{movie_id}?containers=mp4&video_codecs=av1"),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn stream_handoff_maps_transcoder_busy_to_503() {
        // A transcoder at capacity returns {error:"transcoder_busy"}; media-core
        // surfaces that as a 503 with the same error code so the client backs off.
        let (base, handle) = spawn_mock_transcoder(
            json!({ "error": "transcoder_busy", "cpuCap": true }),
            StatusCode::SERVICE_UNAVAILABLE,
        )
        .await;
        let state = test_state_with_transcoder(&base).await;
        let file_id = seed_media_file(&state, "/lib/needs-transcode.mkv").await;
        let movie_id = seed_movie_for_file(&state, file_id).await;

        let app = crate::build_router(state);
        let resp = app
            .oneshot(req(
                "GET",
                format!("/api/media/stream/movie/{movie_id}?containers=mp4&video_codecs=av1"),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let v = body_json(resp).await;
        assert_eq!(v["error"], "transcoder_busy");
        handle.abort();
    }

    #[tokio::test]
    async fn stream_handoff_preserves_known_grant_errors_without_backend_details() {
        for (status, code) in [
            (StatusCode::GATEWAY_TIMEOUT, "transcode_planning_timeout"),
            (
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "dolby_vision_unsupported",
            ),
        ] {
            let (base, handle) = spawn_mock_transcoder(
                json!({"error": code, "debug": "private upstream detail"}),
                status,
            )
            .await;
            let state = test_state_with_transcoder(&base).await;
            let file = seed_media_file(&state, "/lib/format.mkv").await;
            let movie = seed_movie_for_file(&state, file).await;
            let resp = crate::build_router(state)
                .oneshot(req(
                    "GET",
                    format!("/api/media/stream/movie/{movie}?force_transcode=true"),
                ))
                .await
                .unwrap();
            assert_eq!(resp.status(), status);
            assert_eq!(body_json(resp).await, json!({"error": code}));
            handle.abort();
        }
    }

    #[tokio::test]
    async fn stream_handoff_timeout_differs_from_an_unreachable_transcoder() {
        // The peer accepts TCP connections but never answers the grant.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let state = test_state_with_transcoder(&base).await;
        let file_id = seed_media_file(&state, "/lib/slow.mkv").await;
        let movie_id = seed_movie_for_file(&state, file_id).await;
        let resp = crate::build_router(state)
            .oneshot(req(
                "GET",
                format!("/api/media/stream/movie/{movie_id}?containers=mp4&video_codecs=av1"),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::GATEWAY_TIMEOUT);
        assert_eq!(
            body_json(resp).await,
            json!({"error": "transcode_planning_timeout"})
        );
    }

    #[tokio::test]
    async fn stream_handoff_degrades_to_503_when_transcoder_unreachable() {
        // A configured-but-dead transcoder must degrade to the offline 503 path,
        // not a 500 — an outage looks identical to the M3-only posture.
        // Point at a port with nothing listening.
        let state = test_state_with_transcoder("http://127.0.0.1:1").await;
        let file_id = seed_media_file(&state, "/lib/needs-transcode.mkv").await;
        let movie_id = seed_movie_for_file(&state, file_id).await;

        let app = crate::build_router(state);
        let resp = app
            .oneshot(req(
                "GET",
                format!("/api/media/stream/movie/{movie_id}?containers=mp4&video_codecs=av1"),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn a_room_profile_forces_the_transcoder_and_its_absence_changes_nothing() {
        let seen = Arc::new(tokio::sync::Mutex::new(None));
        let (base, handle) = spawn_mock_transcoder_capture(
            json!({ "directPlay": false, "sessionId": "s1", "roomCorrected": true }),
            StatusCode::OK,
            seen.clone(),
        )
        .await;
        let state = test_state_with_transcoder(&base).await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.mp4");
        std::fs::write(&path, b"film").unwrap();
        let file_id = seed_media_file(&state, path.to_str().unwrap()).await;
        let movie = seed_movie_for_file(&state, file_id).await;
        sqlx::query("UPDATE media_files SET audio_tracks_json = ?")
            .bind(r#"[{"index":1,"codec":"aac","channels":2}]"#)
            .execute(&state.db.pool)
            .await
            .unwrap();
        let filters: Vec<u8> = [1.0f32, 0.0, 1.0, 0.0]
            .iter()
            .flat_map(|f| f.to_le_bytes())
            .collect();
        sqlx::query(
            "INSERT INTO room_profiles VALUES (5, 'u', 'Room', '2.0', 't', 1, \
             '{\"seats\":[],\"curve\":{\"hz\":[],\"before_db\":[],\"predicted_after_db\":[]}}', \
             2, 0, '[[0,0],[1,1]]', ?)",
        )
        .bind(&filters)
        .execute(&state.db.pool)
        .await
        .unwrap();
        let app = crate::build_router(state);
        let get = async |query: &str| {
            let uri = format!("/api/media/stream/movie/{movie}{query}");
            let resp = app.clone().oneshot(req("GET", uri)).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "{query}");
            axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap()
        };
        let caps = "containers=mp4&video_codecs=h264";
        let grant = async |body: Value| {
            let uri = format!("/api/media/play/movie/{movie}/grant");
            let resp = app
                .clone()
                .oneshot(json_req("POST", uri, body.to_string()))
                .await
                .unwrap();
            body_json(resp).await
        };

        // It direct-plays without a profile, and with one that does not exist.
        for query in [
            format!("?{caps}"),
            format!("?{caps}&room_profile=77"),
            format!("?{caps}&room_profile=junk"),
            String::new(),
        ] {
            assert_eq!(&get(&query).await[..], b"film", "{query}");
        }
        assert!(seen.lock().await.is_none());
        let plain = grant(json!({"containers": ["mp4"], "video_codecs": ["h264"]})).await;
        assert!(plain.get("room_correction").is_none());
        let mut unknown =
            grant(json!({"containers": ["mp4"], "video_codecs": ["h264"], "room_profile": "77"}))
                .await;
        assert_eq!(plain["directPlay"], true);
        assert_eq!(unknown["room_correction"], "unknown_profile");
        unknown.as_object_mut().unwrap().remove("room_correction");
        assert_eq!(plain, unknown);

        for query in [format!("?{caps}&room_profile=5"), "?room_profile=5".into()] {
            let v: Value = serde_json::from_slice(&get(&query).await).unwrap();
            assert_eq!(v["sessionId"], "s1");
            assert_eq!(v["room_correction"], "applied");
            let sent = seen.lock().await.take().unwrap();
            // The client's own flag: it also means "do not copy Dolby Vision".
            assert_eq!(sent["force_transcode"], false);
            assert_eq!(sent["caps"]["video_codecs"], json!(["h264"]));
            assert_eq!(sent["room"]["layout"], "2.0");
            assert_eq!(sent["room"]["pairs"], json!([[0, 0], [1, 1]]));
        }
        let v =
            grant(json!({"containers": ["mp4"], "video_codecs": ["h264"], "room_profile": "5"}))
                .await;
        assert_eq!(v["directPlay"], false);
        assert_eq!(v["transcoderRequired"], true);
        assert_eq!(v["room_correction"], "applied");
        assert_eq!(
            v["streamUrl"],
            format!("/api/media/stream/movie/{movie}?room_profile=5")
        );

        // A transcode without a profile sends the grant it always sent.
        let v: Value =
            serde_json::from_slice(&get("?containers=mp4&video_codecs=av1&room_profile=77").await)
                .unwrap();
        assert_eq!(v["room_correction"], "unknown_profile");
        let v: Value =
            serde_json::from_slice(&get("?containers=mp4&video_codecs=av1&start_secs=60").await)
                .unwrap();
        assert!(v.get("room_correction").is_none());
        let sent = seen.lock().await.take().unwrap();
        let mut keys: Vec<&str> = sent
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "caps",
                "file",
                "force_transcode",
                "media_id",
                "media_kind",
                "start_secs",
                "sub"
            ]
        );
        assert_eq!(sent["force_transcode"], false);
        handle.abort();
    }

    #[tokio::test]
    async fn handoff_forwards_every_subtitle_track_and_the_list_url() {
        let tracks = json!([
            { "key": "emb-2", "url": "/api/transcode/session/s/subs/emb-2.vtt", "language": "eng",
              "title": null, "forced": false, "sdh": false, "source": "embedded", "shifted": false },
            { "key": "ext-0", "url": "/api/transcode/session/s/subs/ext-0.vtt", "language": "spa",
              "title": "Español", "forced": false, "sdh": true, "source": "external", "shifted": true },
        ]);
        let grant = json!({
            "directPlay": false,
            "transcode": true,
            "sessionId": "s",
            "subtitle": null,
            "subtitles": tracks,
            "subtitlesUrl": "/api/transcode/session/s/subtitles",
        });
        let (base, handle) = spawn_mock_transcoder(grant, StatusCode::OK).await;
        let state = test_state_with_transcoder(&base).await;
        let file_id = seed_media_file(&state, "/lib/needs-transcode.mkv").await;
        let movie_id = seed_movie_for_file(&state, file_id).await;

        let resp = crate::build_router(state)
            .oneshot(req(
                "GET",
                format!("/api/media/stream/movie/{movie_id}?containers=mp4&video_codecs=av1"),
            ))
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        let v = body_json(resp).await;
        assert_eq!(v["subtitles"], tracks);
        assert_eq!(v["subtitlesUrl"], "/api/transcode/session/s/subtitles");
        handle.abort();
    }

    /// A stand-in for the transcoder's two cache lookups, recording what
    /// media-core asked.
    async fn spawn_mock_subtitle_cache(
        seen: Arc<tokio::sync::Mutex<Vec<Value>>>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let seen_track = seen.clone();
        let app = Router::new()
            .route(
                "/api/transcode/subtitles/tracks",
                post(move |Json(body): Json<Value>| {
                    let seen = seen.clone();
                    async move {
                        seen.lock().await.push(body);
                        Json(json!({
                            "tracks": [
                                { "key": "emb-2", "language": "eng", "title": null, "forced": false,
                                  "sdh": false, "source": "embedded", "shifted": false },
                                { "key": "../evil", "language": "eng" },
                            ],
                            "complete": false,
                            "pending": true,
                        }))
                    }
                }),
            )
            .route(
                "/api/transcode/subtitles/track",
                post(move |Json(body): Json<Value>| {
                    let seen = seen_track.clone();
                    async move {
                        let found = body["key"] == "emb-2";
                        seen.lock().await.push(body);
                        if found {
                            (StatusCode::OK, "WEBVTT\n\n00:01.000 --> 00:02.000\nHi\n")
                        } else {
                            (StatusCode::NOT_FOUND, "")
                        }
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (format!("http://{addr}"), handle)
    }

    #[tokio::test]
    async fn a_direct_play_title_lists_and_serves_its_cached_subtitle_tracks() {
        let seen = Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let (base, handle) = spawn_mock_subtitle_cache(seen.clone()).await;
        let state = test_state_with_transcoder(&base).await;
        let file_id = seed_media_file(&state, "/lib/plays-directly.mp4").await;
        let movie_id = seed_movie_for_file(&state, file_id).await;
        let app = crate::build_router(state);

        let resp = app
            .clone()
            .oneshot(req(
                "GET",
                format!("/api/media/stream/movie/{movie_id}/subtitles"),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let v = body_json(resp).await;
        assert_eq!(
            v,
            json!({
                "subtitles": [{
                    "key": "emb-2",
                    "url": format!("/api/media/stream/movie/{movie_id}/subs/emb-2.vtt"),
                    "language": "eng", "title": null, "forced": false, "sdh": false,
                    "source": "embedded", "shifted": false,
                }],
                "pending": true,
            }),
            "a key that is not a track key is dropped"
        );
        {
            let asked = seen.lock().await;
            assert_eq!(asked[0]["path"], "/lib/plays-directly.mp4");
            assert_eq!(asked[0]["extract"], true);
            assert!(asked[0]["subtitle_tracks"].is_array());
        }

        let resp = app
            .clone()
            .oneshot(req(
                "GET",
                format!("/api/media/stream/movie/{movie_id}/subs/emb-2.vtt"),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers()["content-type"], "text/vtt");
        let body = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        assert!(body.starts_with(b"WEBVTT"));

        let before = seen.lock().await.len();
        for bad in [
            format!("/api/media/stream/movie/{movie_id}/subs/emb-9.vtt"),
            format!("/api/media/stream/movie/{movie_id}/subs/emb-2"),
            format!("/api/media/stream/movie/{movie_id}/subs/EMB-2.vtt"),
            format!("/api/media/stream/movie/{movie_id}/subs/..%2Fx.vtt"),
            "/api/media/stream/movie/999999/subs/emb-2.vtt".to_string(),
            "/api/media/stream/track/1/subs/emb-2.vtt".to_string(),
            "/api/media/stream/movie/999999/subtitles".to_string(),
        ] {
            let resp = app.clone().oneshot(req("GET", &bad)).await.unwrap();
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{bad}");
        }
        assert_eq!(
            seen.lock().await.len(),
            before + 1,
            "only the well-formed unknown key reached the transcoder"
        );
        handle.abort();
    }

    #[tokio::test]
    async fn direct_play_subtitles_are_empty_not_an_error_without_a_transcoder() {
        let state = test_state_with_transcoder("http://127.0.0.1:1").await;
        let file_id = seed_media_file(&state, "/lib/plays-directly.mp4").await;
        let movie_id = seed_movie_for_file(&state, file_id).await;
        let app = crate::build_router(state);

        let resp = app
            .clone()
            .oneshot(req(
                "GET",
                format!("/api/media/stream/movie/{movie_id}/subtitles"),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            body_json(resp).await,
            json!({ "subtitles": [], "pending": false })
        );
        let resp = app
            .oneshot(req(
                "GET",
                format!("/api/media/stream/movie/{movie_id}/subs/emb-2.vtt"),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn prepare_picture_subtitles_validates_body_kinds_and_maps_status_contract() {
        let seen = Arc::new(tokio::sync::Mutex::new(Vec::<Value>::new()));
        let next = Arc::new(tokio::sync::Mutex::new((
            StatusCode::ACCEPTED,
            json!({ "pending": true, "picture_read": "pending" }),
        )));
        let seen_c = seen.clone();
        let next_c = next.clone();
        let app_mock = Router::new().route(
            "/api/transcode/subtitles/tracks",
            post(move |Json(body): Json<Value>| {
                let seen = seen_c.clone();
                let next = next_c.clone();
                async move {
                    seen.lock().await.push(body);
                    let (st, val) = next.lock().await.clone();
                    (st, Json(val))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let handle = tokio::spawn(async move { axum::serve(listener, app_mock).await.unwrap() });

        let state = test_state_with_transcoder(&base).await;
        let file_id = seed_media_file(&state, "/lib/film.mkv").await;
        sqlx::query("UPDATE media_files SET subtitle_tracks_json = ? WHERE id = ?")
            .bind(r#"[{"index":2,"codec":"hdmv_pgs_subtitle","language":"eng","forced":true}]"#)
            .bind(file_id)
            .execute(&state.db.pool)
            .await
            .unwrap();
        let movie_id = seed_movie_for_file(&state, file_id).await;
        let app = crate::build_router(state);
        let uri = format!("/api/media/subtitles/movie/{movie_id}/prepare-picture");

        // Reject missing/wrong content-type, empty body, extra fields, non-objects,
        // and oversized payloads without calling the transcoder.
        let resp = app.clone().oneshot(req("POST", &uri)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        for ct in [None, Some("text/plain")] {
            let mut builder = axum::http::Request::builder().method("POST").uri(&uri);
            if let Some(ct) = ct {
                builder = builder.header("content-type", ct);
            }
            let resp = app
                .clone()
                .oneshot(builder.body(axum::body::Body::from("{}")).unwrap())
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{ct:?}");
        }
        for bad in [
            "",
            "   ",
            r#"{"path":"/etc/passwd"}"#,
            r#"{"track":2}"#,
            "[]",
            "not-json",
        ] {
            let resp = app
                .clone()
                .oneshot(json_req("POST", &uri, bad))
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{bad}");
        }
        let oversized = format!(
            "{{\"a\":\"{}\"}}",
            "x".repeat(MAX_PREPARE_PICTURE_BODY_BYTES)
        );
        let resp = app
            .clone()
            .oneshot(json_req("POST", &uri, oversized))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
        for bad_uri in [
            "/api/media/subtitles/track/1/prepare-picture",
            "/api/media/subtitles/movie/999999/prepare-picture",
        ] {
            let resp = app
                .clone()
                .oneshot(json_req("POST", bad_uri, "{}"))
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{bad_uri}");
        }
        assert!(seen.lock().await.is_empty());

        // Accept application/json with charset parameter.
        let resp = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri(&uri)
                    .header("content-type", "application/json; charset=utf-8")
                    .body(axum::body::Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        assert_eq!(body_json(resp).await, json!({ "pending": true }));

        let cases = [
            (
                StatusCode::ACCEPTED,
                json!({ "pending": true, "picture_read": "pending" }),
                StatusCode::ACCEPTED,
                json!({ "pending": true }),
            ),
            (
                StatusCode::OK,
                json!({ "pending": false, "picture_read": "ready" }),
                StatusCode::OK,
                json!({ "pending": false }),
            ),
            (
                StatusCode::CONFLICT,
                json!({ "error": "picture_read_disabled", "detail": "/private" }),
                StatusCode::CONFLICT,
                json!({ "error": "picture_read_disabled" }),
            ),
            (
                StatusCode::CONFLICT,
                json!({ "error": "playback_inactive" }),
                StatusCode::CONFLICT,
                json!({ "error": "playback_inactive" }),
            ),
            (
                StatusCode::TOO_MANY_REQUESTS,
                json!({ "error": "picture_read_busy" }),
                StatusCode::TOO_MANY_REQUESTS,
                json!({ "error": "picture_read_busy" }),
            ),
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                json!({ "error": "picture_read_unavailable" }),
                StatusCode::UNPROCESSABLE_ENTITY,
                json!({ "error": "picture_read_unavailable" }),
            ),
            (
                StatusCode::SERVICE_UNAVAILABLE,
                json!({ "error": "upstream /secret/path" }),
                StatusCode::SERVICE_UNAVAILABLE,
                json!({ "error": "picture_read_worker_unavailable" }),
            ),
        ];
        for (up_st, up_body, want_st, want_body) in cases {
            *next.lock().await = (up_st, up_body);
            let resp = app
                .clone()
                .oneshot(json_req("POST", &uri, "{}"))
                .await
                .unwrap();
            assert_eq!(resp.status(), want_st);
            assert_eq!(body_json(resp).await, want_body);
        }
        let sent = seen.lock().await;
        assert_eq!(sent[0]["path"], "/lib/film.mkv");
        assert_eq!(sent[0]["extract"], false);
        assert_eq!(sent[0]["request_ocr"], true);
        assert_eq!(sent[0]["subtitle_tracks"][0]["index"], 2);
        handle.abort();
    }

    #[tokio::test]
    async fn prepare_picture_subtitles_fails_safely_for_older_or_unreachable_transcoder() {
        // An older transcoder ignores request_ocr and answers 200 with a track list.
        let app_mock = Router::new().route(
            "/api/transcode/subtitles/tracks",
            post(|| async { Json(json!({ "tracks": [], "complete": false, "pending": false })) }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let handle = tokio::spawn(async move { axum::serve(listener, app_mock).await.unwrap() });

        for url in [Some(base.as_str()), Some("http://127.0.0.1:1"), None] {
            let state = match url {
                Some(u) => test_state_with_transcoder(u).await,
                None => test_state().await,
            };
            let file_id = seed_media_file(&state, "/lib/film.mkv").await;
            let movie_id = seed_movie_for_file(&state, file_id).await;
            let resp = crate::build_router(state)
                .oneshot(json_req(
                    "POST",
                    format!("/api/media/subtitles/movie/{movie_id}/prepare-picture"),
                    "{}",
                ))
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE, "{url:?}");
            assert_eq!(
                body_json(resp).await,
                json!({ "error": "picture_read_worker_unavailable" })
            );
        }
        handle.abort();
    }
}
