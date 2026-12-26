//! Transcode planning (§4.3). A pure function over a file's cached probe
//! metadata + a client's advertised capabilities that produces the SMALLEST
//! re-encode satisfying the client.
//!
//! The gate is media-core's [`capability::decide`]: when a file direct-plays,
//! the plan is [`TranscodePlan::DirectPlay`] and no ffmpeg ever runs. Only when
//! `decide()` denies do we compute per-stream operations:
//!
//! * video — copy when the codec is already accepted *and* the height is in
//!   range; otherwise re-encode to the smallest accepted target (h264), adding
//!   a scale filter when the source exceeds the client's `max_height` and a
//!   tone-map flag when the source is HDR and the client is SDR.
//! * audio — copy only when the codec is accepted *and* the track is stereo/
//!   mono; otherwise transcode to AAC (stereo). Multichannel (5.1/7.1) audio is
//!   downmixed because the browser MSE path rejects a >2-channel append.
//! * subtitles — NOT carried on the live stream. Inline WebVTT extraction
//!   stalled the first segment under `-re` (and was orphaned with no master
//!   playlist), so it is disabled; image formats were already dropped (libass
//!   can't render bitmaps). A title transcodes without in-player subs rather
//!   than not playing at all; selectable subs return via a sidecar `<track>`.
//!   See [`plan_subtitle`].
//!
//! This is deliberately deterministic: every branch is exercised by a unit
//! test, and `ffmpeg_args` (in [`crate::args`]) turns a plan into a concrete
//! invocation. No real transcode happens here.

use media_core::capability::{ClientCaps, decide, over_bitrate_cap};
pub use media_core::models::preferred_audio_index;
use media_core::models::{AudioTrack, MediaFileRow, SubtitleTrack};
use media_core::room::{PlayableRoom, aac_kbps, client_fits, track_fits};
use serde::{Serialize, Serializer};
use std::sync::Arc;

use crate::dovi::DoviP8;

/// Target H.264 height once we re-encode. The capability matrix only ever
/// down-scales to 1080p in v1 (§4.3); 4K passthrough requires an HEVC-capable
/// client and is handled by `decide()` returning direct-play.
pub const DEFAULT_TARGET_HEIGHT: i64 = 1080;

/// The accepted text-subtitle codecs we can repackage as WebVTT without
/// burning pixels.
const TEXT_SUBTITLE_CODECS: &[&str] = &[
    "subrip", "srt", "webvtt", "vtt", "ass", "ssa", "mov_text", "text",
];

/// Image-based (bitmap) subtitle codecs. These can only be shown by
/// compositing onto the video; we currently drop them (see [`plan_subtitle`])
/// because the libass `subtitles` filter cannot render bitmap subtitles.
const IMAGE_SUBTITLE_CODECS: &[&str] = &[
    "hdmv_pgs_subtitle",
    "pgssub",
    "pgs",
    "dvd_subtitle",
    "dvdsub",
    "vobsub",
];

/// Output codec of a video RE-ENCODE.
///
/// `H264` is the historical (and default) target, delivered in MPEG-TS. `Hevc`
/// and `Av1` are opt-in ([`ReencodePolicy`], `TRANSCODER_REENCODE_CODECS`,
/// default off): same picture at fewer bits, delivered in fMP4 segments to a
/// client that advertised it can decode them there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoCodec {
    H264,
    Hevc,
    Av1,
}

impl VideoCodec {
    /// Parse one `TRANSCODER_REENCODE_CODECS` token (case-insensitive).
    pub fn parse(s: &str) -> Option<VideoCodec> {
        match s.trim().to_ascii_lowercase().as_str() {
            "h264" | "avc" => Some(VideoCodec::H264),
            "hevc" | "h265" => Some(VideoCodec::Hevc),
            "av1" => Some(VideoCodec::Av1),
            _ => None,
        }
    }

    /// Lowercase name, as used in logs and plan reasons.
    pub fn name(self) -> &'static str {
        match self {
            VideoCodec::H264 => "h264",
            VideoCodec::Hevc => "hevc",
            VideoCodec::Av1 => "av1",
        }
    }
}

/// The shared shape of a plain (non-Dolby-Vision) video re-encode, whichever
/// [`VideoOp`] variant carries it. See [`VideoOp::reencode`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reencode {
    pub codec: VideoCodec,
    pub scale_to_height: Option<i64>,
    pub tone_map: bool,
    pub burn_subtitle_index: Option<i64>,
    pub source_height: Option<i64>,
}

impl Reencode {
    /// Height of the encoded picture: the scale target when down-scaling,
    /// else the source's own height.
    pub fn output_height(&self) -> Option<i64> {
        self.scale_to_height.or(self.source_height)
    }
}

/// What to do with the video stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum VideoOp {
    /// `-c:v copy` — keep the elementary stream untouched.
    Copy,
    /// `-c:v copy` of a **Dolby Vision profile 8** HEVC stream, metadata
    /// intact, always in fMP4 segments. Its base picture is HDR10 or HLG, so
    /// any HDR client plays it (see [`crate::dovi`]).
    CopyDolbyVision(DoviP8),
    /// Re-encode to H.264. `scale_to_height` is `Some` when we down-scale,
    /// `tone_map` is set when collapsing HDR → SDR, and `burn_subtitle_index`
    /// carries the absolute stream index of an image subtitle to burn in.
    /// `source_height` is the probe height of the source; with no scale the
    /// OUTPUT keeps it, so the bitrate ladder must key on it (an unscaled 4K
    /// re-encode needs the 4K rate arm, not the 1080p default).
    EncodeH264 {
        scale_to_height: Option<i64>,
        tone_map: bool,
        burn_subtitle_index: Option<i64>,
        source_height: Option<i64>,
    },
    /// Re-encode to `codec`: the same pipeline as [`VideoOp::EncodeH264`]
    /// (identical scale / tone-map / burn semantics) with a different encoder.
    /// The planner emits it ONLY for [`VideoCodec::Hevc`] / [`VideoCodec::Av1`],
    /// always with fMP4 segments; an H.264 re-encode stays `EncodeH264`, so
    /// the serialized plan and argv of every existing session are unchanged.
    /// (`codec: H264` is accepted by the args builder and behaves exactly like
    /// `EncodeH264`.)
    Encode {
        codec: VideoCodec,
        scale_to_height: Option<i64>,
        tone_map: bool,
        burn_subtitle_index: Option<i64>,
        source_height: Option<i64>,
    },
    /// Re-encode a **Dolby Vision** source to H.264 SDR via libplacebo, which
    /// APPLIES the DV RPU metadata (`apply_dolbyvision`) before tone-mapping to
    /// BT.709. Profile 5 (single-layer, no HDR10-compatible base) is the reason
    /// this exists: stream-copying it hands AVPlayer an undecodable elementary
    /// stream (CoreMediaErrorDomain -4), and a plain re-encode without the RPU
    /// produces grossly wrong colors (green skies, magenta skin). libplacebo
    /// needs a Vulkan device (Mesa ANV on the iGPU) — a separate pipeline from
    /// the VAAPI path, so it is its own op. Always caps output at
    /// `DEFAULT_TARGET_HEIGHT` so the (CPU libx264) encode stays tractable.
    EncodeDolbyVision {
        /// `Some(h)` to down-scale to height `h` (CPU scale after libplacebo);
        /// `None` keeps the source resolution.
        scale_to_height: Option<i64>,
        /// Probe height of the source — keys the H.264 bitrate ladder.
        source_height: Option<i64>,
    },
}

impl VideoOp {
    /// The plain re-encode this op describes, or `None` for a copy and for the
    /// Dolby Vision libplacebo route (which has its own fixed H.264 pipeline).
    pub fn reencode(&self) -> Option<Reencode> {
        match *self {
            VideoOp::EncodeH264 {
                scale_to_height,
                tone_map,
                burn_subtitle_index,
                source_height,
            } => Some(Reencode {
                codec: VideoCodec::H264,
                scale_to_height,
                tone_map,
                burn_subtitle_index,
                source_height,
            }),
            VideoOp::Encode {
                codec,
                scale_to_height,
                tone_map,
                burn_subtitle_index,
                source_height,
            } => Some(Reencode {
                codec,
                scale_to_height,
                tone_map,
                burn_subtitle_index,
                source_height,
            }),
            VideoOp::Copy | VideoOp::CopyDolbyVision { .. } | VideoOp::EncodeDolbyVision { .. } => {
                None
            }
        }
    }
}

/// Which codecs a video re-encode may target beyond H.264, in preference
/// order. Empty (the default) means every re-encode is H.264, exactly as
/// before the flag existed.
///
/// This is the RESOLVED policy: the operator's `TRANSCODER_REENCODE_CODECS`
/// request intersected with what the boot-time encoder probe proved works for
/// the selected encoder family (see [`ReencodePolicy::resolve`] and
/// [`crate::encoders::probe_reencode_codecs`]). It is threaded into the
/// planner as a parameter, so the test matrix never
/// touches process env.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ReencodePolicy {
    /// Usable non-H.264 codecs, most preferred first. H.264 is never listed:
    /// it is the implicit fallback when the client can decode none of these.
    pub codecs: Vec<VideoCodec>,
}

/// Env var naming the re-encode codecs: a comma list in PREFERENCE order, e.g.
/// `h264` (default), `hevc`, `hevc,av1`, `av1,hevc`. `h264` entries are
/// accepted and ignored (H.264 is always the fallback).
pub const REENCODE_CODECS_ENV: &str = "TRANSCODER_REENCODE_CODECS";

impl ReencodePolicy {
    /// H.264 only: today's behavior.
    pub fn h264_only() -> Self {
        Self::default()
    }

    /// Parse a `TRANSCODER_REENCODE_CODECS` value into the REQUESTED codecs in
    /// the operator's preference order. Unknown tokens and `h264` are dropped,
    /// duplicates collapse onto their first position; unset / empty / `h264`
    /// yields an empty list (feature off).
    pub fn parse_requested(value: &str) -> Vec<VideoCodec> {
        let mut out = Vec::new();
        for codec in value.split(',').filter_map(VideoCodec::parse) {
            if codec != VideoCodec::H264 && !out.contains(&codec) {
                out.push(codec);
            }
        }
        out
    }

    /// The requested codecs from [`REENCODE_CODECS_ENV`]. Read once at boot.
    pub fn requested_from_env() -> Vec<VideoCodec> {
        Self::parse_requested(&std::env::var(REENCODE_CODECS_ENV).unwrap_or_default())
    }

    /// Keep each requested codec whose encoder the probe proved (`works`),
    /// preserving the requested order.
    pub fn resolve(requested: &[VideoCodec], works: impl Fn(VideoCodec) -> bool) -> Self {
        ReencodePolicy {
            codecs: requested
                .iter()
                .copied()
                .filter(|c| *c != VideoCodec::H264 && works(*c))
                .collect(),
        }
    }

    /// The codec to re-encode to for this client: the first policy codec the
    /// client advertised it can decode in fMP4 HLS, else H.264.
    pub fn pick(&self, caps: &ClientCaps) -> VideoCodec {
        self.codecs
            .iter()
            .copied()
            .find(|c| match c {
                VideoCodec::Hevc => caps.hls_fmp4_hevc,
                VideoCodec::Av1 => caps.hls_fmp4_av1,
                VideoCodec::H264 => false,
            })
            .unwrap_or(VideoCodec::H264)
    }
}

/// What to do with the audio stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum AudioOp {
    /// `-c:a copy`.
    Copy,
    /// `-c:a aac -b:a <kbps>k`.
    EncodeAac { bitrate_kbps: u32 },
    /// AAC re-encode of a track that ends before the video does, followed by
    /// silence up to the video's end (see [`pad_short_audio`]); only ever set
    /// after a packet read confirmed where the track ends. Times are
    /// whole seconds of SOURCE time: the track's last second rounded down,
    /// the video's end rounded to the nearest.
    EncodeAacPadded {
        bitrate_kbps: u32,
        /// Output channel count (`-ac`): 2 unless the client takes more.
        channels: u32,
        audio_end_secs: u32,
        pad_to_secs: u32,
    },
    /// Decode, play through a room-correction profile's filters, encode to AAC
    /// with one channel per speaker of the profile. See [`apply_room`].
    RoomCorrected {
        /// Channel count of the source track, which picks its channel mapping.
        source_channels: i64,
        bitrate_kbps: u32,
        #[serde(serialize_with = "room_digest")]
        room: Arc<PlayableRoom>,
    },
}

/// The plan is echoed in the grant response; megabytes of filters are not.
fn room_digest<S: Serializer>(room: &Arc<PlayableRoom>, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(room.digest())
}

/// What to do with subtitles.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum SubtitleOp {
    /// No subtitle stream selected.
    None,
    /// Repackage a text subtitle as WebVTT (`-c:s webvtt`).
    ExtractWebVtt { source_index: i64 },
}

/// A subtitle track selected for **sidecar** WebVTT extraction. Unlike
/// [`SubtitleOp`] — which governs the LIVE HLS output and stays `None` — this
/// drives a SEPARATE one-shot ffmpeg pass (no `-re`, no HLS) that writes a
/// COMPLETE `subtitles.vtt` beside the session, loaded by the player as a
/// `<track>`. Decoupled from the segment stream, it reintroduces selectable
/// subs without the first-segment stall that killed inline extraction (see
/// [`plan_subtitle`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SidecarSubtitle {
    /// Absolute source stream index to extract (`-map 0:<index>`).
    pub source_index: i64,
    /// ISO language tag from the probe, when known (for `<track srclang>`).
    pub language: Option<String>,
    /// Whether the chosen track is a forced/narrative track.
    pub forced: bool,
}

/// Default AAC bitrate when we have to re-encode audio (§4.3).
pub const DEFAULT_AAC_BITRATE_KBPS: u32 = 192;

/// AAC bitrate when the re-encode is a multichannel → stereo DOWNMIX. A 5.1
/// mix folded to 2.0 carries more spectral content than a native stereo
/// track; 192k audibly smears it, 256k is transparent for AAC-LC stereo.
pub const DOWNMIX_AAC_BITRATE_KBPS: u32 = 256;

/// HLS segment container for the session's output.
///
/// MPEG-TS is the default (H.264-only delivery: hls.js transmuxes TS→fMP4
/// itself but its transmuxer DEMUXES ONLY H.264). fMP4 is selected when (and
/// only when) the output video is NOT H.264: an HEVC copy, or an opt-in
/// HEVC/AV1 re-encode ([`VideoOp::Encode`]). Those must arrive already in
/// fMP4 for hls.js/MSE (and Apple's HLS spec requires fMP4 for HEVC too).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SegmentFormat {
    #[default]
    MpegTs,
    Fmp4,
}

/// The resolved plan. `DirectPlay` short-circuits the whole pipeline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TranscodePlan {
    DirectPlay {
        reason: String,
    },
    Transcode {
        video: VideoOp,
        audio: AudioOp,
        subtitle: SubtitleOp,
        /// HLS segment container (TS for H.264 delivery, fMP4 for HEVC copy).
        #[serde(default)]
        segment_format: SegmentFormat,
        /// Audio-relative index (`-map 0:a:<n>`) of the track to play: the first
        /// English-tagged audio, else the file's first audio. Some releases flag a
        /// foreign track DEFAULT (e.g. Italian on "Hoppers"), so taking `0:a:0`
        /// blindly played the wrong language; this lands on English like
        /// Plex/Jellyfin. See [`preferred_audio_index`].
        #[serde(default)]
        audio_index: usize,
        /// ADDITIONAL audio tracks to mux in after the primary `audio_index`, as
        /// `(audio-relative source index, per-track op)`, in menu order. Non-empty
        /// ONLY for a `native_hls` client (AVPlayer), which exposes them as
        /// switchable in-band renditions; the primary stays first so it's the
        /// default. Empty for browser/MSE (single track) — the single-audio arg
        /// path is then byte-identical to before. See [`plan_extra_audio`].
        #[serde(default)]
        extra_audio: Vec<(usize, AudioOp)>,
        /// Extra audio tracks for an `alt_audio` (hls.js) client, same shape as
        /// `extra_audio` but NEVER muxed in-band: each is segmented into its own
        /// `audio_{n}.m3u8` rendition by a separate pass, and the session serves
        /// a master advertising them. Empty for every other client, which then
        /// gets byte-identical args/playlists. See [`plan_alt_audio`].
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        alt_audio: Vec<(usize, AudioOp)>,
        /// Echo of why direct-play was denied — useful for telemetry/inventory.
        reason: String,
    },
}

