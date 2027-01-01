//! HTTP surface. `/health` + `/version` are public; everything under
//! `/api/media/*` sits behind the internal-principal layer.
//!
//! The routes themselves are data ([`MEDIA_ROUTES`], which the gateway also
//! allow-lists from): a new route needs an entry there, an arm in `handler`
//! and a gateway policy, or the build fails.
//!
//! This module owns the router assembly, the principal layer wiring, and the
//! helpers more than one resource needs (pagination, FTS escaping, path
//! containment, acting-sub resolution, the admin gate). Handlers live in the
//! per-resource submodules below and are re-exported here where other crates
//! consume the type.

use axum::Json;
use axum::extract::{Path, Query, Request, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{MethodFilter, MethodRouter, on};
use axum::{Extension, Router, middleware};
use emerald_contracts::internal_principal::InternalClaims;
use emerald_contracts::routes::{MEDIA_ROUTES, MediaRoute, Route};
use serde::Deserialize;
use serde_json::{Value, json};
use tower::ServiceExt;
use tower_http::services::ServeFile;

use crate::auth::principal_layer;
use crate::capability::{self, ClientCaps};
use crate::config::PrincipalMode;
use crate::error::{AppError, AppResult};
use crate::models::{EpisodeRow, MediaFileRow, MovieRow, ShowRow, WatchStateRow};
use crate::route_table::mount;
use crate::{AppState, SCHEMA_VERSION};

mod audiobooks;
mod catalog;
mod chapters;
mod collections;
mod content_marks;
mod duplicates;
mod fix_match;
mod health;
mod images;
mod import;
mod language;
mod library;
mod markers;
mod moments;
mod music;
mod photos;
mod playlists;
mod podcasts;
mod refresh;
mod room;
mod scan;
mod second_reading;
mod stores;
mod stream;
mod subtitles;
#[cfg(test)]
pub(crate) mod testsupport;
mod themes;
mod watch;
mod youtube;

pub use markers::{MarkerQuery, MarkerUpsert};
pub use podcasts::PodcastAddBody;
pub use room::CAPTURE_BODY_LIMIT;
pub(crate) use room::{
    clear_programmes as clear_room_programmes, programme_args, purge_expired as purge_room_sessions,
};
pub use stores::{ListItemBody, ListItemQuery, NameBody, ReorderBody};
pub use subtitles::{SubtitleFileQuery, SubtitleLangBody};
pub use watch::{WatchQuery, WatchUpsert};

use self::audiobooks::{get_audiobook, list_audiobooks};
use self::chapters::get_chapters;
use self::collections::{
    add_collection_item, create_collection, delete_collection, delete_collection_item,
    get_collection, list_collections, rename_collection,
};
use self::content_marks::{
    delete_content_mark, get_content_marks, get_content_reports, get_review_films,
    get_title_review, post_content_report, post_manual_mark, post_reviewed, put_content_mark,
    put_content_marks,
};
use self::duplicates::list_duplicates;
use self::fix_match::{fix_match, match_candidates};
use self::health::{health, version};
use self::images::get_image;
use self::import::{IMPORT_BODY_LIMIT, import_backup, import_watch};
use self::language::list_language_checks;
use self::library::{
    get_episode, get_movie, get_show, list_episodes, list_episodes_all, list_movies, list_shows,
};
use self::markers::{delete_marker, get_markers, marker_coverage, put_marker};
use self::moments::{moments_status, search_moments};
use self::music::{list_albums, list_artists, list_tracks};
use self::photos::{list_photos, photo_file};
use self::playlists::{
    add_playlist_item, create_playlist, delete_playlist, delete_playlist_item, get_playlist,
    list_playlists, rename_playlist, reorder_playlist,
};
use self::podcasts::{
    add_podcast, delete_podcast, list_podcast_episodes, list_podcasts, refresh_podcast_route,
};
use self::refresh::refresh_title;
use self::room::{
    create_room_session, delete_room_profile, delete_room_session, list_room_profiles,
    list_room_sessions, post_room_capture, room_signal, solve_room_session,
};
use self::scan::{scan_status, trigger_scan};
use self::second_reading::list_second_reading;
use self::stream::{
    play_grant, prepare_picture_subtitles, stream_file, stream_subtitle_track, stream_subtitles,
};
use self::subtitles::{
    download_subtitle, get_subtitle_schedule, list_subtitles, put_subtitle_schedule,
    subtitle_coverage, subtitle_file, subtitle_job_status, transcribe_subtitle,
};
use self::themes::show_theme;
use self::watch::{
    delete_watch, delete_watch_one, get_next_up, get_watch, post_watch, post_watch_bulk,
};
use self::youtube::{
    list_youtube_channels, list_youtube_videos, youtube_channel_art, youtube_thumb,
};

/// Bounded total-request timeout for the small, fast JSON/metadata handlers. The
/// streaming route is intentionally excluded (see [`router`]).
const API_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

pub fn router(state: AppState) -> Router {
    // §7-2: the fast JSON/metadata handlers get a bounded TimeoutLayer so a
    // wedged query cannot pin a connection indefinitely. The direct-play
    // `/stream` route is split out and NOT wrapped — a blanket request timeout
    // there would truncate a legitimate multi-hour playback. Its abuse vector
    // (too many long-lived streams) is instead bounded by the per-instance
    // `stream_semaphore` that `stream_file` acquires.
    let stream = |r: &&'static Route<MediaRoute>| matches!(r.id, MediaRoute::StreamFile);
    let slow = |r: &&'static Route<MediaRoute>| {
        matches!(
            r.id,
            MediaRoute::RoomSignal
                | MediaRoute::AddRoomCapture
                | MediaRoute::SolveRoomSession
                | MediaRoute::ImportBackup
                | MediaRoute::ImportWatch
        )
    };
    let public =
        |r: &&'static Route<MediaRoute>| matches!(r.id, MediaRoute::Health | MediaRoute::Version);
    let timed_api = mount(
        MEDIA_ROUTES
            .iter()
            .filter(|r| !public(r) && !stream(r) && !slow(r)),
        handler,
    )
    .layer(tower_http::timeout::TimeoutLayer::with_status_code(
        StatusCode::REQUEST_TIMEOUT,
        API_REQUEST_TIMEOUT,
    ));
    let stream_api = mount(MEDIA_ROUTES.iter().filter(stream), handler);

    // Room correction's slow calls: a recording uploaded over Wi-Fi, five
    // minutes of sound to encode, a solve. And an import's: a copy of media.db,
    // and a history behind a running scan. The timeout only bounds a stuck one.
    let slow_api = mount(MEDIA_ROUTES.iter().filter(slow), handler).layer(
        tower_http::timeout::TimeoutLayer::with_status_code(
            StatusCode::REQUEST_TIMEOUT,
            crate::playback_budget::ROOM_REQUEST_TIMEOUT,
        ),
    );

    let api = timed_api
        .merge(stream_api)
        .merge(slow_api)
        .layer(middleware::from_fn_with_state(
            state.clone(),
            principal_layer,
        ));

    mount(MEDIA_ROUTES.iter().filter(public), handler)
        .merge(api)
        .with_state(state)
}

