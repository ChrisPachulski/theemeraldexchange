//! Stands in for `sidecars.rs` on a commit whose services cannot be linked in
//! the way it does: the same services, as their own binaries, over loopback.
//! Nothing here names a type of theirs, only environment variables, so it
//! works on any commit that builds them.
//!
//! `SECURITY_MATRIX_BINS` is the directory holding the binaries; without them
//! every path runs, only the gateway's own verdict is measured, and the suite
//! says so.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::time::Duration;

use axum::extract::Request;
use axum::http::StatusCode;

use crate::inventory::Surface;

/// Whether the services are real here: read once the fixture is up.
pub fn real() -> bool {
    REAL.get().copied().unwrap_or(false)
}
static REAL: OnceLock<bool> = OnceLock::new();

const PATIENCE: Duration = Duration::from_secs(4);
const DEAD: &str = "http://127.0.0.1:9";

struct Service {
    child: Child,
    port: u16,
}

pub struct Sidecars {
    services: Vec<(Surface, Service)>,
}

impl Drop for Sidecars {
    fn drop(&mut self) {
        for (_, s) in &mut self.services {
            let _ = s.child.kill();
        }
    }
}

pub enum Verdict {
    Refused(StatusCode),
    Empty(StatusCode),
    Ran(StatusCode, Option<axum::body::Bytes>),
}

impl Sidecars {
    pub async fn start(dir: &Path, media_db: &str, principal: &str, stream: &str) -> Sidecars {
        let bins = std::env::var_os("SECURITY_MATRIX_BINS").map(PathBuf::from);
        let mut services = vec![];
        for (surface, name, port_key, ready) in [
            (
                Surface::MediaCore,
                "media-core",
                "MEDIA_CORE_PORT",
                "/health",
            ),
            (
                Surface::Transcoder,
                "transcoder",
                "TRANSCODER_PORT",
                "/health",
            ),
            (Surface::Iptv, "iptv", "IPTV_PORT", "/healthz"),
        ] {
            let Some(bin) = bins.as_ref().map(|b| b.join(name)).filter(|b| b.is_file()) else {
                continue;
            };
            let port = std::net::TcpListener::bind("127.0.0.1:0")
                .and_then(|l| l.local_addr())
                .expect("a free port")
                .port();
            let p = |n: &str| dir.join(n).to_str().expect("utf-8 path").to_string();
            // Its own copy: a scan it is asked for must not prune the titles
            // the gateway reads ratings from.
            let own = p("media-core-own.db");
            std::fs::copy(media_db, &own).expect("copy media.db");
            let child = Command::new(bin)
                .current_dir(dir)
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap_or_default())
                .env("RUST_LOG", "off")
                .env(port_key, port.to_string())
                .env("INTERNAL_PRINCIPAL_SECRET", principal)
                .env("STREAM_TOKEN_SECRET", stream)
                .env("MEDIA_INTERNAL_PRINCIPAL_MODE", "enforce")
                .env("MEDIA_DB_PATH", own)
                .env("MEDIA_BOOT_SCAN", "0")
                .env("MEDIA_SCAN_INTERVAL_SECS", "0")
                .env("TRANSCODER_MEDIA_ROOT", p("no-library"))
                .env("TRANSCODER_TMP_DIR", p("transcode"))
                .env("TRANSCODER_FFMPEG_BIN", "/nonexistent/eex-test/ffmpeg")
                .env("TRANSCODER_KEYFRAME_WARM", "0")
                .env("XTREAM_HOST", DEAD)
                .env("XTREAM_USERNAME", "fixture")
                .env("XTREAM_PASSWORD", "fixture")
                .env("IPTV_EXTERNAL_EPG_URLS", DEAD)
                .env("IPTV_DB_PATH", p("iptv.db"))
                .env("IPTV_REMUX_TMP_DIR", p("remux"))
                .env("IPTV_FFMPEG_BIN", "/nonexistent/eex-test/ffmpeg")
                .env("IPTV_FEED_CHECK", "0")
                .env("DVR_ENABLED", "1")
                .env("DVR_DIR", p("dvr"))
                .env("DB_BACKUP_DIR", p("backups"))
                .env("ARR_MUTATE_RATE_CAPACITY", "1000000")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap_or_else(|e| panic!("start {name}: {e}"));
            let service = Service { child, port };
            for i in 0.. {
                if matches!(ask(port, "GET", ready, &[], &[]), Some((200, ..))) {
                    break;
                }
                assert!(i < 150, "{name} never answered {ready}");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            services.push((surface, service));
        }
        let _ = REAL.set(services.len() == 3);
        Sidecars { services }
    }