impl TranscodePlan {
    /// True iff the file can be sent as-is (no ffmpeg).
    pub fn is_direct_play(&self) -> bool {
        matches!(self, TranscodePlan::DirectPlay { .. })
    }

    /// Whether the track that plays first goes through a room-correction
    /// profile: what the client is told it hears.
    pub fn plays_corrected(&self) -> bool {
        matches!(
            self,
            TranscodePlan::Transcode {
                audio: AudioOp::RoomCorrected { .. },
                ..
            }
        )
    }

    /// The room-correction filters any of the plan's audio plays through.
    pub fn room(&self) -> Option<&Arc<PlayableRoom>> {
        let TranscodePlan::Transcode {
            audio,
            extra_audio,
            alt_audio,
            ..
        } = self
        else {
            return None;
        };
        std::iter::once(audio)
            .chain(extra_audio.iter().chain(alt_audio).map(|(_, op)| op))
            .find_map(|op| match op {
                AudioOp::RoomCorrected { room, .. } => Some(room),
                _ => None,
            })
    }

    /// True iff the plan RE-ENCODES the video stream (libx264/HW H.264) — the
    /// only work that actually loads the CPU. A copy-remux (changing only the
    /// container and/or audio codec) uses negligible CPU, so it must NOT be
    /// charged against the stricter CPU-transcode cap; otherwise a box with no
    /// HW encoder (every session resolves to the CPU encoder) throttles the
    /// whole household to ONE concurrent stream even though remuxes are nearly
    /// free, and a second title (or a reopen within the idle-reap window) 503s.
    pub fn reencodes_video(&self) -> bool {
        matches!(
            self,
            TranscodePlan::Transcode {
                video: VideoOp::EncodeH264 { .. }
                    | VideoOp::Encode { .. }
                    | VideoOp::EncodeDolbyVision { .. },
                ..
            }
        )
    }

    /// Codec of the video this plan DELIVERS when it re-encodes: `Some` for
    /// every re-encode (the Dolby Vision route is always H.264), `None` for a
    /// copy or direct play.
    pub fn reencode_codec(&self) -> Option<VideoCodec> {
        match self {
            TranscodePlan::Transcode { video, .. } => match video {
                VideoOp::EncodeDolbyVision { .. } => Some(VideoCodec::H264),
                other => other.reencode().map(|r| r.codec),
            },
            TranscodePlan::DirectPlay { .. } => None,
        }
    }

    /// The profile 8 record this plan copies through, if it does.
    pub fn copied_dolby_vision(&self) -> Option<DoviP8> {
        match self {
            TranscodePlan::Transcode {
                video: VideoOp::CopyDolbyVision(dv),
                ..
            } => Some(*dv),
            _ => None,
        }
    }

    /// Turn a planned Dolby Vision re-encode into a copy, once the file's own
    /// record says it can be one. The caller has checked [`may_copy_dolby_vision`].
    pub fn copy_dolby_vision(&mut self, dv: DoviP8) {
        if let TranscodePlan::Transcode {
            video: video @ VideoOp::EncodeDolbyVision { .. },
            segment_format,
            reason,
            ..
        } = self
        {
            *video = VideoOp::CopyDolbyVision(dv);
            *segment_format = SegmentFormat::Fmp4;
            *reason = "dolby vision P8 copied, HDR base picture".to_string();
        }
    }
}

fn contains_ci(haystack: &[String], needle: &str) -> bool {
    haystack.iter().any(|c| c.eq_ignore_ascii_case(needle))
}

/// Is this codec+profile pair safe to COPY (`-c:v copy`) for the client?
///
/// The codec STRING alone is not enough: browsers advertise/decode only the
/// 8-bit 4:2:0 profiles. A 10-bit H.264 (Hi10P — ffprobe profile "High 10")
/// stream is still `h264`, so a codec-only gate video-copies it straight into
/// an HLS session no browser can decode — the player demuxes it, MSE rejects
/// (or renders garbage on) the append, and the user gets the grey-box-at-0:00
/// failure class with a "successful" session on the server.
///
/// This mirrors the AAC-copy-only-≤2ch pattern in [`plan_audio`]: copy is the
/// CONSERVATIVE branch (only profiles proven browser-decodable), re-encode is
/// the permissive fallback (a needless re-encode costs some GPU/CPU; a wrong
/// copy is a total playback failure).
///
/// * h264 — allowlist of the 8-bit 4:2:0 profiles every target browser
///   decodes. "High 10", "High 10 Intra", "High 4:2:2", "High 4:4:4
///   Predictive" all fall through to re-encode.
/// * hevc — "Main" and "Main 10". An hevc copy is additionally gated on the
///   client's `hls_fmp4_hevc` bit in [`plan_transcode`] (HEVC can only be
///   delivered in fMP4 segments); a client setting that bit probed real
///   Main 10 hardware decode, so both 8- and 10-bit profiles are copy-safe.
/// * unknown/empty profile on h264/hevc — re-encode. Mirrors the
///   unknown-channel-count audio rule: we cannot prove the copy is safe.
/// * other codecs (vp9/av1/…) — never copied; see `hls_copy_deliverable` in
///   [`plan_transcode`]: there is no HLS segment container the shipped player
///   stack demuxes them from, so the codec gate alone is not enough.
fn video_profile_copy_safe(codec: &str, profile: Option<&str>) -> bool {
    let profile = profile.map(str::trim).unwrap_or("").to_ascii_lowercase();
    match codec.trim().to_ascii_lowercase().as_str() {
        "h264" | "avc" | "avc1" => matches!(
            profile.as_str(),
            "baseline" | "constrained baseline" | "main" | "high" | "constrained high"
        ),
        "hevc" | "h265" => matches!(profile.as_str(), "main" | "main 10"),
        _ => true,
    }
}

pub(crate) fn is_text_subtitle(codec: &str) -> bool {
    TEXT_SUBTITLE_CODECS
        .iter()
        .any(|c| codec.eq_ignore_ascii_case(c))
}

fn is_image_subtitle(codec: &str) -> bool {
    IMAGE_SUBTITLE_CODECS
        .iter()
        .any(|c| codec.eq_ignore_ascii_case(c))
}

/// Subtitle disposition for the live HLS output. Currently always `None`:
/// inline subtitle handling is DISABLED on the real-time stream for two reasons.
///
/// 1. **Latency.** Under `-re` (real-time input pacing) the HLS muxer holds a
///    segment open until *every* mapped stream — including the sparse subtitle
///    stream — reaches the segment boundary. On a title whose first subtitle cue
///    is late, that delays the FIRST video segment by ~9s of wall-clock, long
///    enough to blow past the player's manifest-readiness window and leave a grey
///    rectangle at 0:00. (Measured: ~13s with the WebVTT map, ~4.5s without it.)
/// 2. **It delivered nothing.** ffmpeg wrote the WebVTT rendition as a separate
///    `index_vtt.m3u8`, but the muxer emits no master playlist (`-master_pl_name`
///    is unset), so nothing referenced it — the extracted subs were orphaned and
///    never shown by the player anyway.
///
/// So removing inline extraction costs no working feature and fixes the stall.
/// Subtitles return instead as a pre-extracted **sidecar WebVTT** (`<track>`,
/// decoupled from the live stream) — IMPLEMENTED by [`plan_sidecar_subtitle`] +
/// [`crate::args::sidecar_vtt_args`] + the session manager's one-shot extraction.
/// This live-stream disposition therefore stays `None` on purpose.
///
/// Returns `(op, burn_index)`; both are `None`. Detection is still run for the
/// log trail (and to keep the text/image classifiers + the `ExtractWebVtt` op
/// live for the args-builder test).
///
/// Image subtitles (PGS/VOBSUB/DVD) were already dropped: the libass `subtitles`
/// filter cannot decode bitmaps and would abort the session ("Only text based
/// subtitles are currently supported"); a correct burn needs an `overlay`-based
/// filtergraph fed by the decoded subtitle stream.
fn plan_subtitle(file: &MediaFileRow) -> (SubtitleOp, Option<i64>) {
    let tracks = file.subtitle_tracks();
    let is_text = |t: &&SubtitleTrack| is_text_subtitle(t.codec.as_deref().unwrap_or("").trim());
    if let Some(track) = tracks
        .iter()
        .find(|t| t.forced && is_text(t))
        .or_else(|| tracks.iter().find(is_text))
    {
        tracing::debug!(
            path = %file.path,
            index = track.index,
            "text subtitle present; inline extraction disabled (needs sidecar)"
        );
    } else if tracks
        .iter()
        .any(|t| is_image_subtitle(t.codec.as_deref().unwrap_or("").trim()))
    {
        tracing::debug!(path = %file.path, "dropping image-only subtitles (burn-in not yet supported)");
    }
    (SubtitleOp::None, None)
}

/// Choose the best TEXT subtitle track to pre-extract to a sidecar WebVTT, or
/// `None` when the file carries no text subtitle.
///
/// Selection mirrors the (now dormant) inline picker in [`plan_subtitle`]: a
/// FORCED text track wins (foreign-dialogue subs the viewer almost always wants
/// burned on), else the FIRST text track in probe order. Image subtitles
/// (PGS/VOBSUB/DVD) are never eligible — WebVTT is text-only, and a bitmap
/// track can only be shown by compositing onto the video (the dropped burn-in
/// path) — so they are skipped here exactly as in [`plan_subtitle`].
///
/// Pure over the file's probe metadata. The actual extraction command is
/// [`crate::args::sidecar_vtt_args`]; the one-shot run is wired into the session
/// manager's start path (decoupled from the live HLS child).
pub fn plan_sidecar_subtitle(file: &MediaFileRow) -> Option<SidecarSubtitle> {
    let tracks = file.subtitle_tracks();
    let is_text = |t: &&SubtitleTrack| is_text_subtitle(t.codec.as_deref().unwrap_or("").trim());
    let chosen = tracks
        .iter()
        .find(|t| t.forced && is_text(t))
        .or_else(|| tracks.iter().find(is_text))?;
    Some(SidecarSubtitle {
        source_index: chosen.index,
        language: chosen.language.clone(),
        forced: chosen.forced,
    })
}

/// Compute the transcode plan for `file` against `caps`.
///
/// Pure and deterministic — see the module-level test matrix.
pub fn plan_transcode(file: &MediaFileRow, caps: &ClientCaps) -> TranscodePlan {
    plan_transcode_with(file, caps, &ReencodePolicy::h264_only())
}

/// [`plan_transcode`] with an explicit [`ReencodePolicy`]: a video re-encode
/// targets the first policy codec the client can decode in fMP4 HLS instead
/// of H.264. With the default (empty) policy this IS `plan_transcode`.
pub fn plan_transcode_with(
    file: &MediaFileRow,
    caps: &ClientCaps,
    policy: &ReencodePolicy,
) -> TranscodePlan {
    let decision = decide(file, caps);
    if decision.direct_play {
        return TranscodePlan::DirectPlay {
            reason: decision.reason,
        };
    }
    plan_transcode_ops_policy(file, caps, decision.reason, policy)
}

/// Like [`plan_transcode`] but never returns `DirectPlay`: the client has
/// explicitly asked for buffered (HLS) delivery, so a direct-play-eligible
/// file resolves to a lossless copy-remux (h264→TS, hevc→fMP4) instead of a
/// progressive grant. Per-stream copy-vs-reencode safety gates are unchanged.
pub fn plan_transcode_forced(file: &MediaFileRow, caps: &ClientCaps) -> TranscodePlan {
    plan_transcode_forced_with(file, caps, &ReencodePolicy::h264_only())
}

/// Decoder recovery for a copied stream. Reject every copy candidate, keeping
/// the requested limits and track selection. The normal planner still handles
/// downscaling, HDR to SDR and Dolby Vision correctly for H.264 output.
pub(crate) fn plan_recovery(file: &MediaFileRow, caps: &ClientCaps) -> TranscodePlan {
    let recovery = ClientCaps {
        video_codecs: Vec::new(),
        audio_codecs: Vec::new(),
        hdr: false,
        ..caps.clone()
    };
    plan_transcode_ops_policy(
        file,
        &recovery,
        "client could not decode copied video".into(),
        &ReencodePolicy::h264_only(),
    )
}

/// [`plan_transcode_forced`] with an explicit [`ReencodePolicy`] (see
/// [`plan_transcode_with`]).
pub fn plan_transcode_forced_with(
    file: &MediaFileRow,
    caps: &ClientCaps,
    policy: &ReencodePolicy,
) -> TranscodePlan {
    plan_transcode_ops_policy(file, caps, "forced buffered delivery".to_string(), policy)
}

/// True when the probed HDR label marks the source as Dolby Vision. media-core's
/// probe sets `hdr_format = "Dolby Vision"` from stream side-data; the transcoder
/// grant additionally back-fills it after a frame-level probe for in-band RPU
/// (Profile 5 in Matroska carries no stream-level DV box). See
/// [`crate::routes`] grant DV detection.
/// Whether the probe named ANY HDR format for the source video (HDR10, HLG,
/// Dolby Vision, ...). A missing or blank format means SDR.
pub fn is_hdr(hdr_format: Option<&str>) -> bool {
    hdr_format.map(str::trim).is_some_and(|h| !h.is_empty())
}

pub fn is_dolby_vision(hdr_format: Option<&str>) -> bool {
    hdr_format
        .map(str::trim)
        .map(|h| h.to_ascii_lowercase().contains("dolby vision") || h.eq_ignore_ascii_case("dovi"))
        .unwrap_or(false)
}

/// DV profile parsed from the probe's label ("Dolby Vision P5" → 5). `None`
/// for a bare "Dolby Vision" (stream-level config box absent or predates the
/// profile capture) — unknown profile fails closed to the RPU re-encode.
pub fn dolby_vision_profile(hdr_format: Option<&str>) -> Option<u8> {
    let label = hdr_format?.trim().to_ascii_lowercase();
    let rest = label.strip_prefix("dolby vision p")?;
    rest.split_whitespace().next()?.parse().ok()
}

/// Whether `file` is a profile 8 Dolby Vision title this client can be sent
/// untouched, pending the file's own record ([`crate::dovi`]).
/// `TRANSCODER_DV_PASSTHROUGH=0` turns the copy off.
pub fn may_copy_dolby_vision(file: &MediaFileRow, caps: &ClientCaps) -> bool {
    let on = !matches!(
        std::env::var("TRANSCODER_DV_PASSTHROUGH")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "0" | "false" | "no" | "off"
    );
    let codec = file.video_codec.as_deref().unwrap_or("").trim();
    let too_tall = matches!((caps.max_height, file.video_height), (Some(max), Some(h)) if h > max);
    on && (codec.eq_ignore_ascii_case("hevc") || codec.eq_ignore_ascii_case("h265"))
        && dolby_vision_profile(file.hdr_format.as_deref()) == Some(8)
        && caps.hdr
        && caps.hls_fmp4_hevc
        && !too_tall
        && over_bitrate_cap(file, caps).is_none()
}

#[cfg(test)]
fn plan_transcode_ops(file: &MediaFileRow, caps: &ClientCaps, reason: String) -> TranscodePlan {
    plan_transcode_ops_policy(file, caps, reason, &ReencodePolicy::h264_only())
}

