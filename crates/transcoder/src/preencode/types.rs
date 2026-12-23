//! Shared wire types for the pre-encode store: the QUEUE the predictor writes
//! and the worker reads, the PLAY LOG the transcoder writes and the predictor
//! reads, and the stable client-profile serialization both carry.
//!
//! Everything here is plain serde data with no behaviour beyond
//! canonicalization, so the predictor can depend on this module alone.
//!
//! ## Files (all inside `TRANSCODER_PREENCODE_DIR`)
//!
//! * [`QUEUE_FILE_NAME`] (`queue.json`) — one [`QueueFile`] document, replaced
//!   atomically (write a temp file, rename) by the predictor. The worker
//!   re-reads it before every job, so a rewrite takes effect at the next title.
//! * [`PLAY_LOG_FILE_NAME`] (`plays.jsonl`) — one [`PlayRecord`] per line,
//!   appended by the transcoder for every successfully started session and
//!   trimmed to a bounded size. Read-only for the predictor.
//!
//! ## Queue example
//!
//! ```json
//! {
//!   "version": 1,
//!   "generated_at": 1766400000,
//!   "jobs": [
//!     {
//!       "file_id": 4821,
//!       "media_kind": "episode",
//!       "priority": 100,
//!       "file": {
//!         "id": 4821,
//!         "path": "/media/tv/Show/S01E02.mkv",
//!         "container": "matroska",
//!         "size_bytes": 1503238553,
//!         "duration_secs": 2580,
//!         "video_codec": "hevc",
//!         "video_height": 1080,
//!         "video_profile": "Main 10",
//!         "video_codec_tag": null,
//!         "hdr_format": null,
//!         "audio_tracks_json": "[{\"index\":1,\"codec\":\"eac3\",\"channels\":6,\"language\":\"eng\"}]",
//!         "subtitle_tracks_json": "[]"
//!       },
//!       "profile": {
//!         "containers": ["mp4"],
//!         "video_codecs": ["h264"],
//!         "audio_codecs": ["aac"],
//!         "max_height": 1080,
//!         "hdr": false,
//!         "max_bitrate": null,
//!         "aac_max_channels": 2,
//!         "hls_fmp4_hevc": false,
//!         "native_hls": false,
//!         "alt_audio": false,
//!         "dolby_vision": false,
//!         "force_transcode": false
//!       }
//!     }
//!   ]
//! }
//! ```

use media_core::capability::ClientCaps;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Queue document version this build reads and writes.
pub const QUEUE_VERSION: u32 = 1;
/// Queue file name inside the store directory (predictor → worker).
pub const QUEUE_FILE_NAME: &str = "queue.json";
/// Play-log file name inside the store directory (transcoder → predictor).
pub const PLAY_LOG_FILE_NAME: &str = "plays.jsonl";

/// The source file's probe metadata, in EXACTLY the shape media-core sends as
/// the `file` object of `POST /api/transcode/grant` (its `media_files` row
/// columns, same names). The worker plans from this through the same code the
/// grant uses, so a job only reproduces a live session's ffmpeg argv — and is
/// only ever served — when these fields equal what media-core sends at Play.
/// Copy the row as it is; do not re-probe or normalize.
pub type SourceFile = crate::routes::GrantFile;

/// Everything about the CLIENT that changes the transcode plan, in a canonical
/// form: the codec/container lists are trimmed, lowercased, sorted and
/// de-duplicated (the planner only tests membership, case-insensitively), so
/// two requests from the same kind of device always serialize identically.
///
/// It is [`ClientCaps`] plus `force_transcode`, the one per-request mode that
/// also changes the plan. A profile with a `max_bitrate` (the web Quality
/// pick) is a different profile from one without: it produces a different
/// encode and therefore a different store entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapsProfile {
    #[serde(default)]
    pub containers: Vec<String>,
    #[serde(default)]
    pub video_codecs: Vec<String>,
    #[serde(default = "default_audio_codecs")]
    pub audio_codecs: Vec<String>,
    #[serde(default)]
    pub max_height: Option<i64>,
    #[serde(default)]
    pub hdr: bool,
    /// Client bitrate cap in bits/second, as sent on the wire.
    #[serde(default)]
    pub max_bitrate: Option<i64>,
    #[serde(default = "default_aac_max_channels")]
    pub aac_max_channels: i64,
    #[serde(default)]
    pub hls_fmp4_hevc: bool,
    /// Omitted when false, so every profile recorded without it keeps its key.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hls_fmp4_av1: bool,
    #[serde(default)]
    pub native_hls: bool,
    #[serde(default)]
    pub alt_audio: bool,
    #[serde(default)]
    pub dolby_vision: bool,
    /// Omitted when false, as `hls_fmp4_av1`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub original_file: bool,
    /// The grant's `force_transcode` (client asked for buffered HLS delivery
    /// even though the file could direct-play).
    #[serde(default)]
    pub force_transcode: bool,
}

