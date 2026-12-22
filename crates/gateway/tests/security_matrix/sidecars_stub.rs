//! Stands in for `sidecars.rs` on a revision whose sidecar crates cannot be
//! built the way it does: every path runs, so only the gateway's own verdict
//! is measured. Checks that live in a sidecar are then not proven, and the
//! suite says so.

use std::path::Path;

use axum::extract::Request;
use axum::http::StatusCode;

use crate::inventory::Surface;

pub const REAL: bool = false;

pub struct Sidecars;

#[allow(dead_code)]
pub enum Verdict {
    Refused(StatusCode),
    Empty(StatusCode),
    Ran(StatusCode, Option<axum::body::Bytes>),
}

impl Sidecars {
    pub async fn start(_: &Path, _: &str, _: &str, _: &str) -> Sidecars {
        Sidecars
    }
    pub async fn serve(&self, _: Surface, _: Request) -> Verdict {
        Verdict::Empty(StatusCode::NOT_FOUND)
    }
}

pub async fn file_playlist_token(_: &Path, _: &str, _: &str) {}

pub fn body(bytes: axum::body::Bytes) -> axum::body::Body {
    axum::body::Body::from(bytes)
}