/// The env-independent core: the re-encode `policy` is a parameter so the test
/// matrix never mutates process env (tests run in parallel).
fn plan_transcode_ops_policy(
    file: &MediaFileRow,
    caps: &ClientCaps,
    reason: String,
    policy: &ReencodePolicy,
) -> TranscodePlan {
    // ── Subtitles. burn_index is always None now (image subs are dropped, not
    // burned), so subtitles no longer force a video re-encode on their own. ──
    let (subtitle, burn_index) = plan_subtitle(file);

    // A client bitrate cap (the web's Quality pick) the source exceeds: a copy
    // would ship the source's own bitrate, so the video must be re-encoded
    // (the args builder caps that encode's rate). No cap advertised → false,
    // and every decision below is unchanged.
    let over_cap = over_bitrate_cap(file, caps).is_some();

    // ── Dolby Vision ─────────────────────────────────────────────────────────
    // DV (especially Profile 5: single-layer, no HDR10-compatible base) cannot
    // be stream-copied into a plain HLS that AVPlayer decodes — it fails with
    // CoreMediaErrorDomain -4 — and a naive re-encode that ignores the RPU
    // produces grossly wrong colors. Route it to the libplacebo path, which
    // APPLIES the RPU before tone-mapping to SDR. Capped at DEFAULT_TARGET_HEIGHT
    // because that encode runs on the CPU (libx264) — libplacebo is a Vulkan
    // filter that can't hand frames straight to the iGPU's VAAPI encoder.
    //
    // A profile 8 title an HDR client can take as it is becomes a copy after
    // this: see [`TranscodePlan::copy_dolby_vision`].
    if is_dolby_vision(file.hdr_format.as_deref()) {
        let scale_to_height = match file.video_height {
            Some(h) if h > DEFAULT_TARGET_HEIGHT => Some(DEFAULT_TARGET_HEIGHT),
            _ => None,
        };
        return TranscodePlan::Transcode {
            video: VideoOp::EncodeDolbyVision {
                scale_to_height,
                source_height: file.video_height,
            },
            audio: plan_audio(file, caps),
            subtitle,
            segment_format: SegmentFormat::MpegTs,
            audio_index: preferred_audio_index(file),
            extra_audio: plan_extra_audio(file, caps),
            alt_audio: plan_alt_audio(file, caps),
            reason: format!("{reason} (dolby vision: libplacebo RPU re-encode)"),
        };
    }

    // ── Video ──────────────────────────────────────────────────────────────
    let video_codec = file.video_codec.as_deref().map(str::trim).unwrap_or("");
    let codec_ok = !video_codec.is_empty() && contains_ci(&caps.video_codecs, video_codec);
    // Profile gate: an accepted codec STRING can still hide an undecodable
    // stream (Hi10P is "h264"); see video_profile_copy_safe.
    let profile_ok = video_profile_copy_safe(video_codec, file.video_profile.as_deref());
    // Delivery gate: a copied stream must be playable inside the HLS segments
    // we actually emit. H.264 rides MPEG-TS (hls.js's transmuxer demuxes only
    // H.264 from TS). HEVC is playable ONLY as fMP4 segments, so it copies
    // exclusively when the client advertised `hls_fmp4_hevc` (probed hardware
    // decode + an fMP4-capable player). Everything else (vp9/av1/…) has no
    // deliverable HLS container in the shipped player stack — re-encode.
    // Fixes the latent failure where an hevc-advertising client got an HEVC
    // elementary stream copied into .ts segments: hls.js rejects the append
    // and the player sits grey at 0:00 with a "healthy" session.
    let codec_lc = video_codec.trim().to_ascii_lowercase();
    let is_hevc = matches!(codec_lc.as_str(), "hevc" | "h265");
    let hls_copy_deliverable = match codec_lc.as_str() {
        "h264" | "avc" | "avc1" => true,
        "hevc" | "h265" => caps.hls_fmp4_hevc,
        _ => false,
    };

    let needs_scale =
        matches!((caps.max_height, file.video_height), (Some(max), Some(h)) if h > max);
    let scale_to_height = if needs_scale {
        // Down-scale to the client's max, but never above our H.264 target.
        Some(
            caps.max_height
                .unwrap_or(DEFAULT_TARGET_HEIGHT)
                .min(DEFAULT_TARGET_HEIGHT),
        )
    } else {
        None
    };

    let is_hdr = is_hdr(file.hdr_format.as_deref());
    let tone_map = is_hdr && !caps.hdr;

    // Copy the video only when the codec is accepted, the PROFILE is a
    // known-decodable one for that codec, the copy is DELIVERABLE in an HLS
    // segment container the player demuxes, no scale is needed, no tone-map
    // is needed, and there is no burn-in to composite. Otherwise re-encode to
    // H.264 — the smallest re-encode that satisfies the client.
    let video = if codec_ok
        && profile_ok
        && hls_copy_deliverable
        && !needs_scale
        && !tone_map
        && burn_index.is_none()
        && !over_cap
    {
        VideoOp::Copy
    } else {
        // Re-encode target: H.264 unless the (default-empty) policy names a
        // codec this client advertised it decodes in fMP4 HLS. The Dolby
        // Vision libplacebo route above is deliberately NOT covered: it
        // returned already and stays H.264.
        match policy.pick(caps) {
            VideoCodec::H264 => VideoOp::EncodeH264 {
                scale_to_height,
                tone_map,
                burn_subtitle_index: burn_index,
                source_height: file.video_height,
            },
            codec => VideoOp::Encode {
                codec,
                scale_to_height,
                tone_map,
                burn_subtitle_index: burn_index,
                source_height: file.video_height,
            },
        }
    };

    // Non-H.264 output is only legal in fMP4 segments: an HEVC copy, or an
    // HEVC/AV1 re-encode. Every other plan (H.264 copy or H.264 re-encode)
    // stays on MPEG-TS, the smallest-blast-radius default the whole serving
    // path is proven on.
    let segment_format = match &video {
        VideoOp::Copy if is_hevc => SegmentFormat::Fmp4,
        VideoOp::Encode { codec, .. } if *codec != VideoCodec::H264 => SegmentFormat::Fmp4,
        _ => SegmentFormat::MpegTs,
    };

    // ── Audio ────────────────────────────────────────────────────────────
    let audio = plan_audio(file, caps);

    TranscodePlan::Transcode {
        video,
        audio,
        subtitle,
        segment_format,
        audio_index: preferred_audio_index(file),
        extra_audio: plan_extra_audio(file, caps),
        alt_audio: plan_alt_audio(file, caps),
        reason,
    }
}

/// Audio op: copy only when the chosen track (see [`preferred_audio_index`]) is
/// a codec the CLIENT advertised AND (for AAC) within the client's appendable
/// channel count; otherwise re-encode to AAC (the args builder downmixes to
/// stereo). Gating on the SAME track the `-map` selects keeps the copy/encode
/// decision consistent with the audio that's actually delivered.
fn plan_audio(file: &MediaFileRow, caps: &ClientCaps) -> AudioOp {
    // The accepted set is the client's advertised `audio_codecs` (default
    // ["aac"], the only codec every browser MSE path decodes — Chrome and
    // Firefox reject AC-3/E-AC-3 appends, so passthrough of those is opt-in
    // for clients that probed real system decode, e.g. Safari/Edge).
    //
    // AAC copy requires a second, independent gate: the channel count must be
    // within `caps.aac_max_channels` (default 2). Chrome/Firefox MSE REJECT
    // the SourceBuffer append of a >2-channel AAC track ("audio SourceBuffer
    // error. MediaSource readyState: ended"), failing the whole fragment and
    // freezing the player grey at 0:00 — even though the codec STRING
    // (mp4a.40.2) reports as supported. A client whose decodingInfo probe
    // proved a 6-channel AAC append raises the cap and keeps its surround
    // track. When channel count is unknown we re-encode: a wrongly-copied 5.1
    // track is a silent total playback failure, whereas a needless stereo
    // re-encode merely costs a little CPU. A multichannel source downmixed to
    // stereo gets the higher DOWNMIX bitrate so the fold-down isn't smeared.
    let tracks = file.audio_tracks();
    // The track the `-map` will select (English-preferred), not blindly the first.
    let Some(track) = tracks
        .get(preferred_audio_index(file))
        .or_else(|| tracks.first())
    else {
        // No audio at all: nothing to encode; ffmpeg_args guards on -map, so a
        // copy op is a harmless no-op.
        return AudioOp::Copy;
    };
    audio_op_for(track, caps)
}

/// Copy-vs-re-encode decision for ONE audio track: copy when its codec is a set
/// the client advertised AND (for AAC) within the appendable channel count;
/// otherwise re-encode to stereo AAC. Extracted so every muxed track (primary
/// and each `extra_audio` rendition) is gated identically.
fn audio_op_for(track: &AudioTrack, caps: &ClientCaps) -> AudioOp {
    let codec = track
        .codec
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let codec_accepted = caps
        .audio_codecs
        .iter()
        .any(|c| c.eq_ignore_ascii_case(&codec));
    let channels_safe = if codec == "aac" {
        track
            .channels
            .is_some_and(|c| c <= caps.aac_max_channels.max(2))
    } else {
        // Non-AAC codecs only reach copy when the client explicitly probed
        // them; those are native system decoders, not MSE transmux paths, so
        // the AAC append hazard does not apply.
        true
    };
    if codec_accepted && channels_safe {
        AudioOp::Copy
    } else {
        encode_aac_for(track)
    }
}

/// The stereo AAC re-encode for one track: the higher downmix bitrate when the
/// source is (or may be) multichannel, else the default.
fn encode_aac_for(track: &AudioTrack) -> AudioOp {
    let is_downmix = track.channels.is_none_or(|c| c > 2);
    AudioOp::EncodeAac {
        bitrate_kbps: if is_downmix {
            DOWNMIX_AAC_BITRATE_KBPS
        } else {
            DEFAULT_AAC_BITRATE_KBPS
        },
    }
}

/// A copied audio track whose first packet lands later than this (seconds from
/// the file start) is re-encoded in an fMP4 plan; see
/// [`reencode_late_packet_configured_audio`]. The init segment is written when
/// the first segment closes, never before `HLS_SEGMENT_SECS` (2 s), so 1 s
/// leaves margin and still keeps every ordinary file (Patriot Games' AC-3
/// starts at 0.015 s) on the copy path.
pub const LATE_AUDIO_START_SECS: f64 = 1.0;

/// Codecs whose MP4 sample entry (`dac3`/`dec3`) ffmpeg builds from a PARSED
/// packet rather than from stream extradata.
fn is_packet_configured(track: &AudioTrack) -> bool {
    matches!(
        track
            .codec
            .as_deref()
            .map(|c| c.trim().to_ascii_lowercase())
            .as_deref(),
        Some("ac3" | "eac3")
    )
}

/// Every in-band audio slot of an fMP4 plan as `(audio-relative index, op)`:
/// the primary, then each `extra_audio` rendition. Empty for MPEG-TS plans and
/// direct play. `alt_audio` renditions are MPEG-TS and never at risk.
fn fmp4_audio_slots(plan: &mut TranscodePlan) -> Vec<(usize, &mut AudioOp)> {
    match plan {
        TranscodePlan::Transcode {
            audio,
            audio_index,
            extra_audio,
            segment_format: SegmentFormat::Fmp4,
            ..
        } => std::iter::once((*audio_index, audio))
            .chain(extra_audio.iter_mut().map(|(i, op)| (*i, op)))
            .collect(),
        _ => Vec::new(),
    }
}

/// True when the plan stream-copies an AC-3/E-AC-3 track into fMP4 segments:
/// the only case whose correctness depends on the track's start time, so the
/// only case worth the grant-time start probe.
pub fn needs_audio_start_probe(plan: &TranscodePlan, file: &MediaFileRow) -> bool {
    let tracks = file.audio_tracks();
    let mut plan = plan.clone();
    fmp4_audio_slots(&mut plan)
        .into_iter()
        .any(|(i, op)| *op == AudioOp::Copy && tracks.get(i).is_some_and(is_packet_configured))
}

/// Re-encode every copied AC-3/E-AC-3 track that starts late, returning the
/// absolute stream indexes it changed.
///
/// ffmpeg's HLS muxer writes the fMP4 init segment when the first segment
/// closes. A copied AC-3/E-AC-3 track that has not delivered a packet by then
/// gets an empty `dac3`/`dec3` box ("Cannot write moov atom before AC3
/// packets"), and AVPlayer rejects the whole stream with CoreMediaErrorDomain
/// -16172 within a second. Howl's Moving Castle (2004) is the case: its Italian
/// AC-3 starts at 5.4 s while the first video segment closes at 5 s. An AAC
/// re-encode has its config from the encoder, so it is immune.
///
/// `start_secs` maps ABSOLUTE stream index (ffprobe's `index`, the same as
/// [`AudioTrack::index`]) to that stream's start time. A track missing from it
/// keeps its op: the probe is best-effort and the old behavior is the fallback.
pub fn reencode_late_packet_configured_audio(
    plan: &mut TranscodePlan,
    file: &MediaFileRow,
    start_secs: &std::collections::HashMap<i64, f64>,
) -> Vec<i64> {
    let tracks = file.audio_tracks();
    let mut changed = Vec::new();
    for (i, op) in fmp4_audio_slots(plan) {
        let Some(track) = tracks.get(i) else { continue };
        let late = start_secs
            .get(&track.index)
            .is_some_and(|s| *s > LATE_AUDIO_START_SECS);
        if *op == AudioOp::Copy && is_packet_configured(track) && late {
            *op = encode_aac_for(track);
            changed.push(track.index);
        }
    }
    changed
}

/// The primary audio track is padded when it ends more than this many seconds
/// before the video. Ordinary files differ by a frame or two; a second is far
/// outside that and well inside one HLS segment.
pub const SHORT_AUDIO_GAP_SECS: f64 = 1.0;

/// Where each stream of a source ends, in seconds from the file start (from
/// the grant-time probe). `audio` is keyed by ABSOLUTE stream index, the same
/// as [`AudioTrack::index`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StreamEnds {
    pub video: Option<f64>,
    pub audio: std::collections::HashMap<i64, f64>,
}

/// A primary audio track whose container header says it ends well before the
/// video (see [`short_primary_audio`]).
#[derive(Debug, Clone, PartialEq)]
pub struct ShortAudio {
    /// ABSOLUTE stream index of the track ([`AudioTrack::index`]).
    pub stream_index: i64,
    /// Where the header says the track ends, seconds from the file start.
    pub audio_end: f64,
    /// Where the video ends.
    pub video_end: f64,
}

/// The plan's primary audio track, when the header says it ends more than
/// [`SHORT_AUDIO_GAP_SECS`] before the video. `None` for direct play, for a
/// file with no such track, and whenever either end is unknown.
///
/// This is only a CLAIM. Matroska's `DURATION` is a statistics tag that
/// remuxing tools often leave stale, so the caller must confirm that no
/// packet of the track exists past the claimed end before it acts on it.
pub fn short_primary_audio(
    plan: &TranscodePlan,
    file: &MediaFileRow,
    ends: &StreamEnds,
) -> Option<ShortAudio> {
    let TranscodePlan::Transcode { audio_index, .. } = plan else {
        return None;
    };
    let tracks = file.audio_tracks();
    let track = tracks.get(*audio_index)?;
    let video_end = ends.video?;
    let audio_end = ends.audio.get(&track.index).copied()?;
    (audio_end > 0.0 && video_end - audio_end > SHORT_AUDIO_GAP_SECS).then_some(ShortAudio {
        stream_index: track.index,
        audio_end,
        video_end,
    })
}

/// Channel count for a padded AAC re-encode: the source's, up to what the
/// client proved it can append as AAC (`caps.aac_max_channels`, 2 unless it
/// probed more), never less than stereo. AAC has no 7-channel layout.
fn padded_aac_channels(track: &AudioTrack, caps: &ClientCaps) -> u32 {
    let max = caps.aac_max_channels.clamp(2, 8);
    match track.channels.unwrap_or(2).clamp(2, max) {
        7 => 6,
        c => c as u32,
    }
}

/// Re-encode the primary audio track with trailing silence up to the video's
/// end. `short` must be CONFIRMED (see [`short_primary_audio`]). Returns true
/// when the plan changed.
///
/// A MediaSource can only play up to the end of its SHORTEST track until the
/// stream is ended, and hls.js ends it only after buffering the last fragment.
/// With 8 s of video and 3 s of audio it never gets there: the buffered range
/// stops at 3.09 s, hls.js stops loading (3 of 4 fragments), and playback
/// freezes for good with a non-fatal `bufferStalledError`. Nothing the page
/// can do supplies the missing audio, so the transcoder writes it. A copy
/// cannot be padded, so a copied track becomes an AAC re-encode; it keeps its
/// channel count when the client can take more than stereo.
///
/// `extra_audio` and `alt_audio` renditions are left alone. A track that was to
/// play through a room profile loses the correction: a film that plays to its
/// end matters more, and the grant reports what plays.
pub fn pad_short_audio(
    plan: &mut TranscodePlan,
    file: &MediaFileRow,
    caps: &ClientCaps,
    short: &ShortAudio,
) -> bool {
    let TranscodePlan::Transcode {
        audio, audio_index, ..
    } = plan
    else {
        return false;
    };
    let tracks = file.audio_tracks();
    let Some(track) = tracks.get(*audio_index) else {
        return false;
    };
    if track.index != short.stream_index {
        return false;
    }
    let channels = padded_aac_channels(track, caps);
    let bitrate_kbps = if channels > 2 {
        // 64 kbps a channel: 384k for 5.1, the usual AAC surround rate.
        64 * channels
    } else {
        match audio {
            AudioOp::EncodeAac { bitrate_kbps } | AudioOp::EncodeAacPadded { bitrate_kbps, .. } => {
                *bitrate_kbps
            }
            AudioOp::Copy | AudioOp::RoomCorrected { .. } => match encode_aac_for(track) {
                AudioOp::EncodeAac { bitrate_kbps } => bitrate_kbps,
                _ => DEFAULT_AAC_BITRATE_KBPS,
            },
        }
    };
    *audio = AudioOp::EncodeAacPadded {
        bitrate_kbps,
        channels,
        audio_end_secs: short.audio_end.floor() as u32,
        // Nearest second, not rounded up: ffmpeg 5.1 tags a 6.000 s video
        // 6.023 s, and rounding that up left a second of sound after the
        // last picture. Within half a second either way is inside the last
        // segment, where a short track no longer stalls the player.
        pad_to_secs: short.video_end.round() as u32,
    };
    true
}