fn default_audio_codecs() -> Vec<String> {
    vec!["aac".to_string()]
}

fn default_aac_max_channels() -> i64 {
    2
}

fn canonical_list(list: &[String]) -> Vec<String> {
    let mut out: Vec<String> = list
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    out.sort();
    out.dedup();
    out
}

impl CapsProfile {
    /// The profile of one grant request.
    pub fn from_request(caps: &ClientCaps, force_transcode: bool) -> Self {
        CapsProfile {
            containers: canonical_list(&caps.containers),
            video_codecs: canonical_list(&caps.video_codecs),
            audio_codecs: canonical_list(&caps.audio_codecs),
            max_height: caps.max_height,
            hdr: caps.hdr,
            max_bitrate: caps.max_bitrate,
            aac_max_channels: caps.aac_max_channels,
            hls_fmp4_hevc: caps.hls_fmp4_hevc,
            hls_fmp4_av1: caps.hls_fmp4_av1,
            native_hls: caps.native_hls,
            alt_audio: caps.alt_audio,
            dolby_vision: caps.dolby_vision,
            original_file: caps.original_file,
            force_transcode,
        }
    }

    /// Re-canonicalize a profile read from disk (a hand-written queue may not
    /// be sorted or lowercased).
    pub fn canonical(&self) -> Self {
        CapsProfile {
            containers: canonical_list(&self.containers),
            video_codecs: canonical_list(&self.video_codecs),
            audio_codecs: canonical_list(&self.audio_codecs),
            ..self.clone()
        }
    }

    /// The caps to replay through the planner.
    pub fn to_caps(&self) -> ClientCaps {
        ClientCaps {
            containers: self.containers.clone(),
            video_codecs: self.video_codecs.clone(),
            max_height: self.max_height,
            hdr: self.hdr,
            max_bitrate: self.max_bitrate,
            audio_codecs: self.audio_codecs.clone(),
            aac_max_channels: self.aac_max_channels,
            hls_fmp4_hevc: self.hls_fmp4_hevc,
            hls_fmp4_av1: self.hls_fmp4_av1,
            native_hls: self.native_hls,
            alt_audio: self.alt_audio,
            dolby_vision: self.dolby_vision,
            original_file: self.original_file,
        }
    }

    /// Short stable id of the canonical profile: the first 16 hex characters of
    /// the SHA-256 of its canonical JSON. For grouping and logs; the profile
    /// itself is what gets replayed.
    pub fn key(&self) -> String {
        let json = serde_json::to_vec(&self.canonical()).unwrap_or_default();
        let digest = Sha256::digest(&json);
        hex(&digest[..8])
    }
}

/// Lowercase hex of `bytes`.
pub(crate) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    s
}

/// The queue the predictor writes (`queue.json`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueueFile {
    /// Must be [`QUEUE_VERSION`]; any other value makes the worker ignore the
    /// file (and say so in the log) rather than guess.
    pub version: u32,
    /// Unix seconds the predictor wrote the file. Informational.
    #[serde(default)]
    pub generated_at: u64,
    /// Titles to pre-encode. Order does not matter; `priority` does.
    #[serde(default)]
    pub jobs: Vec<Job>,
}

/// One title to pre-encode for one client profile.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Job {
    /// media-core's `media_files.id`. Carried into the entry's `meta.json` and
    /// the logs; the store itself keys on the file's path, size and mtime.
    pub file_id: i64,
    /// `movie` / `episode` / … as the grant sends it. Only matters for live
    /// kinds, which are never pre-encoded.
    #[serde(default = "default_media_kind")]
    pub media_kind: String,
    /// Higher is more wanted: encoded first, evicted last. Entries the current
    /// queue no longer lists drop to the lowest priority and are the first to
    /// go when the disk budget is full. The disk budget itself is enforced by
    /// the store; the predictor only has to order its wishes.
    #[serde(default)]
    pub priority: i64,
    /// Source file metadata (see [`SourceFile`]); `file.path` is the source path.
    pub file: SourceFile,
    /// Client profile to encode for (see [`CapsProfile`]).
    pub profile: CapsProfile,
}

fn default_media_kind() -> String {
    "movie".to_string()
}