/// The handler behind each route of [`MEDIA_ROUTES`].
fn handler(id: MediaRoute, m: MethodFilter) -> MethodRouter<AppState> {
    match id {
        MediaRoute::Health => on(m, health),
        MediaRoute::Version => on(m, version),
        MediaRoute::ListMovies => on(m, list_movies),
        MediaRoute::GetMovie => on(m, get_movie),
        MediaRoute::ListShows => on(m, list_shows),
        MediaRoute::GetShow => on(m, get_show),
        MediaRoute::ListShowEpisodes => on(m, list_episodes),
        MediaRoute::ListEpisodes => on(m, list_episodes_all),
        MediaRoute::GetEpisode => on(m, get_episode),
        MediaRoute::ListArtists => on(m, list_artists),
        MediaRoute::ListAlbums => on(m, list_albums),
        MediaRoute::ListTracks => on(m, list_tracks),
        MediaRoute::PlayGrant => on(m, play_grant),
        MediaRoute::GetWatch => on(m, get_watch),
        MediaRoute::PostWatch => on(m, post_watch),
        MediaRoute::DeleteWatch => on(m, delete_watch),
        MediaRoute::NextUp => on(m, get_next_up),
        MediaRoute::WatchBulk => on(m, post_watch_bulk),
        MediaRoute::DeleteWatchOne => on(m, delete_watch_one),
        MediaRoute::ListPlaylists => on(m, list_playlists),
        MediaRoute::CreatePlaylist => on(m, create_playlist),
        MediaRoute::GetPlaylist => on(m, get_playlist),
        MediaRoute::RenamePlaylist => on(m, rename_playlist),
        MediaRoute::DeletePlaylist => on(m, delete_playlist),
        MediaRoute::AddPlaylistItem => on(m, add_playlist_item),
        MediaRoute::ReorderPlaylist => on(m, reorder_playlist),
        MediaRoute::DeletePlaylistItem => on(m, delete_playlist_item),
        MediaRoute::ListCollections => on(m, list_collections),
        MediaRoute::CreateCollection => on(m, create_collection),
        MediaRoute::GetCollection => on(m, get_collection),
        MediaRoute::RenameCollection => on(m, rename_collection),
        MediaRoute::DeleteCollection => on(m, delete_collection),
        MediaRoute::AddCollectionItem => on(m, add_collection_item),
        MediaRoute::DeleteCollectionItem => on(m, delete_collection_item),
        MediaRoute::ListPhotos => on(m, list_photos),
        MediaRoute::PhotoFile => on(m, photo_file),
        MediaRoute::GetImage => on(m, get_image),
        MediaRoute::ShowTheme => on(m, show_theme),
        MediaRoute::ListAudiobooks => on(m, list_audiobooks),
        MediaRoute::GetAudiobook => on(m, get_audiobook),
        MediaRoute::YoutubeChannels => on(m, list_youtube_channels),
        MediaRoute::YoutubeChannelArt => on(m, youtube_channel_art),
        MediaRoute::YoutubeVideos => on(m, list_youtube_videos),
        MediaRoute::YoutubeThumb => on(m, youtube_thumb),
        MediaRoute::ListPodcasts => on(m, list_podcasts),
        MediaRoute::AddPodcast => on(m, add_podcast),
        MediaRoute::DeletePodcast => on(m, delete_podcast),
        MediaRoute::RefreshPodcast => on(m, refresh_podcast_route),
        MediaRoute::ListPodcastEpisodes => on(m, list_podcast_episodes),
        MediaRoute::SubtitleJobStatus => on(m, subtitle_job_status),
        MediaRoute::SubtitleCoverage => on(m, subtitle_coverage),
        MediaRoute::GetSubtitleSchedule => on(m, get_subtitle_schedule),
        MediaRoute::PutSubtitleSchedule => on(m, put_subtitle_schedule).layer(
            axum::extract::DefaultBodyLimit::max(crate::subtitle_prep::schedule::MAX_BODY_BYTES),
        ),
        MediaRoute::ListSubtitles => on(m, list_subtitles),
        MediaRoute::SubtitleFile => on(m, subtitle_file),
        MediaRoute::DownloadSubtitle => on(m, download_subtitle),
        MediaRoute::TranscribeSubtitle => on(m, transcribe_subtitle),
        MediaRoute::PreparePictureSubtitles => on(m, prepare_picture_subtitles).layer(
            axum::extract::DefaultBodyLimit::max(stream::MAX_PREPARE_PICTURE_BODY_BYTES),
        ),
        MediaRoute::GetMarkers => on(m, get_markers),
        MediaRoute::PutMarker => on(m, put_marker),
        MediaRoute::DeleteMarker => on(m, delete_marker),
        MediaRoute::MarkerCoverage => on(m, marker_coverage),
        MediaRoute::GetContentMarks => on(m, get_content_marks),
        // A dense film's marks run past the default body limit.
        MediaRoute::PutContentMarks => on(m, put_content_marks).layer(
            axum::extract::DefaultBodyLimit::max(content_marks::MAX_MARKS_BODY_BYTES),
        ),
        MediaRoute::PostManualMark => on(m, post_manual_mark),
        MediaRoute::ListReviewFilms => on(m, get_review_films),
        MediaRoute::GetTitleReview => on(m, get_title_review),
        MediaRoute::PutContentMark => on(m, put_content_mark),
        MediaRoute::PostReviewed => on(m, post_reviewed),
        MediaRoute::DeleteContentMark => on(m, delete_content_mark),
        MediaRoute::ListContentReports => on(m, get_content_reports),
        MediaRoute::PostContentReport => on(m, post_content_report),
        MediaRoute::GetChapters => on(m, get_chapters),
        MediaRoute::MomentsStatus => on(m, moments_status),
        MediaRoute::SearchMoments => on(m, search_moments),
        MediaRoute::ImportBackup => on(m, import_backup),
        MediaRoute::ImportWatch => {
            on(m, import_watch).layer(axum::extract::DefaultBodyLimit::max(IMPORT_BODY_LIMIT))
        }
        MediaRoute::TriggerScan => on(m, trigger_scan),
        MediaRoute::ScanStatus => on(m, scan_status),
        MediaRoute::RefreshTitle => on(m, refresh_title),
        MediaRoute::MatchCandidates => on(m, match_candidates),
        MediaRoute::FixMatch => on(m, fix_match),
        MediaRoute::ListDuplicates => on(m, list_duplicates),
        MediaRoute::ListLanguageChecks => on(m, list_language_checks),
        MediaRoute::ListSecondReading => on(m, list_second_reading),
        MediaRoute::StreamFile => on(m, stream_file),
        MediaRoute::StreamSubtitles => on(m, stream_subtitles),
        MediaRoute::StreamSubtitleTrack => on(m, stream_subtitle_track),
        MediaRoute::ListRoomSessions => on(m, list_room_sessions),
        MediaRoute::CreateRoomSession => on(m, create_room_session),
        MediaRoute::DeleteRoomSession => on(m, delete_room_session),
        MediaRoute::RoomSignal => on(m, room_signal),
        // Reads its own body, up to CAPTURE_BODY_LIMIT, when its turn comes.
        MediaRoute::AddRoomCapture => on(m, post_room_capture),
        MediaRoute::SolveRoomSession => on(m, solve_room_session),
        MediaRoute::ListRoomProfiles => on(m, list_room_profiles),
        MediaRoute::DeleteRoomProfile => on(m, delete_room_profile),
    }
}

