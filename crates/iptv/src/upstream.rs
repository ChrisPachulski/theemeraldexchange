//! The one place a live channel's upstream URL is decided. Every dialer (the
//! raw live proxy, the AVPlayer remux, the DVR recorder, the feed check's
//! capture) gets its URL from here, so "which source is this channel on" has
//! one answer:
//!
//! - an Xtream channel: `<host>/live/<user>/<pass>/<id>.ts`, needing the
//!   provider credentials;
//! - a tuner channel (an id in the reserved range, see [`crate::tuner`]): the
//!   stream URL its device's lineup listed, handed out only when it is plain
//!   http on that device's own stream authority, and needing no credentials.
//!
//! `Streams::upstream_for` is the async entry point (a tuner channel is a
//! database read). [`xtream_live_url`] is its pure Xtream half, for the one
//! caller that is synchronous and Xtream-only by signature (`dvr::live_url`).

use axum::http::StatusCode;
use axum::response::Response;
use sqlx::SqlitePool;

use crate::config::Config;
use crate::hls::{internal, json_error};
use crate::streams::{Streams, encode_uri_component};
use crate::tuner::{self, Source, TunerChannel};
use crate::xtream::Creds;

/// The Xtream live .ts URL of `stream_id`.
pub fn xtream_live_url(c: &Creds, stream_id: &str) -> String {
    format!(
        "{}/live/{}/{}/{stream_id}.ts",
        c.host,
        encode_uri_component(&c.username),
        encode_uri_component(&c.password)
    )
}

/// Where to dial for one channel. Not `Debug`: the URL of an Xtream channel
/// carries the provider credentials.
#[derive(Clone)]
pub struct Upstream {
    pub stream_id: String,
    pub url: String,
    pub source: Source,
    /// The lineup row, for a tuner channel: device, guide number, codecs.
    pub tuner: Option<TunerChannel>,
    creds: Option<Creds>,
}

impl Upstream {
    /// The URL of a candidate feed of this channel. An Xtream channel's
    /// siblings are other Xtream streams on the same credentials. A tuner
    /// channel has no cross-source sibling: any feed resolves to its own URL
    /// (resolve another device's channel with `upstream_for`).
    pub fn feed_url(&self, feed: &str) -> String {
        match &self.creds {
            Some(c) if feed != self.stream_id && !tuner::is_tuner_stream(feed) => {
                xtream_live_url(c, feed)
            }
            _ => self.url.clone(),
        }
    }

    /// The provider credentials behind an Xtream channel; None for a tuner's.
    pub fn creds(&self) -> Option<&Creds> {
        self.creds.as_ref()
    }

    /// The remux should re-encode from its first launch: the lineup already
    /// says the video is MPEG-2, which AVPlayer cannot take as a copy.
    pub fn reencode_hint(&self) -> bool {
        self.tuner.as_ref().is_some_and(TunerChannel::is_mpeg2)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum UpstreamError {
    /// An Xtream channel and no provider credentials (`xtream_credentials_missing`).
    NoCredentials(String),
    /// A tuner id that is not an enabled, unprotected channel of a known
    /// device, or whose stream URL is not on that device.
    UnknownChannel,
    Db(String),
}

impl UpstreamError {
    /// The response the byte routes give for it.
    pub fn response(&self) -> Response {
        match self {
            UpstreamError::NoCredentials(e) => internal(e),
            UpstreamError::UnknownChannel => json_error(StatusCode::NOT_FOUND, "not_found"),
            UpstreamError::Db(e) => internal(e),
        }
    }
}

impl std::fmt::Display for UpstreamError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            UpstreamError::NoCredentials(e) | UpstreamError::Db(e) => f.write_str(e),
            UpstreamError::UnknownChannel => f.write_str("unknown_channel"),
        }
    }
}

impl Streams {
    /// Resolve `stream_id` to the URL to dial and the source it is on.
    pub async fn upstream_for(
        &self,
        db: &SqlitePool,
        config: &Config,
        stream_id: &str,
    ) -> Result<Upstream, UpstreamError> {
        if let Some(id) = tuner::tuner_id(stream_id) {
            let ch = self
                .tuners
                .channel(db, id)
                .await
                .map_err(|e| UpstreamError::Db(e.to_string()))?
                .ok_or(UpstreamError::UnknownChannel)?;
            return Ok(Upstream {
                stream_id: stream_id.to_string(),
                url: ch.url.clone(),
                source: Source::Tuner,
                tuner: Some(ch),
                creds: None,
            });
        }
        let creds = Creds::from_config(config).map_err(UpstreamError::NoCredentials)?;
        Ok(Upstream {
            stream_id: stream_id.to_string(),
            url: xtream_live_url(&creds, stream_id),
            source: Source::Xtream,
            tuner: None,
            creds: Some(creds),
        })
    }
}
