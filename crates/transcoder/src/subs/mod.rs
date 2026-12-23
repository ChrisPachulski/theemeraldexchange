//! Prepared subtitles: every track a file can offer, as timing-checked WebVTT.
//!
//! One source file yields a [`Manifest`] of [`PreparedTrack`]s from four
//! sources: embedded text streams, external files beside the video, image
//! streams (PGS / VOBSUB) read into text, and a track generated from the audio
//! when nothing else exists. Each track carries a [`SyncVerdict`] from a check
//! against the file's own audio; only [`SyncVerdict::offered`] tracks reach a
//! player. A subtitle two seconds off is worse than none.
//!
//! Preparation runs ahead of playback (the nightly pass, or a one-shot at first
//! play) and never on the live stream's ffmpeg, so it cannot hold a video
//! segment open.

pub mod background;
pub mod embedded;
pub mod external;
pub mod generate;
pub mod lang;
pub mod ocr;
pub mod offer;
pub mod pgs;
pub mod prepare;
pub mod sync;
pub mod vobsub;
pub mod vtt;

use serde::{Deserialize, Serialize};

/// One subtitle cue on the source file's timeline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cue {
    pub start_ms: u64,
    pub end_ms: u64,
    /// Cue payload, newline-separated lines, WebVTT markup allowed.
    pub text: String,
}

/// Where a prepared track came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TrackSource {
    /// A text subtitle stream in the container (absolute stream index).
    Embedded { index: i64 },
    /// A subtitle file beside the video (path relative to the video's directory).
    External { file: String },
    /// An image subtitle stream (PGS / VOBSUB) read into text.
    Ocr { index: i64 },
    /// Transcribed from the file's audio (absolute audio stream index).
    Generated { audio_index: i64 },
}

impl TrackSource {
    /// Stable, URL- and filename-safe key, unique within one file's manifest
    /// once combined with [`PreparedTrack::key`]'s ordinal.
    pub fn slug(&self) -> &'static str {
        match self {
            Self::Embedded { .. } => "emb",
            Self::External { .. } => "ext",
            Self::Ocr { .. } => "ocr",
            Self::Generated { .. } => "gen",
        }
    }
}

/// Result of checking a track's cue times against the file's audio.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum SyncVerdict {
    /// Cues already line up with speech. `offset_ms` is the residual measured
    /// offset (cue time minus speech time), small enough to leave alone.
    Verified { offset_ms: i64, confidence: f32 },
    /// Cues were off by a confidently measured amount and have been corrected:
    /// `new = (old * scale) - offset_ms`. The stored cues are the corrected ones.
    Shifted {
        offset_ms: i64,
        scale: f64,
        confidence: f32,
    },
    /// No alignment with the audio could be established. Never offered.
    Rejected { reason: String },
    /// The check could not run (no audio, too few cues). Offered only for
    /// sources that share the container's clock by construction.
    Unchecked { reason: String },
}

impl SyncVerdict {
    /// Whether a track with this verdict may be shown to a viewer. Embedded,
    /// OCR'd and generated tracks are timed by the container or the audio
    /// itself, so an inconclusive check does not hide them; an external file
    /// has no such guarantee and needs a positive result.
    pub fn offered(&self, source: &TrackSource) -> bool {
        match self {
            Self::Verified { .. } | Self::Shifted { .. } => true,
            Self::Rejected { .. } => false,
            Self::Unchecked { .. } => !matches!(source, TrackSource::External { .. }),
        }
    }
}

/// One ready-to-serve subtitle track.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PreparedTrack {
    /// Unique within the manifest, `[a-z0-9-]+`; names the served `.vtt`.
    pub key: String,
    pub source: TrackSource,
    /// ISO 639-2/B tag when known (`eng`, `spa`), as ffprobe reports it.
    pub language: Option<String>,
    /// Human label from the container or filename (`SDH`, `Signs & Songs`).
    pub title: Option<String>,
    pub forced: bool,
    /// For the hearing impaired (carries sound descriptions).
    pub sdh: bool,
    pub sync: SyncVerdict,
    /// Number of cues in `vtt`.
    pub cues: usize,
    /// The complete WebVTT document, already corrected per `sync`.
    pub vtt: String,
}

impl PreparedTrack {
    pub fn offered(&self) -> bool {
        self.cues > 0 && self.sync.offered(&self.source)
    }
}

/// Everything prepared for one source file. Cached on the scratch disk keyed by
/// path + (mtime, size), like the keyframe index.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct Manifest {
    pub tracks: Vec<PreparedTrack>,
    /// True once OCR, external discovery, sync and generation have all had
    /// their turn. A first-play quick extraction stores `false`, so the nightly
    /// pass still completes the file.
    pub complete: bool,
    /// The caller's preparation rule these tracks were made under. A later
    /// preparation reuses them only under the same rule.
    #[serde(default)]
    pub rule: i64,
}

impl Manifest {
    /// Tracks a player may be offered, in manifest order.
    pub fn offered(&self) -> impl Iterator<Item = &PreparedTrack> {
        self.tracks.iter().filter(|t| t.offered())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(source: TrackSource, sync: SyncVerdict, cues: usize) -> PreparedTrack {
        PreparedTrack {
            key: "k".into(),
            source,
            language: None,
            title: None,
            forced: false,
            sdh: false,
            sync,
            cues,
            vtt: String::new(),
        }
    }

    #[test]
    fn rejected_and_empty_tracks_are_never_offered() {
        let rejected = SyncVerdict::Rejected {
            reason: "no peak".into(),
        };
        assert!(!track(TrackSource::Embedded { index: 2 }, rejected, 10).offered());
        let ok = SyncVerdict::Verified {
            offset_ms: 20,
            confidence: 0.9,
        };
        assert!(!track(TrackSource::Embedded { index: 2 }, ok.clone(), 0).offered());
        assert!(track(TrackSource::Embedded { index: 2 }, ok, 1).offered());
    }

    #[test]
    fn an_unchecked_external_file_is_withheld_but_an_embedded_stream_is_not() {
        let unchecked = SyncVerdict::Unchecked {
            reason: "no audio".into(),
        };
        assert!(track(TrackSource::Embedded { index: 2 }, unchecked.clone(), 5).offered());
        assert!(track(TrackSource::Ocr { index: 3 }, unchecked.clone(), 5).offered());
        assert!(
            !track(
                TrackSource::External {
                    file: "a.srt".into()
                },
                unchecked,
                5
            )
            .offered()
        );
    }
}