/// One line of `plays.jsonl`: a session that started successfully.
///
/// Deliberately carries no member identifier: the profile says which kind of
/// device asked, the file says what it asked for.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlayRecord {
    /// Unix seconds the session started.
    pub ts: u64,
    /// media-core's `media_files.id` when the grant carried it.
    #[serde(default)]
    pub file_id: Option<i64>,
    pub media_kind: String,
    /// The movie/episode id the grant named.
    pub media_id: i64,
    /// The grant's `file` object, ready to be copied into a [`Job`].
    pub file: SourceFile,
    /// The grant's canonical client profile, ready to be copied into a [`Job`].
    pub profile: CapsProfile,
    /// [`CapsProfile::key`] of `profile`.
    pub profile_key: String,
    /// Resume offset the client asked for (0 = from the beginning).
    #[serde(default)]
    pub start_secs: u64,
    /// True when the play was served from the store (no ffmpeg).
    #[serde(default)]
    pub preencoded: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_is_canonical_and_order_insensitive() {
        let a = ClientCaps {
            containers: vec!["MP4".into(), "mkv".into()],
            video_codecs: vec!["hevc".into(), "H264".into(), "h264".into()],
            ..ClientCaps::default()
        };
        let b = ClientCaps {
            containers: vec!["mkv".into(), " mp4 ".into()],
            video_codecs: vec!["h264".into(), "HEVC".into()],
            ..ClientCaps::default()
        };
        let pa = CapsProfile::from_request(&a, false);
        let pb = CapsProfile::from_request(&b, false);
        assert_eq!(pa, pb);
        assert_eq!(pa.key(), pb.key());
        assert_eq!(pa.video_codecs, vec!["h264", "hevc"]);
        assert_eq!(pa.key().len(), 16);
    }

    #[test]
    fn anything_that_changes_the_plan_changes_the_key() {
        let base = CapsProfile::from_request(&ClientCaps::default(), false);
        let capped = CapsProfile {
            max_bitrate: Some(4_000_000),
            ..base.clone()
        };
        let forced = CapsProfile {
            force_transcode: true,
            ..base.clone()
        };
        let native = CapsProfile {
            native_hls: true,
            ..base.clone()
        };
        let keys = [base.key(), capped.key(), forced.key(), native.key()];
        for (i, a) in keys.iter().enumerate() {
            for b in &keys[i + 1..] {
                assert_ne!(a, b);
            }
        }
    }

    #[test]
    fn profile_round_trips_through_json_and_caps() {
        let caps = ClientCaps {
            containers: vec!["mp4".into()],
            video_codecs: vec!["h264".into()],
            max_height: Some(1080),
            hdr: true,
            max_bitrate: Some(8_000_000),
            audio_codecs: vec!["aac".into(), "eac3".into()],
            aac_max_channels: 6,
            hls_fmp4_hevc: true,
            hls_fmp4_av1: true,
            native_hls: true,
            alt_audio: false,
            dolby_vision: true,
            original_file: true,
        };
        let p = CapsProfile::from_request(&caps, true);
        let json = serde_json::to_string(&p).unwrap();
        let back: CapsProfile = serde_json::from_str(&json).unwrap();
        assert_eq!(p, back);
        // Replaying the profile gives the planner the same caps again.
        assert_eq!(CapsProfile::from_request(&back.to_caps(), true), p);
    }

    #[test]
    fn exact_profile_json_is_stable() {
        // The predictor targets this exact shape; a change here is a wire break.
        let p = CapsProfile::from_request(
            &ClientCaps {
                containers: vec!["mp4".into()],
                video_codecs: vec!["h264".into()],
                max_height: Some(1080),
                ..ClientCaps::default()
            },
            false,
        );
        assert_eq!(
            serde_json::to_string(&p).unwrap(),
            r#"{"containers":["mp4"],"video_codecs":["h264"],"audio_codecs":["aac"],"max_height":1080,"hdr":false,"max_bitrate":null,"aac_max_channels":2,"hls_fmp4_hevc":false,"native_hls":false,"alt_audio":false,"dolby_vision":false,"force_transcode":false}"#
        );
    }

    #[test]
    fn a_minimal_queue_parses_with_defaults() {
        let q: QueueFile = serde_json::from_str(
            r#"{"version":1,"jobs":[{"file_id":7,"file":{"path":"/media/a.mkv"},"profile":{}}]}"#,
        )
        .unwrap();
        assert_eq!(q.jobs.len(), 1);
        let j = &q.jobs[0];
        assert_eq!(j.media_kind, "movie");
        assert_eq!(j.priority, 0);
        assert_eq!(j.profile.audio_codecs, vec!["aac"]);
        assert_eq!(j.profile.aac_max_channels, 2);
    }
}