/// List-endpoint query params. Every field here is evaluated — do not add
/// accepted-but-ignored params (a `genre` filter was once deserialized and
/// silently dropped; nothing in server/ or the SPA ever sent it).
#[derive(Debug, Deserialize)]
pub struct ListQuery {
    pub q: Option<String>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

/// Normalize the pagination knobs: limit defaults to 50 and clamps to
/// `1..=200`; offset defaults to 0 and never goes negative.
pub(crate) fn paginate(limit: Option<i64>, offset: Option<i64>) -> (i64, i64) {
    let limit = limit.unwrap_or(50).clamp(1, 200);
    let offset = offset.unwrap_or(0).max(0);
    (limit, offset)
}

/// Turn a free-text search box value into a safe FTS5 MATCH expression (§7-7).
///
/// Each whitespace-separated word becomes a double-quoted prefix term
/// (`"word"*`) AND-ed together, so "the dark" matches a row with a token
/// starting with "the" and one starting with "dark", case- and diacritic-folded
/// by the unicode61/remove_diacritics tokenizer. Quoting makes every term a
/// string literal, so FTS5 operators a user might type (`-`, `*`, `:`, `(`, `"`,
/// `AND`/`OR`/`NOT`) cannot inject query syntax. Returns `None` when the term
/// has no usable tokens, so the caller falls back to the unfiltered listing.
pub(crate) fn fts_query(raw: &str) -> Option<String> {
    let terms: Vec<String> = raw
        .split_whitespace()
        .map(|w| w.replace('"', "").trim().to_string())
        .filter(|w| !w.is_empty())
        .map(|w| format!("\"{w}\"*"))
        .collect();
    if terms.is_empty() {
        None
    } else {
        Some(terms.join(" "))
    }
}

/// Page-only query params for the endpoints with no search box (photos,
/// audiobooks, podcast episodes).
#[derive(Debug, Deserialize)]
pub struct PageQuery {
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

/// Content type by extension for the photo and YouTube file endpoints.
pub(super) fn image_content_type(path: &str) -> &'static str {
    match path.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()) {
        Some(ext) => match ext.as_str() {
            "jpg" | "jpeg" => "image/jpeg",
            "png" => "image/png",
            "gif" => "image/gif",
            "webp" => "image/webp",
            "heic" | "heif" => "image/heic",
            "tif" | "tiff" => "image/tiff",
            "bmp" => "image/bmp",
            _ => "application/octet-stream",
        },
        None => "application/octet-stream",
    }
}

