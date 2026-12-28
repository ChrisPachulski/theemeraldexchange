//! HLS manifest and segment delivery handlers for transcode sessions.

use std::time::Duration;

use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::http::StatusCode;
use axum::http::header::USER_AGENT;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use emerald_contracts::internal_principal::InternalClaims;
use serde_json::json;

use crate::session::{SIDECAR_SUBTITLE_NAME, segment_index};

use super::{
    AppState, forbidden, session_authorized, session_not_found, subtitle_not_found, vtt_response,
    vtt_response_vary_ua,
};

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

pub(super) async fn session_manifest(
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
pub(super) async fn session_segment(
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
