//! GET /api/admin/updates: the running version and what the self-updater
//! (crates/updater) last did.
//!
//! The updater writes `status.json` into a folder the server sees read-only
//! (`/updates`). One way: there is nothing here the server could ask the
//! updater to do. The file is re-typed on the way out, never passed through.

use axum::Router;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::AppState;

const DEFAULT_FILE: &str = "/updates/status.json";
const MAX_BYTES: u64 = 64 * 1024;

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Last {
    version: String,
    /// `applied` | `sent_back`
    result: String,
    /// Unix seconds.
    at: u64,
    #[serde(default)]
    reason: Option<String>,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Waiting {
    version: String,
    since: u64,
    /// What it is waiting for, in words.
    reason: String,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Updates {
    /// `on` | `off` | `unavailable`
    automatic: String,
    #[serde(default)]
    checked_at: Option<u64>,
    #[serde(default)]
    last: Option<Last>,
    #[serde(default)]
    waiting: Option<Waiting>,
    /// Why updates are not arriving, when they are not.
    #[serde(default)]
    problem: Option<String>,
}

fn read(file: &str) -> Option<Updates> {
    use std::io::Read;
    let mut text = String::new();
    std::fs::File::open(file)
        .ok()?
        .take(MAX_BYTES)
        .read_to_string(&mut text)
        .ok()?;
    serde_json::from_str(&text).ok()
}

pub fn router() -> Router<AppState> {
    Router::new().route("/api/admin/updates", get(updates))
}

/// `updates` is null on an install without the updater.
async fn updates(State(st): State<AppState>, _admin: auth::RequireAdmin) -> Response {
    let file = std::env::var("EMERALD_UPDATES_STATUS").unwrap_or_else(|_| DEFAULT_FILE.into());
    let updates = tokio::task::spawn_blocking(move || read(&file))
        .await
        .ok()
        .flatten();
    axum::Json(json!({ "version": st.config.release, "updates": updates })).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{ADMIN, ALICE, get_req, member, send, state_in};

    #[test]
    fn the_status_file_is_retyped_and_a_bad_one_is_no_status() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("status.json");
        let path = file.to_str().unwrap();
        assert_eq!(read(path), None);
        std::fs::write(
            &file,
            r#"{"schema":1,"automatic":"on","checked_at":5,"extra":"dropped",
                "last":{"version":"1.2.0","result":"sent_back","at":4,"reason":"did not become healthy"}}"#,
        )
        .unwrap();
        let up = read(path).unwrap();
        assert_eq!(up.last.as_ref().unwrap().result, "sent_back");
        assert!(!serde_json::to_string(&up).unwrap().contains("dropped"));
        std::fs::write(&file, "{").unwrap();
        assert_eq!(read(path), None);
    }

    #[tokio::test]
    async fn only_an_admin_sees_it() {
        let dir = tempfile::tempdir().unwrap();
        let st = state_in(&dir, &[]).await;
        let app = crate::router(st.clone());
        let ask = |cookie: Option<String>| {
            let mut req = get_req("/api/admin/updates");
            if let Some(c) = cookie {
                req.headers_mut().insert("cookie", c.parse().unwrap());
            }
            req
        };
        assert_eq!(send(&app, ask(None)).await.status, 401);
        let user = member(&st, ALICE, "alice", "user").await;
        assert_eq!(send(&app, ask(Some(user))).await.status, 403);
        let admin = member(&st, ADMIN, "admin", "admin").await;
        let res = send(&app, ask(Some(admin))).await;
        assert_eq!(res.status, 200);
        let body: serde_json::Value = serde_json::from_str(&res.body).unwrap();
        assert_eq!(body["version"], st.config.release.as_str());
        assert!(body["updates"].is_null());
    }
}