/// Play every audio track of `plan` through `room`, so switching language keeps
/// the correction. A track with no usable channel count keeps its op, and a
/// profile with more speakers than the client accepts leaves the plan alone:
/// both play the original sound.
pub fn apply_room(
    plan: &mut TranscodePlan,
    file: &MediaFileRow,
    caps: &ClientCaps,
    room: &Arc<PlayableRoom>,
) {
    let TranscodePlan::Transcode {
        audio,
        audio_index,
        extra_audio,
        alt_audio,
        ..
    } = plan
    else {
        return;
    };
    if !client_fits(room.layout(), caps) {
        return;
    }
    let tracks = file.audio_tracks();
    let primary = std::iter::once((*audio_index, audio));
    let others = extra_audio.iter_mut().chain(alt_audio);
    for (index, op) in primary.chain(others.map(|(i, op)| (*i, op))) {
        if let Some(track) = tracks.get(index).filter(|t| track_fits(t)) {
            *op = AudioOp::RoomCorrected {
                source_channels: track.channels.unwrap_or(2),
                bitrate_kbps: aac_kbps(room.layout()),
                room: room.clone(),
            };
        }
    }
}

/// The ADDITIONAL audio tracks to mux after the primary (English-preferred) one,
/// as `(audio-relative index, per-track op)` in menu order. Empty unless the
/// client is a `native_hls` player (AVPlayer exposes in-band alt-audio) AND the
/// file actually has a second track — so browser/MSE and single-track titles are
/// unchanged. The primary index is skipped (it's mapped first, as the default).
pub fn plan_extra_audio(file: &MediaFileRow, caps: &ClientCaps) -> Vec<(usize, AudioOp)> {
    if !caps.native_hls {
        return Vec::new();
    }
    other_audio_tracks(file, caps)
}

/// The extra audio tracks to deliver as SEPARATE HLS renditions to an
/// `alt_audio` (hls.js) client, in the same `(audio-relative index, op)` shape
/// as [`plan_extra_audio`]. hls.js demuxes only the first audio PID of a TS,
/// so in-band muxing is useless there; the primary stays in-band in the video
/// variant and each extra becomes its own `audio_{n}.m3u8`. Empty unless the
/// client opted in (a `native_hls` client keeps its in-band path instead) and
/// the file has a second track.
pub fn plan_alt_audio(file: &MediaFileRow, caps: &ClientCaps) -> Vec<(usize, AudioOp)> {
    if !caps.alt_audio || caps.native_hls {
        return Vec::new();
    }
    other_audio_tracks(file, caps)
}

