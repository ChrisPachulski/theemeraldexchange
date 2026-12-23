//! /api/transcode (routes/transcode.ts): the transcoder's HLS surface for
//! files that cannot direct-play. A `?t=` `remux` token bound to the session
//! in the path (`media:session:<sid>`) authenticates a cookieless hls.js or
//! AVPlayer; anything else needs the session. Either way the forward carries
//! an internal principal, which the transcoder's owner binding relies on.
//!
//! `/grant`, `/warm`, `/langid`, `/subtext` and `/subtitles/*` are server-to-server
//! control paths: the transcoder trusts the principal and takes a file path
//! from the body (`/subtext` and `/subtitles/track` answer with its dialogue,
//! whatever the caller's rating cap), and media-core calls them directly, so a
//! browser never reaches them through here.
//!
//! A session's own subtitle routes (`/session/<sid>/subtitles`,
//! `/session/<sid>/subs/<key>.vtt`) are ordinary session paths: the token
//! bound to `<sid>` covers them like the segments.

use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::Response;
use axum::routing::any;
use emerald_contracts::routes::TranscodeRoute;

use super::gate::{self, Gated, Who};
use super::media::FORWARD_RESPONSE;
use super::path::Target;
use super::{copy, principal_headers, query_without_token};
use crate::AppState;
use crate::arr::shared::{query_first, query_pairs};
use crate::media_token;
use crate::routes::err;
use media_core::playback_budget::TRANSCODE_TTFB;

/// Range on segments, revalidation of the manifest, and the client's
/// User-Agent: the transcoder serves AppleCoreMedia a finite VOD playlist
/// so AVKit shows a scrubber instead of a LIVE badge.
const FORWARD_REQUEST: &[&str] = &[
    "range",
    "if-range",
    "if-none-match",
    "if-modified-since",
    "user-agent",
];

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/transcode", any(proxy))
        .route("/api/transcode/{*rest}", any(proxy))
}

impl Gated for TranscodeRoute {
    async fn token(
        st: &AppState,
        target: &Target<Self>,
        query: &[(String, String)],
    ) -> Result<Option<Who>, Response> {
        let Some(token) = query_first(query, "t").filter(|t| !t.is_empty()) else {
            return Ok(None);
        };
        let rid = media_token::session_resource_id(target.capture("id"));
        match media_token::verify(
            &st.config.auth.stream_token_secret,
            token,
            &[media_token::HLS],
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

async fn proxy(State(st): State<AppState>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let (target, cleared) = match gate::gate::<TranscodeRoute>(&st, &parts).await {
        Ok(ok) => ok,
        // Hono's answer to an undecodable path here was its 404.
        Err(res) if res.status() == StatusCode::BAD_REQUEST => {
            return err(StatusCode::NOT_FOUND, "not_found");
        }
        Err(res) => return res,
    };
    let mut headers = match principal_headers(&st, &cleared, &parts.headers).await {
        Ok(h) => h,
        Err(res) => return res,
    };
    copy(&parts.headers, &mut headers, FORWARD_REQUEST);
    let forwarded = if matches!(parts.method, Method::GET | Method::HEAD) {
        None
    } else {
        copy(&parts.headers, &mut headers, &["content-type"]);
        Some(
            axum::body::to_bytes(body, usize::MAX)
                .await
                .unwrap_or_default(),
        )
    };

    let query = query_without_token(&parts.uri);
    let sent = st
        .proxy
        .send(&st, &cleared, &query, headers, forwarded, TRANSCODE_TTFB);
    let res = match sent.await {
        Ok(res) => res,
        Err(res) => return res,
    };

    // hls.js resolves segment URIs against the manifest URL and drops its
    // query, so the manifest is buffered and every URI gets the token back.
    let pairs = query_pairs(&parts.uri);
    if let Some(token) = query_first(&pairs, "t").filter(|t| !t.is_empty())
        && res.status().is_success()
        && cleared.path().ends_with(".m3u8")
    {
        let status = res.status();
        let mut out = HeaderMap::new();
        copy(res.headers(), &mut out, FORWARD_RESPONSE);
        out.entry(header::CONTENT_TYPE)
            .or_insert(HeaderValue::from_static("application/octet-stream"));
        let text = match res.bytes().await {
            Ok(b) => String::from_utf8_lossy(&b).into_owned(),
            Err(e) => {
                tracing::error!(event = "proxy", "transcoder manifest read failed: {e}");
                return err(StatusCode::INTERNAL_SERVER_ERROR, "internal");
            }
        };
        let rewritten = append_token_to_manifest(&text, token);
        // A fixed length, not chunked: a lost terminating chunk left hls.js
        // waiting out its 20 s manifest timeout. A growing EVENT playlist is
        // never edge-cached or tunnel-buffered.
        out.insert(header::CONTENT_LENGTH, HeaderValue::from(rewritten.len()));
        out.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        out.insert("x-accel-buffering", HeaderValue::from_static("no"));
        let mut r = Response::new(Body::from(rewritten));
        *r.status_mut() = status;
        *r.headers_mut() = out;
        return r;
    }
    // The session's subtitle list, asked for with the session token: every
    // track URL gets that token back, as the grant's entries did.
    if target.id() == TranscodeRoute::SessionSubtitles
        && res.status().is_success()
        && let Some(token) = query_first(&pairs, "t").filter(|t| !t.is_empty())
    {
        let status = res.status();
        let bytes = res.bytes().await.unwrap_or_default();
        return match super::media::tokened_subtitle_list(&bytes, token) {
            Some(body) => super::media::subtitle_list_response(status, body),
            None => err(StatusCode::BAD_GATEWAY, "bad_subtitle_list"),
        };
    }
    super::respond(res, Some(FORWARD_RESPONSE))
}

/// `?t=<token>` on every fetchable URI of an HLS manifest: bare relative
/// lines (segments, variant playlists) and every quoted `URI="..."` /
/// `URI='...'` attribute on any tag line (the fMP4 init map, the I-frame
/// playlist, renditions). Absolute URLs, other tags and blank lines are left
/// alone; a URI that already has a query gets `&`.
pub fn append_token_to_manifest(manifest: &str, token: &str) -> String {
    static URI_ATTR: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let uri_attr = URI_ATTR.get_or_init(|| {
        regex::Regex::new(r#"URI=(?:"([^"']+)"|'([^"']+)')"#).expect("static regex")
    });
    let tokenize = |uri: &str| {
        let absolute = uri
            .get(..7)
            .is_some_and(|p| p.eq_ignore_ascii_case("http://"))
            || uri
                .get(..8)
                .is_some_and(|p| p.eq_ignore_ascii_case("https://"));
        if absolute {
            return uri.to_string();
        }
        let sep = if uri.contains('?') { '&' } else { '?' };
        format!("{uri}{sep}t={token}")
    };
    manifest
        .split('\n')
        .map(|line| {
            let trimmed = auth::js_trim(line);
            if trimmed.starts_with('#') && uri_attr.is_match(trimmed) {
                return uri_attr
                    .replace_all(line, |c: &regex::Captures| match (c.get(1), c.get(2)) {
                        (Some(u), _) => format!("URI=\"{}\"", tokenize(u.as_str())),
                        (_, Some(u)) => format!("URI='{}'", tokenize(u.as_str())),
                        _ => c[0].to_string(),
                    })
                    .into_owned();
            }
            if trimmed.is_empty() || trimmed.starts_with('#') {
                return line.to_string();
            }
            tokenize(trimmed)
        })
        .collect::<Vec<_>>()
        .join("\n")
}