/// Defense-in-depth: a streamed path must resolve inside one of the configured
/// library roots. The path is DB-sourced (not raw user input), but a buggy or
/// poisoned scan could persist a path containing `..` or a symlink escaping the
/// library; we must never serve such a file. Canonicalizes both sides so `..`
/// and symlinks are resolved before the prefix check. With no roots configured
/// (dev/tests), containment is skipped. Uses `tokio::fs` so the canonicalize
/// syscalls (blocking FS I/O, possibly against a stalled mount) run off the
/// async runtime instead of pinning a request worker.
async fn path_within_roots(path: &std::path::Path, roots: &[std::path::PathBuf]) -> bool {
    if roots.is_empty() {
        return true;
    }
    let Ok(canon) = tokio::fs::canonicalize(path).await else {
        return false;
    };
    for r in roots {
        if let Ok(root) = tokio::fs::canonicalize(r).await
            && canon.starts_with(&root)
        {
            return true;
        }
    }
    false
}

/// Resolve the acting `sub`. A verified internal principal is always
/// authoritative. The client-supplied `?sub=` fallback is honored **only** in
/// `Off` mode (local/dev, no auth boundary). In `log`/`enforce` mode, trusting
/// `?sub=` would be an IDOR: an authenticated caller — or, in `log` mode, one
/// whose token simply failed to verify — could read or overwrite any other
/// user's watch state by naming their `sub`. So outside `Off` mode the only
/// accepted identity is the verified principal.
fn acting_sub(
    claims: &Option<InternalClaims>,
    query_sub: Option<String>,
    mode: &PrincipalMode,
) -> AppResult<String> {
    if let Some(c) = claims {
        return Ok(c.sub.clone());
    }
    if *mode != PrincipalMode::Off {
        return Err(AppError::Unauthorized(
            "internal-principal required to resolve acting user".into(),
        ));
    }
    match query_sub.filter(|s| !s.is_empty()) {
        Some(s) => Ok(s),
        None => Err(AppError::BadRequest("sub required".into())),
    }
}