    pub async fn serve(&self, surface: Surface, req: Request) -> Verdict {
        let Some((_, s)) = self.services.iter().find(|(x, _)| *x == surface) else {
            return Verdict::Empty(StatusCode::NOT_FOUND);
        };
        let (port, method) = (s.port, req.method().to_string());
        let path = req
            .uri()
            .path_and_query()
            .map_or("/", |p| p.as_str())
            .to_string();
        let headers: Vec<(String, String)> = req
            .headers()
            .iter()
            .filter(|(k, _)| !matches!(k.as_str(), "content-length" | "transfer-encoding"))
            .filter_map(|(k, v)| Some((k.to_string(), v.to_str().ok()?.to_string())))
            .collect();
        let body = axum::body::to_bytes(req.into_body(), 8 << 20)
            .await
            .unwrap_or_default();
        let sent =
            tokio::task::spawn_blocking(move || ask(port, &method, &path, &headers, &body)).await;
        // No answer in time: the handler is past its checks and at work.
        let Ok(Some((status, json, body))) = sent else {
            return Verdict::Ran(StatusCode::OK, None);
        };
        let status = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
        match status.as_u16() {
            401 | 403 => Verdict::Refused(status),
            404 | 405 if !json => Verdict::Empty(status),
            _ if status.is_success() && json => Verdict::Ran(status, Some(body.into())),
            _ => Verdict::Ran(status, None),
        }
    }
}

/// One HTTP/1.0 exchange: the status, whether the body is JSON, the body.
/// HTTP/1.0, so the body is never chunked and ends where the connection does.
fn ask(
    port: u16,
    method: &str,
    path: &str,
    headers: &[(String, String)],
    body: &[u8],
) -> Option<(u16, bool, Vec<u8>)> {
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).ok()?;
    s.set_read_timeout(Some(PATIENCE)).ok()?;
    let mut head = format!(
        "{method} {path} HTTP/1.0\r\nhost: svc\r\ncontent-length: {}\r\n",
        body.len()
    );
    for (k, v) in headers {
        if k != "host" && k != "connection" {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
    }
    head.push_str("\r\n");
    s.write_all(head.as_bytes()).ok()?;
    s.write_all(body).ok()?;
    let mut buf = vec![];
    let mut chunk = [0u8; 16 * 1024];
    let end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i;
        }
        let n = s.read(&mut chunk).ok().filter(|n| *n > 0)?;
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..end]).to_ascii_lowercase();
    let status = head.split(' ').nth(1)?.parse().ok()?;
    let json = head.contains("content-type: application/json");
    let mut body = buf.split_off(end + 4);
    while body.len() < 8 << 20 {
        match s.read(&mut chunk) {
            Ok(n) if n > 0 => body.extend_from_slice(&chunk[..n]),
            _ => break,
        }
    }
    Some((status, json, body))
}

/// As in sidecars.rs, by the table alone.
pub async fn file_playlist_token(dir: &Path, jti: &str, sub: &str) {
    let path = dir.join("iptv.db");
    if !path.is_file() {
        return;
    }
    let url = format!("sqlite://{}", path.to_str().expect("utf-8 path"));
    let pool = sqlx::SqlitePool::connect(&url).await.expect("iptv.db");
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
