//! What stands behind the gateway's proxies: each sidecar's own router, in
//! this process, in enforce mode, so a cell's status is the one a caller gets
//! end to end and a check that lives in the sidecar is proven too.
//!
//! [`Sidecars::serve`] keeps only the verdict: a 401 or 403 is passed through,
//! a path no route matches is that router's 404 or 405, and anything else is
//! 200 plus a note that the handler ran. Whether a title exists or a provider
//! answers is not this suite's business; ffmpeg, whisper and every upstream
//! are absent, and all addresses are the loopback discard port.
//!
//! `scripts/security-suite.sh` swaps this file for `sidecars_process.rs` on a
//! commit whose sidecars do not build this way.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::Request;
use axum::http::StatusCode;
use tower::ServiceExt;

use crate::inventory::Surface;

/// These are the services' own handlers, not stand-ins.
pub fn real() -> bool {
    true
}
const DEAD: &str = "http://127.0.0.1:9";
/// A handler still working after this long is past its checks.
const PATIENCE: Duration = Duration::from_secs(2);

pub struct Sidecars {
    media_core: Router,
    transcoder: Router,
    iptv: Router,
}

pub enum Verdict {
    /// 401 or 403 from the sidecar's own checks.
    Refused(StatusCode),
    /// An empty 404 or 405: no such route (or a file handler's miss).
    Empty(StatusCode),
    /// The handler ran, and what it answered: a title that does not exist is
    /// still a caller let through. A JSON success body is kept for the
    /// gateway to read.
    Ran(StatusCode, Option<axum::body::Bytes>),
}

impl Sidecars {
    pub async fn start(dir: &Path, media_db: &str, principal: &str, stream: &str) -> Sidecars {
        Sidecars {
            media_core: media_core(dir, media_db, principal).await,
            transcoder: transcoder(dir, principal),
            iptv: iptv(dir, principal, stream).await,
        }
    }

    pub async fn serve(&self, surface: Surface, req: Request) -> Verdict {
        let router = match surface {
            Surface::MediaCore => &self.media_core,
            Surface::Transcoder => &self.transcoder,
            Surface::Iptv => &self.iptv,
            Surface::Edge => unreachable!("the edge is not a sidecar"),
        };
        // On its own task: a request given up on must not cancel the handler
        // inside a transaction.
        let task = tokio::spawn(router.clone().oneshot(req));
        let res = match tokio::time::timeout(PATIENCE, task).await {
            Ok(Ok(Ok(res))) => res,
            _ => return Verdict::Ran(StatusCode::OK, None),
        };
        let status = res.status();
        if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
            return Verdict::Refused(status);
        }
        let json = res
            .headers()
            .get("content-type")
            .is_some_and(|v| v.as_bytes().starts_with(b"application/json"));
        let unmatched = matches!(
            status,
            StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED
        );
        if unmatched && !json {
            return Verdict::Empty(status);
        }
        if !(status.is_success() && json) {
            return Verdict::Ran(status, None);
        }
        let body = axum::body::to_bytes(res.into_body(), 8 << 20).await;
        Verdict::Ran(status, body.ok())
    }
}

async fn media_core(dir: &Path, media_db: &str, principal: &str) -> Router {
    use media_core::config::{Config, PrincipalMode};
    let db = media_core::db::Db::connect(media_db)
        .await
        .expect("media.db");
    let config = Config {
        db_path: media_db.into(),
        library_roots: vec![],
        music_roots: vec![],
        photo_roots: vec![],
        audiobook_roots: vec![],
        youtube_roots: vec![],
        internal_principal_secret: Some(principal.into()),
        principal_mode: PrincipalMode::Enforce,
        tmdb_api_key: None,
        transcoder_url: None,
        opensubtitles_api_key: None,
        whisper_bin: None,
        subtitles_dir: dir.join("subtitles"),
        artwork_dir: dir.join("artwork"),
        images_dir: dir.join("images"),
        tmdb_image_base: DEAD.into(),
        ..Config::from_env().expect("media-core config")
    };
    media_core::build_router(media_core::AppState {
        artwork: Arc::new(media_core::artwork::Store::open(
            config.images_dir.clone(),
            config.image_cache_bytes,
        )),
        db,
        config: Arc::new(config),
        tmdb: media_core::tmdb::TmdbClient::new(None),
        // "A scan is running": POST /scan answers 409 past its admin check
        // instead of pruning the fixture library.
        scanning: Arc::new(std::sync::atomic::AtomicBool::new(true)),
        stream_semaphore: Arc::new(tokio::sync::Semaphore::new(64)),
        moments: None,
    })
}

