//! "Is anyone watching?", for the self-updater, which never interrupts a film.
//!
//! Every playback request and every chunk of a stream marks the moment in
//! memory; at most every [`WRITE_EVERY`] the mark is also written to
//! `last-played` beside server.db (one line, unix seconds). The updater asks
//! with `emerald --busy` / `eex-gateway busy`, a second process that only
//! reads that file, so nothing about who watches what is served over HTTP.
//!
//! Playback is the last mark, not an open connection: a film paused and
//! forgotten holds its connection for days.

use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::{Body, Bytes, HttpBody};
use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::Response;

use crate::AppState;

const WRITE_EVERY: Duration = Duration::from_secs(15);
/// Playback this recent still counts as watching.
pub const DEFAULT_IDLE: Duration = Duration::from_secs(10 * 60);
const FILE: &str = "last-played";

/// Streams, their manifests and segments, and the player's progress reports.
const PLAYBACK: &[&str] = &[
    "/api/media/stream/",
    "/api/media/playback/",
    "/api/transcode/session/",
    "/api/iptv/stream/",
];

fn is_playback(method: &axum::http::Method, path: &str) -> bool {
    PLAYBACK.iter().any(|p| path.starts_with(p))
        || (path == "/api/media/watch" && method == axum::http::Method::POST)
        || (path.starts_with("/api/dvr/recordings/") && path.ends_with("/play"))
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Where the mark of the install that keeps `server_db` is.
pub fn mark_file(server_db: &str) -> PathBuf {
    Path::new(server_db).with_file_name(FILE)
}

pub struct Activity {
    file: PathBuf,
    written: AtomicU64,
}

impl Activity {
    pub fn new(server_db: &str) -> Activity {
        Activity {
            file: mark_file(server_db),
            written: AtomicU64::new(0),
        }
    }

    fn mark(&self) {
        let (now, last) = (now(), self.written.load(Ordering::Relaxed));
        if now < last.saturating_add(WRITE_EVERY.as_secs()) && now >= last {
            return;
        }
        if self
            .written
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
        {
            let file = self.file.clone();
            // Best effort: losing one mark is repaired by the next.
            tokio::task::spawn_blocking(move || std::fs::write(file, format!("{now}\n")));
        }
    }
}

/// Whether something was played within `idle`. No mark at all is "no"; a mark
/// from the future (the clock was set back) is not trusted beyond `idle`.
pub fn playing(server_db: &str, idle: Duration) -> bool {
    std::fs::read_to_string(mark_file(server_db))
        .ok()
        .and_then(|t| t.trim().parse::<u64>().ok())
        .is_some_and(|at| now().abs_diff(at) < idle.as_secs())
}

pub async fn track(State(st): State<AppState>, req: Request, next: Next) -> Response {
    let playback = is_playback(req.method(), req.uri().path());
    let res = next.run(req).await;
    if !playback || !res.status().is_success() {
        return res;
    }
    st.activity.mark();
    let activity = st.activity.clone();
    res.map(|body| Body::new(Marked { body, activity }))
}

/// The response body, unchanged, marking each chunk that goes out.
struct Marked {
    body: Body,
    activity: Arc<Activity>,
}

impl HttpBody for Marked {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Bytes>, axum::Error>>> {
        let polled = Pin::new(&mut self.body).poll_frame(cx);
        if let Poll::Ready(Some(Ok(_))) = &polled {
            self.activity.mark();
        }
        polled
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
    use axum::http::Method;

    #[test]
    fn playback_is_streams_segments_and_progress_and_nothing_else() {
        for p in [
            "/api/media/stream/movie/7",
            "/api/transcode/session/a/seg1.ts",
            "/api/iptv/stream/live/9.ts",
            "/api/dvr/recordings/x/play",
        ] {
            assert!(is_playback(&Method::GET, p), "{p}");
        }
        assert!(is_playback(&Method::POST, "/api/media/watch"));
        for p in [
            "/api/media/watch",
            "/api/media/movies",
            "/api/health",
            "/api/transcode/sessions",
            "/api/dvr/recordings",
        ] {
            assert!(!is_playback(&Method::GET, p), "{p}");
        }
    }

    #[test]
    fn a_mark_counts_until_it_is_older_than_the_idle_time() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("server.db");
        let db = db.to_str().unwrap();
        let idle = Duration::from_secs(600);
        assert!(!playing(db, idle), "nothing was ever played");
        let at = |secs: u64| std::fs::write(mark_file(db), format!("{secs}\n")).unwrap();
        at(now() - 30);
        assert!(playing(db, idle));
        at(now() - 700);
        assert!(!playing(db, idle));
        at(now() + 90_000);
        assert!(
            !playing(db, idle),
            "a clock set back must not block forever"
        );
        std::fs::write(mark_file(db), "garbage").unwrap();
        assert!(!playing(db, idle));
    }

    #[tokio::test]
    async fn each_chunk_of_a_stream_marks() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("server.db");
        let db = db.to_str().unwrap();
        let activity = Arc::new(Activity::new(db));
        let body = Body::new(Marked {
            body: Body::from("film"),
            activity,
        });
        assert_eq!(body.size_hint().exact(), Some(4));
        assert_eq!(axum::body::to_bytes(body, 10).await.unwrap(), "film");
        for _ in 0..100 {
            if playing(db, Duration::from_secs(60)) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the chunk was not marked");
    }
}