/// Every audio track except the primary ([`preferred_audio_index`]), each with
/// its own copy-vs-encode op, in probe order. Empty for a single-track file.
fn other_audio_tracks(file: &MediaFileRow, caps: &ClientCaps) -> Vec<(usize, AudioOp)> {
    let tracks = file.audio_tracks();
    if tracks.len() < 2 {
        return Vec::new();
    }
    let primary = preferred_audio_index(file);
    tracks
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != primary)
        .map(|(i, t)| (i, audio_op_for(t, caps)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use media_core::models::{AudioTrack, SubtitleTrack};
    use media_core::room::{FilterMatrix, FirGain, Layout, RoomMatrix};

    fn caps_h264_1080_sdr() -> ClientCaps {
        ClientCaps {
            containers: vec!["mp4".into()],
            video_codecs: vec!["h264".into()],
            max_height: Some(1080),
            ..ClientCaps::default()
        }
    }

    fn file(
        container: Option<&str>,
        video_codec: Option<&str>,
        video_height: Option<i64>,
        hdr_format: Option<&str>,
        audio: Vec<AudioTrack>,
        subs: Vec<SubtitleTrack>,
    ) -> MediaFileRow {
        MediaFileRow {
            id: 1,
            path: "/library/movie.mkv".into(),
            size_bytes: 1_000_000,
            mtime: "0".into(),
            container: container.map(str::to_string),
            duration_secs: Some(7200),
            video_codec: video_codec.map(str::to_string),
            video_height,
            video_profile: Some("main".into()),
            video_codec_tag: None,
            hdr_format: hdr_format.map(str::to_string),
            audio_tracks_json: serde_json::to_string(&audio).unwrap(),
            subtitle_tracks_json: serde_json::to_string(&subs).unwrap(),
            scanned_at: "0".into(),
        }
    }

    /// An audio track with an explicit language tag (for audio-selection tests).
    fn audio_lang(index: i64, lang: Option<&str>) -> AudioTrack {
        AudioTrack {
            index,
            codec: Some("aac".into()),
            channels: Some(2),
            language: lang.map(str::to_string),
            title: None,
        }
    }

    #[test]
    fn preferred_audio_index_lands_on_english_over_a_defaulted_foreign_track() {
        // "Hoppers": track 0 is Italian (flagged DEFAULT upstream), track 1 is
        // English. Mapping 0:a:0 blindly played Italian; we must select English
        // (audio-relative index 1), matching Plex/Jellyfin.
        let f = file(
            Some("mkv"),
            Some("h264"),
            Some(1080),
            None,
            vec![audio_lang(0, Some("ita")), audio_lang(1, Some("eng"))],
            vec![],
        );
        assert_eq!(preferred_audio_index(&f), 1);
    }

    #[test]
    fn preferred_audio_index_matches_regional_and_named_english_but_not_bengali() {
        let regional = file(
            Some("mkv"),
            Some("h264"),
            Some(1080),
            None,
            vec![audio_lang(0, Some("fra")), audio_lang(1, Some("en-US"))],
            vec![],
        );
        assert_eq!(preferred_audio_index(&regional), 1);
        // No English → leave the file's first track. "bn" must not read as English.
        let none = file(
            Some("mkv"),
            Some("h264"),
            Some(1080),
            None,
            vec![audio_lang(0, Some("ita")), audio_lang(1, Some("bn"))],
            vec![],
        );
        assert_eq!(preferred_audio_index(&none), 0);
    }

    #[test]
    fn native_client_muxes_all_audio_english_first() {
        // native_hls: primary = English (idx 1); extras = the others in order.
        let mut caps = caps_h264_1080_sdr();
        caps.native_hls = true;
        let f = file(
            Some("mkv"),
            Some("h264"),
            Some(1080),
            None,
            vec![
                audio_lang(0, Some("ita")),
                audio_lang(1, Some("eng")),
                audio_lang(2, Some("fra")),
            ],
            vec![],
        );
        match plan_transcode(&f, &caps) {
            TranscodePlan::Transcode {
                audio_index,
                extra_audio,
                ..
            } => {
                assert_eq!(audio_index, 1, "English is the default/primary");
                assert_eq!(
                    extra_audio.iter().map(|(i, _)| *i).collect::<Vec<_>>(),
                    vec![0, 2],
                    "the other tracks are muxed in, primary excluded"
                );
            }
            other => panic!("expected transcode, got {other:?}"),
        }
    }

    #[test]
    fn browser_client_stays_single_english_track() {
        // Default caps (native_hls false): no extra tracks — the web path is
        // unchanged, so a capable browser can't regress to the foreign default.
        let f = file(
            Some("mkv"),
            Some("h264"),
            Some(1080),
            None,
            vec![audio_lang(0, Some("ita")), audio_lang(1, Some("eng"))],
            vec![],
        );
        match plan_transcode(&f, &caps_h264_1080_sdr()) {
            TranscodePlan::Transcode {
                audio_index,
                extra_audio,
                alt_audio,
                ..
            } => {
                assert_eq!(audio_index, 1);
                assert!(extra_audio.is_empty(), "browser gets English only");
                assert!(
                    alt_audio.is_empty(),
                    "no renditions without the alt_audio flag"
                );
            }
            other => panic!("expected transcode, got {other:?}"),
        }
    }

    #[test]
    fn alt_audio_client_gets_renditions_not_in_band_tracks() {
        // hls.js opted in: the extras become separate renditions (alt_audio),
        // never in-band (extra_audio), each gated like the primary — the DTS
        // track is re-encoded to stereo AAC, the AAC one copied.
        let mut caps = caps_h264_1080_sdr();
        caps.alt_audio = true;
        let dts = AudioTrack {
            codec: Some("dts".into()),
            channels: Some(6),
            ..audio_lang(2, Some("fra"))
        };
        let f = file(
            Some("mkv"),
            Some("h264"),
            Some(1080),
            None,
            vec![audio_lang(0, Some("ita")), audio_lang(1, Some("eng")), dts],
            vec![],
        );
        match plan_transcode(&f, &caps) {
            TranscodePlan::Transcode {
                audio_index,
                extra_audio,
                alt_audio,
                ..
            } => {
                assert_eq!(audio_index, 1, "English stays the in-band primary");
                assert!(extra_audio.is_empty(), "nothing muxed in-band for hls.js");
                assert_eq!(
                    alt_audio,
                    vec![
                        (0, AudioOp::Copy),
                        (
                            2,
                            AudioOp::EncodeAac {
                                bitrate_kbps: DOWNMIX_AAC_BITRATE_KBPS
                            }
                        ),
                    ]
                );
            }
            other => panic!("expected transcode, got {other:?}"),
        }
        // A native client keeps its in-band path even if it also sent the flag.
        caps.native_hls = true;
        assert!(plan_alt_audio(&f, &caps).is_empty());
        // A single-track title has nothing to offer.
        caps.native_hls = false;
        let single = file(
            Some("mkv"),
            Some("h264"),
            Some(1080),
            None,
            vec![audio_lang(0, Some("eng"))],
            vec![],
        );
        assert!(plan_alt_audio(&single, &caps).is_empty());
    }

    #[test]
    fn transcode_plan_maps_the_english_audio_track() {
        // The plan carries the English index and the ffmpeg args map 0:a:1.
        let f = file(
            Some("mkv"),
            Some("av1"),
            Some(1080),
            None,
            vec![audio_lang(0, Some("ita")), audio_lang(1, Some("eng"))],
            vec![],
        );
        let plan = plan_transcode(&f, &caps_h264_1080_sdr());
        match &plan {
            TranscodePlan::Transcode { audio_index, .. } => assert_eq!(*audio_index, 1),
            other => panic!("expected transcode, got {other:?}"),
        }
        let args =
            crate::args::ffmpeg_args(&plan, "/in.mkv", "/tmp/s", 0, crate::args::HwEncoder::Cpu)
                .join(" ");
        assert!(
            args.contains("-map 0:a:1?"),
            "english track not mapped; args: {args}"
        );
    }

    /// The Apple app's `PlaybackCaps.appleNative` (EmeraldKit Media.swift).
    fn caps_apple_tv() -> ClientCaps {
        ClientCaps {
            containers: vec!["mp4".into()],
            video_codecs: vec!["h264".into(), "hevc".into()],
            max_height: Some(2160),
            hdr: true,
            audio_codecs: vec!["aac".into(), "ac3".into(), "eac3".into()],
            aac_max_channels: 6,
            hls_fmp4_hevc: true,
            native_hls: true,
            ..ClientCaps::default()
        }
    }

    fn track(index: i64, codec: &str, lang: &str) -> AudioTrack {
        AudioTrack {
            index,
            codec: Some(codec.into()),
            channels: Some(6),
            language: Some(lang.into()),
            title: None,
        }
    }

    /// Howl's Moving Castle (2004): 4K HDR HEVC in mkv, Japanese E-AC-3 at 0 s,
    /// English DTS and Italian AC-3 both starting at 5.4 s.
    fn howls() -> MediaFileRow {
        file(
            Some("mkv"),
            Some("hevc"),
            Some(2160),
            Some("HDR10"),
            vec![
                track(1, "eac3", "jpn"),
                track(2, "dts", "eng"),
                track(3, "ac3", "ita"),
            ],
            vec![],
        )
    }

    fn starts(pairs: &[(i64, f64)]) -> std::collections::HashMap<i64, f64> {
        pairs.iter().copied().collect()
    }

    fn audio_ops(plan: &TranscodePlan) -> (AudioOp, Vec<(usize, AudioOp)>) {
        match plan {
            TranscodePlan::Transcode {
                audio, extra_audio, ..
            } => (audio.clone(), extra_audio.clone()),
            other => panic!("expected transcode, got {other:?}"),
        }
    }

    fn ends(video: Option<f64>, audio: &[(i64, f64)]) -> StreamEnds {
        StreamEnds {
            video,
            audio: audio.iter().copied().collect(),
        }
    }

    fn h264_aac_mkv() -> MediaFileRow {
        file(
            Some("mkv"),
            Some("h264"),
            Some(1080),
            None,
            vec![audio_lang(1, Some("eng"))],
            vec![],
        )
    }

    #[test]
    fn audio_that_ends_early_is_reencoded_with_trailing_silence() {
        // Rig case a-audio-shorter-mkv: 8 s of video, 3.02 s of AAC, both
        // copied. The browser froze at 3.04 s for good.
        let f = h264_aac_mkv();
        let caps = caps_h264_1080_sdr();
        let mut plan = plan_transcode(&f, &caps);
        assert_eq!(audio_ops(&plan).0, AudioOp::Copy);
        let short = short_primary_audio(&plan, &f, &ends(Some(8.0), &[(1, 3.021)]))
            .expect("3 s of audio under 8 s of video is short");
        assert_eq!(
            short,
            ShortAudio {
                stream_index: 1,
                audio_end: 3.021,
                video_end: 8.0
            }
        );
        assert!(pad_short_audio(&mut plan, &f, &caps, &short));
        assert_eq!(
            audio_ops(&plan).0,
            AudioOp::EncodeAacPadded {
                bitrate_kbps: DEFAULT_AAC_BITRATE_KBPS,
                channels: 2,
                audio_end_secs: 3,
                pad_to_secs: 8,
            }
        );
    }

    #[test]
    fn pad_target_is_the_nearest_second_to_the_video_end() {
        // The same 6 s video as two ffmpeg versions tag it (5.1: 6.023 s).
        let f = h264_aac_mkv();
        let caps = caps_h264_1080_sdr();
        for (video_end, want) in [(6.0, 6), (6.023, 6), (6.6, 7)] {
            let mut plan = plan_transcode(&f, &caps);
            let short = ShortAudio {
                stream_index: 1,
                audio_end: 2.023,
                video_end,
            };
            assert!(pad_short_audio(&mut plan, &f, &caps, &short));
            match audio_ops(&plan).0 {
                AudioOp::EncodeAacPadded { pad_to_secs, .. } => {
                    assert_eq!(pad_to_secs, want, "video end {video_end}")
                }
                other => panic!("expected a padded encode, got {other:?}"),
            }
        }
    }

    #[test]
    fn audio_about_as_long_as_the_video_is_not_short() {
        let f = h264_aac_mkv();
        let plan = plan_transcode(&f, &caps_h264_1080_sdr());
        // A frame or two short, a hair long, and exactly at the threshold.
        for audio_end in [7199.95, 7200.4, 7199.0] {
            assert_eq!(
                short_primary_audio(&plan, &f, &ends(Some(7200.0), &[(1, audio_end)])),
                None
            );
        }
        // Unknown ends: the probe is best-effort.
        assert_eq!(
            short_primary_audio(&plan, &f, &ends(None, &[(1, 3.0)])),
            None
        );
        assert_eq!(short_primary_audio(&plan, &f, &ends(Some(8.0), &[])), None);
    }

    #[test]
    fn padded_surround_keeps_its_channels_when_the_client_takes_them() {
        let surround = |channels| {
            file(
                Some("mkv"),
                Some("h264"),
                Some(1080),
                None,
                vec![AudioTrack {
                    index: 1,
                    codec: Some("aac".into()),
                    channels: Some(channels),
                    language: Some("eng".into()),
                    title: None,
                }],
                vec![],
            )
        };
        let short = ShortAudio {
            stream_index: 1,
            audio_end: 3.0,
            video_end: 8.0,
        };
        let padded = |f: &MediaFileRow, caps: &ClientCaps| {
            let mut plan = plan_transcode(f, caps);
            assert!(pad_short_audio(&mut plan, f, caps, &short));
            match audio_ops(&plan).0 {
                AudioOp::EncodeAacPadded {
                    channels,
                    bitrate_kbps,
                    ..
                } => (channels, bitrate_kbps),
                other => panic!("expected a padded encode, got {other:?}"),
            }
        };
        // A client that proved a 6-channel AAC append keeps 5.1.
        let six = ClientCaps {
            aac_max_channels: 6,
            ..caps_h264_1080_sdr()
        };
        assert_eq!(padded(&surround(6), &six), (6, 384));
        // 7.1 is capped to what it proved.
        assert_eq!(padded(&surround(8), &six), (6, 384));
        // The default client only ever gets stereo.
        assert_eq!(
            padded(&surround(6), &caps_h264_1080_sdr()),
            (2, DOWNMIX_AAC_BITRATE_KBPS)
        );
    }

    #[test]
    fn late_ac3_copy_in_fmp4_is_reencoded_to_aac() {
        let f = howls();
        let mut plan = plan_transcode(&f, &caps_apple_tv());
        assert!(
            matches!(
                plan,
                TranscodePlan::Transcode {
                    segment_format: SegmentFormat::Fmp4,
                    ..
                }
            ),
            "HEVC copy must be fMP4: {plan:?}"
        );
        assert!(needs_audio_start_probe(&plan, &f));
        let changed = reencode_late_packet_configured_audio(
            &mut plan,
            &f,
            &starts(&[(1, 0.0), (2, 5.4), (3, 5.4)]),
        );
        assert_eq!(changed, vec![3], "only the late AC-3 changes");
        let (primary, extras) = audio_ops(&plan);
        assert!(
            matches!(primary, AudioOp::EncodeAac { .. }),
            "DTS stays AAC"
        );
        assert_eq!(
            extras,
            vec![
                (0, AudioOp::Copy),
                (
                    2,
                    AudioOp::EncodeAac {
                        bitrate_kbps: DOWNMIX_AAC_BITRATE_KBPS
                    }
                ),
            ],
            "E-AC-3 at 0 s keeps passthrough; the late AC-3 becomes AAC"
        );
        let args =
            crate::args::ffmpeg_args(&plan, "/in.mkv", "/tmp/s", 0, crate::args::HwEncoder::Cpu)
                .join(" ");
        assert!(args.contains("-c:a:1 copy"), "E-AC-3 copied: {args}");
        assert!(
            args.contains("-c:a:2 aac -ac:a:2 2 -b:a:2 256k"),
            "late AC-3 encoded: {args}"
        );
    }

    #[test]
    fn early_ac3_keeps_passthrough() {
        // Patriot Games (1992): AC-3 starts at 0.015 s and plays as a copy.
        let f = file(
            Some("mkv"),
            Some("hevc"),
            Some(1080),
            None,
            vec![track(1, "ac3", "eng")],
            vec![],
        );
        let mut plan = plan_transcode(&f, &caps_apple_tv());
        assert!(needs_audio_start_probe(&plan, &f));
        let before = plan.clone();
        assert!(
            reencode_late_packet_configured_audio(&mut plan, &f, &starts(&[(1, 0.015)])).is_empty()
        );
        assert_eq!(plan, before);
    }

    #[test]
    fn missing_start_time_keeps_the_plan() {
        // A failed or partial probe falls back to the prior behavior.
        let f = howls();
        let mut plan = plan_transcode(&f, &caps_apple_tv());
        let before = plan.clone();
        assert!(reencode_late_packet_configured_audio(&mut plan, &f, &starts(&[])).is_empty());
        assert_eq!(plan, before);
    }

    #[test]
    fn mpeg_ts_plans_never_probe_or_change() {
        // H.264 copy rides MPEG-TS, whose AC-3 needs no init box.
        let f = file(
            Some("mkv"),
            Some("h264"),
            Some(1080),
            None,
            vec![track(1, "ac3", "eng")],
            vec![],
        );
        let mut plan = plan_transcode(&f, &caps_apple_tv());
        assert!(!needs_audio_start_probe(&plan, &f));
        let before = plan.clone();
        assert!(
            reencode_late_packet_configured_audio(&mut plan, &f, &starts(&[(1, 9.0)])).is_empty()
        );
        assert_eq!(plan, before);
    }

    /// Stereo AAC — the browser-safe, copyable baseline.
    fn aac(index: i64) -> AudioTrack {
        AudioTrack {
            index,
            codec: Some("aac".into()),
            channels: Some(2),
            language: Some("eng".into()),
            title: None,
        }
    }
    /// Multichannel (5.1) AAC — accepted codec but must be downmixed, not copied.
    fn aac_51(index: i64) -> AudioTrack {
        AudioTrack {
            index,
            codec: Some("aac".into()),
            channels: Some(6),
            language: Some("eng".into()),
            title: None,
        }
    }
    /// AAC with unknown channel count — re-encode conservatively.
    fn aac_unknown_channels(index: i64) -> AudioTrack {
        AudioTrack {
            index,
            codec: Some("aac".into()),
            channels: None,
            language: Some("eng".into()),
            title: None,
        }
    }
    fn eac3(index: i64) -> AudioTrack {
        AudioTrack {
            index,
            codec: Some("eac3".into()),
            channels: Some(6),
            language: Some("eng".into()),
            title: None,
        }
    }
    fn dts(index: i64) -> AudioTrack {
        AudioTrack {
            index,
            codec: Some("dts".into()),
            channels: Some(8),
            language: Some("eng".into()),
            title: None,
        }
    }
    fn sub(index: i64, codec: &str, forced: bool) -> SubtitleTrack {
        SubtitleTrack {
            index,
            codec: Some(codec.into()),
            language: Some("eng".into()),
            title: None,
            forced,
        }
    }

    #[test]
    fn reencodes_video_only_for_encode_plans() {
        let direct = TranscodePlan::DirectPlay { reason: "x".into() };
        assert!(!direct.reencodes_video());
        let remux = TranscodePlan::Transcode {
            video: VideoOp::Copy,
            audio: AudioOp::EncodeAac { bitrate_kbps: 192 },
            subtitle: SubtitleOp::None,
            segment_format: SegmentFormat::MpegTs,
            audio_index: 0,
            extra_audio: Vec::new(),
            alt_audio: Vec::new(),
            reason: "container".into(),
        };
        assert!(
            !remux.reencodes_video(),
            "copy-remux must not count as a video re-encode"
        );
        let encode = TranscodePlan::Transcode {
            video: VideoOp::EncodeH264 {
                scale_to_height: None,
                tone_map: false,
                burn_subtitle_index: None,
                source_height: Some(1080),
            },
            audio: AudioOp::Copy,
            subtitle: SubtitleOp::None,
            segment_format: SegmentFormat::MpegTs,
            audio_index: 0,
            extra_audio: Vec::new(),
            alt_audio: Vec::new(),
            reason: "hevc".into(),
        };
        assert!(encode.reencodes_video());
    }

    #[test]
    fn h264_aac_mp4_1080p_sdr_is_direct_play() {
        let f = file(
            Some("mp4"),
            Some("h264"),
            Some(1080),
            None,
            vec![aac(1)],
            vec![],
        );
        let plan = plan_transcode(&f, &caps_h264_1080_sdr());
        assert!(plan.is_direct_play(), "got {plan:?}");
    }

    fn caps_apple_hevc_hdr() -> ClientCaps {
        ClientCaps {
            containers: vec!["mp4".into()],
            video_codecs: vec!["h264".into(), "hevc".into()],
            max_height: Some(2160),
            hdr: true,
            hls_fmp4_hevc: true,
            ..ClientCaps::default()
        }
    }

    #[test]
    fn is_dolby_vision_matches_label() {
        assert!(is_dolby_vision(Some("Dolby Vision")));
        assert!(is_dolby_vision(Some("dolby vision")));
        assert!(is_dolby_vision(Some("DOVI")));
        assert!(!is_dolby_vision(Some("HDR10")));
        assert!(!is_dolby_vision(Some("")));
        assert!(!is_dolby_vision(None));
    }

    #[test]
    fn dolby_vision_reencodes_via_libplacebo_even_for_hdr_client() {
        // A DV source must NOT be stream-copied even when the client advertises
        // HEVC+HDR+fMP4 (which otherwise copies): copied DV P5 fails AVPlayer
        // (-4). It routes to the libplacebo RPU re-encode (EncodeDolbyVision).
        let f = file(
            Some("matroska"),
            Some("hevc"),
            Some(1080),
            Some("Dolby Vision"),
            vec![aac(1)],
            vec![],
        );
        let plan = plan_transcode_ops(&f, &caps_apple_hevc_hdr(), "test".into());
        match &plan {
            TranscodePlan::Transcode {
                video,
                segment_format,
                ..
            } => {
                assert!(
                    matches!(video, VideoOp::EncodeDolbyVision { .. }),
                    "DV must use the libplacebo encode path, got {video:?}"
                );
                assert_eq!(*segment_format, SegmentFormat::MpegTs);
            }
            other => panic!("expected Transcode, got {other:?}"),
        }
        // Re-encode → forced keyframes → uniform segments → CPU-charged AND the
        // native VOD manifest may be synthesized.
        assert!(plan.reencodes_video());
    }

    #[test]
    fn dolby_vision_4k_capped_to_target_height() {
        let f = file(
            Some("matroska"),
            Some("hevc"),
            Some(2160),
            Some("Dolby Vision"),
            vec![aac(1)],
            vec![],
        );
        match plan_transcode_ops(&f, &caps_apple_hevc_hdr(), "t".into()) {
            TranscodePlan::Transcode {
                video:
                    VideoOp::EncodeDolbyVision {
                        scale_to_height,
                        source_height,
                    },
                ..
            } => {
                assert_eq!(scale_to_height, Some(DEFAULT_TARGET_HEIGHT));
                assert_eq!(source_height, Some(2160));
            }
            other => panic!("expected EncodeDolbyVision, got {other:?}"),
        }
    }

    #[test]
    fn dolby_vision_profile_parses_label() {
        assert_eq!(dolby_vision_profile(Some("Dolby Vision P5")), Some(5));
        assert_eq!(dolby_vision_profile(Some("dolby vision p8")), Some(8));
        assert_eq!(dolby_vision_profile(Some("Dolby Vision")), None);
        assert_eq!(dolby_vision_profile(Some("HDR10")), None);
        assert_eq!(dolby_vision_profile(None), None);
    }

    #[test]
    fn a_profile_8_title_an_hdr_client_can_take_is_copied() {
        let dv = |label: &str, height: i64| {
            file(
                Some("matroska"),
                Some("hevc"),
                Some(height),
                Some(label),
                vec![aac(1)],
                vec![],
            )
        };
        let apple = caps_apple_hevc_hdr();
        let p8 = dv("Dolby Vision P8", 2160);
        assert!(may_copy_dolby_vision(&p8, &apple));

        let record = DoviP8 { level: 6, base: 1 };
        let mut plan = plan_transcode(&p8, &apple);
        assert!(plan.reencodes_video(), "until the file's record is read");
        plan.copy_dolby_vision(record);
        assert_eq!(plan.copied_dolby_vision(), Some(record));
        assert!(!plan.reencodes_video());
        match &plan {
            TranscodePlan::Transcode { segment_format, .. } => {
                assert_eq!(*segment_format, SegmentFormat::Fmp4)
            }
            other => panic!("expected Transcode, got {other:?}"),
        }

        // No HDR base picture, a second layer, or an unknown profile.
        for label in ["Dolby Vision P5", "Dolby Vision P7", "Dolby Vision"] {
            assert!(!may_copy_dolby_vision(&dv(label, 2160), &apple), "{label}");
        }
        for caps in [
            ClientCaps {
                hdr: false,
                ..apple.clone()
            },
            ClientCaps {
                hls_fmp4_hevc: false,
                ..apple.clone()
            },
            ClientCaps {
                max_height: Some(1080),
                ..apple.clone()
            },
        ] {
            assert!(!may_copy_dolby_vision(&p8, &caps), "{caps:?}");
        }

        // Any other plan is left as it is.
        let mut hdr10 = plan_transcode(&dv("HDR10", 2160), &apple);
        let before = hdr10.clone();
        hdr10.copy_dolby_vision(record);
        assert_eq!(hdr10, before);
    }

    #[test]
    fn hevc_forces_h264_reencode_audio_copy() {
        let f = file(
            Some("mp4"),
            Some("hevc"),
            Some(1080),
            None,
            vec![aac(1)],
            vec![],
        );
        let plan = plan_transcode(&f, &caps_h264_1080_sdr());
        match plan {
            TranscodePlan::Transcode {
                video,
                audio,
                subtitle,
                ..
            } => {
                assert_eq!(
                    video,
                    VideoOp::EncodeH264 {
                        scale_to_height: None,
                        tone_map: false,
                        burn_subtitle_index: None,
                        source_height: Some(1080),
                    }
                );
                assert_eq!(audio, AudioOp::Copy, "aac is accepted, must copy");
                assert_eq!(subtitle, SubtitleOp::None);
            }
            other => panic!("expected transcode, got {other:?}"),
        }
    }

    #[test]
    fn four_k_h264_scales_to_1080p() {
        // 4K h264 to a 1080p-max client: codec is fine, but height forces a
        // scaling re-encode.
        let f = file(
            Some("mp4"),
            Some("h264"),
            Some(2160),
            None,
            vec![aac(1)],
            vec![],
        );
        let plan = plan_transcode(&f, &caps_h264_1080_sdr());
        match plan {
            TranscodePlan::Transcode { video, .. } => assert_eq!(
                video,
                VideoOp::EncodeH264 {
                    scale_to_height: Some(1080),
                    tone_map: false,
                    burn_subtitle_index: None,
                    source_height: Some(2160),
                }
            ),
            other => panic!("expected transcode, got {other:?}"),
        }
    }

    #[test]
    fn unscaled_4k_reencode_carries_source_height() {
        // 4K HEVC to a client with NO height cap: the codec forces a re-encode
        // but nothing scales, so the OUTPUT stays 2160p. The plan must carry
        // the source height for the bitrate ladder — keyed on scale_to_height
        // alone the >1080p arm was unreachable and 4K got the 1080p rate.
        let f = file(
            Some("mp4"),
            Some("hevc"),
            Some(2160),
            None,
            vec![aac(1)],
            vec![],
        );
        let caps = ClientCaps {
            max_height: None,
            ..caps_h264_1080_sdr()
        };
        let plan = plan_transcode(&f, &caps);
        match plan {
            TranscodePlan::Transcode { video, .. } => assert_eq!(
                video,
                VideoOp::EncodeH264 {
                    scale_to_height: None,
                    tone_map: false,
                    burn_subtitle_index: None,
                    source_height: Some(2160),
                }
            ),
            other => panic!("expected transcode, got {other:?}"),
        }
    }

    #[test]
    fn hdr_to_sdr_client_sets_tone_map() {
        let f = file(
            Some("mp4"),
            Some("h264"),
            Some(1080),
            Some("HDR10"),
            vec![aac(1)],
            vec![],
        );
        let plan = plan_transcode(&f, &caps_h264_1080_sdr());
        match plan {
            TranscodePlan::Transcode { video, .. } => assert_eq!(
                video,
                VideoOp::EncodeH264 {
                    scale_to_height: None,
                    tone_map: true,
                    burn_subtitle_index: None,
                    source_height: Some(1080),
                }
            ),
            other => panic!("expected transcode, got {other:?}"),
        }
    }

    #[test]
    fn non_aac_audio_transcodes_to_aac() {
        // DTS is not browser-decodable → must re-encode to AAC. (Codec mismatch
        // on video forces the transcode gate regardless.)
        let f = file(
            Some("mp4"),
            Some("hevc"),
            Some(1080),
            None,
            vec![dts(1)],
            vec![],
        );
        let plan = plan_transcode(&f, &caps_h264_1080_sdr());
        match plan {
            TranscodePlan::Transcode { audio, .. } => {
                // 8-channel DTS folds down to stereo → the downmix bitrate.
                assert_eq!(audio, AudioOp::EncodeAac { bitrate_kbps: 256 });
            }
            other => panic!("expected transcode, got {other:?}"),
        }
    }

    #[test]
    fn eac3_audio_is_reencoded_to_aac_for_browsers() {
        // E-AC-3 (Dolby Digital Plus) is NOT decodable by Chrome/Firefox MSE, so
        // it must be re-encoded to AAC rather than copied — copying it played
        // video with dead audio (or a grey 0:00). Regression for the American
        // Dad! S01E07 (EAC3 5.1) grey-screen report.
        let f = file(
            Some("mp4"),
            Some("hevc"),
            Some(1080),
            None,
            vec![eac3(1)],
            vec![],
        );
        let plan = plan_transcode(&f, &caps_h264_1080_sdr());
        match plan {
            TranscodePlan::Transcode { audio, .. } => {
                // 5.1 E-AC-3 → stereo AAC downmix at the higher bitrate.
                assert_eq!(audio, AudioOp::EncodeAac { bitrate_kbps: 256 })
            }
            other => panic!("expected transcode, got {other:?}"),
        }
    }

    #[test]
    fn multichannel_aac_is_downmixed_not_copied() {
        // AAC is an accepted codec, but 5.1 (6ch) must be RE-ENCODED so the args
        // builder downmixes it to stereo. Copying it hands hls.js a multichannel
        // AAC that Chrome/Firefox MSE refuses to append → grey 0:00. Regression
        // for American Dad! S02E03 (10-bit HEVC + EAC3→AAC 5.1). Use mkv (wrong
        // container) so video just remuxes (Copy) and the audio op is isolated.
        let f = file(
            Some("mkv"),
            Some("h264"),
            Some(1080),
            None,
            vec![aac_51(1)],
            vec![],
        );
        let plan = plan_transcode(&f, &caps_h264_1080_sdr());
        match plan {
            TranscodePlan::Transcode { video, audio, .. } => {
                assert_eq!(
                    video,
                    VideoOp::Copy,
                    "container-only mismatch remuxes video"
                );
                assert_eq!(
                    audio,
                    AudioOp::EncodeAac { bitrate_kbps: 256 },
                    "5.1 AAC must re-encode (downmix at 256k), not copy"
                );
            }
            other => panic!("expected transcode, got {other:?}"),
        }
    }

    #[test]
    fn unknown_channel_aac_is_reencoded() {
        // Channel count unknown → re-encode (conservative). A wrongly-copied 5.1
        // track is a silent total failure; a needless stereo re-encode is cheap.
        let f = file(
            Some("mkv"),
            Some("h264"),
            Some(1080),
            None,
            vec![aac_unknown_channels(1)],
            vec![],
        );
        let plan = plan_transcode(&f, &caps_h264_1080_sdr());
        match plan {
            TranscodePlan::Transcode { audio, .. } => {
                // Unknown channel count → conservative downmix path (256k).
                assert_eq!(audio, AudioOp::EncodeAac { bitrate_kbps: 256 });
            }
            other => panic!("expected transcode, got {other:?}"),
        }
    }

    #[test]
    fn multichannel_aac_mp4_still_direct_plays() {
        // Scope boundary: the channel gate is a TRANSCODE-path concern only.
        // Direct-play serves the original file to the native <video> element,
        // which decodes 5.1 fine — so an h264 + AAC 5.1 + mp4 file (everything
        // else accepted) still direct-plays. decide() does not gate on channels.
        let f = file(
            Some("mp4"),
            Some("h264"),
            Some(1080),
            None,
            vec![aac_51(1)],
            vec![],
        );
        let plan = plan_transcode(&f, &caps_h264_1080_sdr());
        assert!(
            plan.is_direct_play(),
            "5.1 AAC mp4 must still direct-play: {plan:?}"
        );
    }

    #[test]
    fn text_subtitle_not_inline_extracted_on_live_stream() {
        // Inline WebVTT extraction is disabled: under -re it delays the first
        // video segment ~9s (grey 0:00) AND was orphaned (no master playlist),
        // so a text sub yields SubtitleOp::None. The video op is still driven by
        // the codec mismatch (hevc). Subs will return via a sidecar (see
        // plan_subtitle TODO). Regression for American Dad! S01E07.
        let f = file(
            Some("mp4"),
            Some("hevc"),
            Some(1080),
            None,
            vec![aac(1)],
            vec![sub(2, "ass", false)],
        );
        let plan = plan_transcode(&f, &caps_h264_1080_sdr());
        match plan {
            TranscodePlan::Transcode {
                video, subtitle, ..
            } => {
                assert_eq!(
                    subtitle,
                    SubtitleOp::None,
                    "text sub must not inline-extract"
                );
                assert_eq!(
                    video,
                    VideoOp::EncodeH264 {
                        scale_to_height: None,
                        tone_map: false,
                        burn_subtitle_index: None,
                        source_height: Some(1080),
                    }
                );
            }
            other => panic!("expected transcode, got {other:?}"),
        }
    }

    #[test]
    fn pgs_subtitle_is_dropped_not_burned() {
        // PGS is image-based. The libass `subtitles` filter cannot render bitmap
        // subs (it crashes the ffmpeg session), so the planner DROPS them rather
        // than emitting a burn-in. Because the burn no longer forces a re-encode,
        // an otherwise-copyable h264 stream now just remuxes (video Copy) — the
        // container change to HLS is what the transcode is for.
        let f = file(
            Some("mp4"),
            Some("h264"),
            Some(1080),
            None,
            vec![aac(1)],
            vec![sub(3, "hdmv_pgs_subtitle", false)],
        );
        // Force the transcode gate via an unsupported container so decide()
        // denies; otherwise an all-accepted file direct-plays and the subtitle
        // disposition is moot. Use mkv the client doesn't list.
        let mut f = f;
        f.container = Some("mkv".into());
        let plan = plan_transcode(&f, &caps_h264_1080_sdr());
        match plan {
            TranscodePlan::Transcode {
                video, subtitle, ..
            } => {
                assert_eq!(subtitle, SubtitleOp::None);
                assert_eq!(video, VideoOp::Copy);
            }
            other => panic!("expected transcode, got {other:?}"),
        }
    }

    #[test]
    fn text_subtitles_yield_none_regardless_of_forced_flag() {
        // With inline extraction disabled, neither a forced nor a plain text
        // track is selected onto the live stream — both yield None (sidecar TODO).
        let f = file(
            Some("mkv"),
            Some("h264"),
            Some(1080),
            None,
            vec![aac(1)],
            vec![sub(2, "subrip", false), sub(3, "subrip", true)],
        );
        let plan = plan_transcode(&f, &caps_h264_1080_sdr());
        match plan {
            TranscodePlan::Transcode { subtitle, .. } => {
                assert_eq!(subtitle, SubtitleOp::None);
            }
            other => panic!("expected transcode, got {other:?}"),
        }
    }

    #[test]
    fn sidecar_subtitle_prefers_forced_text_track() {
        // A forced text track wins over an earlier non-forced one — it carries
        // the foreign-dialogue lines the viewer almost always wants shown.
        let f = file(
            Some("mkv"),
            Some("h264"),
            Some(1080),
            None,
            vec![aac(1)],
            vec![sub(2, "subrip", false), sub(3, "ass", true)],
        );
        let pick = plan_sidecar_subtitle(&f).expect("a text track must be chosen");
        assert_eq!(pick.source_index, 3, "forced track wins");
        assert!(pick.forced);
        assert_eq!(pick.language.as_deref(), Some("eng"));
    }

    #[test]
    fn sidecar_subtitle_falls_back_to_first_text_track() {
        // No forced track → the first text track in probe order is extracted.
        let f = file(
            Some("mkv"),
            Some("h264"),
            Some(1080),
            None,
            vec![aac(1)],
            vec![sub(4, "mov_text", false), sub(5, "subrip", false)],
        );
        let pick = plan_sidecar_subtitle(&f).expect("a text track must be chosen");
        assert_eq!(
            pick.source_index, 4,
            "first text track wins absent a forced one"
        );
        assert!(!pick.forced);
    }

    #[test]
    fn sidecar_subtitle_skips_image_only_tracks() {
        // WebVTT is text-only: a file whose ONLY subtitle is bitmap (PGS) has no
        // sidecar candidate (it would need burn-in, which is dropped).
        let f = file(
            Some("mkv"),
            Some("h264"),
            Some(1080),
            None,
            vec![aac(1)],
            vec![sub(2, "hdmv_pgs_subtitle", false)],
        );
        assert_eq!(plan_sidecar_subtitle(&f), None);
    }

    #[test]
    fn sidecar_subtitle_none_when_no_subtitles() {
        let f = file(
            Some("mkv"),
            Some("h264"),
            Some(1080),
            None,
            vec![aac(1)],
            vec![],
        );
        assert_eq!(plan_sidecar_subtitle(&f), None);
    }

    #[test]
    fn sidecar_subtitle_picks_text_over_image_when_both_present() {
        // A bitmap track present alongside a text track must not shadow it: the
        // text track is the sidecar candidate, image tracks are simply ignored.
        let f = file(
            Some("mkv"),
            Some("h264"),
            Some(1080),
            None,
            vec![aac(1)],
            vec![sub(2, "hdmv_pgs_subtitle", false), sub(3, "subrip", false)],
        );
        let pick = plan_sidecar_subtitle(&f).expect("the text track must be chosen");
        assert_eq!(pick.source_index, 3);
    }

    #[test]
    fn hi10p_h264_is_reencoded_not_copied() {
        // Failure class: 10-bit H.264 ("High 10" / Hi10P) is still codec
        // string "h264", so a codec-only copy gate video-copied it to browsers
        // that can only decode 8-bit profiles → grey box with a "healthy"
        // session. The profile gate must force a re-encode. (mkv container so
        // decide() denies and the planner — not direct-play — is exercised.)
        let mut f = file(
            Some("mkv"),
            Some("h264"),
            Some(1080),
            None,
            vec![aac(1)],
            vec![],
        );
        f.video_profile = Some("High 10".into());
        let plan = plan_transcode(&f, &caps_h264_1080_sdr());
        match plan {
            TranscodePlan::Transcode { video, .. } => assert_eq!(
                video,
                VideoOp::EncodeH264 {
                    scale_to_height: None,
                    tone_map: false,
                    burn_subtitle_index: None,
                    source_height: Some(1080),
                },
                "Hi10P must re-encode, never copy"
            ),
            other => panic!("expected transcode, got {other:?}"),
        }
    }

    #[test]
    fn non_browser_h264_profiles_all_reencode() {
        // Every non-8-bit-4:2:0 h264 profile ffprobe can report must fall to
        // the re-encode branch — the allowlist, not a '10'-substring check, is
        // the gate (High 4:2:2 / High 4:4:4 contain no "10" but are equally
        // undecodable in browsers).
        for profile in [
            "High 10",
            "High 10 Intra",
            "High 4:2:2",
            "High 4:4:4 Predictive",
        ] {
            let mut f = file(
                Some("mkv"),
                Some("h264"),
                Some(1080),
                None,
                vec![aac(1)],
                vec![],
            );
            f.video_profile = Some(profile.into());
            let plan = plan_transcode(&f, &caps_h264_1080_sdr());
            match plan {
                TranscodePlan::Transcode { video, .. } => assert!(
                    matches!(video, VideoOp::EncodeH264 { .. }),
                    "profile {profile:?} must re-encode, got {video:?}"
                ),
                other => panic!("expected transcode, got {other:?}"),
            }
        }
    }

    #[test]
    fn browser_safe_h264_profiles_still_copy() {
        // The conservative gate must NOT regress the common case: the 8-bit
        // 4:2:0 profiles keep the copy-remux fast path.
        for profile in ["Baseline", "Constrained Baseline", "Main", "High"] {
            let mut f = file(
                Some("mkv"),
                Some("h264"),
                Some(1080),
                None,
                vec![aac(1)],
                vec![],
            );
            f.video_profile = Some(profile.into());
            let plan = plan_transcode(&f, &caps_h264_1080_sdr());
            match plan {
                TranscodePlan::Transcode { video, .. } => assert_eq!(
                    video,
                    VideoOp::Copy,
                    "browser-safe profile {profile:?} must copy"
                ),
                other => panic!("expected transcode, got {other:?}"),
            }
        }
    }

    #[test]
    fn hevc_never_copies_without_fmp4_capability() {
        // THE latent grey-box bug: an hevc-advertising client without the
        // `hls_fmp4_hevc` bit must get a RE-ENCODE, never a copy — hls.js's
        // TS transmuxer demuxes only H.264, so an HEVC elementary stream in
        // .ts segments is rejected at the MSE append (grey 0:00 with a
        // "healthy" session). Both Main and Main 10 must re-encode.
        for profile in ["Main", "Main 10"] {
            let mut f = file(
                Some("mkv"),
                Some("hevc"),
                Some(1080),
                None,
                vec![aac(1)],
                vec![],
            );
            f.video_profile = Some(profile.into());
            let caps = ClientCaps {
                video_codecs: vec!["h264".into(), "hevc".into()],
                hls_fmp4_hevc: false,
                ..caps_h264_1080_sdr()
            };
            let plan = plan_transcode(&f, &caps);
            match plan {
                TranscodePlan::Transcode {
                    video,
                    segment_format,
                    ..
                } => {
                    assert!(
                        matches!(video, VideoOp::EncodeH264 { .. }),
                        "hevc {profile} without fmp4 caps must re-encode, got {video:?}"
                    );
                    assert_eq!(segment_format, SegmentFormat::MpegTs);
                }
                other => panic!("expected transcode, got {other:?}"),
            }
        }
    }

    #[test]
    fn hevc_copies_into_fmp4_for_fmp4_capable_client() {
        // The zero-loss path this work exists for: MKV + HEVC (Main or
        // Main 10) to a client that probed HEVC hardware decode and an
        // fMP4-capable player → video COPY, fMP4 segments.
        for profile in ["Main", "Main 10"] {
            let mut f = file(
                Some("mkv"),
                Some("hevc"),
                Some(1080),
                None,
                vec![aac(1)],
                vec![],
            );
            f.video_profile = Some(profile.into());
            let caps = ClientCaps {
                video_codecs: vec!["h264".into(), "hevc".into()],
                hls_fmp4_hevc: true,
                ..caps_h264_1080_sdr()
            };
            let plan = plan_transcode(&f, &caps);
            match plan {
                TranscodePlan::Transcode {
                    video,
                    segment_format,
                    ..
                } => {
                    assert_eq!(video, VideoOp::Copy, "hevc {profile} must copy");
                    assert_eq!(
                        segment_format,
                        SegmentFormat::Fmp4,
                        "hevc copy must ride fMP4 segments"
                    );
                }
                other => panic!("expected transcode, got {other:?}"),
            }
        }
    }

    #[test]
    fn hevc_reencode_keeps_mpegts_even_with_fmp4_caps() {
        // fMP4 is selected by the COPY, not by the caps bit alone: an HEVC
        // source that still needs a re-encode (tone-map for an SDR client)
        // outputs H.264 and stays on the proven MPEG-TS path.
        let mut f = file(
            Some("mkv"),
            Some("hevc"),
            Some(1080),
            Some("HDR10"),
            vec![aac(1)],
            vec![],
        );
        f.video_profile = Some("Main 10".into());
        let caps = ClientCaps {
            video_codecs: vec!["h264".into(), "hevc".into()],
            hls_fmp4_hevc: true,
            hdr: false,
            ..caps_h264_1080_sdr()
        };
        match plan_transcode(&f, &caps) {
            TranscodePlan::Transcode {
                video,
                segment_format,
                ..
            } => {
                assert!(matches!(video, VideoOp::EncodeH264 { tone_map: true, .. }));
                assert_eq!(segment_format, SegmentFormat::MpegTs);
            }
            other => panic!("expected transcode, got {other:?}"),
        }
    }

    #[test]
    fn vp9_never_copies_even_when_advertised() {
        // No HLS segment container in the shipped player stack demuxes VP9;
        // an advertised vp9 cap affects direct-play only — the transcode
        // path must re-encode.
        let f = file(
            Some("mkv"),
            Some("vp9"),
            Some(1080),
            None,
            vec![aac(1)],
            vec![],
        );
        let caps = ClientCaps {
            video_codecs: vec!["h264".into(), "vp9".into()],
            hls_fmp4_hevc: true,
            ..caps_h264_1080_sdr()
        };
        match plan_transcode(&f, &caps) {
            TranscodePlan::Transcode { video, .. } => assert!(
                matches!(video, VideoOp::EncodeH264 { .. }),
                "vp9 must re-encode on the HLS path, got {video:?}"
            ),
            other => panic!("expected transcode, got {other:?}"),
        }
    }

    #[test]
    fn aac_51_copies_when_client_raised_channel_cap() {
        // A client whose decodingInfo probe proved a 6-channel AAC append
        // (Safari/Edge/Firefox) advertises aac_max_channels: 6 and keeps the
        // surround track via copy instead of a stereo downmix.
        let f = file(
            Some("mkv"),
            Some("h264"),
            Some(1080),
            None,
            vec![aac_51(1)],
            vec![],
        );
        let caps = ClientCaps {
            aac_max_channels: 6,
            ..caps_h264_1080_sdr()
        };
        match plan_transcode(&f, &caps) {
            TranscodePlan::Transcode { audio, .. } => {
                assert_eq!(audio, AudioOp::Copy, "5.1 AAC must copy at cap 6");
            }
            other => panic!("expected transcode, got {other:?}"),
        }
    }

    #[test]
    fn advertised_eac3_copies_instead_of_reencoding() {
        // Safari/Edge probe real system E-AC-3 decode and advertise it; the
        // track passes through untouched instead of a lossy AAC re-encode.
        let f = file(
            Some("mkv"),
            Some("h264"),
            Some(1080),
            None,
            vec![eac3(1)],
            vec![],
        );
        let caps = ClientCaps {
            audio_codecs: vec!["aac".into(), "eac3".into()],
            ..caps_h264_1080_sdr()
        };
        match plan_transcode(&f, &caps) {
            TranscodePlan::Transcode { audio, .. } => {
                assert_eq!(audio, AudioOp::Copy, "advertised eac3 must copy");
            }
            other => panic!("expected transcode, got {other:?}"),
        }
    }

    #[test]
    fn unknown_h264_profile_reencodes_conservatively() {
        // Unknown profile → we cannot prove the copy is browser-safe, so
        // re-encode (mirrors the unknown-channel-count audio rule).
        for profile in [None, Some("")] {
            let mut f = file(
                Some("mkv"),
                Some("h264"),
                Some(1080),
                None,
                vec![aac(1)],
                vec![],
            );
            f.video_profile = profile.map(str::to_string);
            let plan = plan_transcode(&f, &caps_h264_1080_sdr());
            match plan {
                TranscodePlan::Transcode { video, .. } => assert!(
                    matches!(video, VideoOp::EncodeH264 { .. }),
                    "unknown profile must re-encode, got {video:?}"
                ),
                other => panic!("expected transcode, got {other:?}"),
            }
        }
    }

    #[test]
    fn container_only_mismatch_copies_both_streams() {
        // mkv h264/aac to an mp4-only client: only the container is wrong, so
        // remux (copy video + copy audio) is the smallest fix.
        let f = file(
            Some("mkv"),
            Some("h264"),
            Some(1080),
            None,
            vec![aac(1)],
            vec![],
        );
        let plan = plan_transcode(&f, &caps_h264_1080_sdr());
        match plan {
            TranscodePlan::Transcode { video, audio, .. } => {
                assert_eq!(video, VideoOp::Copy);
                assert_eq!(audio, AudioOp::Copy);
            }
            other => panic!("expected transcode, got {other:?}"),
        }
    }

    #[test]
    fn forced_direct_play_eligible_resolves_to_lossless_copy_remux() {
        // The stall-escalation contract: a file decide() would direct-play
        // must, under force_transcode, become a pure container change —
        // copy/copy into MPEG-TS — never a re-encode and never DirectPlay.
        let f = file(
            Some("mp4"),
            Some("h264"),
            Some(1080),
            None,
            vec![aac(1)],
            vec![],
        );
        let caps = caps_h264_1080_sdr();
        assert!(plan_transcode(&f, &caps).is_direct_play(), "precondition");
        match plan_transcode_forced(&f, &caps) {
            TranscodePlan::Transcode {
                video,
                audio,
                segment_format,
                reason,
                ..
            } => {
                assert_eq!(video, VideoOp::Copy);
                assert_eq!(audio, AudioOp::Copy);
                assert_eq!(segment_format, SegmentFormat::MpegTs);
                assert_eq!(reason, "forced buffered delivery");
            }
            other => panic!("expected forced copy-remux, got {other:?}"),
        }
    }

    #[test]
    fn forced_hevc_with_fmp4_caps_copies_into_fmp4() {
        let f = file(
            Some("mp4"),
            Some("hevc"),
            Some(1080),
            None,
            vec![aac(1)],
            vec![],
        );
        let caps = ClientCaps {
            video_codecs: vec!["h264".into(), "hevc".into()],
            hls_fmp4_hevc: true,
            ..caps_h264_1080_sdr()
        };
        match plan_transcode_forced(&f, &caps) {
            TranscodePlan::Transcode {
                video,
                audio,
                segment_format,
                ..
            } => {
                assert_eq!(video, VideoOp::Copy);
                assert_eq!(audio, AudioOp::Copy);
                assert_eq!(segment_format, SegmentFormat::Fmp4);
            }
            other => panic!("expected forced hevc fmp4 copy, got {other:?}"),
        }
    }

    /// The caps the Apple apps send: mp4, h264+hevc, native HLS, fMP4-HEVC.
    fn caps_apple_native() -> ClientCaps {
        ClientCaps {
            video_codecs: vec!["h264".into(), "hevc".into()],
            max_height: Some(2160),
            hls_fmp4_hevc: true,
            native_hls: true,
            ..caps_h264_1080_sdr()
        }
    }

    /// The Intern (2015): x265 Main 10 SDR mp4 (stored "mov"), AAC, tagged `tag`.
    fn hevc_mp4_tagged(tag: Option<&str>) -> MediaFileRow {
        let mut f = file(
            Some("mov"),
            Some("hevc"),
            Some(800),
            None,
            vec![aac(1)],
            vec![],
        );
        f.video_profile = Some("Main 10".into());
        f.video_codec_tag = tag.map(str::to_string);
        f
    }

    #[test]
    fn hev1_hevc_to_apple_native_is_fmp4_hvc1_copy_remux_not_direct_play() {
        // REGRESSION: an hev1 mp4 direct-played to the Apple TV with no
        // picture. It must become the lossless HEVC fMP4 copy-remux, whose
        // ffmpeg args re-tag the sample entry hvc1.
        let f = hevc_mp4_tagged(Some("hev1"));
        let caps = caps_apple_native();
        for plan in [plan_transcode(&f, &caps), plan_transcode_forced(&f, &caps)] {
            match &plan {
                TranscodePlan::Transcode {
                    video,
                    audio,
                    segment_format,
                    ..
                } => {
                    assert_eq!(*video, VideoOp::Copy);
                    assert_eq!(*audio, AudioOp::Copy);
                    assert_eq!(*segment_format, SegmentFormat::Fmp4);
                }
                other => panic!("expected hevc fmp4 copy-remux, got {other:?}"),
            }
            let args = crate::args::ffmpeg_args(
                &plan,
                "/in.mp4",
                "/tmp/s",
                0,
                crate::args::HwEncoder::Vaapi,
            )
            .join(" ");
            assert!(args.contains("-c:v copy"), "{args}");
            assert!(args.contains("-tag:v hvc1"), "{args}");
            assert!(args.contains("-hls_segment_type fmp4"), "{args}");
        }
        if let TranscodePlan::Transcode { reason, .. } = plan_transcode(&f, &caps) {
            assert!(reason.contains("hev1"), "reason: {reason}");
        }
    }

    #[test]
    fn hvc1_and_untagged_hevc_still_direct_play_to_apple_native() {
        for tag in [Some("hvc1"), None] {
            let f = hevc_mp4_tagged(tag);
            assert!(
                plan_transcode(&f, &caps_apple_native()).is_direct_play(),
                "{tag:?} must direct-play"
            );
        }
    }

    #[test]
    fn hev1_hevc_to_client_without_fmp4_hevc_reencodes_never_raw() {
        // hls.js on a browser that can't take fMP4 HEVC: no deliverable copy,
        // so the planner's usual H.264 re-encode; never DirectPlay.
        let f = hevc_mp4_tagged(Some("hev1"));
        let caps = ClientCaps {
            video_codecs: vec!["h264".into(), "hevc".into()],
            ..caps_h264_1080_sdr()
        };
        match plan_transcode(&f, &caps) {
            TranscodePlan::Transcode { video, .. } => {
                assert!(matches!(video, VideoOp::EncodeH264 { .. }), "{video:?}");
            }
            other => panic!("expected re-encode, got {other:?}"),
        }
    }

    #[test]
    fn forced_still_reencodes_when_copy_is_unsafe() {
        // Forcing buffered delivery must NOT bypass per-stream safety gates:
        // Hi10P (undecodable profile) still re-encodes video, and 5.1 AAC on
        // a 2ch client still downmixes.
        let mut f = file(
            Some("mp4"),
            Some("h264"),
            Some(1080),
            None,
            vec![aac_51(1)],
            vec![],
        );
        f.video_profile = Some("high 10".into());
        match plan_transcode_forced(&f, &caps_h264_1080_sdr()) {
            TranscodePlan::Transcode { video, audio, .. } => {
                assert!(
                    matches!(video, VideoOp::EncodeH264 { .. }),
                    "Hi10P must re-encode even when forced, got {video:?}"
                );
                assert!(
                    matches!(audio, AudioOp::EncodeAac { .. }),
                    "5.1 AAC on a 2ch client must re-encode even when forced, got {audio:?}"
                );
            }
            other => panic!("expected transcode, got {other:?}"),
        }
    }

    /// A ~10 Mbps direct-play-eligible h264/AAC mp4 (9 GB over 2 h).
    fn ten_mbps_h264() -> MediaFileRow {
        let mut f = file(
            Some("mp4"),
            Some("h264"),
            Some(1080),
            None,
            vec![aac(1)],
            vec![],
        );
        f.size_bytes = 9_000_000_000;
        f
    }

    #[test]
    fn no_bitrate_cap_keeps_direct_play_and_copy() {
        // Flag absent = old behaviour: no cap advertised, the plan is exactly
        // what it was before the cap existed.
        let f = ten_mbps_h264();
        let caps = caps_h264_1080_sdr();
        assert!(plan_transcode(&f, &caps).is_direct_play());
        match plan_transcode_forced(&f, &caps) {
            TranscodePlan::Transcode { video, .. } => assert_eq!(video, VideoOp::Copy),
            other => panic!("expected copy-remux, got {other:?}"),
        }
    }

    #[test]
    fn bitrate_cap_below_the_source_forces_a_reencode() {
        // A copy would ship the source's 10 Mbps past a 4 Mbps Quality pick,
        // whether media-core handed it off as over-cap or as forced HLS.
        let f = ten_mbps_h264();
        let caps = ClientCaps {
            max_bitrate: Some(4_000_000),
            ..caps_h264_1080_sdr()
        };
        for plan in [plan_transcode(&f, &caps), plan_transcode_forced(&f, &caps)] {
            match plan {
                TranscodePlan::Transcode {
                    video,
                    audio,
                    segment_format,
                    ..
                } => {
                    assert!(matches!(video, VideoOp::EncodeH264 { .. }), "{video:?}");
                    assert_eq!(audio, AudioOp::Copy, "the cap only touches video");
                    assert_eq!(segment_format, SegmentFormat::MpegTs);
                }
                other => panic!("expected a re-encode, got {other:?}"),
            }
        }
    }

    #[test]
    fn bitrate_cap_above_the_source_changes_nothing() {
        let f = ten_mbps_h264();
        let caps = ClientCaps {
            max_bitrate: Some(20_000_000),
            ..caps_h264_1080_sdr()
        };
        assert!(plan_transcode(&f, &caps).is_direct_play());
        match plan_transcode_forced(&f, &caps) {
            TranscodePlan::Transcode { video, .. } => assert_eq!(video, VideoOp::Copy),
            other => panic!("expected copy-remux, got {other:?}"),
        }
    }

    fn playable(layout: Layout, m: &FilterMatrix) -> Arc<PlayableRoom> {
        let matrix = RoomMatrix::new(layout, m).unwrap();
        Arc::new(PlayableRoom::new(matrix, FirGain::new(1.0).unwrap()))
    }

    fn room(layout: Layout) -> Arc<PlayableRoom> {
        let m = FilterMatrix::identity(layout.channels(), 8);
        playable(layout, &m)
    }

    fn surround_film() -> MediaFileRow {
        let track = |index, codec: &str, channels, language: &str| AudioTrack {
            index,
            codec: Some(codec.into()),
            channels,
            language: Some(language.into()),
            title: None,
        };
        file(
            Some("mp4"),
            Some("h264"),
            Some(1080),
            None,
            vec![
                track(1, "ac3", Some(6), "ita"),
                track(2, "aac", Some(2), "eng"),
                track(3, "aac", None, "fra"),
            ],
            Vec::new(),
        )
    }

    fn ops(plan: &TranscodePlan) -> Vec<(usize, Option<i64>)> {
        let TranscodePlan::Transcode {
            audio,
            audio_index,
            extra_audio,
            alt_audio,
            ..
        } = plan
        else {
            panic!("direct play");
        };
        std::iter::once((*audio_index, audio))
            .chain(extra_audio.iter().chain(alt_audio).map(|(i, op)| (*i, op)))
            .map(|(i, op)| match op {
                AudioOp::RoomCorrected {
                    source_channels, ..
                } => (i, Some(*source_channels)),
                _ => (i, None),
            })
            .collect()
    }

    #[test]
    fn a_room_profile_corrects_every_language_and_copies_the_video() {
        let film = surround_film();
        let native = ClientCaps {
            native_hls: true,
            ..caps_h264_1080_sdr()
        };
        let web = ClientCaps {
            alt_audio: true,
            ..caps_h264_1080_sdr()
        };
        for (caps, layout) in [
            (&native, Layout::Surround51),
            (&native, Layout::Stereo),
            (&web, Layout::Stereo),
        ] {
            let mut plan = plan_transcode_forced(&film, caps);
            apply_room(&mut plan, &film, caps, &room(layout));
            // English first; the track of unknown shape keeps the original sound.
            assert_eq!(ops(&plan), [(1, Some(2)), (0, Some(6)), (2, None)]);
            assert!(matches!(
                plan,
                TranscodePlan::Transcode {
                    video: VideoOp::Copy,
                    ..
                }
            ));
            assert!(plan.room().is_some());
        }
    }

    /// A film that freezes where its sound ends is worse than an uncorrected one.
    #[test]
    fn a_corrected_track_that_ends_early_is_padded_and_reported_as_uncorrected() {
        let film = surround_film();
        let caps = caps_h264_1080_sdr();
        let mut plan = plan_transcode_forced(&film, &caps);
        apply_room(&mut plan, &film, &caps, &room(Layout::Stereo));
        assert!(plan.plays_corrected());
        let short = ShortAudio {
            stream_index: 2,
            audio_end: 10.0,
            video_end: 60.0,
        };
        assert!(pad_short_audio(&mut plan, &film, &caps, &short));
        assert!(!plan.plays_corrected());
        assert!(matches!(
            plan,
            TranscodePlan::Transcode {
                audio: AudioOp::EncodeAacPadded {
                    channels: 2,
                    pad_to_secs: 60,
                    ..
                },
                ..
            }
        ));
    }

    #[test]
    fn a_surround_profile_leaves_a_stereo_only_client_the_original() {
        let film = surround_film();
        let caps = caps_h264_1080_sdr();
        let before = plan_transcode_forced(&film, &caps);
        let mut plan = before.clone();
        apply_room(&mut plan, &film, &caps, &room(Layout::Surround51));
        assert_eq!(plan, before);
    }

    #[test]
    fn plans_differ_by_filters_and_never_print_them() {
        let film = surround_film();
        let caps = caps_h264_1080_sdr();
        let original = plan_transcode_forced(&film, &caps);
        let with = |room: &Arc<PlayableRoom>| {
            let mut plan = original.clone();
            apply_room(&mut plan, &film, &caps, room);
            plan
        };
        let mut other = FilterMatrix::identity(2, 8);
        other.data[0] = 0.5;
        let other = playable(Layout::Stereo, &other);
        let one = with(&room(Layout::Stereo));
        assert_eq!(one, with(&room(Layout::Stereo)), "same filters coalesce");
        assert_ne!(one, with(&other));
        assert_ne!(one, original);
        let json = serde_json::to_string(&one).unwrap();
        assert!(json.len() < 1000, "{json}");
    }
}

/// The opt-in HEVC/AV1 re-encode matrix (`ReencodePolicy`): flag off is
/// today's plan exactly; flag on × client capability × probe result.
#[cfg(test)]
mod reencode_codec_tests {
    use super::*;

    fn track(index: i64, codec: &str, channels: i64) -> AudioTrack {
        AudioTrack {
            index,
            codec: Some(codec.into()),
            channels: Some(channels),
            language: Some("eng".into()),
            title: None,
        }
    }

    fn file(codec: &str, height: i64, hdr: Option<&str>, audio: Vec<AudioTrack>) -> MediaFileRow {
        MediaFileRow {
            id: 1,
            path: "/library/movie.mkv".into(),
            size_bytes: 1_000_000,
            mtime: "0".into(),
            container: Some("mkv".into()),
            duration_secs: Some(7200),
            video_codec: Some(codec.into()),
            video_height: Some(height),
            video_profile: Some("main".into()),
            video_codec_tag: None,
            hdr_format: hdr.map(str::to_string),
            audio_tracks_json: serde_json::to_string(&audio).unwrap(),
            subtitle_tracks_json: "[]".into(),
            scanned_at: "0".into(),
        }
    }

    /// A web client: mp4/h264 direct play, 1080p SDR, plus whichever fMP4
    /// decode bits the test turns on.
    fn caps(fmp4_hevc: bool, fmp4_av1: bool) -> ClientCaps {
        ClientCaps {
            containers: vec!["mp4".into()],
            video_codecs: if fmp4_hevc {
                vec!["h264".into(), "hevc".into()]
            } else {
                vec!["h264".into()]
            },
            max_height: Some(1080),
            hls_fmp4_hevc: fmp4_hevc,
            hls_fmp4_av1: fmp4_av1,
            ..ClientCaps::default()
        }
    }

    fn policy(codecs: &[VideoCodec]) -> ReencodePolicy {
        ReencodePolicy {
            codecs: codecs.to_vec(),
        }
    }

    /// A source every client here must have RE-ENCODED: 4K H.264 over the
    /// 1080p `max_height`.
    fn four_k_h264() -> MediaFileRow {
        file("h264", 2160, None, vec![track(1, "aac", 2)])
    }

    fn video_and_format(plan: &TranscodePlan) -> (VideoOp, SegmentFormat) {
        match plan {
            TranscodePlan::Transcode {
                video,
                segment_format,
                ..
            } => (video.clone(), *segment_format),
            other => panic!("expected a transcode, got {other:?}"),
        }
    }

    fn encode(codec: VideoCodec) -> VideoOp {
        VideoOp::Encode {
            codec,
            scale_to_height: Some(1080),
            tone_map: false,
            burn_subtitle_index: None,
            source_height: Some(2160),
        }
    }

    const H264_4K_TO_1080: VideoOp = VideoOp::EncodeH264 {
        scale_to_height: Some(1080),
        tone_map: false,
        burn_subtitle_index: None,
        source_height: Some(2160),
    };

    #[test]
    fn requested_codecs_parse_in_preference_order() {
        use VideoCodec::*;
        let p = ReencodePolicy::parse_requested;
        assert_eq!(p(""), vec![]);
        assert_eq!(p("h264"), vec![]);
        assert_eq!(p("hevc"), vec![Hevc]);
        assert_eq!(p("h264,hevc"), vec![Hevc]);
        assert_eq!(p("hevc,av1"), vec![Hevc, Av1]);
        // Order is the operator's preference; spelling and case are lenient.
        assert_eq!(p(" AV1 , H265 "), vec![Av1, Hevc]);
        // Duplicates collapse, unknown tokens are dropped.
        assert_eq!(p("hevc,hevc,vp9,,av1"), vec![Hevc, Av1]);
        assert_eq!(p("on"), vec![], "a truthy value is not a codec list");
    }

    #[test]
    fn resolve_keeps_only_probed_codecs_in_requested_order() {
        use VideoCodec::*;
        let r = |req: &[VideoCodec], ok: &[VideoCodec]| {
            ReencodePolicy::resolve(req, |c| ok.contains(&c)).codecs
        };
        assert_eq!(r(&[], &[Hevc, Av1]), vec![], "flag off: probe is moot");
        assert_eq!(r(&[Hevc], &[Hevc]), vec![Hevc]);
        assert_eq!(r(&[Hevc], &[]), vec![], "probe failed: H.264 only");
        // The deployed NAS shape: hevc_vaapi works, av1_vaapi does not.
        assert_eq!(r(&[Hevc, Av1], &[Hevc]), vec![Hevc]);
        assert_eq!(r(&[Av1, Hevc], &[Hevc, Av1]), vec![Av1, Hevc]);
        // H.264 is never a policy entry, even if a caller passes it.
        assert_eq!(r(&[H264, Hevc], &[H264, Hevc]), vec![Hevc]);
    }

    #[test]
    fn flag_off_is_todays_plan_for_every_client() {
        // The default policy must reproduce plan_transcode exactly, including
        // for a client that advertises BOTH fMP4 decode bits.
        let sources = [
            four_k_h264(),
            file("hevc", 2160, Some("HDR10"), vec![track(1, "eac3", 6)]),
            file("hevc", 1080, None, vec![track(1, "aac", 2)]),
            file("vp9", 1080, None, vec![track(1, "aac", 2)]),
            file("h264", 1080, None, vec![track(1, "dts", 6)]),
        ];
        for f in &sources {
            for c in [caps(false, false), caps(true, false), caps(true, true)] {
                let off = ReencodePolicy::h264_only();
                assert_eq!(plan_transcode_with(f, &c, &off), plan_transcode(f, &c));
                assert_eq!(
                    plan_transcode_forced_with(f, &c, &off),
                    plan_transcode_forced(f, &c)
                );
                assert_ne!(
                    plan_transcode(f, &c).reencode_codec(),
                    Some(VideoCodec::Hevc)
                );
            }
        }
        let (video, format) = video_and_format(&plan_transcode(&four_k_h264(), &caps(true, true)));
        assert_eq!(video, H264_4K_TO_1080);
        assert_eq!(format, SegmentFormat::MpegTs);
    }

    #[test]
    fn hevc_policy_reencodes_to_hevc_fmp4_for_a_capable_client() {
        let plan = plan_transcode_with(
            &four_k_h264(),
            &caps(true, false),
            &policy(&[VideoCodec::Hevc]),
        );
        let (video, format) = video_and_format(&plan);
        assert_eq!(video, encode(VideoCodec::Hevc));
        assert_eq!(format, SegmentFormat::Fmp4, "HEVC is only legal in fMP4");
        assert!(plan.reencodes_video(), "an HEVC re-encode IS a re-encode");
        assert_eq!(plan.reencode_codec(), Some(VideoCodec::Hevc));
    }

    #[test]
    fn hevc_policy_keeps_h264_for_a_client_without_fmp4_hevc() {
        let plan = plan_transcode_with(
            &four_k_h264(),
            &caps(false, false),
            &policy(&[VideoCodec::Hevc]),
        );
        assert_eq!(
            video_and_format(&plan),
            (H264_4K_TO_1080, SegmentFormat::MpegTs)
        );
        // ...and it is the very plan the flag-off path produces.
        assert_eq!(plan, plan_transcode(&four_k_h264(), &caps(false, false)));
        // Listing "hevc" as a direct-play codec is NOT the fMP4 HLS bit.
        let mut c = caps(false, false);
        c.video_codecs.push("hevc".into());
        let plan = plan_transcode_with(&four_k_h264(), &c, &policy(&[VideoCodec::Hevc]));
        assert_eq!(plan.reencode_codec(), Some(VideoCodec::H264));
    }

    #[test]
    fn preference_order_and_client_bits_pick_the_codec() {
        use VideoCodec::*;
        let f = four_k_h264();
        let pick = |pol: &[VideoCodec], hevc: bool, av1: bool| {
            plan_transcode_with(&f, &caps(hevc, av1), &policy(pol))
                .reencode_codec()
                .unwrap()
        };
        // Default order (hevc,av1): HEVC wins when the client decodes both.
        assert_eq!(pick(&[Hevc, Av1], true, true), Hevc);
        // Operator-reversed order: AV1 wins.
        assert_eq!(pick(&[Av1, Hevc], true, true), Av1);
        // The client decodes only one of them: that one, whatever the order.
        assert_eq!(pick(&[Hevc, Av1], false, true), Av1);
        assert_eq!(pick(&[Av1, Hevc], true, false), Hevc);
        // Probe dropped AV1 (the NAS shape): an AV1-only client gets H.264.
        assert_eq!(pick(&[Hevc], false, true), H264);
        assert_eq!(pick(&[Av1], true, false), H264);
        assert_eq!(pick(&[Hevc, Av1], false, false), H264);
    }

    #[test]
    fn av1_reencode_rides_fmp4() {
        let plan = plan_transcode_with(
            &four_k_h264(),
            &caps(false, true),
            &policy(&[VideoCodec::Av1]),
        );
        assert_eq!(
            video_and_format(&plan),
            (encode(VideoCodec::Av1), SegmentFormat::Fmp4)
        );
    }

    #[test]
    fn a_copyable_stream_is_still_copied_never_reencoded() {
        // The policy only changes the codec of a re-encode that was going to
        // happen anyway; it never turns a copy into an encode.
        let pol = policy(&[VideoCodec::Hevc, VideoCodec::Av1]);
        let hevc = file("hevc", 1080, None, vec![track(1, "aac", 2)]);
        let (video, format) =
            video_and_format(&plan_transcode_with(&hevc, &caps(true, true), &pol));
        assert_eq!(video, VideoOp::Copy);
        assert_eq!(format, SegmentFormat::Fmp4);
        // H.264 in mkv: container-only mismatch, copy into MPEG-TS.
        let h264 = file("h264", 1080, None, vec![track(1, "aac", 2)]);
        let (video, format) =
            video_and_format(&plan_transcode_with(&h264, &caps(true, true), &pol));
        assert_eq!(video, VideoOp::Copy);
        assert_eq!(format, SegmentFormat::MpegTs);
    }

    #[test]
    fn direct_play_is_untouched_by_the_policy() {
        let mut f = file("h264", 1080, None, vec![track(1, "aac", 2)]);
        f.container = Some("mp4".into());
        let plan = plan_transcode_with(&f, &caps(true, true), &policy(&[VideoCodec::Hevc]));
        assert!(plan.is_direct_play());
        assert_eq!(plan.reencode_codec(), None);
    }

    #[test]
    fn tone_map_and_scale_carry_into_the_hevc_op() {
        // 4K HDR10 HEVC to an SDR 1080p client: scale + tone-map, now to HEVC.
        let f = file("hevc", 2160, Some("HDR10"), vec![track(1, "aac", 2)]);
        let plan = plan_transcode_with(&f, &caps(true, false), &policy(&[VideoCodec::Hevc]));
        let (video, format) = video_and_format(&plan);
        assert_eq!(
            video,
            VideoOp::Encode {
                codec: VideoCodec::Hevc,
                scale_to_height: Some(1080),
                tone_map: true,
                burn_subtitle_index: None,
                source_height: Some(2160),
            }
        );
        assert_eq!(format, SegmentFormat::Fmp4);
        // Same shape as the H.264 op it replaces, field for field.
        let h264 = plan_transcode(&f, &caps(true, false));
        let (h264_video, _) = video_and_format(&h264);
        assert_eq!(
            video.reencode().map(|r| (r.scale_to_height, r.tone_map)),
            h264_video
                .reencode()
                .map(|r| (r.scale_to_height, r.tone_map))
        );
    }

    #[test]
    fn an_undeliverable_codec_and_a_bitrate_cap_both_reencode_to_hevc() {
        let pol = policy(&[VideoCodec::Hevc]);
        // VP9 has no HLS copy path: re-encode, unscaled.
        let vp9 = file("vp9", 1080, None, vec![track(1, "aac", 2)]);
        let plan = plan_transcode_with(&vp9, &caps(true, false), &pol);
        assert_eq!(plan.reencode_codec(), Some(VideoCodec::Hevc));
        // Over the client's bitrate cap (the web Quality pick): a copyable
        // HEVC source is re-encoded, and to HEVC rather than H.264.
        let mut hevc = file("hevc", 1080, None, vec![track(1, "aac", 2)]);
        hevc.size_bytes = 9_000_000_000; // 10 Mbps over 7200 s
        let capped = ClientCaps {
            max_bitrate: Some(4_000_000),
            ..caps(true, false)
        };
        for plan in [
            plan_transcode_with(&hevc, &capped, &pol),
            plan_transcode_forced_with(&hevc, &capped, &pol),
        ] {
            let (video, format) = video_and_format(&plan);
            assert!(
                matches!(
                    video,
                    VideoOp::Encode {
                        codec: VideoCodec::Hevc,
                        scale_to_height: None,
                        ..
                    }
                ),
                "{video:?}"
            );
            assert_eq!(format, SegmentFormat::Fmp4);
        }
    }

    #[test]
    fn dolby_vision_stays_on_the_h264_libplacebo_route() {
        let f = file(
            "hevc",
            2160,
            Some("Dolby Vision P5"),
            vec![track(1, "aac", 2)],
        );
        let pol = policy(&[VideoCodec::Hevc, VideoCodec::Av1]);
        let plan = plan_transcode_ops_policy(&f, &caps(true, true), "t".into(), &pol);
        let (video, format) = video_and_format(&plan);
        assert!(
            matches!(video, VideoOp::EncodeDolbyVision { .. }),
            "{video:?}"
        );
        assert_eq!(format, SegmentFormat::MpegTs);
        assert_eq!(plan.reencode_codec(), Some(VideoCodec::H264));
        assert_eq!(
            plan,
            plan_transcode_ops_policy(
                &f,
                &caps(true, true),
                "t".into(),
                &ReencodePolicy::h264_only()
            )
        );
    }

    #[test]
    fn late_ac3_protection_covers_a_reencoded_fmp4_plan() {
        // The fMP4 init-segment hazard is about the CONTAINER, so an HEVC
        // re-encode that copies AC-3 needs the same start-time probe.
        let f = file("h264", 2160, None, vec![track(1, "ac3", 6)]);
        let c = ClientCaps {
            audio_codecs: vec!["aac".into(), "ac3".into()],
            ..caps(true, false)
        };
        let mut plan = plan_transcode_with(&f, &c, &policy(&[VideoCodec::Hevc]));
        assert!(needs_audio_start_probe(&plan, &f));
        let starts = std::collections::HashMap::from([(1i64, 5.4f64)]);
        assert_eq!(
            reencode_late_packet_configured_audio(&mut plan, &f, &starts),
            vec![1]
        );
        // The H.264/MPEG-TS plan for the same file never needed the probe.
        assert!(!needs_audio_start_probe(&plan_transcode(&f, &c), &f));
    }

    #[test]
    fn serialized_h264_plan_is_unchanged_and_hevc_is_additive() {
        let h264 = plan_transcode(&four_k_h264(), &caps(true, false));
        let v = serde_json::to_value(&h264).unwrap();
        assert_eq!(
            v["video"],
            serde_json::json!({ "EncodeH264": {
                "scale_to_height": 1080,
                "tone_map": false,
                "burn_subtitle_index": null,
                "source_height": 2160,
            }})
        );
        assert_eq!(v["segment_format"], "mpeg_ts");
        let hevc = plan_transcode_with(
            &four_k_h264(),
            &caps(true, false),
            &policy(&[VideoCodec::Hevc]),
        );
        let v = serde_json::to_value(&hevc).unwrap();
        assert_eq!(
            v["video"],
            serde_json::json!({ "Encode": {
                "codec": "hevc",
                "scale_to_height": 1080,
                "tone_map": false,
                "burn_subtitle_index": null,
                "source_height": 2160,
            }})
        );
        assert_eq!(v["segment_format"], "fmp4");
    }

    #[test]
    fn reencode_view_covers_both_encode_variants_only() {
        assert_eq!(
            H264_4K_TO_1080.reencode().map(|r| r.codec),
            Some(VideoCodec::H264)
        );
        let r = encode(VideoCodec::Av1).reencode().unwrap();
        assert_eq!(r.codec, VideoCodec::Av1);
        assert_eq!(r.output_height(), Some(1080));
        assert_eq!(VideoOp::Copy.reencode(), None);
        assert_eq!(
            VideoOp::CopyDolbyVision(DoviP8 { level: 6, base: 1 }).reencode(),
            None
        );
        let dv = VideoOp::EncodeDolbyVision {
            scale_to_height: None,
            source_height: Some(1080),
        };
        assert_eq!(dv.reencode(), None);
    }
}