fn transcoder(dir: &Path, principal: &str) -> Router {
    use transcoder::args::HwEncoder;
    use transcoder::concurrency::{Caps, Limiter};
    use transcoder::langid::LangId;
    use transcoder::session::SessionManager;
    transcoder::build_router(transcoder::AppState {
        sessions: SessionManager::new(
            Limiter::new(Caps::default()),
            "/nonexistent/eex-test/ffmpeg".into(),
            dir.join("transcode"),
            HwEncoder::Cpu,
        ),
        principal_mode: media_core::config::PrincipalMode::Enforce,
        internal_principal_secret: Some(Arc::new(principal.into())),
        langid: LangId::default(),
        subtext: transcoder::subtext::Subtext::new("/nonexistent/eex-test/ffmpeg", f64::INFINITY),
        subtitle_tools: Default::default(),
    })
}

async fn iptv(dir: &Path, principal: &str, stream: &str) -> Router {
    let p = |name: &str| dir.join(name).to_str().expect("utf-8 path").to_string();
    let config = iptv::config::Config::from_lookup(|k| {
        Some(match k {
            "STREAM_TOKEN_SECRET" => stream.to_string(),
            "INTERNAL_PRINCIPAL_SECRET" => principal.to_string(),
            "MEDIA_INTERNAL_PRINCIPAL_MODE" => "enforce".into(),
            "XTREAM_HOST" => DEAD.into(),
            "XTREAM_USERNAME" | "XTREAM_PASSWORD" => "fixture".into(),
            "IPTV_DB_PATH" => p("iptv.db"),
            "IPTV_REMUX_TMP_DIR" => p("remux"),
            "IPTV_FFMPEG_BIN" => "/nonexistent/eex-test/ffmpeg".into(),
            "IPTV_FEED_CHECK" => "0".into(),
            "DVR_ENABLED" => "1".into(),
            "DVR_DIR" => p("dvr"),
            "ARR_MUTATE_RATE_CAPACITY" => "1000000".into(),
            _ => return None,
        })
    })
    .expect("iptv config");
    let pool = iptv::db::open(&config.iptv_db_path).await.expect("iptv.db");
    iptv::api::router(iptv::api::AppState::new(pool, Arc::new(config)))
}

/// The playlist export only opens for a token on file. The row cannot be
/// revoked: another cell's account deletion must not decide this one's.
pub async fn file_playlist_token(dir: &Path, jti: &str, sub: &str) {
    let path = dir.join("iptv.db");
    let pool = iptv::db::open(path.to_str().expect("utf-8 path"))
        .await
        .expect("iptv.db");
    sqlx::query(
        "INSERT INTO iptv_playlist_tokens (jti, sub, issued_at, expires_at) \
         VALUES (?, ?, '2026-01-01T00:00:00.000Z', '2099-01-01T00:00:00.000Z')",
    )
    .bind(jti)
    .bind(sub)
    .execute(&pool)
    .await
    .expect("playlist token row");
    sqlx::query(
        "CREATE TRIGGER IF NOT EXISTS keep_tokens BEFORE UPDATE ON iptv_playlist_tokens \
         BEGIN SELECT RAISE(IGNORE); END",
    )
    .execute(&pool)
    .await
    .expect("playlist token trigger");
    pool.close().await;
}