/// Admin gate for marker writes. Mirrors `authorize_scan`: `Off` mode (local
/// dev, no auth boundary) allows; otherwise only a verified `admin` principal.
fn require_admin(claims: &Option<InternalClaims>, mode: &PrincipalMode) -> AppResult<()> {
    if *mode == PrincipalMode::Off {
        return Ok(());
    }
    let is_admin = claims.as_ref().map(|c| c.role == "admin").unwrap_or(false);
    if is_admin {
        Ok(())
    } else {
        Err(AppError::Unauthorized("admin role required".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn require_admin_gate() {
        use emerald_contracts::internal_principal::{DEFAULT_TTL_SECS, InternalClaims};
        let now = 1_748_000_000;
        let claims = |role: &str| {
            Some(InternalClaims {
                iss: "eex".into(),
                sub: "plex:1".into(),
                role: role.into(),
                auth_mode: "plex".into(),
                server_id: "s".into(),
                device_id: None,
                req_id: "r".into(),
                iat: now,
                exp: now + DEFAULT_TTL_SECS,
            })
        };
        assert!(require_admin(&claims("admin"), &PrincipalMode::Enforce).is_ok());
        assert!(matches!(
            require_admin(&claims("user"), &PrincipalMode::Enforce),
            Err(AppError::Unauthorized(_))
        ));
        // Off mode (local dev) allows even without claims.
        assert!(require_admin(&None, &PrincipalMode::Off).is_ok());
    }

    #[tokio::test]
    async fn acting_sub_rejects_query_sub_outside_off_mode() {
        use emerald_contracts::internal_principal::{DEFAULT_TTL_SECS, InternalClaims};
        // Off mode: ?sub= is honored (local/dev).
        assert_eq!(
            acting_sub(&None, Some("plex:1".into()), &PrincipalMode::Off).unwrap(),
            "plex:1"
        );
        // Log mode with no verified claims (e.g. a token that failed to
        // verify): ?sub= must be REJECTED — this is the IDOR guard.
        let err = acting_sub(&None, Some("plex:victim".into()), &PrincipalMode::Log);
        assert!(matches!(err, Err(AppError::Unauthorized(_))));
        // Enforce mode likewise rejects a bare ?sub=.
        let err = acting_sub(&None, Some("plex:victim".into()), &PrincipalMode::Enforce);
        assert!(matches!(err, Err(AppError::Unauthorized(_))));
        // A verified principal is always authoritative and ignores ?sub=.
        let now = 1_748_000_000;
        let claims = Some(InternalClaims {
            iss: "eex".into(),
            sub: "plex:real".into(),
            role: "user".into(),
            auth_mode: "plex".into(),
            server_id: "srv".into(),
            device_id: None,
            req_id: "r1".into(),
            iat: now,
            exp: now + DEFAULT_TTL_SECS,
        });
        assert_eq!(
            acting_sub(
                &claims,
                Some("plex:attacker".into()),
                &PrincipalMode::Enforce
            )
            .unwrap(),
            "plex:real"
        );
    }
}
