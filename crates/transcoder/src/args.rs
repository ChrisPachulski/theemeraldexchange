//! ffmpeg argument assembly (§4.2 HLS invocation, §4.4 encoder selection).
//!
//! Pure string assembly from a [`TranscodePlan`] → a `Vec<String>` ready for
//! `tokio::process::Command::args`. The HLS muxer is configured per media kind:
//!
//! * LIVE (iptv/channel) — paced to wall-clock with `-re` and a bounded sliding
//!   window (`-hls_list_size 8 -hls_flags delete_segments+append_list+omit_endlist`),
//!   mirroring `iptvRemux.ts`. Only the live edge is ever on disk.
//! * VOD (movies/episodes, the default) — transcoded full-speed and retained
//!   WHOLE (`-hls_list_size 0 -hls_flags append_list -hls_playlist_type event`,
//!   no `-re`, no delete). The EVENT playlist grows as the encoder races ahead,
//!   so the player buffers deep and seeks to any produced position; a clean EOF
//!   appends `EXT-X-ENDLIST` for full seek-to-end. Requires durable scratch
//!   sized for a whole title (see docker-compose.yml), not a RAM tmpfs.
//!
//! Snapshot-tested per plan and per kind.

use crate::plan::{
    AudioOp, DOWNMIX_AAC_BITRATE_KBPS, Reencode, SegmentFormat, SubtitleOp, TranscodePlan,
    VideoCodec, VideoOp,
};
use media_core::launch::file_arg;

/// Hardware encoder family, selected from `TRANSCODER_HW_ENCODER`, with
/// `TRANSCODER_FORCE_CPU=1` pinning `Cpu` regardless of that value (§4.4).
/// `Cpu` is the always-available libx264 fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HwEncoder {
    VideoToolbox,
    Nvenc,
    Vaapi,
    Qsv,
    Cpu,
}

impl HwEncoder {
    /// Parse the `TRANSCODER_HW_ENCODER` value; unknown / empty → `Cpu`.
    pub fn parse(s: &str) -> HwEncoder {
        match s.trim().to_ascii_lowercase().as_str() {
            "videotoolbox" | "vt" => HwEncoder::VideoToolbox,
            "nvenc" => HwEncoder::Nvenc,
            "vaapi" => HwEncoder::Vaapi,
            "qsv" => HwEncoder::Qsv,
            _ => HwEncoder::Cpu,
        }
    }

    /// True when `TRANSCODER_FORCE_CPU` is set to a truthy value (`1`, `true`,
    /// `yes`, `on`, case-insensitive). Unset / empty / `0` / `false` / `no` /
    /// `off` are all NOT forced. This is the operator escape hatch from §4.4:
    /// pin the service to libx264 regardless of `TRANSCODER_HW_ENCODER` (e.g.
    /// to sidestep a flaky GPU driver without changing the encoder family).
    fn force_cpu_from_env() -> bool {
        match std::env::var("TRANSCODER_FORCE_CPU") {
            Ok(v) => matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            ),
            Err(_) => false,
        }
    }

    /// Read the selection from the environment. `TRANSCODER_FORCE_CPU=1` (or any
    /// truthy spelling) forces `Cpu` regardless of `TRANSCODER_HW_ENCODER`;
    /// otherwise the family is parsed from `TRANSCODER_HW_ENCODER`.
    pub fn from_env() -> HwEncoder {
        if Self::force_cpu_from_env() {
            return HwEncoder::Cpu;
        }
        HwEncoder::parse(&std::env::var("TRANSCODER_HW_ENCODER").unwrap_or_default())
    }

    /// The ffmpeg `-c:v` encoder name for H.264 on this family.
    pub fn h264_encoder(self) -> &'static str {
        match self {
            HwEncoder::VideoToolbox => "h264_videotoolbox",
            HwEncoder::Nvenc => "h264_nvenc",
            HwEncoder::Vaapi => "h264_vaapi",
            HwEncoder::Qsv => "h264_qsv",
            HwEncoder::Cpu => "libx264",
        }
    }

    /// The ffmpeg `-c:v` encoder name for `codec` on this family.
    ///
    /// H.264 is [`h264_encoder`](Self::h264_encoder). HEVC has an encoder in
    /// every family. AV1 has none on VideoToolbox, so that pair resolves to the
    /// CPU `libsvtav1`; it is unreachable for live sessions, where AV1 is only
    /// ever selected after [`crate::encoders::probe_reencode_codecs`] proved a
    /// HARDWARE AV1 encoder (the CPU and VideoToolbox families are never
    /// probed for AV1), and exists for the offline pre-encoder.
    pub fn encoder_for(self, codec: VideoCodec) -> &'static str {
        match (codec, self) {
            (VideoCodec::H264, _) => self.h264_encoder(),
            (VideoCodec::Hevc, HwEncoder::VideoToolbox) => "hevc_videotoolbox",
            (VideoCodec::Hevc, HwEncoder::Nvenc) => "hevc_nvenc",
            (VideoCodec::Hevc, HwEncoder::Vaapi) => "hevc_vaapi",
            (VideoCodec::Hevc, HwEncoder::Qsv) => "hevc_qsv",
            (VideoCodec::Hevc, HwEncoder::Cpu) => "libx265",
            (VideoCodec::Av1, HwEncoder::Nvenc) => "av1_nvenc",
            (VideoCodec::Av1, HwEncoder::Vaapi) => "av1_vaapi",
            (VideoCodec::Av1, HwEncoder::Qsv) => "av1_qsv",
            (VideoCodec::Av1, HwEncoder::VideoToolbox | HwEncoder::Cpu) => "libsvtav1",
        }
    }

    /// True when `codec` on this family is a HARDWARE encoder. The live
    /// session path only ever re-encodes AV1 on hardware (CPU AV1 is far too
    /// slow for an on-demand session).
    pub fn has_hw_encoder_for(self, codec: VideoCodec) -> bool {
        !matches!(
            (codec, self),
            (_, HwEncoder::Cpu) | (VideoCodec::Av1, HwEncoder::VideoToolbox)
        )
    }

    /// True when this family runs on the CPU (counts against the stricter CPU
    /// concurrency cap, §4.4/§4.5 phase 6).
    pub fn is_cpu(self) -> bool {
        matches!(self, HwEncoder::Cpu)
    }
}

/// Bitrate target (kbps) for an H.264 re-encode at the given OUTPUT height
/// (the scale target when scaling, else the source height), capped at ~90% of
/// the SOURCE's whole-container average so a low-bitrate source is never
/// inflated past its own quality. `maxrate`/`bufsize` are derived from this.
///
/// The ladder is sized for the deployed encoder, Gen12 VDEnc (h264_vaapi
/// low_power), which needs ~25-40% more bitrate than x264 for equal quality:
/// the old 6 Mbps 1080p arm produced visible blocking/banding ("looked like
/// mud"), worst on tone-mapped HDR. 10 Mbps tracks the Jellyfin 1080p
/// sweet spot (8-10 Mbps) plus the VDEnc penalty.
fn h264_bitrate_kbps(height: Option<i64>, source_avg_kbps: Option<u32>) -> u32 {
    let ladder = match height.unwrap_or(1080) {
        h if h <= 480 => 2_000,
        h if h <= 720 => 4_000,
        h if h <= 1080 => 10_000,
        _ => 14_000,
    };
    match source_avg_kbps {
        // 90% of the container average approximates the video stream's share
        // (audio + mux overhead eat the rest); floor at 1 Mbps so a corrupt/
        // tiny probe value can't starve the encode into garbage.
        Some(src) if src > 0 => ladder.min((src.saturating_mul(9) / 10).max(1_000)),
        _ => ladder,
    }
}

/// `(-b:v, -maxrate, -bufsize)` kbps for an H.264 re-encode. Without a client
/// cap this is the ladder's own envelope (1.5x peak, 3x buffer), unchanged.
/// A client cap (the web's Quality pick, bits/s / 1000) bounds the PEAK, as
/// Apple's `preferredPeakBitRate` does: `-maxrate` stays at or under the cap
/// less an allowance for the audio, the target never exceeds it, and the VBV
/// buffer is one second (= maxrate). Measured on incompressible content with
/// 2 s segments, that holds every segment at ~maxrate; a 2x buffer let
/// segments overshoot a 4 Mbps cap by 25%.
fn h264_rate_control(
    height: Option<i64>,
    source_avg_kbps: Option<u32>,
    client_max_kbps: Option<u32>,
) -> (u32, u32, u32) {
    rate_envelope(h264_bitrate_kbps(height, source_avg_kbps), client_max_kbps)
}

/// UNMEASURED placeholder: an HEVC re-encode targets this percentage of the
/// bitrate the H.264 ladder would have used for the same output. 70% is the
/// usual rule of thumb for HEVC vs H.264 at equal quality; nothing has been
/// measured on the deployed encoder (hevc_vaapi on the Alder Lake iGPU), so a
/// later VMAF sweep replaces it. Override: `TRANSCODER_HEVC_BITRATE_RATIO`.
pub const HEVC_BITRATE_RATIO_PCT_DEFAULT: u32 = 70;

/// UNMEASURED placeholder, as [`HEVC_BITRATE_RATIO_PCT_DEFAULT`] but for AV1
/// (60% of the H.264 ladder). Override: `TRANSCODER_AV1_BITRATE_RATIO`.
pub const AV1_BITRATE_RATIO_PCT_DEFAULT: u32 = 60;

/// Env var overriding [`HEVC_BITRATE_RATIO_PCT_DEFAULT`], as a fraction
/// (`0.70`) of the H.264 ladder.
pub const HEVC_BITRATE_RATIO_ENV: &str = "TRANSCODER_HEVC_BITRATE_RATIO";
/// Env var overriding [`AV1_BITRATE_RATIO_PCT_DEFAULT`], as a fraction
/// (`0.60`) of the H.264 ladder.
pub const AV1_BITRATE_RATIO_ENV: &str = "TRANSCODER_AV1_BITRATE_RATIO";

/// Per-codec bitrate ratios against the H.264 ladder, in percent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CodecRateRatios {
    pub hevc_pct: u32,
    pub av1_pct: u32,
}

impl Default for CodecRateRatios {
    fn default() -> Self {
        CodecRateRatios {
            hevc_pct: HEVC_BITRATE_RATIO_PCT_DEFAULT,
            av1_pct: AV1_BITRATE_RATIO_PCT_DEFAULT,
        }
    }
}

impl CodecRateRatios {
    /// Parse one override: a fraction of the H.264 ladder (`0.70`). Anything
    /// unparsable, or outside 0.20..=1.50 (a typo such as `70` would otherwise
    /// multiply every bitrate by 70), keeps `default_pct`.
    pub fn parse_pct(value: Option<&str>, default_pct: u32) -> u32 {
        value
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|r| r.is_finite() && (0.20..=1.50).contains(r))
            .map_or(default_pct, |r| (r * 100.0).round() as u32)
    }

    /// The ratios from the two override env vars (defaults where unset).
    pub fn from_env() -> Self {
        let var = |k: &str| std::env::var(k).ok();
        CodecRateRatios {
            hevc_pct: Self::parse_pct(
                var(HEVC_BITRATE_RATIO_ENV).as_deref(),
                HEVC_BITRATE_RATIO_PCT_DEFAULT,
            ),
            av1_pct: Self::parse_pct(
                var(AV1_BITRATE_RATIO_ENV).as_deref(),
                AV1_BITRATE_RATIO_PCT_DEFAULT,
            ),
        }
    }

    fn pct(self, codec: VideoCodec) -> u32 {
        match codec {
            VideoCodec::H264 => 100,
            VideoCodec::Hevc => self.hevc_pct,
            VideoCodec::Av1 => self.av1_pct,
        }
    }
}

/// The process-wide ratios, read from env ONCE on first use. The args builder
/// stays a pure function of its inputs for H.264 (ratio fixed at 100%) and for
/// any process whose env is not changed mid-run; the pure, parameterized core
/// is [`rate_control`].
fn env_rate_ratios() -> CodecRateRatios {
    static RATIOS: std::sync::OnceLock<CodecRateRatios> = std::sync::OnceLock::new();
    *RATIOS.get_or_init(CodecRateRatios::from_env)
}

/// THE rate-control mapping for every video re-encode: `(codec, output
/// height, source average kbps, client cap kbps)` to `(-b:v, -maxrate,
/// -bufsize)` in kbps.
///
/// H.264 is the measured ladder (`h264_bitrate_kbps`, capped by the source's
/// own average). HEVC and AV1 take that same H.264 target times a named,
/// UNMEASURED ratio (`ratios`; defaults 0.70 / 0.60) so the stream carries the
/// quality the H.264 re-encode would have had at fewer bits. The client cap
/// then bounds the peak identically for every codec (see `rate_envelope`).
/// Offline SVT-AV1 uses the peak and buffer with a quality target instead
/// of the first value.
pub fn rate_control(
    codec: VideoCodec,
    height: Option<i64>,
    source_avg_kbps: Option<u32>,
    client_max_kbps: Option<u32>,
    ratios: CodecRateRatios,
) -> (u32, u32, u32) {
    let h264 = h264_bitrate_kbps(height, source_avg_kbps);
    // u64 so a pathological override cannot overflow; floored so a tiny
    // ratio on the 1 Mbps source floor cannot starve the encoder.
    let scaled = (u64::from(h264) * u64::from(ratios.pct(codec)) / 100).max(300);
    rate_envelope(u32::try_from(scaled).unwrap_or(u32::MAX), client_max_kbps)
}

/// `(target, maxrate, bufsize)` around a target bitrate, shared by every
/// codec: the uncapped 1.5x-peak / 3x-buffer envelope, or the client-capped
/// peak with a one-second VBV.
fn rate_envelope(br: u32, client_max_kbps: Option<u32>) -> (u32, u32, u32) {
    let Some(cap) = client_max_kbps else {
        return (br, br + br / 2, br * 3);
    };
    // ponytail: a fixed allowance for the largest single AAC track we encode;
    // a COPIED high-bitrate audio track can still push the total over the cap.
    // Floored so a nonsense tiny cap can't starve the encoder into garbage.
    let video_cap = cap.saturating_sub(DOWNMIX_AAC_BITRATE_KBPS).max(500);
    let br = br.min(video_cap);
    let maxrate = (br + br / 2).min(video_cap);
    (br, maxrate, maxrate)
}

/// DRM render node used for VAAPI hardware encode. Must match the device mapped
/// into the transcoder container in docker-compose.yml; change both together if
/// the host enumerates the iGPU at a different node. (QSV auto-selects the lone
/// render node via `qsv=hw`, so it needs no path here.)
pub(crate) const VAAPI_RENDER_NODE: &str = "/dev/dri/renderD128";

/// HLS target segment duration (seconds). Used both for `-hls_time` and for the
/// re-encode keyframe cadence (`-force_key_frames`), which MUST stay in lockstep:
/// the HLS muxer can only cut a segment at a keyframe, so if the encoder's GOP
/// runs longer than this the first segment can't close until the next native
/// keyframe — tens of seconds in. That pushes the first segment past the
/// backend's manifest-readiness probe, and the player is handed a not-yet-written
/// playlist (503) → a grey rectangle stuck at 0:00. (Most acute for live `-re`
/// pacing, but the cadence pin matters for full-speed VOD re-encodes too.)
///
/// 2s, not 4s: the first frame can't show until the first segment closes (one
/// full segment of CONTENT), so the segment length is a hard floor on startup
/// latency AND on the rebuffer after a forward-seek re-grant. Measured on the
/// NAS iGPU (4K HDR HEVC -> 1080p h264_vaapi, ~2.2x realtime): time-to-first-
/// segment dropped 1792ms -> 942ms (-47%) going 4->2, seg0 45KB vs 90KB. The
/// cost is ~2x segment count / playlist length — negligible at household scale.
/// Copy-remux is unaffected (it cuts at the source's own keyframes, so a 2s
/// target just floors at the source GOP).
pub(crate) const HLS_SEGMENT_SECS: u32 = 2;

/// Make a built argv cut its segments every `secs` instead of every
/// [`HLS_SEGMENT_SECS`]. Only a copy-remux restarted inside a title is given
/// another value, the one that makes it cut where its playlist says (see
/// `vod_manifest::copy_grid`); every other argv keeps the default.
pub(crate) fn set_hls_time(args: &mut [String], secs: f64) {
    if let Some(at) = args.iter().position(|a| a == "-hls_time")
        && let Some(value) = args.get_mut(at + 1)
    {
        *value = secs.to_string();
    }
}

/// mov-muxer options (`-hls_segment_options`) for every fMP4 session (copy-remux
/// and re-encode alike).
///
/// By default ffmpeg's fMP4 HLS output starts every track's first `tfdt` at
/// zero and records how the tracks line up (the encoder's B-frame delay, a
/// `-output_ts_offset` resume offset, and after a `-ss` resume the lead of a
/// COPIED audio track) ONLY in the init segment's edit lists. Three things go
/// wrong with that:
/// * hls.js and browser MSE ignore edit lists, so they would play such a
///   session out of sync by that lead (measured 0.47 s on a resumed
///   libx265 + copied-AAC session, against 0 for the same resume in MPEG-TS,
///   which carries real PTS);
/// * the init segment then DEPENDS on where the child started, so a backfill
///   or crash respawn rewrites `init.mp4` with different edit lists under the
///   same (immutably cached) URL, mis-timing whichever segments a player
///   pairs with the other copy;
/// * on a resumed HEVC copy, `-output_ts_offset` would land only in `elst`
///   instead of each fragment's `tfdt`, breaking AVPlayer's WebVTT subtitle
///   alignment across resume and backfill.
///
/// These options make every fragment self-describing instead, as CMAF does:
/// * `frag_discont` + `use_editlist=0`: `tfdt` holds each track's real
///   decode time and no edit list is written;
/// * `negative_cts_offsets`: `trun` v1 signed composition offsets, so the
///   first video frame is presented at its `tfdt` rather than a B-frame delay
///   later.
///
/// The init segment is then a pure function of the stream parameters: byte
/// identical for a fresh start, a resume, a backfill and a crash respawn.
pub(crate) const FMP4_SEGMENT_OPTIONS: &str =
    "movflags=+frag_discont+negative_cts_offsets:use_editlist=0";

/// Output timestamp offset (`-output_ts_offset`) shared by the main pipeline
/// and its alternate-audio rendition pass on an `alt_audio` session. ffmpeg
/// shifts each HLS output so its FIRST packet starts at zero, and that first
/// packet differs per output: the video's B-frame dts lead (or, on a resumed
/// copy-remux, the keyframe before `-ss`) in the main stream versus the AAC
/// priming in an audio-only rendition — measured 60 ms apart from 0 and seconds
/// apart on a resume. hls.js places alternate audio by PTS against the main
/// stream, so that skew plays out as A/V drift. Pushing both outputs this far
/// positive means neither is shifted, so source time maps to the same PTS in
/// both. Larger than any realistic source GOP; the player's timeline is
/// unaffected (hls.js rebases on the first fragment's PTS).
pub(crate) const ALT_AUDIO_TS_OFFSET_SECS: u32 = 30;

/// How far before its keyframe a copy-remux resume seeks.
///
/// `-ss <keyframe time>` does not start a stream copy on that keyframe. The
/// demuxer is sent to the nearest keyframe at or before the seek point, and
/// for a video with B-frames in a container that seeks by DTS (Matroska,
/// MPEG-TS) ffmpeg first moves the seek point 3/23 s earlier, so it lands a
/// whole GOP before; everything from there on is then copied, while re-encoded
/// audio is cut at the seek point itself, which leaves the first segment with
/// video and no audio. Rounding the time up to a whole second, as the session
/// used to, only hid that for keyframes on whole seconds.
///
/// So the seek point goes this far BEFORE the keyframe and `-copypriorss 0`
/// drops what the demuxer returns ahead of it: wherever the container lands,
/// the first packet copied is the first keyframe at or after the seek point
/// (the intended one), and audio, copied or re-encoded, starts within this
/// much of it. Measured with ffmpeg 6.1 on Matroska, MP4, MOV, WebM and
/// MPEG-TS, H.264 with B-frames, HEVC and MPEG-2. Larger than the rounding of
/// a millisecond timebase, far smaller than a frame.
pub(crate) const COPY_SEEK_BACKOFF_SECS: f64 = 0.002;

fn keyframe_seek(keyframe_secs: Option<f64>) -> Option<f64> {
    keyframe_secs
        .map(|k| k - COPY_SEEK_BACKOFF_SECS)
        .filter(|s| s.is_finite() && *s > 0.0)
}

/// The `-ss` value of a session's main child, `None` at the start of the
/// title. A separate audio pass has to seek to the same value: the player
/// lines the two up by timestamp, and each counts from its own `-ss`.
pub(crate) fn input_seek(
    start_secs: u64,
    start_millis: u32,
    keyframe_secs: Option<f64>,
) -> Option<String> {
    if let Some(seek) = keyframe_seek(keyframe_secs) {
        return Some(format!("{seek:.3}"));
    }
    match (start_secs, start_millis) {
        (0, 0) => None,
        (secs, 0) => Some(secs.to_string()),
        (secs, millis) => Some(format!("{secs}.{millis:03}")),
    }
}

/// Bitstream filter for a copied video whose packets can arrive untimed.
///
/// libavformat drops the timestamp of a Matroska block that lies before zero,
/// so a file with a negative start hands ffmpeg its first video packets with
/// neither PTS nor DTS. ffmpeg fills in a DTS when it copies (the previous one
/// plus the frame duration) but no PTS, and the MPEG-TS and MP4 muxers refuse
/// a first packet without one: ffmpeg exits before it has written anything.
/// This gives such a packet its DTS as PTS and leaves every timed packet as it
/// is. Those frames are then presented in decode order (B-frames a few frames
/// out of place until the timestamps start), which a viewer barely notices
/// and is the price of not dropping the whole first GOP.
///
/// Only used on the retry of a spawn the muxer refused: on a healthy HEVC
/// copy ffmpeg 6.1 rounds a few DTS differently with the filter in the chain.
pub(crate) const FILL_MISSING_VIDEO_TS: &str = r"setts=pts=if(eq(PTS\,NOPTS)\,DTS\,PTS)";

/// Is this media kind a LIVE source (an unbounded stream with no EOF)?
///
/// Live streams must keep `omit_endlist`: ffmpeg only "ends" a live remux when
/// the upstream dies, and writing `EXT-X-ENDLIST` then would make every player
/// treat the outage as the programme ending instead of retrying. Finite VOD
/// (movie/episode — everything the local-library grant path produces today)
/// must NOT omit it: without `EXT-X-ENDLIST` a finished title looks like a
/// stalled live stream, so players poll the manifest forever and never fire
/// their natural "ended" handling.
///
/// Matching is by kind name so a future IPTV port onto this crate inherits the
/// correct live semantics; anything unrecognized is treated as FINITE — the
/// failure mode of a mislabeled live stream (premature ENDLIST on upstream
/// death) is more recoverable than every movie ending in a livelocked player.
pub(crate) fn is_live_media_kind(kind: &str) -> bool {
    matches!(
        kind.trim().to_ascii_lowercase().as_str(),
        "live" | "iptv" | "channel"
    )
}

/// Audio filter on every AAC re-encode: start the encoded track at output
/// time 0, padding silence up to the source track's first packet.
///
/// A track that begins after the video (a commentary or dub that starts 3 s
/// in) otherwise leaves the first HLS segments with video packets only.
/// hls.js sizes its MediaSource from the first segment, builds a video-only
/// SourceBuffer, and dies with a fatal `bufferAppendError` when audio turns
/// up in a later segment. `first_pts=0` makes libswresample insert the missing
/// lead-in (and trim anything before 0); with no `async` it does nothing after
/// the first frame, so a track that already starts at 0 is untouched. After
/// an input `-ss` ffmpeg rebases timestamps to 0, so a resume needs no other
/// value. Stream copies cannot be padded and are not covered.
pub const AUDIO_START_PAD_FILTER: &str = "aresample=first_pts=0";

/// Also used by the one-frame boot probe for the DV tone mapper.
pub(crate) const DOLBY_VISION_SOFTWARE_FILTER: &str = "format=p010le,hwupload,\
     libplacebo=apply_dolbyvision=true:colorspace=bt709:color_primaries=bt709:color_trc=bt709:range=tv:format=yuv420p,\
     hwdownload,format=yuv420p";

/// True for the ffmpeg stderr lines that mean the SOURCE is damaged (as
/// opposed to a bad argv or a dead disk): the copy-remux child prints one
/// and exits at the first packet its bitstream filter cannot parse.
pub fn is_damage_stderr_line(line: &str) -> bool {
    line.contains("Invalid data found when processing input")
        || line.contains("Error applying bitstream filters")
}

/// ffmpeg's exit status for `AVERROR_INVALIDDATA` (its low byte): how a
/// copy-remux child that died on a damaged packet exits on ffmpeg 6.x.
/// ffmpeg 5.1 exits 1 for every error, so the stderr line
/// ([`is_damage_stderr_line`]) is the signal that works on both.
pub const FFMPEG_EXIT_INVALID_DATA: i32 = 183;

/// Everything [`ffmpeg_args_for`] needs to assemble one ffmpeg invocation.
#[derive(Clone, Copy)]
/// Bundled as a struct so the session manager's growing per-session knobs
/// (kind-dependent HLS flags, crash-resume segment numbering) don't balloon
/// the positional-argument wrappers below.
pub struct ArgSpec<'a> {
    /// The resolved transcode plan (never `DirectPlay` in practice).
    pub plan: &'a TranscodePlan,
    /// Absolute source path.
    pub input: &'a str,
    /// Per-session tmpdir; the playlist and segments land here.
    pub session_dir: &'a str,
    /// Seek offset for resume/seek (`-ss`); 0 for a fresh start.
    pub start_secs: u64,
    /// Source time (seconds) of the keyframe a copy-remux resume must start
    /// on; `None` for everything else. When set it replaces `start_secs` as
    /// the seek (see `COPY_SEEK_BACKOFF_SECS`).
    pub keyframe_secs: Option<f64>,
    /// Give copied video packets that reach the muxer without a timestamp one
    /// (see `FILL_MISSING_VIDEO_TS`). Off unless a first attempt died
    /// having written only an empty segment.
    pub fill_missing_ts: bool,
    /// Selected HW encoder family.
    pub encoder: HwEncoder,
    /// Full-hardware VAAPI decode (see [`ffmpeg_args_hw`] docs).
    pub hw_decode: bool,
    /// Source video codec (lowercase, e.g. `hevc`/`h264`/`av1`), used to pick the
    /// HDR tone-map route: hevc/h264 VAAPI surfaces hwmap to Vulkan for libplacebo,
    /// but AV1/VP9 surfaces do NOT (ffmpeg hwmap "Function not implemented"), so
    /// AV1/VP9 HDR decodes on the CPU and hwuploads to Vulkan instead. `None`
    /// behaves as hevc/h264 (Vulkan-hwmap-safe).
    pub source_codec: Option<&'a str>,
    /// The session's media kind (`movie`/`episode`/…). Drives the HLS endlist
    /// semantics: live kinds keep `omit_endlist`, finite VOD gets
    /// `EXT-X-ENDLIST` on clean EOF (see `is_live_media_kind`).
    pub media_kind: &'a str,
    /// First segment number for this invocation (`-start_number`). 0 for a
    /// fresh session; a supervisor respawn passes the next number after the
    /// furthest segment the previous child wrote, keeping segment numbering
    /// MONOTONIC across respawns — a player (or cache) still holding the
    /// pre-respawn playlist can then never alias a stale `seg_00000.ts` name
    /// onto new media.
    pub start_number: u64,
    /// Whole-container average bitrate of the SOURCE (kbps), when known. Caps
    /// the re-encode bitrate ladder (see `h264_bitrate_kbps`); `None` leaves
    /// the ladder uncapped.
    pub source_avg_kbps: Option<u32>,
    /// The client's bitrate cap (kbps) from the grant, when it sent one. Caps
    /// a video re-encode's peak (see `h264_rate_control`); `None` (every
    /// client that sends no cap) leaves the ladder exactly as it was.
    pub client_max_kbps: Option<u32>,
    /// The source picture is KNOWN to have an odd width or height (probed at
    /// spawn for a video re-encode). Only then does an unscaled re-encode get
    /// the even-dimension handling (see `EVEN_CROP_FILTER`); `false`, which
    /// includes "not probed", leaves every argv exactly as it was.
    pub source_odd_size: bool,
    /// Milliseconds added to `start_secs`. Only a damage repair sets it: the
    /// re-encode must pick the film up exactly where the kept segments end, or
    /// everything timed against the playlist (subtitles) is off after it.
    pub start_millis: u32,
}

/// Build the ffmpeg argument vector for a transcode plan (software-decode path).
///
/// Thin wrapper over [`ffmpeg_args_for`] with hardware decode OFF — the
/// historical 5-arg signature, kept for the call sites and tests that assert
/// the CPU-decode behavior. Defaults to a FINITE (vod) media kind; the session
/// manager calls [`ffmpeg_args_for`] directly with the session's real kind.
pub fn ffmpeg_args(
    plan: &TranscodePlan,
    input: &str,
    session_dir: &str,
    start_secs: u64,
    encoder: HwEncoder,
) -> Vec<String> {
    ffmpeg_args_hw(plan, input, session_dir, start_secs, encoder, false)
}

/// Historical 6-arg wrapper over [`ffmpeg_args_for`] (finite/vod media kind).
///
/// * `hw_decode` — when set (and the family is VAAPI and the plan re-encodes
///   video with no subtitle burn-in), decode the source straight into VAAPI
///   surfaces (`-hwaccel vaapi -hwaccel_output_format vaapi`) and run tone-map +
///   scale on the iGPU (`tonemap_vaapi`/`scale_vaapi`), encoding with
///   `h264_vaapi` and NO CPU<->GPU `hwupload`. The whole pipeline (decode, VPP,
///   encode) then runs on the GPU. Otherwise the software-decode path runs (CPU
///   decode + CPU scale/tonemap/burn, then `format=nv12,hwupload` for a VAAPI/QSV
///   encoder). Only enable `hw_decode` for a source codec the device can decode —
///   under `-hwaccel_output_format vaapi` an undecodable codec has no software
///   fallback and hard-fails the session.
pub fn ffmpeg_args_hw(
    plan: &TranscodePlan,
    input: &str,
    session_dir: &str,
    start_secs: u64,
    encoder: HwEncoder,
    hw_decode: bool,
) -> Vec<String> {
    ffmpeg_args_for(&ArgSpec {
        plan,
        input,
        session_dir,
        start_secs,
        keyframe_secs: None,
        fill_missing_ts: false,
        encoder,
        hw_decode,
        source_codec: None,
        media_kind: "movie",
        start_number: 0,
        source_avg_kbps: None,
        client_max_kbps: None,
        source_odd_size: false,
        start_millis: 0,
    })
}

/// Build the full ffmpeg argument vector for a transcode plan (see [`ArgSpec`]
/// for the per-field semantics).
///
/// Returns an empty vec for a [`TranscodePlan::DirectPlay`] (caller should
/// never invoke ffmpeg in that case — this is a defensive no-op).
pub fn ffmpeg_args_for(spec: &ArgSpec<'_>) -> Vec<String> {
    let ArgSpec {
        plan,
        input,
        session_dir,
        start_secs,
        keyframe_secs,
        fill_missing_ts,
        encoder,
        hw_decode,
        source_codec,
        media_kind,
        start_number,
        source_avg_kbps,
        client_max_kbps,
        source_odd_size,
        start_millis,
    } = *spec;
    let (video, audio, subtitle, segment_format, audio_index, extra_audio, alt_audio) = match plan {
        TranscodePlan::DirectPlay { .. } => return Vec::new(),
        TranscodePlan::Transcode {
            video,
            audio,
            subtitle,
            segment_format,
            audio_index,
            extra_audio,
            alt_audio,
            ..
        } => (
            video,
            audio,
            subtitle,
            *segment_format,
            *audio_index,
            extra_audio,
            alt_audio,
        ),
    };
    let fmp4 = segment_format == SegmentFormat::Fmp4;
    // The rate cap already sets aside the largest plain AAC track; a corrected
    // surround track is larger.
    let client_max_kbps = match audio {
        AudioOp::RoomCorrected { bitrate_kbps, .. } => client_max_kbps
            .map(|cap| cap.saturating_sub(bitrate_kbps.saturating_sub(DOWNMIX_AAC_BITRATE_KBPS))),
        _ => client_max_kbps,
    };

    let mut a: Vec<String> = Vec::new();
    let push = |a: &mut Vec<String>, s: &str| a.push(s.to_string());

    push(&mut a, "-hide_banner");
    push(&mut a, "-loglevel");
    push(&mut a, "warning");
    push(&mut a, "-nostdin");

    // Full-hardware pipeline: decode the source directly into VAAPI surfaces and
    // keep every frame on the GPU through tone-map/scale/encode. Only for a VAAPI
    // re-encode with NO subtitle burn-in — image burn-in needs the libass
    // `subtitles` filter, which runs on CPU frames the GPU path doesn't have. The
    // caller gates `hw_decode` on a HW-decodable source codec, since
    // -hwaccel_output_format vaapi has no software fallback for an undecodable one.
    // Dolby Vision rides the same pipeline (libplacebo applies the RPU on the
    // GPU); the caller only sets `hw_decode` for it on a VAAPI-decodable source.
    // `reencode` is the plain re-encode (H.264, or opt-in HEVC/AV1): one
    // pipeline whatever the output codec, only the encoder differs.
    let reencode: Option<Reencode> = video.reencode();
    let is_dolby_vision = matches!(video, VideoOp::EncodeDolbyVision { .. });
    let full_hw = hw_decode
        && matches!(encoder, HwEncoder::Vaapi)
        && (is_dolby_vision || reencode.is_some_and(|r| r.burn_subtitle_index.is_none()));

    // VAAPI and QSV both encode from Intel hardware surfaces, so they need a
    // device initialized BEFORE -i (a global option) and the filtergraph
    // terminated with an upload to it (see the EncodeH264 branch). The init
    // differs per family: VAAPI takes an explicit DRM render node; QSV uses
    // `qsv=hw` (auto-selects the lone render node) plus `-filter_hw_device` so
    // the hwupload filter knows which device to target. Emitted only for a real
    // video re-encode — VideoToolbox/NVENC take software frames directly, and a
    // copy-remux (VideoOp::Copy — the common case for local titles that only
    // transcode because their container/audio isn't browser-safe) never touches
    // the encoder, so opening the GPU device for it would be pure waste.
    let hw_surface_reencode =
        matches!(encoder, HwEncoder::Vaapi | HwEncoder::Qsv) && reencode.is_some();
    // HDR->SDR tone-map runs libplacebo (a VULKAN filter), never tonemap_vaapi:
    // tonemap_vaapi hard-errors ("No mastering display data from input" ->
    // "Invalid argument") on HDR10 without mastering-display metadata (x265 rips:
    // War of the Worlds, Game of Thrones S5) and crash-loops the session so it
    // never emits a segment; libplacebo tone-maps robustly with or without that
    // metadata at the same GPU speed. libplacebo needs a Vulkan device and frames
    // ON that device. HEVC/H264 VAAPI-decoded surfaces hwmap to Vulkan directly
    // (the fast full-HW route). AV1/VP9 VAAPI surfaces do NOT (ffmpeg hwmap
    // "Function not implemented"), so those decode on the CPU and hwupload to
    // Vulkan — still GPU-tone-mapped and GPU-encoded, ~1.4x realtime on 4K.
    let is_hdr_tonemap = reencode.is_some_and(|r| r.tone_map && r.burn_subtitle_index.is_none());
    let vulkan_hwmap_safe = matches!(
        source_codec.map(str::to_ascii_lowercase).as_deref(),
        None | Some("hevc" | "h265" | "h264" | "avc" | "avc1")
    );
    // AV1/VP9 HDR tone-map: CPU-decode + hwupload-to-Vulkan libplacebo. Only when
    // the VAAPI encoder is selected (the Vulkan->VAAPI handoff targets h264_vaapi).
    let cpu_vulkan_tonemap =
        matches!(encoder, HwEncoder::Vaapi) && is_hdr_tonemap && !vulkan_hwmap_safe;
    // Suppress the VAAPI full-HW decode route for the AV1/VP9 tone-map case (its
    // surfaces can't reach Vulkan) — everything else keeps its prior gate.
    let full_hw = full_hw && !cpu_vulkan_tonemap;
    // Full-HW (VAAPI-decode) HDR tone-map or Dolby Vision: hevc/h264 only, needs
    // a Vulkan device for libplacebo.
    let full_hw_tonemap = full_hw && (is_hdr_tonemap || is_dolby_vision);
    if cpu_vulkan_tonemap {
        // No -hwaccel: decode on the CPU. Both a Vulkan device (for libplacebo)
        // and a VAAPI device (for the h264_vaapi encode the filtergraph hwmaps
        // back to) are initialized before -i.
        push(&mut a, "-init_hw_device");
        push(&mut a, "vulkan=vk");
        push(&mut a, "-init_hw_device");
        push(&mut a, &format!("vaapi=va:{VAAPI_RENDER_NODE}"));
    } else if full_hw {
        if full_hw_tonemap {
            push(&mut a, "-init_hw_device");
            push(&mut a, "vulkan=vk");
        }
        // Hardware-decode into VAAPI surfaces; the decoder, the VPP filters, and
        // h264_vaapi all share the device derived from this hw frames context, so
        // no separate -vaapi_device is needed. These are input options (they
        // apply to the -i that follows).
        push(&mut a, "-hwaccel");
        push(&mut a, "vaapi");
        push(&mut a, "-hwaccel_device");
        push(&mut a, VAAPI_RENDER_NODE);
        push(&mut a, "-hwaccel_output_format");
        push(&mut a, "vaapi");
    } else if hw_surface_reencode {
        match encoder {
            HwEncoder::Vaapi => {
                push(&mut a, "-vaapi_device");
                push(&mut a, VAAPI_RENDER_NODE);
            }
            HwEncoder::Qsv => {
                push(&mut a, "-init_hw_device");
                push(&mut a, "qsv=hw");
                push(&mut a, "-filter_hw_device");
                push(&mut a, "hw");
            }
            _ => {}
        }
    }

    // Software fallback for a Dolby Vision re-encode (no VAAPI full-HW: another
    // encoder, a failed boot probe, or a source the iGPU cannot decode). It
    // still runs libplacebo, a VULKAN filter, which applies the DV RPU, so
    // initialize a Vulkan device (Mesa ANV on the iGPU) BEFORE -i. Decode stays
    // on the CPU (libplacebo `hwupload`s CPU frames into Vulkan) and the encode
    // is libx264: about 0.5x realtime for a 4K source on the NAS, which is why
    // the full-HW route above is preferred whenever it is available.
    if is_dolby_vision && !full_hw {
        push(&mut a, "-init_hw_device");
        push(&mut a, "vulkan");
    }

    // Seek BEFORE input for fast keyframe seek (§4.2). Omit at 0. A copy-remux
    // resume seeks just short of its keyframe (see COPY_SEEK_BACKOFF_SECS).
    let seek_arg = input_seek(start_secs, start_millis, keyframe_secs);
    if let Some(seek) = &seek_arg {
        push(&mut a, "-ss");
        a.push(seek.clone());
    }

    // Real-time input pacing (`-re`) is for LIVE sources ONLY. A live remux
    // streams at wall-clock rate, and its HLS sliding window (delete_segments +
    // hls_list_size 8) tracks the consumer so the bounded scratch only ever
    // holds the live edge. Finite VOD titles do the OPPOSITE: they transcode AS
    // FAST AS THE ENCODER ALLOWS and retain every segment (list_size 0, no
    // delete — see the HLS muxer block), so the player buffers deep ahead of
    // playback and can seek to anything already produced. Pacing a VOD title
    // with -re is exactly what pinned the buffer to the live edge (~one segment
    // at a time) and made forward-seeking impossible — segments past "now"
    // didn't exist yet. -re is an input option, so it sits with -ss before -i.
    if is_live_media_kind(media_kind) {
        push(&mut a, "-re");
    }

    push(&mut a, "-fflags");
    push(&mut a, "+genpts");
    // Sources are filesystem paths by contract; without this ffmpeg treats
    // "https://…" / "concat:" / "subfile:" inputs as URLs (SSRF, file oracle).
    a.extend(media_core::local_input::LOCAL_INPUT.map(String::from));
    push(&mut a, "-i");
    a.push(file_arg(input));

    let audio_slots: Vec<(usize, &AudioOp)> = std::iter::once((audio_index, audio))
        .chain(extra_audio.iter().map(|(i, op)| (*i, op)))
        .collect();
    push_room_filters(&mut a, session_dir, &audio_slots);

    // ── Stream mapping ─────────────────────────────────────────────────────
    // Audio map is the English-preferred track (see `plan::preferred_audio_index`)
    // — not blindly `0:a:0`, which played a DEFAULT-flagged foreign track.
    push(&mut a, "-map");
    push(&mut a, "0:v:0");
    // A padded track (see `plan::pad_short_audio`) is left out entirely when
    // the session starts at or after its last second: there is nothing left
    // to decode, and an output that gains audio a segment late is worse than
    // a video-only one. In-band extra tracks keep the map so their output
    // stream numbers do not shift.
    let audio_already_over = extra_audio.is_empty()
        && matches!(audio, AudioOp::EncodeAacPadded { audio_end_secs, .. }
            if start_secs >= u64::from(*audio_end_secs));
    if !audio_already_over {
        push(&mut a, "-map");
        a.push(audio_map(audio_index, audio));
    }
    // Native (AVPlayer) clients also get the remaining audio tracks muxed in for
    // in-band language switching; the primary above stays first, so it's default.
    // Empty for browser/MSE (single track) — the single-audio path below is then
    // byte-for-byte what it always was.
    for (idx, op) in extra_audio.iter() {
        push(&mut a, "-map");
        a.push(audio_map(*idx, op));
    }

    // ── Video ────────────────────────────────────────────────────────────
    if fill_missing_ts && matches!(video, VideoOp::Copy | VideoOp::CopyDolbyVision(_)) {
        push(&mut a, "-bsf:v");
        push(&mut a, FILL_MISSING_VIDEO_TS);
    }
    match video {
        VideoOp::Copy => {
            push(&mut a, "-c:v");
            push(&mut a, "copy");
            // fMP4 segments only ever carry an HEVC copy (see plan.rs). Tag
            // the sample entry `hvc1` (out-of-band parameter sets): Apple's
            // HLS spec requires hvc1 — Safari refuses hev1 — and hls.js/
            // Chrome accept hvc1 fine since the extradata rides the init
            // segment. ffmpeg's mov muxer defaults to hev1 for HEVC copies.
            if fmp4 {
                push(&mut a, "-tag:v");
                push(&mut a, "hvc1");
            }
        }
        VideoOp::CopyDolbyVision(_) => {
            push(&mut a, "-c:v");
            push(&mut a, "copy");
            // Per Apple's HLS authoring spec a profile 8 stream is `hvc1`: any
            // decoder plays its base picture. The Dolby Vision record is added
            // when init.mp4 is served (see crate::dovi).
            push(&mut a, "-tag:v");
            push(&mut a, "hvc1");
        }
        VideoOp::EncodeH264 { .. } | VideoOp::Encode { .. } => {
            let Reencode {
                codec,
                scale_to_height,
                tone_map,
                burn_subtitle_index,
                source_height,
            } = reencode.expect("both arms are plain re-encodes");
            push(&mut a, "-c:v");
            push(&mut a, encoder.encoder_for(codec));

            // Per-encoder speed/quality/GOP options. For H.264 this is the
            // historical argv, byte for byte (see `push_encoder_tuning`).
            push_encoder_tuning(&mut a, encoder, codec, is_live_media_kind(media_kind));

            // Key the ladder on the OUTPUT height: the scale target when
            // down-scaling, else the source's own height (an unscaled re-encode
            // keeps it). Keying on scale_to_height alone (capped at 1080/None)
            // made the >1080p arm unreachable — an unscaled 4K re-encode got
            // the 1080p rate and looked like mud. The source's own average
            // bitrate caps the ladder so a lean source isn't inflated.
            let (br, maxrate, bufsize) = rate_control(
                codec,
                scale_to_height.or(source_height),
                source_avg_kbps,
                client_max_kbps,
                env_rate_ratios(),
            );
            // SVT-AV1 4 rejects a maximum rate in target-bitrate mode.
            // Use capped quality for this offline encoder so the same peak
            // and buffer limits still apply. Live AV1 uses hardware.
            if codec == VideoCodec::Av1 && !encoder.has_hw_encoder_for(codec) {
                push(&mut a, "-crf");
                push(&mut a, "32");
            } else {
                push(&mut a, "-b:v");
                a.push(format!("{br}k"));
            }
            push(&mut a, "-maxrate");
            a.push(format!("{maxrate}k"));
            push(&mut a, "-bufsize");
            a.push(format!("{bufsize}k"));

            // Force a keyframe at every HLS segment boundary. The encoder's
            // native GOP can be far longer than a segment (h264_vaapi defaults to
            // ~tens of seconds), and the HLS muxer can only split at a keyframe —
            // so without this the FIRST segment doesn't close until the first
            // native keyframe past `hls_time`. Under -re (real-time pacing) that
            // is tens of seconds of wall-clock, blowing past the backend's
            // manifest-readiness probe; the player then loads a 503 and sits grey
            // at 0:00. The time-based expr is fps- and VFR-safe. Re-encode only:
            // a copy-remux cuts at the source's own keyframes (nothing to force).
            push(&mut a, "-force_key_frames");
            a.push(format!("expr:gte(t,n_forced*{HLS_SEGMENT_SECS})"));

            // Filtergraph. Under full-HW the frames are already VAAPI surfaces
            // decoded on the GPU, so tone-map/scale run on the iGPU
            // (tonemap_vaapi/scale_vaapi) and the graph terminates in NV12
            // directly — no upload. The software path scales/tone-maps/burns on
            // CPU frames, then converts to NV12 and uploads as the LAST link.
            let mut vf = if cpu_vulkan_tonemap {
                // AV1/VP9 HDR: CPU-decoded frames are hwuploaded to Vulkan for
                // libplacebo (tone-map + scale), then hwmapped to a VAAPI surface
                // for h264_vaapi. No trailing hwupload (already a GPU surface).
                Some(build_cpu_vulkan_tonemap_filter(
                    scale_to_height,
                    source_odd_size,
                ))
            } else if full_hw {
                Some(build_vaapi_hw_filter(
                    scale_to_height,
                    tone_map,
                    source_odd_size,
                ))
            } else {
                build_video_filter(
                    scale_to_height,
                    tone_map,
                    burn_subtitle_index,
                    input,
                    source_odd_size,
                )
            };

            // VAAPI/QSV software-decode path: the CPU-decoded (and CPU-scaled/
            // tone-mapped) frames must be converted to NV12 (8-bit 4:2:0 — the
            // format the iGPU encoder wants; this also collapses 10-bit p010
            // sources) and uploaded to a GPU surface. The upload is the LAST link
            // so it sits after any CPU filter; when there is no other filter it
            // stands alone as the whole graph. QSV takes an `extra_hw_frames`
            // surface pool for its look-ahead; VAAPI needs no such hint. Skipped
            // under full-HW (frames are already on the GPU). Empirically validated
            // against the deployed ffmpeg for plain 8-bit, 10-bit, scaled, and
            // 4K-HDR-tone-mapped sources (see crates/transcoder HW bring-up).
            if !full_hw && !cpu_vulkan_tonemap {
                let upload = match encoder {
                    HwEncoder::Vaapi => Some("format=nv12,hwupload"),
                    HwEncoder::Qsv => Some("format=nv12,hwupload=extra_hw_frames=64"),
                    // Any other encoder keeps the source's pixel format: a 10-bit
                    // or 4:2:2 source became H.264 High 10 / High 4:2:2, which
                    // browsers and AVPlayer cannot decode. The tone-map chain
                    // already ends in yuv420p.
                    _ if vf.as_deref().is_some_and(|f| f.ends_with("format=yuv420p")) => None,
                    _ => Some("format=yuv420p"),
                };
                if let Some(up) = upload {
                    vf = Some(match vf {
                        Some(existing) => format!("{existing},{up}"),
                        None => up.to_string(),
                    });
                }
            }

            if let Some(filter) = vf {
                push(&mut a, "-vf");
                a.push(filter);
            }
        }
        VideoOp::EncodeDolbyVision {
            scale_to_height,
            source_height,
        } if full_hw => {
            // Full-HW: VAAPI decode -> Vulkan (libplacebo applies the RPU,
            // tone-maps and scales) -> VAAPI h264. Same encoder settings, rate
            // ladder and forced keyframes as every other iGPU re-encode, so the
            // synthesized native VOD manifest matches the segments one-for-one.
            push(&mut a, "-c:v");
            push(&mut a, encoder.h264_encoder());
            push_vaapi_h264_quality(&mut a);
            let (br, maxrate, bufsize) = h264_rate_control(
                scale_to_height.or(*source_height),
                source_avg_kbps,
                client_max_kbps,
            );
            push(&mut a, "-b:v");
            a.push(format!("{br}k"));
            push(&mut a, "-maxrate");
            a.push(format!("{maxrate}k"));
            push(&mut a, "-bufsize");
            a.push(format!("{bufsize}k"));
            push(&mut a, "-force_key_frames");
            a.push(format!("expr:gte(t,n_forced*{HLS_SEGMENT_SECS})"));
            push(&mut a, "-vf");
            a.push(build_vaapi_dv_filter(*scale_to_height, source_odd_size));
        }
        VideoOp::EncodeDolbyVision {
            scale_to_height,
            source_height,
        } => {
            // Software fallback: libplacebo (Vulkan) applies the DV RPU and
            // tone-maps to BT.709 SDR on CPU-decoded frames, then libx264
            // encodes. Forced keyframes keep segments exactly HLS_SEGMENT_SECS
            // long, so the synthesized native VOD manifest still matches the
            // on-disk segments one-for-one.
            push(&mut a, "-c:v");
            push(&mut a, "libx264");
            push(&mut a, "-preset");
            push(
                &mut a,
                if is_live_media_kind(media_kind) {
                    "veryfast"
                } else {
                    "fast"
                },
            );
            let (br, maxrate, bufsize) = h264_rate_control(
                scale_to_height.or(*source_height),
                source_avg_kbps,
                client_max_kbps,
            );
            push(&mut a, "-b:v");
            a.push(format!("{br}k"));
            push(&mut a, "-maxrate");
            a.push(format!("{maxrate}k"));
            push(&mut a, "-bufsize");
            a.push(format!("{bufsize}k"));
            push(&mut a, "-force_key_frames");
            a.push(format!("expr:gte(t,n_forced*{HLS_SEGMENT_SECS})"));

            // CPU-decode → hwupload to Vulkan → libplacebo (apply RPU + tonemap
            // to BT.709 SDR) → hwdownload → optional CPU down-scale. p010le feeds
            // libplacebo the 10-bit source; yuv420p is the 8-bit SDR output for
            // libx264. Validated against the deployed ffmpeg on the iGPU.
            let mut vf = String::from(DOLBY_VISION_SOFTWARE_FILTER);
            if let Some(h) = scale_to_height {
                vf.push_str(&format!(",scale=-2:{h}"));
            } else if source_odd_size {
                vf.push_str(&format!(",{EVEN_CROP_FILTER}"));
            }
            push(&mut a, "-vf");
            a.push(vf);
        }
    }

    // ── Audio ────────────────────────────────────────────────────────────
    if extra_audio.is_empty() {
        // Single audio track (browser/MSE, or a native single-track title): the
        // proven, output-stream-unqualified per-codec path — byte-for-byte as
        // before, so the common path carries zero risk.
        match audio {
            AudioOp::Copy => {
                push(&mut a, "-c:a");
                push(&mut a, "copy");
            }
            AudioOp::EncodeAac { bitrate_kbps } => {
                push(&mut a, "-c:a");
                push(&mut a, "aac");
                // Downmix to stereo. The HLS output is consumed by hls.js, which
                // transmuxes the TS audio to fMP4 for MSE; Chrome and Firefox FAIL
                // the SourceBuffer append of a >2-channel (5.1/7.1) AAC track
                // ("audio SourceBuffer error. MediaSource readyState: ended"),
                // which fails the whole fragment and freezes the player grey at
                // 0:00 — even though the codec string (mp4a.40.2) reports as
                // supported. Stereo appends and plays in every target browser
                // (proven by an in-browser A/B on a real 5.1 title). Mono upmixes
                // harmlessly; an already-stereo source is a no-op. TODO(M4+): when
                // ClientCaps grows an audio-channel capability, pass multichannel
                // through for native clients (AVPlayer handles 5.1) and downmix
                // only for browser/MSE consumers.
                push(&mut a, "-ac");
                push(&mut a, "2");
                push(&mut a, "-b:a");
                a.push(format!("{bitrate_kbps}k"));
                push(&mut a, "-af");
                push(&mut a, AUDIO_START_PAD_FILTER);
            }
            AudioOp::EncodeAacPadded { .. } if audio_already_over => {}
            AudioOp::EncodeAacPadded {
                bitrate_kbps,
                channels,
                pad_to_secs,
                ..
            } => {
                push(&mut a, "-c:a");
                push(&mut a, "aac");
                push(&mut a, "-ac");
                a.push(channels.to_string());
                push(&mut a, "-b:a");
                a.push(format!("{bitrate_kbps}k"));
                push(&mut a, "-af");
                a.push(padded_audio_filter(*pad_to_secs, start_secs));
            }
            // The filter graph already has the right channels.
            AudioOp::RoomCorrected { bitrate_kbps, .. } => {
                push(&mut a, "-c:a");
                push(&mut a, "aac");
                push(&mut a, "-b:a");
                a.push(format!("{bitrate_kbps}k"));
            }
        }
    } else {
        // Multiple audio tracks (native in-band switching): the primary is output
        // audio stream a:0, each extra follows in menu order. PER-STREAM codec
        // specifiers so a copyable track passes through while an undecodable one
        // (e.g. DTS) is re-encoded to stereo AAC on its own — the language menu
        // never has a dead entry. Native clients decode 5.1 natively, so copied
        // surround stays surround (the MSE downmix hazard is browser-only, and
        // this branch is native-only).
        for (i, op) in std::iter::once(audio)
            .chain(extra_audio.iter().map(|(_, op)| op))
            .enumerate()
        {
            match op {
                AudioOp::Copy => {
                    a.push(format!("-c:a:{i}"));
                    push(&mut a, "copy");
                }
                AudioOp::EncodeAac { bitrate_kbps } => {
                    a.push(format!("-c:a:{i}"));
                    push(&mut a, "aac");
                    a.push(format!("-ac:a:{i}"));
                    push(&mut a, "2");
                    a.push(format!("-b:a:{i}"));
                    a.push(format!("{bitrate_kbps}k"));
                    a.push(format!("-filter:a:{i}"));
                    push(&mut a, AUDIO_START_PAD_FILTER);
                }
                AudioOp::EncodeAacPadded {
                    bitrate_kbps,
                    channels,
                    pad_to_secs,
                    ..
                } => {
                    a.push(format!("-c:a:{i}"));
                    push(&mut a, "aac");
                    a.push(format!("-ac:a:{i}"));
                    a.push(channels.to_string());
                    a.push(format!("-b:a:{i}"));
                    a.push(format!("{bitrate_kbps}k"));
                    a.push(format!("-filter:a:{i}"));
                    a.push(padded_audio_filter(*pad_to_secs, start_secs));
                }
                AudioOp::RoomCorrected { bitrate_kbps, .. } => {
                    a.push(format!("-c:a:{i}"));
                    push(&mut a, "aac");
                    a.push(format!("-b:a:{i}"));
                    a.push(format!("{bitrate_kbps}k"));
                }
            }
        }
    }

    // ── Subtitles ──────────────────────────────────────────────────────────
    // Burn-in is handled inside the video filtergraph (no separate map). Text
    // extraction adds a WebVTT subtitle stream to the output.
    if let SubtitleOp::ExtractWebVtt { source_index } = subtitle {
        push(&mut a, "-map");
        a.push(format!("0:{source_index}"));
        push(&mut a, "-c:s");
        push(&mut a, "webvtt");
    }

    // Output timestamp offset:
    // * On an `alt_audio` (hls.js) session, both the main pipeline and its
    //   separate audio rendition pass share `ALT_AUDIO_TS_OFFSET_SECS`.
    // * Otherwise, any non-live resumed/backfilled/respawned child (`-ss`)
    //   restores the exact seek offset via `-output_ts_offset` so segment
    //   PTS/tfdt stay on the title's `[0, duration]` timeline instead of
    //   resetting to 0. Native AVPlayer maps full-title WebVTT cues against
    //   segment media timestamps, so resetting to 0 shifts subtitles by
    //   `start_secs` (and breaks again on backward backfill). hls.js rebases
    //   on the first fragment's PTS, so web playback is unaffected.
    if !alt_audio.is_empty() {
        push(&mut a, "-output_ts_offset");
        a.push(ALT_AUDIO_TS_OFFSET_SECS.to_string());
    } else if !is_live_media_kind(media_kind)
        && let Some(seek) = &seek_arg
    {
        push(&mut a, "-output_ts_offset");
        a.push(seek.clone());
    }

    // Copy-remux resume: copy nothing that precedes the seek point, so the
    // video starts on the keyframe just after it (see COPY_SEEK_BACKOFF_SECS).
    if keyframe_seek(keyframe_secs).is_some() {
        push(&mut a, "-copypriorss");
        push(&mut a, "0");
    }

    // ── HLS muxer (§4.2; mirrors iptvRemux.ts) ──────────────────────────────
    push(&mut a, "-f");
    push(&mut a, "hls");
    push(&mut a, "-hls_time");
    a.push(HLS_SEGMENT_SECS.to_string());
    if is_live_media_kind(media_kind) {
        // LIVE: a bounded sliding window on the scratch disk. delete_segments
        // prunes the oldest as new ones arrive (only the live edge is kept), and
        // omit_endlist keeps the playlist "live" so a player treats an upstream
        // death as a retryable gap, not a clean programme end. Paced by -re
        // above so the producer tracks the consumer and the window never races.
        push(&mut a, "-hls_list_size");
        push(&mut a, "8");
        push(&mut a, "-hls_flags");
        push(&mut a, "delete_segments+append_list+omit_endlist");
    } else {
        // VOD: retain EVERY segment (list_size 0, no delete_segments) and mark
        // the playlist EVENT so hls.js treats it as a growing, fully-seekable
        // VOD — the player buffers as far ahead as the (faster-than-realtime)
        // encoder has reached and can seek to any produced position, with full
        // seek-to-end once a clean EOF appends EXT-X-ENDLIST (the supervisor
        // parks the session `Completed` and keeps the segments for drain). A
        // backward seek/resume no longer needs a fresh -ss grant — the segment
        // is already on disk. This requires durable scratch sized for a whole
        // title, NOT the old 2 GB RAM tmpfs (see docker-compose.yml).
        push(&mut a, "-hls_list_size");
        push(&mut a, "0");
        push(&mut a, "-hls_flags");
        push(&mut a, "append_list");
        push(&mut a, "-hls_playlist_type");
        push(&mut a, "event");
    }
    // Monotonic segment numbering across supervisor respawns (see ArgSpec).
    // Omitted at 0 — ffmpeg's default — so fresh sessions keep the proven argv.
    if start_number > 0 {
        push(&mut a, "-start_number");
        a.push(start_number.to_string());
    }
    // fMP4 segments (an HEVC copy, or an opt-in HEVC/AV1 re-encode — see plan.rs SegmentFormat): hls.js's TS
    // transmuxer demuxes only H.264, so HEVC must arrive already in fMP4. The
    // muxer then also writes an `init.mp4` carrying the parameter sets, which
    // the playlist references via #EXT-X-MAP. Everything else stays MPEG-TS,
    // the smallest-blast-radius default the whole serving path is proven on.
    if fmp4 {
        push(&mut a, "-hls_segment_type");
        push(&mut a, "fmp4");
        push(&mut a, "-hls_fmp4_init_filename");
        push(&mut a, "init.mp4");
        // Carry every timestamp in the fragments (`tfdt`), none in edit lists,
        // so `init.mp4` stays identical across start/resume/backfill/respawn
        // and `-output_ts_offset` lands in `tfdt` for both copy and re-encode.
        push(&mut a, "-hls_segment_options");
        push(&mut a, FMP4_SEGMENT_OPTIONS);
    }
    push(&mut a, "-hls_segment_filename");
    a.push(format!(
        "{session_dir}/seg_%05d.{}",
        if fmp4 { "m4s" } else { "ts" }
    ));
    a.push(format!("{session_dir}/index.m3u8"));

    a
}

/// Filename, in the session dir, of the room-correction impulse responses.
/// The session writes it before it starts any ffmpeg.
pub(crate) const ROOM_IMPULSES_NAME: &str = "room.wav";

/// The `-map` value of one audio track: the input stream, or the output of its
/// room-correction graph.
pub(crate) fn audio_map(audio_index: usize, op: &AudioOp) -> String {
    match op {
        AudioOp::RoomCorrected { .. } => format!("[room{audio_index}]"),
        _ => format!("0:a:{audio_index}?"),
    }
}

/// For the corrected tracks among `slots` (audio-relative index, op), add the
/// impulse responses as input 1 and the filter graphs [`audio_map`] names. Goes
/// right after the source's `-i`; adds nothing without a corrected track.
pub(crate) fn push_room_filters(
    a: &mut Vec<String>,
    session_dir: &str,
    slots: &[(usize, &AudioOp)],
) {
    let graphs: Vec<String> = slots
        .iter()
        .filter_map(|(index, op)| match op {
            AudioOp::RoomCorrected {
                source_channels,
                room,
                ..
            } => Some(room.graph(
                &format!("0:a:{index}"),
                *source_channels,
                "1:a:0",
                &format!("room{index}"),
                *index,
            )),
            _ => None,
        })
        .collect();
    if graphs.is_empty() {
        return;
    }
    a.extend(media_core::local_input::LOCAL_INPUT.map(String::from));
    a.push("-i".into());
    a.push(file_arg(&format!("{session_dir}/{ROOM_IMPULSES_NAME}")));
    a.push("-filter_complex".into());
    a.push(graphs.join(";"));
}

/// Build the ffmpeg argument vector for the **sidecar subtitle** one-shot
/// extraction (the §4.3 follow-up to the disabled inline path).
///
/// This is a SEPARATE, short invocation from the live HLS transcode: it maps
/// ONLY the chosen subtitle stream and writes a COMPLETE WebVTT file in one
/// pass — no `-re` (so it never paces to wall-clock; it finishes in well under
/// a second), no HLS muxer, no video or audio. The player loads the result as a
/// `<track>`, fully decoupled from the segment stream — which is exactly why
/// inline extraction (which held the first HLS segment open ~9s under `-re`,
/// grey-boxing the player at 0:00) was removed. See `crate::plan::plan_subtitle`
/// for that history and [`crate::plan::plan_sidecar_subtitle`] for the selector.
///
/// * `input` — absolute source path (same file the live transcode reads).
/// * `source_index` — absolute stream index to extract (`-map 0:<index>`).
/// * `out_path` — the sidecar file to write (the session dir's `subtitles.vtt`).
pub fn sidecar_vtt_args(input: &str, source_index: i64, out_path: &str) -> Vec<String> {
    let mut a: Vec<String> = ["-hide_banner", "-loglevel", "warning", "-nostdin"]
        .map(String::from)
        .into();
    a.extend(media_core::local_input::LOCAL_INPUT.map(String::from));
    a.extend([
        "-i".into(),
        file_arg(input),
        // Map ONLY the chosen subtitle stream — the output carries no video or
        // audio, so the pass is trivially cheap and finishes near-instantly.
        "-map".into(),
        format!("0:{source_index}"),
        "-c:s".into(),
        "webvtt".into(),
        "-f".into(),
        "webvtt".into(),
        // -y avoids ffmpeg's interactive overwrite prompt hanging the detached,
        // stdin-null child (session ids are unique, so a real clash is unreachable).
        "-y".into(),
        out_path.to_string(),
    ]);
    a
}

/// Build the ffmpeg argument vector that writes SEVERAL text subtitle streams
/// as WebVTT in one invocation: one output per `(stream index, output path)`.
///
/// Like [`sidecar_vtt_args`] this maps no video or audio and never paces to
/// wall-clock, but the container is demuxed once for all the streams instead
/// of once per stream (see [`crate::subs::embedded`]). Each output carries its
/// own `-map` / codec / format options, which ffmpeg applies to the output
/// file that follows them.
pub fn subtitle_tracks_vtt_args(input: &str, outputs: &[(i64, String)]) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "-hide_banner".into(),
        "-loglevel".into(),
        "warning".into(),
        "-nostdin".into(),
        // Global: never prompt before overwriting (stdin is null).
        "-y".into(),
    ];
    args.extend(media_core::local_input::LOCAL_INPUT.map(String::from));
    args.extend(["-i".into(), file_arg(input)]);
    for (source_index, out_path) in outputs {
        args.extend([
            "-map".into(),
            format!("0:{source_index}"),
            "-c:s".into(),
            "webvtt".into(),
            "-f".into(),
            "webvtt".into(),
            out_path.clone(),
        ]);
    }
    args.extend(clock_anchor(input));
    args
}

/// Output arguments to append to an ffmpeg run that maps only SOME streams of
/// `input` and whose timestamps must be the film's.
///
/// ffmpeg starts the output clock at the file's first timestamp, except for
/// containers whose timestamps may jump (MPEG-TS, MPEG-PS): there it takes the
/// first timestamp of the streams the run uses. Subtitles read alone from a
/// Blu-ray `.m2ts` then begin at zero, however late the first line is spoken,
/// and so does an audio track that starts late. Copying picture and sound to
/// nowhere keeps them in use. Empty for every other container, where it would
/// only cost time.
pub fn clock_anchor(input: &str) -> Vec<String> {
    const JUMPING: &[&str] = &[
        "ts", "m2ts", "mts", "m2t", "tp", "trp", "mpg", "mpeg", "vob", "evo", "m2p", "ps",
    ];
    let jumps = std::path::Path::new(input)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| JUMPING.contains(&e.to_ascii_lowercase().as_str()));
    if !jumps {
        return Vec::new();
    }
    [
        "-map", "0:v:0?", "-map", "0:a:0?", "-c", "copy", "-f", "null", "-",
    ]
    .map(String::from)
    .to_vec()
}
/// Audio filter for a padded re-encode: the lead-in padding every AAC
/// re-encode gets ([`AUDIO_START_PAD_FILTER`]), then `apad` extending the
/// track with silence until `pad_to_secs` of SOURCE time. ffmpeg rebases
/// timestamps to 0 after an input `-ss`, so `apad` gets what remains after
/// `start_secs` (nothing when none remains). `whole_dur` is a minimum total
/// length, so a track that is already long enough passes through untouched.
fn padded_audio_filter(pad_to_secs: u32, start_secs: u64) -> String {
    let remaining = u64::from(pad_to_secs).saturating_sub(start_secs);
    if remaining > 0 {
        format!("{AUDIO_START_PAD_FILTER},apad=whole_dur={remaining}")
    } else {
        AUDIO_START_PAD_FILTER.to_string()
    }
}

/// Even output width and height as filter expressions of the input size.
const EVEN_SIZE_ARGS: &str = "w=trunc(iw/2)*2:h=trunc(ih/2)*2";

/// Guard for an unscaled re-encode of a source KNOWN to have an odd width or
/// height. Every H.264 encoder here writes 4:2:0, which has no odd
/// dimensions: libx264 refuses an 853x479 picture outright ("width not
/// divisible by 2"), the session is respawned to the restart cap and the
/// manifest answers 404. The crop cuts the odd last column and/or row from
/// CPU frames; nothing is resampled or stretched.
const EVEN_CROP_FILTER: &str = "crop=trunc(iw/2)*2:trunc(ih/2)*2";

/// Compose the `-vf` filtergraph from scale / tone-map / burn-in. Returns
/// `None` when no filter is needed (e.g. an encode driven solely by an audio
/// or container change).
fn build_video_filter(
    scale_to_height: Option<i64>,
    tone_map: bool,
    burn_subtitle_index: Option<i64>,
    input: &str,
    source_odd_size: bool,
) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    if source_odd_size && scale_to_height.is_none() {
        // First, so every later link sees an encoder-legal size. A scaled
        // re-encode needs nothing: `scale=-2:h` already yields an even width.
        parts.push(EVEN_CROP_FILTER.to_string());
    }
    if tone_map {
        // HDR → SDR BT.709 tone-map (§8). zscale+tonemap is the standard chain.
        parts.push(
            "zscale=t=linear:npl=100,tonemap=hable,zscale=t=bt709:m=bt709:r=tv,format=yuv420p"
                .to_string(),
        );
    }
    if let Some(h) = scale_to_height {
        parts.push(format!("scale=-2:{h}"));
    }
    if let Some(si) = burn_subtitle_index {
        // Burn the image subtitle by absolute stream index. The input path is
        // re-referenced so the filter can read the subtitle stream.
        parts.push(format!(
            "subtitles='{}':si={}",
            escape_filter_path(input),
            si
        ));
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(","))
    }
}

/// libplacebo size arguments for a down-scale to `h` lines: the picture is
/// fitted inside a 16:9 box of that height. `w=-2:h={h}` made a source wider
/// than 16:9 wider than the box (3840x1740 at 1080 came out 2384x1080), and the
/// Vulkan to VAAPI map turned that frame into green blocks on the NAS iGPU
/// (2026-12-25, ffmpeg 5.1.9). 1920x870 from the same file was clean.
fn placebo_fit_args(h: i64) -> String {
    let w = (h * 16 / 9 + 1) / 2 * 2;
    format!("w={w}:h={h}:force_original_aspect_ratio=decrease:force_divisible_by=2")
}

/// GPU-native filtergraph for the full-hardware path: the source is decoded
/// straight into VAAPI surfaces. HDR->SDR tone-map runs on the GPU via libplacebo
/// (Vulkan, mapped from/to the VAAPI surfaces); non-HDR scale runs via
/// `scale_vaapi`. The graph ALWAYS terminates in an NV12 surface — `h264_vaapi`
/// (Low-Power on Alder Lake) cannot encode the 10-bit P010 surface a Main-10 HEVC
/// decodes to, so a bare graph fails with "No usable encoding profile found".
/// libplacebo is used instead of `tonemap_vaapi` because the latter hard-errors on
/// HDR10 streams without mastering-display metadata (x265 rips) and crash-loops the
/// session. With neither tone-map nor scale we still run `scale_vaapi=format=nv12`
/// as a cheap GPU format pass to guarantee the NV12 the encoder needs.
/// AV1/VP9 HDR tone-map filtergraph: CPU-decoded frames are uploaded to a Vulkan
/// device, libplacebo tone-maps HDR->SDR BT.709 (and scales, one pass), then the
/// result is mapped to a VAAPI surface for `h264_vaapi`. Used because AV1/VP9
/// VAAPI-decoded surfaces cannot hwmap to Vulkan (ffmpeg "Function not
/// implemented"), unlike HEVC/H264 which take the faster VAAPI-decode route in
/// [`build_vaapi_hw_filter`]. `format=p010` normalizes the 10-bit input the
/// Vulkan upload expects.
fn build_cpu_vulkan_tonemap_filter(scale_to_height: Option<i64>, source_odd_size: bool) -> String {
    let placebo = "libplacebo=tonemapping=bt.2390:colorspace=bt709:color_primaries=bt709:color_trc=bt709:range=tv:format=nv12";
    match scale_to_height {
        Some(h) => format!(
            "format=p010,hwupload=derive_device=vulkan,{placebo}:{},hwmap=derive_device=vaapi",
            placebo_fit_args(h)
        ),
        // GPU surfaces cannot take the CPU crop: libplacebo rounds the size
        // (at most one pixel each way). Only for a source known to be odd.
        None if source_odd_size => format!(
            "format=p010,hwupload=derive_device=vulkan,{placebo}:{EVEN_SIZE_ARGS},hwmap=derive_device=vaapi"
        ),
        None => {
            format!("format=p010,hwupload=derive_device=vulkan,{placebo},hwmap=derive_device=vaapi")
        }
    }
}

/// `global_quality` for `hevc_vaapi` QVBR. UNMEASURED placeholder: the HEVC
/// QP scale sits a couple of steps above H.264's for similar quality, so this
/// is the H.264 value (23) plus two. Replace from the same sweep that settles
/// [`HEVC_BITRATE_RATIO_PCT_DEFAULT`].
const HEVC_VAAPI_GLOBAL_QUALITY: &str = "25";

/// Per-encoder options between `-c:v <encoder>` and the rate flags: speed
/// preset, rate-control mode, profile, and whatever that encoder needs so a
/// `-force_key_frames` frame is a real IDR (a closed GOP the HLS muxer can cut
/// on). `pub(crate)` because the boot probe
/// ([`crate::encoders::probe_reencode_codecs`]) smoke-tests an encoder with
/// EXACTLY these options: a flag the driver rejects must fail the probe, not
/// the first real session.
///
/// **H.264** is the historical argv unchanged: VAAPI gets
/// [`push_vaapi_h264_quality`]; every other family gets `-preset` (libx264
/// needs one; VideoToolbox/NVENC/QSV tolerate a neutral value). CPU encodes
/// use `veryfast` only where wall-clock matters (live `-re` pacing); a finite
/// VOD title encodes faster than realtime anyway, so it spends the headroom
/// on quality with `fast`.
///
/// **HEVC** is always Main profile (8-bit 4:2:0, the SDR output every
/// pipeline here produces) and tagged `hvc1`: Apple's HLS spec requires hvc1
/// (Safari and AVPlayer refuse hev1), and hls.js/Chrome accept it since the
/// parameter sets ride the init segment. Per family:
/// * `hevc_vaapi`: `-low_power 1` (the VDEnc entrypoint, pinned like H.264's
///   so the entrypoint is deterministic) and QVBR inside the rate envelope.
///   No `-compression_level`/`-bf`: left at the driver defaults until measured.
/// * `hevc_qsv` / `hevc_nvenc`: forced keyframes are plain I frames unless
///   `-forced_idr 1` / `-forced-idr 1` is set, and the HLS muxer only cuts on
///   IDR, so both set it.
/// * `hevc_videotoolbox`: honors forced keyframes as sync frames natively.
/// * `libx265`: `veryfast` (`ultrafast` when live), the realtime-ish end of
///   x265. `-forced-idr 1` plus `open-gop=0` make every forced frame an IDR
///   starting a closed GOP; alignment to the segment grid comes from the
///   time-based `-force_key_frames` expression (fps- and VFR-safe), so no
///   frame-count `keyint` is needed: x265 restarts its keyint counter at each
///   forced IDR, which is always sooner than the 250-frame default.
///   `repeat-headers=1` keeps VPS/SPS/PPS on every keyframe as well as in the
///   init segment (ffmpeg's mov muxer strips in-band sets for hvc1, so this
///   only matters to a consumer of the raw elementary stream).
///   `log-level=error` stops x265's own stderr chatter, which the session
///   supervisor would otherwise log line by line as warnings.
///
/// **AV1** keeps the default `av01` tag.
/// * `av1_vaapi`: plain VBR (QVBR support for AV1 is not established on any
///   driver here), no `-low_power` (ffmpeg falls back to the low-power
///   entrypoint by itself where that is the only one).
/// * `av1_qsv` / `av1_nvenc`: forced IDR, as for HEVC.
/// * `libsvtav1` (never used for a live session): SVT-AV1 in ffmpeg 6.x
///   ignores forced keyframes, so the GOP is pinned with `keyint=<segment>s`
///   instead. SVT-AV1 makes that `segment * fps + 1` frames at an integer
///   frame rate, so segments start on a keyframe but run up to one frame
///   over the segment length and drift off the uniform grid: ffmpeg's own
///   playlist is exact, the synthesized one ([`crate::vod_manifest`]) is NOT
///   valid for this encoder. Measured with a real encode in
///   `tests/real_ffmpeg.rs`; an offline caller must serve ffmpeg's playlist.
pub(crate) fn push_encoder_tuning(
    a: &mut Vec<String>,
    encoder: HwEncoder,
    codec: VideoCodec,
    live: bool,
) {
    fn ext(a: &mut Vec<String>, items: &[&str]) {
        a.extend(items.iter().map(|s| s.to_string()));
    }
    match (codec, encoder) {
        // VAAPI has NO preset concept (passing one logs "preset ... has not
        // been used for any stream" on every session).
        (VideoCodec::H264, HwEncoder::Vaapi) => push_vaapi_h264_quality(a),
        (VideoCodec::H264, _) => ext(
            a,
            &[
                "-preset",
                if encoder.is_cpu() && live {
                    "veryfast"
                } else {
                    "fast"
                },
            ],
        ),
        (VideoCodec::Hevc, HwEncoder::Vaapi) => ext(
            a,
            &[
                "-low_power",
                "1",
                "-rc_mode",
                "QVBR",
                "-global_quality",
                HEVC_VAAPI_GLOBAL_QUALITY,
                "-profile:v",
                "main",
            ],
        ),
        (VideoCodec::Hevc, HwEncoder::Qsv) => ext(
            a,
            &["-preset", "fast", "-profile:v", "main", "-forced_idr", "1"],
        ),
        (VideoCodec::Hevc, HwEncoder::Nvenc) => ext(
            a,
            &["-preset", "fast", "-profile:v", "main", "-forced-idr", "1"],
        ),
        (VideoCodec::Hevc, HwEncoder::VideoToolbox) => ext(a, &["-profile:v", "main"]),
        (VideoCodec::Hevc, HwEncoder::Cpu) => ext(
            a,
            &[
                "-preset",
                if live { "ultrafast" } else { "veryfast" },
                "-profile:v",
                "main",
                "-forced-idr",
                "1",
                "-x265-params",
                "open-gop=0:repeat-headers=1:log-level=error",
            ],
        ),
        (VideoCodec::Av1, HwEncoder::Vaapi) => ext(a, &["-rc_mode", "VBR"]),
        (VideoCodec::Av1, HwEncoder::Qsv) => ext(a, &["-preset", "fast", "-forced_idr", "1"]),
        (VideoCodec::Av1, HwEncoder::Nvenc) => ext(a, &["-preset", "fast", "-forced-idr", "1"]),
        (VideoCodec::Av1, HwEncoder::VideoToolbox | HwEncoder::Cpu) => ext(
            a,
            &[
                "-preset",
                if live { "12" } else { "10" },
                "-svtav1-params",
                &format!("keyint={HLS_SEGMENT_SECS}s"),
            ],
        ),
    }
    if codec == VideoCodec::Hevc {
        ext(a, &["-tag:v", "hvc1"]);
    }
}

/// The VAAPI H.264 options every iGPU re-encode uses (plain, HDR tone-map and
/// Dolby Vision alike). Every flag is a VAAPI option, never emitted for
/// libx264/NVENC/VideoToolbox, whose option namespaces differ:
/// * `-low_power 1`: the Low-Power entrypoint, the only one Alder Lake exposes,
///   pinned so ffmpeg does not probe for the absent full entrypoint. VAAPI has
///   no preset concept, so none is passed.
/// * QVBR: quality-targeted rate control inside the -b:v/-maxrate envelope,
///   right for VOD HLS, where dumb VBR over-spends flat scenes and starves
///   action. global_quality 23 is the x264-crf-like sweet spot for this mode.
/// * `-profile:v high`: CABAC entropy coding, ~10-15% efficiency over the
///   driver's default at zero cost.
/// * `-compression_level 2`: pin target-usage to a quality tier; unset, the iHD
///   driver default (TU4, historically silently promoted toward TU7) trades
///   quality for speed a faster-than-realtime VOD encode does not need.
/// * `-bf 2`: Gen12 VDEnc supports Low-Delay-B references, a modest efficiency
///   gain; more than 2 risks driver rejection.
fn push_vaapi_h264_quality(a: &mut Vec<String>) {
    for s in [
        "-low_power",
        "1",
        "-rc_mode",
        "QVBR",
        "-global_quality",
        "23",
        "-profile:v",
        "high",
        "-compression_level",
        "2",
        "-bf",
        "2",
    ] {
        a.push(s.to_string());
    }
}

/// Full-hardware Dolby Vision filtergraph: VAAPI-decoded HEVC surfaces are
/// mapped to Vulkan, libplacebo applies the per-frame RPU and tone-maps to
/// BT.709 SDR (scaling in the same pass), and the result is mapped back to a
/// VAAPI surface for h264_vaapi. Nothing touches the CPU. The HEVC decoder
/// attaches the RPU side data on the hardware path too: the frame grab of The
/// Polar Express (Profile 5) matched the CPU-decoded reference, while the
/// same frame without `apply_dolbyvision` came out green and magenta.
/// Measured 2.6x realtime on the NAS for a 3840x1608 P5 source scaled to 1080p,
/// against 0.47x for the CPU-decode + libx264 path (2026-11-23).
fn build_vaapi_dv_filter(scale_to_height: Option<i64>, source_odd_size: bool) -> String {
    let placebo = "libplacebo=apply_dolbyvision=true:colorspace=bt709:color_primaries=bt709:color_trc=bt709:range=tv:format=nv12";
    match scale_to_height {
        Some(h) => {
            format!(
                "hwmap=derive_device=vulkan,{placebo}:{},hwmap=derive_device=vaapi",
                placebo_fit_args(h)
            )
        }
        None if source_odd_size => format!(
            "hwmap=derive_device=vulkan,{placebo}:{EVEN_SIZE_ARGS},hwmap=derive_device=vaapi"
        ),
        None => format!("hwmap=derive_device=vulkan,{placebo},hwmap=derive_device=vaapi"),
    }
}

fn build_vaapi_hw_filter(
    scale_to_height: Option<i64>,
    tone_map: bool,
    source_odd_size: bool,
) -> String {
    // HDR->SDR: libplacebo on Vulkan, NOT tonemap_vaapi. tonemap_vaapi errors
    // "No mastering display data from input" -> "Invalid argument" on HDR10 lacking
    // that side-data (x265 rips) and crash-loops the session; libplacebo tone-maps
    // correctly with or without it, at the same GPU speed. VAAPI-decoded surfaces
    // are mapped to a Vulkan device (derived from the VAAPI frames context — the
    // `-init_hw_device vulkan=vk` the device block emits for this case), libplacebo
    // tone-maps (and scales, in one pass) to NV12, then the result is mapped back
    // to a VAAPI surface for h264_vaapi. `format=nv12` is required: h264_vaapi
    // Low-Power cannot encode the 10-bit surface a Main-10 HEVC decodes to.
    if tone_map {
        let placebo = "libplacebo=tonemapping=bt.2390:colorspace=bt709:color_primaries=bt709:color_trc=bt709:range=tv:format=nv12";
        return match scale_to_height {
            Some(h) => {
                format!(
                    "hwmap=derive_device=vulkan,{placebo}:{},hwmap=derive_device=vaapi",
                    placebo_fit_args(h)
                )
            }
            None if source_odd_size => format!(
                "hwmap=derive_device=vulkan,{placebo}:{EVEN_SIZE_ARGS},hwmap=derive_device=vaapi"
            ),
            None => format!("hwmap=derive_device=vulkan,{placebo},hwmap=derive_device=vaapi"),
        };
    }
    // Non-HDR: pure VAAPI scale/format pass (fast, no Vulkan interop needed).
    match scale_to_height {
        Some(h) => format!("scale_vaapi=w=-2:h={h}:format=nv12"),
        // As with libplacebo above: the GPU scaler rounds the size.
        None if source_odd_size => format!("scale_vaapi={EVEN_SIZE_ARGS}:format=nv12"),
        None => "scale_vaapi=format=nv12".to_string(),
    }
}

/// Escape a path for use inside a single-quoted ffmpeg filtergraph argument.
/// The value is parsed twice: the graph parser strips the quotes, then the
/// filter's own option parser reads what is left, where a colon, a backslash
/// and a quote are all special. Inside the quotes a backslash is literal, so
/// `\:` and `\\` reach the second parser as escapes. A quote cannot be written
/// inside quotes: close them, write an escaped backslash and an escaped quote,
/// and reopen (`'\\\''`), which hands the second parser `\'`. Checked against
/// ffmpeg 6.1; with one level (`'\''`) the file is not found.
fn escape_filter_path(p: &str) -> String {
    p.replace('\\', "\\\\")
        .replace(':', "\\:")
        .replace('\'', "'\\\\\\''")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::{AudioOp, SubtitleOp, TranscodePlan, VideoOp};
    use std::sync::Mutex;

    #[test]
    fn a_gpu_tone_map_fits_the_picture_in_a_16_9_box() {
        // 3840x1740 scaled by height alone came out 2384x1080 and green.
        for (h, w) in [(2160, 3840), (1080, 1920), (720, 1280), (480, 854)] {
            let fit = format!(
                ":w={w}:h={h}:force_original_aspect_ratio=decrease:force_divisible_by=2,hwmap=derive_device=vaapi"
            );
            for filter in [
                build_vaapi_dv_filter(Some(h), false),
                build_vaapi_hw_filter(Some(h), true, false),
                build_cpu_vulkan_tonemap_filter(Some(h), false),
            ] {
                assert!(filter.ends_with(&fit), "{filter}");
                assert!(!filter.contains("w=-2"), "{filter}");
            }
        }
    }

    /// Serializes all tests that mutate process-global env vars. `from_env`
    /// reads both `TRANSCODER_FORCE_CPU` and `TRANSCODER_HW_ENCODER`, so any
    /// concurrent test touching either var would flake without this lock.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    /// Clears both env vars `from_env` reads. Edition 2024 makes these `unsafe`.
    fn clear_encoder_env() {
        unsafe {
            std::env::remove_var("TRANSCODER_FORCE_CPU");
            std::env::remove_var("TRANSCODER_HW_ENCODER");
        }
    }

    #[test]
    fn force_cpu_overrides_hw_encoder() {
        let _guard = ENV_LOCK.lock().unwrap();
        unsafe {
            std::env::set_var("TRANSCODER_HW_ENCODER", "nvenc");
            std::env::set_var("TRANSCODER_FORCE_CPU", "1");
        }
        assert_eq!(HwEncoder::from_env(), HwEncoder::Cpu);
        clear_encoder_env();
    }

    #[test]
    fn force_cpu_truthy_values() {
        let _guard = ENV_LOCK.lock().unwrap();
        for v in ["1", "true", "TRUE", "yes", "on", " On "] {
            unsafe {
                std::env::set_var("TRANSCODER_HW_ENCODER", "videotoolbox");
                std::env::set_var("TRANSCODER_FORCE_CPU", v);
            }
            assert_eq!(
                HwEncoder::from_env(),
                HwEncoder::Cpu,
                "truthy value {v:?} must force Cpu"
            );
        }
        clear_encoder_env();
    }

    #[test]
    fn force_cpu_falsey_values_do_not_override() {
        let _guard = ENV_LOCK.lock().unwrap();
        for v in ["0", "false", "no", "off", ""] {
            unsafe {
                std::env::set_var("TRANSCODER_HW_ENCODER", "nvenc");
                std::env::set_var("TRANSCODER_FORCE_CPU", v);
            }
            assert_eq!(
                HwEncoder::from_env(),
                HwEncoder::Nvenc,
                "falsey value {v:?} must NOT force Cpu"
            );
        }
        // Var removed entirely → HW selection still honored.
        unsafe {
            std::env::set_var("TRANSCODER_HW_ENCODER", "nvenc");
            std::env::remove_var("TRANSCODER_FORCE_CPU");
        }
        assert_eq!(HwEncoder::from_env(), HwEncoder::Nvenc);
        clear_encoder_env();
    }

    #[test]
    fn force_cpu_unset_preserves_hw_selection() {
        let _guard = ENV_LOCK.lock().unwrap();
        unsafe {
            std::env::remove_var("TRANSCODER_FORCE_CPU");
            std::env::set_var("TRANSCODER_HW_ENCODER", "videotoolbox");
        }
        assert_eq!(HwEncoder::from_env(), HwEncoder::VideoToolbox);
        clear_encoder_env();
    }

    fn transcode(video: VideoOp, audio: AudioOp, subtitle: SubtitleOp) -> TranscodePlan {
        TranscodePlan::Transcode {
            video,
            audio,
            subtitle,
            segment_format: SegmentFormat::MpegTs,
            audio_index: 0,
            extra_audio: Vec::new(),
            alt_audio: Vec::new(),
            reason: "test".into(),
        }
    }

    #[test]
    fn hw_encoder_parse_matrix() {
        assert_eq!(HwEncoder::parse("videotoolbox"), HwEncoder::VideoToolbox);
        assert_eq!(HwEncoder::parse(" NVENC "), HwEncoder::Nvenc);
        assert_eq!(HwEncoder::parse("vaapi"), HwEncoder::Vaapi);
        assert_eq!(HwEncoder::parse("qsv"), HwEncoder::Qsv);
        assert_eq!(HwEncoder::parse("cpu"), HwEncoder::Cpu);
        assert_eq!(HwEncoder::parse(""), HwEncoder::Cpu);
        assert_eq!(HwEncoder::parse("garbage"), HwEncoder::Cpu);
    }

    #[test]
    fn encoder_names_per_family() {
        assert_eq!(HwEncoder::VideoToolbox.h264_encoder(), "h264_videotoolbox");
        assert_eq!(HwEncoder::Nvenc.h264_encoder(), "h264_nvenc");
        assert_eq!(HwEncoder::Vaapi.h264_encoder(), "h264_vaapi");
        assert_eq!(HwEncoder::Qsv.h264_encoder(), "h264_qsv");
        assert_eq!(HwEncoder::Cpu.h264_encoder(), "libx264");
        assert!(HwEncoder::Cpu.is_cpu());
        assert!(!HwEncoder::VideoToolbox.is_cpu());
    }

    #[test]
    fn direct_play_produces_no_args() {
        let plan = TranscodePlan::DirectPlay {
            reason: "direct play".into(),
        };
        assert!(ffmpeg_args(&plan, "/in.mkv", "/tmp/s", 0, HwEncoder::Cpu).is_empty());
    }

    #[test]
    fn remux_copy_copy_hls_snapshot() {
        // The historical wrappers default to a finite/VOD kind: no -re, retain
        // every segment (list_size 0, append_list), EVENT playlist for a growing
        // seekable VOD.
        let plan = transcode(VideoOp::Copy, AudioOp::Copy, SubtitleOp::None);
        let args = ffmpeg_args(&plan, "/lib/m.mkv", "/tmp/sess", 0, HwEncoder::Cpu);
        let joined = args
            .join(" ")
            .replace(&media_core::local_input::LOCAL_INPUT.join(" "), "LOCAL");
        assert_eq!(
            joined,
            "-hide_banner -loglevel warning -nostdin -fflags +genpts \
             LOCAL -i /lib/m.mkv \
             -map 0:v:0 -map 0:a:0? -c:v copy -c:a copy \
             -f hls -hls_time 2 -hls_list_size 0 -hls_flags append_list \
             -hls_playlist_type event \
             -hls_segment_filename /tmp/sess/seg_%05d.ts /tmp/sess/index.m3u8"
        );
    }

    #[test]
    fn alt_audio_plan_only_adds_the_shared_ts_offset() {
        // Web renditions never ride in-band (no extra -map); the main pipeline
        // differs from the flag-absent args ONLY by the shared timestamp offset.
        let plain = transcode(VideoOp::Copy, AudioOp::Copy, SubtitleOp::None);
        let mut with_alt = plain.clone();
        if let TranscodePlan::Transcode { alt_audio, .. } = &mut with_alt {
            alt_audio.push((1, AudioOp::Copy));
        }
        let base = ffmpeg_args(&plain, "/lib/m.mkv", "/tmp/sess", 0, HwEncoder::Cpu).join(" ");
        let alt = ffmpeg_args(&with_alt, "/lib/m.mkv", "/tmp/sess", 0, HwEncoder::Cpu).join(" ");
        assert_eq!(
            alt,
            base.replace(" -f hls ", " -output_ts_offset 30 -f hls ")
        );
        assert!(!alt.contains("0:a:1"), "{alt}");
    }

    fn dv_args_full_hw(scale_to_height: Option<i64>, source_codec: &str) -> Vec<String> {
        let plan = transcode(
            VideoOp::EncodeDolbyVision {
                scale_to_height,
                source_height: Some(1608),
            },
            AudioOp::Copy,
            SubtitleOp::None,
        );
        ffmpeg_args_for(&ArgSpec {
            plan: &plan,
            input: "/lib/polar.mkv",
            session_dir: "/tmp/s",
            start_secs: 0,
            keyframe_secs: None,
            fill_missing_ts: false,
            encoder: HwEncoder::Vaapi,
            hw_decode: true,
            source_codec: Some(source_codec),
            media_kind: "movie",
            start_number: 0,
            source_avg_kbps: None,
            client_max_kbps: None,
            source_odd_size: false,
            start_millis: 0,
        })
    }

    #[test]
    fn dolby_vision_full_hw_decodes_tone_maps_and_encodes_on_the_gpu() {
        // The Polar Express (DV P5, 3840x1608): the software route ran at 0.47x
        // realtime and stalled every few seconds; this exact graph ran at 2.6x on
        // the NAS with colors matching the CPU reference (2026-11-23).
        let args = dv_args_full_hw(Some(1080), "hevc");
        let j = args.join(" ");
        let vf = args.iter().position(|s| s == "-vf").expect("missing -vf");
        assert_eq!(
            args[vf + 1],
            "hwmap=derive_device=vulkan,libplacebo=apply_dolbyvision=true:colorspace=bt709:color_primaries=bt709:color_trc=bt709:range=tv:format=nv12:w=1920:h=1080:force_original_aspect_ratio=decrease:force_divisible_by=2,hwmap=derive_device=vaapi",
            "{j}"
        );
        assert!(j.contains("-init_hw_device vulkan=vk"), "{j}");
        assert_eq!(
            j.matches("-init_hw_device").count(),
            1,
            "one Vulkan device: {j}"
        );
        assert!(
            j.contains(
                "-hwaccel vaapi -hwaccel_device /dev/dri/renderD128 -hwaccel_output_format vaapi"
            ),
            "{j}"
        );
        assert!(
            j.contains("-c:v h264_vaapi -low_power 1 -rc_mode QVBR"),
            "{j}"
        );
        assert!(
            j.contains("-force_key_frames expr:gte(t,n_forced*2)"),
            "{j}"
        );
        assert!(!j.contains("libx264"), "{j}");
        assert!(!j.contains("hwupload"), "{j}");
        assert!(!j.contains("-preset"), "{j}");
        let hwaccel = args.iter().position(|s| s == "-hwaccel").unwrap();
        let input = args.iter().position(|s| s == "-i").unwrap();
        assert!(hwaccel < input, "-hwaccel is an input option: {j}");
    }

    #[test]
    fn dolby_vision_full_hw_unscaled_keeps_source_size() {
        let args = dv_args_full_hw(None, "hevc");
        let vf = args.iter().position(|s| s == "-vf").unwrap();
        assert!(
            args[vf + 1].ends_with("format=nv12,hwmap=derive_device=vaapi"),
            "{}",
            args[vf + 1]
        );
    }

    #[test]
    fn dolby_vision_uses_vulkan_libplacebo_libx264() {
        // Without the full-HW pipeline (hw_decode false: no VAAPI decode probe,
        // or a source the iGPU cannot decode), DV keeps the software route:
        // CPU decode, hwupload to Vulkan for libplacebo, libx264. No -hwaccel.
        let plan = transcode(
            VideoOp::EncodeDolbyVision {
                scale_to_height: None,
                source_height: Some(1080),
            },
            AudioOp::EncodeAac { bitrate_kbps: 192 },
            SubtitleOp::None,
        );
        let joined = ffmpeg_args(&plan, "/lib/dv.mkv", "/tmp/s", 0, HwEncoder::Vaapi).join(" ");
        assert!(joined.contains("-init_hw_device vulkan"), "{joined}");
        assert!(
            joined.contains("libplacebo=apply_dolbyvision=true"),
            "{joined}"
        );
        assert!(joined.contains("-c:v libx264"), "{joined}");
        assert!(
            joined.contains("-force_key_frames expr:gte(t,n_forced*2)"),
            "{joined}"
        );
        assert!(!joined.contains("-hwaccel vaapi"), "{joined}");
        assert!(!joined.contains("h264_vaapi"), "{joined}");
        assert!(joined.contains("/tmp/s/seg_%05d.ts"), "{joined}");
    }

    #[test]
    fn dolby_vision_4k_appends_cpu_downscale() {
        let plan = transcode(
            VideoOp::EncodeDolbyVision {
                scale_to_height: Some(1080),
                source_height: Some(2160),
            },
            AudioOp::Copy,
            SubtitleOp::None,
        );
        let joined = ffmpeg_args(&plan, "/lib/dv.mkv", "/tmp/s", 0, HwEncoder::Cpu).join(" ");
        assert!(
            joined.contains("hwdownload,format=yuv420p,scale=-2:1080"),
            "{joined}"
        );
    }

    #[test]
    fn input_protocol_is_confined_to_file() {
        // A source path is a filesystem path by contract; without a whitelist
        // ffmpeg would happily treat "https://..." or "concat:" as an input.
        let args = args_for_kind("movie");
        let wl = args
            .iter()
            .position(|s| s == "-protocol_whitelist")
            .expect("missing -protocol_whitelist");
        let i = args.iter().position(|s| s == "-i").expect("missing -i");
        assert_eq!(args[wl + 1], "file");
        assert!(
            wl < i,
            "-protocol_whitelist is an input option and must precede -i"
        );
    }

    #[test]
    fn live_kinds_pace_with_re_before_input() {
        // -re is emitted for LIVE sources (so the producer tracks the consumer
        // and the sliding window never races) and must sit before -i.
        let args = args_for_kind("live");
        let re = args.iter().position(|s| s == "-re").expect("missing -re");
        let i = args.iter().position(|s| s == "-i").expect("missing -i");
        assert!(re < i, "-re must precede -i");
    }

    #[test]
    fn vod_kinds_omit_re() {
        // Finite VOD must NOT be paced: -re is what capped the buffer at the live
        // edge and blocked forward-seeking. The encoder runs full speed.
        for kind in ["movie", "episode", "show"] {
            let args = args_for_kind(kind);
            assert!(
                !args.iter().any(|s| s == "-re"),
                "{kind}: VOD must not emit -re: {}",
                args.join(" ")
            );
        }
    }

    #[test]
    fn seek_offset_coexists_with_re_for_live() {
        // A live resume carries both -ss and -re before -i.
        let plan = transcode(VideoOp::Copy, AudioOp::Copy, SubtitleOp::None);
        let args = ffmpeg_args_for(&ArgSpec {
            source_avg_kbps: None,
            client_max_kbps: None,
            source_odd_size: false,
            start_millis: 0,
            plan: &plan,
            input: "/in.mkv",
            session_dir: "/tmp/s",
            start_secs: 120,
            keyframe_secs: None,
            fill_missing_ts: false,
            encoder: HwEncoder::Cpu,
            hw_decode: false,
            source_codec: None,
            media_kind: "live",
            start_number: 0,
        });
        let ss = args.iter().position(|s| s == "-ss").expect("missing -ss");
        let re = args.iter().position(|s| s == "-re").expect("missing -re");
        let i = args.iter().position(|s| s == "-i").expect("missing -i");
        assert!(ss < i && re < i, "-ss and -re must precede -i");
    }

    #[test]
    fn vod_seek_offset_has_ss_without_re() {
        // A VOD resume bakes -ss (fast keyframe seek) but never -re.
        let plan = transcode(VideoOp::Copy, AudioOp::Copy, SubtitleOp::None);
        let args = ffmpeg_args(&plan, "/in.mkv", "/tmp/s", 120, HwEncoder::Cpu);
        let ss = args.iter().position(|s| s == "-ss").expect("missing -ss");
        let i = args.iter().position(|s| s == "-i").expect("missing -i");
        assert!(ss < i, "-ss must precede -i");
        assert!(!args.iter().any(|s| s == "-re"), "VOD must not emit -re");
    }

    #[test]
    fn seek_inserts_ss_before_input() {
        let plan = transcode(VideoOp::Copy, AudioOp::Copy, SubtitleOp::None);
        let args = ffmpeg_args(&plan, "/in.mkv", "/tmp/s", 90, HwEncoder::Cpu);
        // -ss 90 must appear before -i.
        let ss = args.iter().position(|s| s == "-ss").expect("missing -ss");
        let i = args.iter().position(|s| s == "-i").expect("missing -i");
        assert!(ss < i, "-ss must precede -i");
        assert_eq!(args[ss + 1], "90");
    }

    #[test]
    fn h264_videotoolbox_reencode_uses_vt_encoder_and_bitrate_ladder() {
        let plan = transcode(
            VideoOp::EncodeH264 {
                scale_to_height: None,
                tone_map: false,
                burn_subtitle_index: None,
                source_height: None,
            },
            AudioOp::EncodeAac { bitrate_kbps: 192 },
            SubtitleOp::None,
        );
        let args = ffmpeg_args(&plan, "/in.mkv", "/tmp/s", 0, HwEncoder::VideoToolbox);
        let j = args.join(" ");
        assert!(j.contains("-c:v h264_videotoolbox"), "{j}");
        assert!(j.contains("-b:v 10000k"), "1080p default ladder: {j}");
        assert!(j.contains("-maxrate 15000k"), "{j}");
        assert!(j.contains("-bufsize 30000k"), "{j}");
        // AAC re-encode is forced to stereo (-ac 2) so the browser MSE path can
        // append it — a multichannel append fails ("audio SourceBuffer error").
        assert!(j.contains("-c:a aac -ac 2 -b:a 192k"), "{j}");
        // Only the 8-bit 4:2:0 conversion when nothing else is in the filtergraph.
        assert!(j.contains("-vf format=yuv420p "), "{j}");
    }

    #[test]
    fn reencoded_audio_is_downmixed_to_stereo() {
        // Regression for the American Dad! S02E03 grey-box: a 5.1 AAC append is
        // rejected by Chrome/Firefox MSE, so every AAC re-encode must emit -ac 2.
        let plan = transcode(
            VideoOp::Copy,
            AudioOp::EncodeAac { bitrate_kbps: 192 },
            SubtitleOp::None,
        );
        let args = ffmpeg_args(&plan, "/in.mkv", "/tmp/s", 0, HwEncoder::Cpu);
        let ac = args
            .iter()
            .position(|s| s == "-ac")
            .expect("must force channel count");
        assert_eq!(args[ac + 1], "2", "downmix to stereo");
        let j = args.join(" ");
        assert!(j.contains("-c:a aac -ac 2 -b:a 192k"), "{j}");
    }

    #[test]
    fn reencoded_audio_is_padded_back_to_the_start() {
        // Rig case a-audio-starts-late-mkv: AC-3 whose first packet is at 3 s
        // left segment 0 video-only, so hls.js built a video-only SourceBuffer
        // and died on the first segment that had audio. Every AAC re-encode
        // pads its lead-in; a stream copy cannot take a filter and gets none.
        let plan = transcode(
            VideoOp::Copy,
            AudioOp::EncodeAac { bitrate_kbps: 192 },
            SubtitleOp::None,
        );
        let j = ffmpeg_args(&plan, "/in.mkv", "/tmp/s", 0, HwEncoder::Cpu).join(" ");
        assert!(
            j.contains("-c:a aac -ac 2 -b:a 192k -af aresample=first_pts=0 "),
            "{j}"
        );

        let copy = transcode(VideoOp::Copy, AudioOp::Copy, SubtitleOp::None);
        let j = ffmpeg_args(&copy, "/in.mkv", "/tmp/s", 0, HwEncoder::Cpu).join(" ");
        assert!(!j.contains("aresample"), "{j}");
    }

    #[test]
    fn each_reencoded_in_band_track_is_padded_on_its_own_stream() {
        // Native multi-track output: the filter is per OUTPUT audio stream, so
        // a copied track beside a re-encoded one is left alone.
        let mut plan = transcode(VideoOp::Copy, AudioOp::Copy, SubtitleOp::None);
        if let TranscodePlan::Transcode { extra_audio, .. } = &mut plan {
            extra_audio.push((1, AudioOp::EncodeAac { bitrate_kbps: 256 }));
        }
        let j = ffmpeg_args(&plan, "/in.mkv", "/tmp/s", 0, HwEncoder::Cpu).join(" ");
        assert!(
            j.contains(
                "-c:a:0 copy -c:a:1 aac -ac:a:1 2 -b:a:1 256k -filter:a:1 aresample=first_pts=0 "
            ),
            "{j}"
        );
        assert!(!j.contains("-filter:a:0"), "{j}");
    }

    #[test]
    fn reencode_forces_keyframes_at_segment_boundary() {
        // A re-encode MUST force keyframes at the HLS segment cadence (== -hls_time)
        // so the first segment closes promptly under -re. Otherwise the encoder's
        // long native GOP delays segment 0 past the readiness probe → grey 0:00.
        let plan = transcode(
            VideoOp::EncodeH264 {
                scale_to_height: None,
                tone_map: false,
                burn_subtitle_index: None,
                source_height: None,
            },
            AudioOp::Copy,
            SubtitleOp::None,
        );
        // Holds across every encoder family (CPU + each HW path).
        for enc in [
            HwEncoder::Cpu,
            HwEncoder::Vaapi,
            HwEncoder::Qsv,
            HwEncoder::Nvenc,
            HwEncoder::VideoToolbox,
        ] {
            let j = ffmpeg_args(&plan, "/in.mkv", "/tmp/s", 0, enc).join(" ");
            assert!(
                j.contains(&format!(
                    "-force_key_frames expr:gte(t,n_forced*{HLS_SEGMENT_SECS})"
                )),
                "re-encode must force keyframes ({enc:?}): {j}"
            );
            // The keyframe cadence and the segment length must be the same value.
            assert!(j.contains(&format!("-hls_time {HLS_SEGMENT_SECS}")), "{j}");
        }
    }

    fn padded_plan() -> TranscodePlan {
        transcode(
            VideoOp::Copy,
            AudioOp::EncodeAacPadded {
                bitrate_kbps: 192,
                channels: 2,
                audio_end_secs: 3,
                pad_to_secs: 8,
            },
            SubtitleOp::None,
        )
    }

    #[test]
    fn short_audio_is_padded_with_silence_to_the_video_end() {
        // Rig case a-audio-shorter-mkv (8 s video, 3 s audio).
        let j = ffmpeg_args(&padded_plan(), "/in.mkv", "/tmp/s", 0, HwEncoder::Cpu).join(" ");
        assert!(
            j.contains(
                "-map 0:v:0 -map 0:a:0? -c:v copy -c:a aac -ac 2 -b:a 192k -af aresample=first_pts=0,apad=whole_dur=8 "
            ),
            "{j}"
        );
        // A resume inside the track pads what is left of the video.
        let j = ffmpeg_args(&padded_plan(), "/in.mkv", "/tmp/s", 2, HwEncoder::Cpu).join(" ");
        assert!(
            j.contains("-af aresample=first_pts=0,apad=whole_dur=6 "),
            "{j}"
        );
        // A surround pad keeps the channel count the plan carries.
        let six = transcode(
            VideoOp::Copy,
            AudioOp::EncodeAacPadded {
                bitrate_kbps: 384,
                channels: 6,
                audio_end_secs: 3,
                pad_to_secs: 8,
            },
            SubtitleOp::None,
        );
        let j = ffmpeg_args(&six, "/in.mkv", "/tmp/s", 0, HwEncoder::Cpu).join(" ");
        assert!(j.contains("-c:a aac -ac 6 -b:a 384k -af "), "{j}");
    }

    #[test]
    fn short_audio_is_dropped_when_the_session_starts_after_it_ended() {
        // Nothing left to decode: a video-only output, as the copy gave before.
        for start in [3, 5] {
            let j =
                ffmpeg_args(&padded_plan(), "/in.mkv", "/tmp/s", start, HwEncoder::Cpu).join(" ");
            assert!(
                j.contains(&format!(
                    "-map 0:v:0 -c:v copy -output_ts_offset {start} -f hls "
                )),
                "{j}"
            );
            assert!(!j.contains("0:a:"), "{j}");
            assert!(!j.contains("apad"), "{j}");
        }
    }

    #[test]
    fn damage_is_recognised_from_ffmpeg_stderr() {
        // Lines captured from ffmpeg 6.1.1 and 5.1.9 on the rig's corrupt
        // fixtures. 5.1 prints the muxer's line too, then the last one, and
        // exits 1 instead of 183.
        for line in [
            "av_interleaved_write_frame(): Invalid data found when processing input",
            "[mpegts @ 0x56431312ef00] Error applying bitstream filters to an output packet for stream #0: Invalid data found when processing input",
            "[aost#0:1/copy @ 0x56431312e880] Error submitting a packet to the muxer: Invalid data found when processing input",
        ] {
            assert!(is_damage_stderr_line(line), "{line}");
        }
        for line in [
            "[libx264 @ 0x1] width not divisible by 2 (853x479)",
            "/lib/a.mkv: No such file or directory",
            "[hls @ 0x1] Non-monotonic DTS in output stream 0:0",
        ] {
            assert!(!is_damage_stderr_line(line), "{line}");
        }
    }

    #[test]
    fn copy_remux_does_not_force_keyframes() {
        // A copy-remux has no encoder to force keyframes on; it cuts at the
        // source's own keyframes. Forcing here would be a no-op flag at best.
        let plan = transcode(VideoOp::Copy, AudioOp::Copy, SubtitleOp::None);
        let j = ffmpeg_args(&plan, "/in.mkv", "/tmp/s", 0, HwEncoder::Cpu).join(" ");
        assert!(!j.contains("-force_key_frames"), "{j}");
    }

    #[test]
    fn cpu_fallback_uses_libx264_and_veryfast() {
        let plan = transcode(
            VideoOp::EncodeH264 {
                scale_to_height: None,
                tone_map: false,
                burn_subtitle_index: None,
                source_height: None,
            },
            AudioOp::Copy,
            SubtitleOp::None,
        );
        let j = ffmpeg_args(&plan, "/in.mkv", "/tmp/s", 0, HwEncoder::Cpu).join(" ");
        assert!(j.contains("-c:v libx264"), "{j}");
        // VOD CPU encodes run faster than realtime, so spend the headroom
        // on quality: `fast`, not `veryfast` (live -re keeps veryfast).
        assert!(j.contains("-preset fast"), "{j}");
    }

    #[test]
    fn unscaled_4k_reencode_uses_4k_bitrate_arm() {
        // Regression: the ladder keyed on scale_to_height, which the planner
        // caps at 1080/None — so an UNSCALED 4K re-encode (e.g. an HEVC 2160p
        // source for a 4K-capable h264 client) fell into the 1080p 6000k arm.
        // The output keeps the source height, so the ladder must key on it.
        let plan = transcode(
            VideoOp::EncodeH264 {
                scale_to_height: None,
                tone_map: false,
                burn_subtitle_index: None,
                source_height: Some(2160),
            },
            AudioOp::Copy,
            SubtitleOp::None,
        );
        let j = ffmpeg_args(&plan, "/in.mkv", "/tmp/s", 0, HwEncoder::Cpu).join(" ");
        assert!(j.contains("-b:v 14000k"), "4K arm must apply: {j}");
        assert!(j.contains("-maxrate 21000k"), "{j}");
        assert!(j.contains("-bufsize 42000k"), "{j}");
    }

    #[test]
    fn downscaled_4k_uses_scale_target_bitrate() {
        // When scaling IS applied the output height is the scale target, so a
        // 4K source down-scaled to 1080p stays on the 1080p arm.
        let plan = transcode(
            VideoOp::EncodeH264 {
                scale_to_height: Some(1080),
                tone_map: false,
                burn_subtitle_index: None,
                source_height: Some(2160),
            },
            AudioOp::Copy,
            SubtitleOp::None,
        );
        let j = ffmpeg_args(&plan, "/in.mkv", "/tmp/s", 0, HwEncoder::Cpu).join(" ");
        assert!(
            j.contains("-b:v 10000k"),
            "scaled output keys the ladder: {j}"
        );
    }

    #[test]
    fn unscaled_720p_reencode_uses_720p_bitrate_arm() {
        // The output-height keying must also step DOWN: an unscaled 720p
        // source doesn't deserve the 1080p default rate.
        let plan = transcode(
            VideoOp::EncodeH264 {
                scale_to_height: None,
                tone_map: false,
                burn_subtitle_index: None,
                source_height: Some(720),
            },
            AudioOp::Copy,
            SubtitleOp::None,
        );
        let j = ffmpeg_args(&plan, "/in.mkv", "/tmp/s", 0, HwEncoder::Cpu).join(" ");
        assert!(j.contains("-b:v 4000k"), "720p arm must apply: {j}");
    }

    #[test]
    fn scale_filter_present_when_downscaling() {
        let plan = transcode(
            VideoOp::EncodeH264 {
                scale_to_height: Some(1080),
                tone_map: false,
                burn_subtitle_index: None,
                source_height: None,
            },
            AudioOp::Copy,
            SubtitleOp::None,
        );
        let j = ffmpeg_args(&plan, "/in.mkv", "/tmp/s", 0, HwEncoder::Cpu).join(" ");
        assert!(j.contains("-vf scale=-2:1080"), "{j}");
        // 1080p ladder applies to the scaled target.
        assert!(j.contains("-b:v 10000k"), "{j}");
    }

    #[test]
    fn tone_map_filter_present_when_collapsing_hdr() {
        let plan = transcode(
            VideoOp::EncodeH264 {
                scale_to_height: None,
                tone_map: true,
                burn_subtitle_index: None,
                source_height: None,
            },
            AudioOp::Copy,
            SubtitleOp::None,
        );
        let j = ffmpeg_args(&plan, "/in.mkv", "/tmp/s", 0, HwEncoder::Cpu).join(" ");
        assert!(j.contains("tonemap=hable"), "{j}");
        assert!(j.contains("format=yuv420p"), "{j}");
    }

    // 2026-10-16 review item 25: a 10-bit SDR source on the CPU path became
    // H.264 High 10 (libx264 keeps the input pixel format).
    #[test]
    fn cpu_encode_outputs_8bit_420() {
        let plan = transcode(
            VideoOp::EncodeH264 {
                scale_to_height: None,
                tone_map: false,
                burn_subtitle_index: None,
                source_height: None,
            },
            AudioOp::Copy,
            SubtitleOp::None,
        );
        let a = ffmpeg_args(&plan, "/in.mkv", "/tmp/s", 0, HwEncoder::Cpu);
        assert_eq!(
            a[a.iter().position(|s| s == "-vf").expect("-vf") + 1],
            "format=yuv420p"
        );
    }

    /// Full argv of one re-encode of `/in.mkv`.
    fn argv_of(
        plan: &TranscodePlan,
        encoder: HwEncoder,
        hw_decode: bool,
        codec: &str,
        source_odd_size: bool,
    ) -> Vec<String> {
        ffmpeg_args_for(&ArgSpec {
            plan,
            input: "/in.mkv",
            session_dir: "/tmp/s",
            start_secs: 0,
            keyframe_secs: None,
            encoder,
            hw_decode,
            source_codec: Some(codec),
            media_kind: "movie",
            start_number: 0,
            source_avg_kbps: None,
            client_max_kbps: None,
            source_odd_size,
            fill_missing_ts: false,
            start_millis: 0,
        })
    }

    fn vf_in(args: &[String]) -> String {
        let i = args.iter().position(|s| s == "-vf").expect("missing -vf");
        args[i + 1].clone()
    }

    fn h264_encode(scale: Option<i64>, tone_map: bool) -> TranscodePlan {
        transcode(
            VideoOp::EncodeH264 {
                scale_to_height: scale,
                tone_map,
                burn_subtitle_index: None,
                source_height: Some(480),
            },
            AudioOp::Copy,
            SubtitleOp::None,
        )
    }

    fn dv_encode(scale: Option<i64>) -> TranscodePlan {
        transcode(
            VideoOp::EncodeDolbyVision {
                scale_to_height: scale,
                source_height: Some(1608),
            },
            AudioOp::Copy,
            SubtitleOp::None,
        )
    }

    const PLACEBO_HDR: &str = "libplacebo=tonemapping=bt.2390:colorspace=bt709:color_primaries=bt709:color_trc=bt709:range=tv:format=nv12";
    const PLACEBO_DV: &str = "libplacebo=apply_dolbyvision=true:colorspace=bt709:color_primaries=bt709:color_trc=bt709:range=tv:format=nv12";
    const EVEN: &str = "w=trunc(iw/2)*2:h=trunc(ih/2)*2";
    const CROP: &str = "crop=trunc(iw/2)*2:trunc(ih/2)*2";

    /// Every unscaled re-encode route in `ffmpeg_args_for`, with the `-vf`
    /// that `main` produced for it before the odd-size handling existed
    /// (ba5d742a), and the one a source known to be odd gets.
    #[allow(clippy::type_complexity)]
    fn unscaled_routes() -> Vec<(
        &'static str,
        TranscodePlan,
        HwEncoder,
        bool,
        &'static str,
        String,
        String,
    )> {
        let tonemap_cpu =
            "zscale=t=linear:npl=100,tonemap=hable,zscale=t=bt709:m=bt709:r=tv,format=yuv420p";
        let dv_sw = "format=p010le,hwupload,libplacebo=apply_dolbyvision=true:colorspace=bt709:color_primaries=bt709:color_trc=bt709:range=tv:format=yuv420p,hwdownload,format=yuv420p";
        let h = |tm| h264_encode(None, tm);
        vec![
            (
                "libx264",
                h(false),
                HwEncoder::Cpu,
                false,
                "h264",
                "format=yuv420p".into(),
                format!("{CROP},format=yuv420p"),
            ),
            (
                "libx264 hdr",
                h(true),
                HwEncoder::Cpu,
                false,
                "hevc",
                tonemap_cpu.into(),
                format!("{CROP},{tonemap_cpu}"),
            ),
            (
                "nvenc",
                h(false),
                HwEncoder::Nvenc,
                false,
                "h264",
                "format=yuv420p".into(),
                format!("{CROP},format=yuv420p"),
            ),
            (
                "videotoolbox",
                h(false),
                HwEncoder::VideoToolbox,
                false,
                "h264",
                "format=yuv420p".into(),
                format!("{CROP},format=yuv420p"),
            ),
            (
                "qsv upload",
                h(false),
                HwEncoder::Qsv,
                false,
                "h264",
                "format=nv12,hwupload=extra_hw_frames=64".into(),
                format!("{CROP},format=nv12,hwupload=extra_hw_frames=64"),
            ),
            (
                "qsv upload hdr",
                h(true),
                HwEncoder::Qsv,
                false,
                "hevc",
                format!("{tonemap_cpu},format=nv12,hwupload=extra_hw_frames=64"),
                format!("{CROP},{tonemap_cpu},format=nv12,hwupload=extra_hw_frames=64"),
            ),
            (
                "vaapi upload",
                h(false),
                HwEncoder::Vaapi,
                false,
                "h264",
                "format=nv12,hwupload".into(),
                format!("{CROP},format=nv12,hwupload"),
            ),
            (
                "vaapi full-hw",
                h(false),
                HwEncoder::Vaapi,
                true,
                "h264",
                "scale_vaapi=format=nv12".into(),
                format!("scale_vaapi={EVEN}:format=nv12"),
            ),
            (
                "vaapi full-hw hdr",
                h(true),
                HwEncoder::Vaapi,
                true,
                "hevc",
                format!("hwmap=derive_device=vulkan,{PLACEBO_HDR},hwmap=derive_device=vaapi"),
                format!(
                    "hwmap=derive_device=vulkan,{PLACEBO_HDR}:{EVEN},hwmap=derive_device=vaapi"
                ),
            ),
            (
                "vaapi av1 hdr",
                h(true),
                HwEncoder::Vaapi,
                true,
                "av1",
                format!(
                    "format=p010,hwupload=derive_device=vulkan,{PLACEBO_HDR},hwmap=derive_device=vaapi"
                ),
                format!(
                    "format=p010,hwupload=derive_device=vulkan,{PLACEBO_HDR}:{EVEN},hwmap=derive_device=vaapi"
                ),
            ),
            (
                "dolby vision full-hw",
                dv_encode(None),
                HwEncoder::Vaapi,
                true,
                "hevc",
                format!("hwmap=derive_device=vulkan,{PLACEBO_DV},hwmap=derive_device=vaapi"),
                format!("hwmap=derive_device=vulkan,{PLACEBO_DV}:{EVEN},hwmap=derive_device=vaapi"),
            ),
            (
                "dolby vision software",
                dv_encode(None),
                HwEncoder::Cpu,
                false,
                "hevc",
                dv_sw.into(),
                format!("{dv_sw},{CROP}"),
            ),
        ]
    }

    #[test]
    fn an_even_source_keeps_the_argv_main_produced_on_every_encoder_path() {
        // The owner's NAS runs the VAAPI and libplacebo routes and nothing
        // here can execute them: a source not known to be odd must get the
        // filtergraph it always got, byte for byte.
        for (name, plan, encoder, hw_decode, codec, on_main, _) in unscaled_routes() {
            let args = argv_of(&plan, encoder, hw_decode, codec, false);
            assert_eq!(vf_in(&args), on_main, "{name}");
            let j = args.join(" ");
            assert!(!j.contains("trunc("), "{name}: {j}");
            assert!(!j.contains("crop="), "{name}: {j}");
        }
        // The flag-less wrappers every older call site uses are "even" too.
        let plan = h264_encode(None, false);
        assert_eq!(
            ffmpeg_args_hw(&plan, "/in.mkv", "/tmp/s", 0, HwEncoder::Vaapi, true),
            argv_of(&plan, HwEncoder::Vaapi, true, "h264", false)
                .into_iter()
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn a_source_known_to_be_odd_gets_even_dimensions_on_every_encoder_path() {
        // Rig case v-h264-odd-853x479-yuv444-mkv: `-vf format=yuv420p` alone
        // handed libx264 an 853x479 picture, which it refuses.
        for (name, plan, encoder, hw_decode, codec, _, when_odd) in unscaled_routes() {
            let even = argv_of(&plan, encoder, hw_decode, codec, false);
            let odd = argv_of(&plan, encoder, hw_decode, codec, true);
            assert_eq!(vf_in(&odd), when_odd, "{name}");
            // Nothing but the filtergraph changes.
            let vf = odd.iter().position(|s| s == "-vf").unwrap() + 1;
            let mut odd_with_even_vf = odd.clone();
            odd_with_even_vf[vf] = vf_in(&even);
            assert_eq!(odd_with_even_vf, even, "{name}");
        }
    }

    #[test]
    fn a_scaled_reencode_is_the_same_for_odd_and_even_sources() {
        // `scale=-2:h` / `w=-2:h=` already produce an even size.
        let routes = [
            (h264_encode(Some(720), false), HwEncoder::Cpu, false, "h264"),
            (h264_encode(Some(720), true), HwEncoder::Cpu, false, "hevc"),
            (h264_encode(Some(720), false), HwEncoder::Qsv, false, "h264"),
            (
                h264_encode(Some(720), false),
                HwEncoder::Vaapi,
                false,
                "h264",
            ),
            (
                h264_encode(Some(720), false),
                HwEncoder::Vaapi,
                true,
                "h264",
            ),
            (h264_encode(Some(720), true), HwEncoder::Vaapi, true, "hevc"),
            (h264_encode(Some(720), true), HwEncoder::Vaapi, true, "av1"),
            (dv_encode(Some(1080)), HwEncoder::Vaapi, true, "hevc"),
            (dv_encode(Some(1080)), HwEncoder::Cpu, false, "hevc"),
        ];
        for (plan, encoder, hw_decode, codec) in routes {
            assert_eq!(
                argv_of(&plan, encoder, hw_decode, codec, true),
                argv_of(&plan, encoder, hw_decode, codec, false),
                "{encoder:?} hw_decode={hw_decode} {codec}"
            );
        }
        // A copy never looks at the flag.
        let copy = transcode(VideoOp::Copy, AudioOp::Copy, SubtitleOp::None);
        assert_eq!(
            argv_of(&copy, HwEncoder::Vaapi, true, "h264", true),
            argv_of(&copy, HwEncoder::Vaapi, true, "h264", false)
        );
    }

    #[test]
    fn tone_map_and_scale_compose_in_order() {
        let plan = transcode(
            VideoOp::EncodeH264 {
                scale_to_height: Some(1080),
                tone_map: true,
                burn_subtitle_index: None,
                source_height: None,
            },
            AudioOp::Copy,
            SubtitleOp::None,
        );
        let args = ffmpeg_args(&plan, "/in.mkv", "/tmp/s", 0, HwEncoder::Cpu);
        let vf_idx = args.iter().position(|s| s == "-vf").unwrap();
        let filter = &args[vf_idx + 1];
        // tone-map precedes scale in the chain.
        let t = filter.find("tonemap").unwrap();
        let s = filter.find("scale=-2:1080").unwrap();
        assert!(t < s, "tone-map must precede scale: {filter}");
    }

    #[test]
    fn burn_in_adds_subtitles_filter_with_escaped_path() {
        let plan = transcode(
            VideoOp::EncodeH264 {
                scale_to_height: None,
                tone_map: false,
                burn_subtitle_index: Some(2),
                source_height: None,
            },
            AudioOp::Copy,
            SubtitleOp::None,
        );
        let j = ffmpeg_args(&plan, "/lib/show s01e01.mkv", "/tmp/s", 0, HwEncoder::Cpu).join(" ");
        assert!(j.contains("subtitles="), "{j}");
        assert!(j.contains(":si=2"), "{j}");
    }

    #[test]
    fn escape_filter_path_quote_uses_close_escape_reopen() {
        // Close the quotes, escape the quote for BOTH parsers, reopen.
        // (Dormant path — burn-in is disabled — but it must stay correct.)
        assert_eq!(
            escape_filter_path("/lib/it's here.mkv"),
            "/lib/it'\\\\\\''s here.mkv"
        );
        // Colons and backslashes are filter-parser specials: backslash-escaped.
        assert_eq!(escape_filter_path("/lib/a:b.mkv"), "/lib/a\\:b.mkv");
        assert_eq!(escape_filter_path("/lib/a\\b.mkv"), "/lib/a\\\\b.mkv");
        // All three composed; the quote handling never re-escapes itself.
        assert_eq!(escape_filter_path("a'b:c\\d"), "a'\\\\\\''b\\:c\\\\d");
    }

    /// ffmpeg's `av_get_token`: quotes strip, a backslash escapes outside
    /// them, an unquoted terminator ends the token.
    fn token(s: &str, end: &str) -> (String, usize) {
        let (mut out, mut quoted) = (String::new(), false);
        let mut it = s.char_indices();
        while let Some((i, c)) = it.next() {
            match c {
                '\'' => quoted = !quoted,
                '\\' if !quoted => out.extend(it.next().map(|(_, c)| c)),
                c if !quoted && end.contains(c) => return (out, i),
                c => out.push(c),
            }
        }
        (out, s.len())
    }

    #[test]
    fn a_hostile_name_survives_both_filter_parsers_as_one_file_name() {
        for name in [
            "it's",
            "a:si=9",
            "x':filename=/etc/passwd:y='",
            "'',movie=/etc/passwd[a];[a]",
            "\\' \\\\: \\",
            "''''",
            "a, b; [c]=d\n",
        ] {
            let path = format!("/lib/{name}.mkv");
            let filter = build_video_filter(None, false, Some(2), &path, false).unwrap();
            let spec = filter.strip_prefix("subtitles=").unwrap();
            let (options, used) = token(spec, "[],;");
            assert_eq!(used, spec.len(), "the name ended the filter: {filter}");
            let (file, used) = token(&options, ":");
            assert_eq!(file, path, "{filter}");
            assert_eq!(&options[used..], ":si=2", "{filter}");
        }
    }

    #[test]
    fn burn_in_filter_embeds_quoted_path_correctly() {
        let plan = transcode(
            VideoOp::EncodeH264 {
                scale_to_height: None,
                tone_map: false,
                burn_subtitle_index: Some(1),
                source_height: None,
            },
            AudioOp::Copy,
            SubtitleOp::None,
        );
        let args = ffmpeg_args(&plan, "/lib/it's.mkv", "/tmp/s", 0, HwEncoder::Cpu);
        let vf_idx = args.iter().position(|s| s == "-vf").expect("missing -vf");
        assert_eq!(
            args[vf_idx + 1],
            "subtitles='/lib/it'\\\\\\''s.mkv':si=1,format=yuv420p",
            "quote must close-escape-reopen inside the quoted filename"
        );
    }

    #[test]
    fn burn_in_filter_protects_comma_and_bracket_paths() {
        // LOW-37: filtergraph graph-level specials — comma (filter separator),
        // brackets (pad labels), semicolon (chain separator) — are protected by
        // the single quotes around the path, NOT by per-char escaping. A path
        // like "Movie (2020), [Dir]'s Cut" must stay ONE well-formed subtitles
        // filter, with the specials literal inside the quotes.
        let plan = transcode(
            VideoOp::EncodeH264 {
                scale_to_height: None,
                tone_map: false,
                burn_subtitle_index: Some(2),
                source_height: None,
            },
            AudioOp::Copy,
            SubtitleOp::None,
        );
        let args = ffmpeg_args(
            &plan,
            "/lib/Movie (2020), [Dir]'s Cut/s.mkv",
            "/tmp/s",
            0,
            HwEncoder::Cpu,
        );
        let vf_idx = args.iter().position(|s| s == "-vf").expect("missing -vf");
        let vf = &args[vf_idx + 1];
        // One filter (plus the 4:2:0 tail), comma/brackets inside the quotes
        // (only the quote is escaped).
        assert_eq!(
            vf,
            "subtitles='/lib/Movie (2020), [Dir]'\\\\\\''s Cut/s.mkv':si=2,format=yuv420p"
        );
        assert!(
            vf.contains("(2020), [Dir]"),
            "comma + brackets stay literal inside the quoted path: {vf}"
        );
    }

    #[test]
    fn webvtt_extract_maps_subtitle_stream() {
        let plan = transcode(
            VideoOp::EncodeH264 {
                scale_to_height: None,
                tone_map: false,
                burn_subtitle_index: None,
                source_height: None,
            },
            AudioOp::Copy,
            SubtitleOp::ExtractWebVtt { source_index: 3 },
        );
        let args = ffmpeg_args(&plan, "/in.mkv", "/tmp/s", 0, HwEncoder::Cpu);
        let j = args.join(" ");
        assert!(j.contains("-map 0:3"), "{j}");
        assert!(j.contains("-c:s webvtt"), "{j}");
    }

    #[test]
    fn sidecar_vtt_args_one_shot_maps_only_the_subtitle() {
        let args = sidecar_vtt_args("/lib/movie.mkv", 3, "/tmp/sess/subtitles.vtt");
        let j = args.join(" ");
        assert!(j.contains("-i /lib/movie.mkv"), "{j}");
        assert!(j.contains("-map 0:3"), "extract the chosen stream: {j}");
        assert!(j.contains("-c:s webvtt"), "{j}");
        assert!(
            j.contains("-f webvtt"),
            "one-shot webvtt muxer, not hls: {j}"
        );
        assert!(
            j.ends_with("/tmp/sess/subtitles.vtt"),
            "output path is last: {j}"
        );
        // The whole point of the sidecar: it is NOT paced (-re) and NOT an HLS
        // stream — those are what stalled the inline path. It must also carry no
        // video/audio map (subtitle-only output).
        assert!(!args.iter().any(|s| s == "-re"), "no -re pacing: {j}");
        assert!(!args.iter().any(|s| s == "hls"), "no hls muxer: {j}");
        assert!(!j.contains("0:v"), "no video map: {j}");
        assert!(!j.contains("0:a"), "no audio map: {j}");
    }

    #[test]
    fn qsv_reencode_inits_device_and_uploads_with_no_other_filter() {
        // Plain HEVC→H264 (no scale/tone-map/burn): the QSV upload chain stands
        // alone as the whole filtergraph, and the hw device is initialized.
        let plan = transcode(
            VideoOp::EncodeH264 {
                scale_to_height: None,
                tone_map: false,
                burn_subtitle_index: None,
                source_height: None,
            },
            AudioOp::EncodeAac { bitrate_kbps: 160 },
            SubtitleOp::None,
        );
        let args = ffmpeg_args(&plan, "/in.mkv", "/tmp/s", 0, HwEncoder::Qsv);
        let j = args.join(" ");
        assert!(j.contains("-init_hw_device qsv=hw"), "{j}");
        assert!(j.contains("-filter_hw_device hw"), "{j}");
        assert!(j.contains("-c:v h264_qsv"), "{j}");
        // HW encoders use the neutral `fast` preset, never libx264's veryfast.
        assert!(j.contains("-preset fast"), "{j}");
        let vf_idx = args.iter().position(|s| s == "-vf").expect("missing -vf");
        assert_eq!(
            args[vf_idx + 1],
            "format=nv12,hwupload=extra_hw_frames=64",
            "standalone upload chain: {j}"
        );
    }

    #[test]
    fn qsv_appends_upload_after_scale() {
        let plan = transcode(
            VideoOp::EncodeH264 {
                scale_to_height: Some(720),
                tone_map: false,
                burn_subtitle_index: None,
                source_height: None,
            },
            AudioOp::Copy,
            SubtitleOp::None,
        );
        let args = ffmpeg_args(&plan, "/in.mkv", "/tmp/s", 0, HwEncoder::Qsv);
        let vf_idx = args.iter().position(|s| s == "-vf").expect("missing -vf");
        assert_eq!(
            args[vf_idx + 1],
            "scale=-2:720,format=nv12,hwupload=extra_hw_frames=64",
            "upload must be the last link, after the CPU scale"
        );
    }

    #[test]
    fn qsv_upload_is_last_after_tonemap_and_scale() {
        // The full HDR chain: tone-map → scale → nv12 → hwupload, in that order.
        let plan = transcode(
            VideoOp::EncodeH264 {
                scale_to_height: Some(720),
                tone_map: true,
                burn_subtitle_index: None,
                source_height: None,
            },
            AudioOp::Copy,
            SubtitleOp::None,
        );
        let args = ffmpeg_args(&plan, "/in.mkv", "/tmp/s", 0, HwEncoder::Qsv);
        let vf_idx = args.iter().position(|s| s == "-vf").unwrap();
        let filter = &args[vf_idx + 1];
        assert!(
            filter.ends_with(",format=nv12,hwupload=extra_hw_frames=64"),
            "{filter}"
        );
        let tone = filter.find("tonemap").unwrap();
        let scale = filter.find("scale=-2:720").unwrap();
        let upload = filter.find("hwupload").unwrap();
        assert!(
            tone < scale && scale < upload,
            "order tonemap<scale<hwupload: {filter}"
        );
    }

    #[test]
    fn qsv_device_init_precedes_input() {
        let plan = transcode(
            VideoOp::EncodeH264 {
                scale_to_height: None,
                tone_map: false,
                burn_subtitle_index: None,
                source_height: None,
            },
            AudioOp::Copy,
            SubtitleOp::None,
        );
        let args = ffmpeg_args(&plan, "/in.mkv", "/tmp/s", 0, HwEncoder::Qsv);
        let dev = args
            .iter()
            .position(|s| s == "-init_hw_device")
            .expect("missing device init");
        let i = args.iter().position(|s| s == "-i").expect("missing -i");
        assert!(dev < i, "-init_hw_device must precede -i (global opt)");
    }

    #[test]
    fn qsv_copy_remux_does_not_init_device() {
        // A pure remux never touches the encoder, so the GPU device must NOT be
        // opened and no hwupload is injected — even when the resolved family is
        // QSV. (Avoids a wasted device-open on the common local-title path.)
        let plan = transcode(VideoOp::Copy, AudioOp::Copy, SubtitleOp::None);
        let j = ffmpeg_args(&plan, "/in.mkv", "/tmp/s", 0, HwEncoder::Qsv).join(" ");
        assert!(
            !j.contains("-init_hw_device"),
            "remux must not init hw device: {j}"
        );
        assert!(!j.contains("hwupload"), "remux must not upload: {j}");
        assert!(j.contains("-c:v copy"), "{j}");
    }

    #[test]
    fn cpu_reencode_never_inits_hw_device() {
        // Regression guard: the CPU (libx264) path must stay free of any QSV
        // device init or hwupload filter.
        let plan = transcode(
            VideoOp::EncodeH264 {
                scale_to_height: Some(720),
                tone_map: true,
                burn_subtitle_index: None,
                source_height: None,
            },
            AudioOp::Copy,
            SubtitleOp::None,
        );
        let j = ffmpeg_args(&plan, "/in.mkv", "/tmp/s", 0, HwEncoder::Cpu).join(" ");
        assert!(!j.contains("-init_hw_device"), "{j}");
        assert!(!j.contains("-vaapi_device"), "{j}");
        assert!(!j.contains("-low_power"), "{j}");
        assert!(!j.contains("hwupload"), "{j}");
        assert!(!j.contains("format=nv12"), "{j}");
    }

    #[test]
    fn vaapi_reencode_inits_device_low_power_and_uploads() {
        // Plain HEVC→H264 on VAAPI: explicit DRM device, low-power entrypoint,
        // and a standalone NV12 upload as the whole filtergraph.
        let plan = transcode(
            VideoOp::EncodeH264 {
                scale_to_height: None,
                tone_map: false,
                burn_subtitle_index: None,
                source_height: None,
            },
            AudioOp::EncodeAac { bitrate_kbps: 160 },
            SubtitleOp::None,
        );
        let args = ffmpeg_args(&plan, "/in.mkv", "/tmp/s", 0, HwEncoder::Vaapi);
        let j = args.join(" ");
        assert!(j.contains("-vaapi_device /dev/dri/renderD128"), "{j}");
        assert!(j.contains("-c:v h264_vaapi"), "{j}");
        assert!(j.contains("-low_power 1"), "{j}");
        // h264_vaapi has no preset; emitting one logs a per-session warning.
        assert!(!j.contains("-preset"), "VAAPI must not emit -preset: {j}");
        // VAAPI's hwupload takes no extra_hw_frames hint (that's QSV-only).
        let vf_idx = args.iter().position(|s| s == "-vf").expect("missing -vf");
        assert_eq!(args[vf_idx + 1], "format=nv12,hwupload", "{j}");
    }

    #[test]
    fn vaapi_reencode_emits_qvbr_quality_flags() {
        // The VDEnc quality pack: QVBR rate control inside the -b:v envelope,
        // High profile (CABAC), a pinned target-usage tier, and LDB B-frames.
        let plan = transcode(
            VideoOp::EncodeH264 {
                scale_to_height: None,
                tone_map: false,
                burn_subtitle_index: None,
                source_height: Some(1080),
            },
            AudioOp::Copy,
            SubtitleOp::None,
        );
        let j = ffmpeg_args(&plan, "/in.mkv", "/tmp/s", 0, HwEncoder::Vaapi).join(" ");
        assert!(j.contains("-rc_mode QVBR"), "{j}");
        assert!(j.contains("-global_quality 23"), "{j}");
        assert!(j.contains("-profile:v high"), "{j}");
        assert!(j.contains("-compression_level 2"), "{j}");
        assert!(j.contains("-bf 2"), "{j}");
    }

    #[test]
    fn non_vaapi_encoders_never_emit_vaapi_quality_flags() {
        // -rc_mode/-global_quality/-compression_level live in the VAAPI option
        // namespace; libx264 (and VT/NVENC) reject or misread them.
        let plan = transcode(
            VideoOp::EncodeH264 {
                scale_to_height: None,
                tone_map: false,
                burn_subtitle_index: None,
                source_height: Some(1080),
            },
            AudioOp::Copy,
            SubtitleOp::None,
        );
        for enc in [HwEncoder::Cpu, HwEncoder::VideoToolbox, HwEncoder::Nvenc] {
            let j = ffmpeg_args(&plan, "/in.mkv", "/tmp/s", 0, enc).join(" ");
            assert!(!j.contains("-rc_mode"), "{enc:?}: {j}");
            assert!(!j.contains("-global_quality"), "{enc:?}: {j}");
            assert!(!j.contains("-compression_level"), "{enc:?}: {j}");
        }
    }

    #[test]
    fn source_bitrate_caps_the_ladder() {
        // A 1080p re-encode of a 4 Mbps source must not be inflated to the
        // 10 Mbps ladder arm: 90% of the source average wins.
        let plan = transcode(
            VideoOp::EncodeH264 {
                scale_to_height: None,
                tone_map: false,
                burn_subtitle_index: None,
                source_height: Some(1080),
            },
            AudioOp::Copy,
            SubtitleOp::None,
        );
        let j = ffmpeg_args_for(&ArgSpec {
            plan: &plan,
            input: "/in.mkv",
            session_dir: "/tmp/s",
            start_secs: 0,
            keyframe_secs: None,
            fill_missing_ts: false,
            encoder: HwEncoder::Cpu,
            hw_decode: false,
            source_codec: None,
            media_kind: "movie",
            start_number: 0,
            source_avg_kbps: Some(4_000),
            client_max_kbps: None,
            source_odd_size: false,
            start_millis: 0,
        })
        .join(" ");
        assert!(j.contains("-b:v 3600k"), "source cap must apply: {j}");

        // A rich source (40 Mbps remux) keeps the full ladder arm.
        let j = ffmpeg_args_for(&ArgSpec {
            plan: &plan,
            input: "/in.mkv",
            session_dir: "/tmp/s",
            start_secs: 0,
            keyframe_secs: None,
            fill_missing_ts: false,
            encoder: HwEncoder::Cpu,
            hw_decode: false,
            source_codec: None,
            media_kind: "movie",
            start_number: 0,
            source_avg_kbps: Some(40_000),
            client_max_kbps: None,
            source_odd_size: false,
            start_millis: 0,
        })
        .join(" ");
        assert!(j.contains("-b:v 10000k"), "rich source keeps ladder: {j}");
    }

    #[test]
    fn client_cap_bounds_the_peak_and_absent_cap_is_unchanged() {
        // No cap: the ladder's own envelope (pinned by the tests above).
        assert_eq!(
            h264_rate_control(Some(1080), None, None),
            (10_000, 15_000, 30_000)
        );
        assert_eq!(
            h264_rate_control(Some(720), Some(2_000), None),
            (1_800, 2_700, 5_400)
        );
        // A generous cap keeps the ladder's target and peak; only the buffer
        // tightens to one second so no segment bursts past the cap.
        assert_eq!(
            h264_rate_control(Some(1080), None, Some(20_000)),
            (10_000, 15_000, 15_000)
        );
        // 12 Mbps: the peak is held to the cap less the audio allowance.
        assert_eq!(
            h264_rate_control(Some(1080), None, Some(12_000)),
            (10_000, 11_744, 11_744)
        );
        // 2 Mbps: target and peak both at the video share of the cap.
        assert_eq!(
            h264_rate_control(Some(1080), None, Some(2_000)),
            (1_744, 1_744, 1_744)
        );
        // A nonsense cap floors instead of starving the encoder.
        assert_eq!(
            h264_rate_control(Some(1080), None, Some(100)),
            (500, 500, 500)
        );

        // And it reaches the argv of both H.264 encode paths.
        for video in [
            VideoOp::EncodeH264 {
                scale_to_height: None,
                tone_map: false,
                burn_subtitle_index: None,
                source_height: Some(1080),
            },
            VideoOp::EncodeDolbyVision {
                scale_to_height: None,
                source_height: Some(1080),
            },
        ] {
            let plan = transcode(video, AudioOp::Copy, SubtitleOp::None);
            let j = ffmpeg_args_for(&ArgSpec {
                plan: &plan,
                input: "/in.mkv",
                session_dir: "/tmp/s",
                start_secs: 0,
                keyframe_secs: None,
                fill_missing_ts: false,
                encoder: HwEncoder::Cpu,
                hw_decode: false,
                source_codec: None,
                media_kind: "movie",
                start_number: 0,
                source_avg_kbps: None,
                client_max_kbps: Some(4_000),
                source_odd_size: false,
                start_millis: 0,
            })
            .join(" ");
            assert!(
                j.contains("-b:v 3744k -maxrate 3744k -bufsize 3744k"),
                "{j}"
            );
        }
    }

    #[test]
    fn fmp4_plan_emits_fmp4_muxer_and_hvc1_tag() {
        // HEVC copy rides fMP4: segment type fmp4, an explicit init segment,
        // .m4s segment names, and the Apple-required hvc1 sample entry tag.
        let plan = TranscodePlan::Transcode {
            video: VideoOp::Copy,
            audio: AudioOp::Copy,
            subtitle: SubtitleOp::None,
            segment_format: SegmentFormat::Fmp4,
            audio_index: 0,
            extra_audio: Vec::new(),
            alt_audio: Vec::new(),
            reason: "container mkv not supported by client".into(),
        };
        let j = ffmpeg_args(&plan, "/in.mkv", "/tmp/s", 0, HwEncoder::Vaapi).join(" ");
        assert!(j.contains("-hls_segment_type fmp4"), "{j}");
        assert!(j.contains("-hls_fmp4_init_filename init.mp4"), "{j}");
        assert!(j.contains("/tmp/s/seg_%05d.m4s"), "{j}");
        assert!(j.contains("-tag:v hvc1"), "{j}");
        assert!(!j.contains("seg_%05d.ts"), "{j}");

        // And the default TS plan emits none of it.
        let ts = transcode(VideoOp::Copy, AudioOp::Copy, SubtitleOp::None);
        let j = ffmpeg_args(&ts, "/in.mkv", "/tmp/s", 0, HwEncoder::Vaapi).join(" ");
        assert!(!j.contains("fmp4"), "{j}");
        assert!(!j.contains("-tag:v"), "{j}");
        assert!(j.contains("/tmp/s/seg_%05d.ts"), "{j}");
    }

    #[test]
    fn dolby_vision_copy_is_hvc1_in_fmp4() {
        let plan = TranscodePlan::Transcode {
            video: VideoOp::CopyDolbyVision(crate::dovi::DoviP8 { level: 6, base: 1 }),
            audio: AudioOp::Copy,
            subtitle: SubtitleOp::None,
            segment_format: SegmentFormat::Fmp4,
            audio_index: 0,
            extra_audio: Vec::new(),
            alt_audio: Vec::new(),
            reason: "dv copy".into(),
        };
        let j = ffmpeg_args(&plan, "/in.mkv", "/tmp/s", 0, HwEncoder::Vaapi).join(" ");
        assert!(j.contains("-c:v copy -tag:v hvc1"), "{j}");
        assert!(j.contains("-hls_segment_type fmp4"), "{j}");
    }

    #[test]
    fn vaapi_appends_upload_after_scale() {
        let plan = transcode(
            VideoOp::EncodeH264 {
                scale_to_height: Some(720),
                tone_map: false,
                burn_subtitle_index: None,
                source_height: None,
            },
            AudioOp::Copy,
            SubtitleOp::None,
        );
        let args = ffmpeg_args(&plan, "/in.mkv", "/tmp/s", 0, HwEncoder::Vaapi);
        let vf_idx = args.iter().position(|s| s == "-vf").expect("missing -vf");
        assert_eq!(
            args[vf_idx + 1],
            "scale=-2:720,format=nv12,hwupload",
            "{}",
            args.join(" ")
        );
    }

    #[test]
    fn vaapi_device_precedes_input() {
        let plan = transcode(
            VideoOp::EncodeH264 {
                scale_to_height: None,
                tone_map: false,
                burn_subtitle_index: None,
                source_height: None,
            },
            AudioOp::Copy,
            SubtitleOp::None,
        );
        let args = ffmpeg_args(&plan, "/in.mkv", "/tmp/s", 0, HwEncoder::Vaapi);
        let dev = args
            .iter()
            .position(|s| s == "-vaapi_device")
            .expect("missing -vaapi_device");
        let i = args.iter().position(|s| s == "-i").expect("missing -i");
        assert!(dev < i, "-vaapi_device must precede -i");
    }

    #[test]
    fn vaapi_copy_remux_does_not_init_device() {
        // A pure remux never re-encodes, so VAAPI must not open the GPU device,
        // emit -low_power, or inject an upload — even when the family is VAAPI.
        let plan = transcode(VideoOp::Copy, AudioOp::Copy, SubtitleOp::None);
        let j = ffmpeg_args(&plan, "/in.mkv", "/tmp/s", 0, HwEncoder::Vaapi).join(" ");
        assert!(!j.contains("-vaapi_device"), "{j}");
        assert!(!j.contains("-low_power"), "{j}");
        assert!(!j.contains("hwupload"), "{j}");
        assert!(j.contains("-c:v copy"), "{j}");
    }

    #[test]
    fn hls_flags_always_present() {
        // VOD default: append-only growing playlist, no deletion, EVENT type.
        let plan = transcode(VideoOp::Copy, AudioOp::Copy, SubtitleOp::None);
        let j = ffmpeg_args(&plan, "/in.mkv", "/tmp/s", 0, HwEncoder::Cpu).join(" ");
        assert!(j.contains("-hls_list_size 0"), "{j}");
        assert!(j.contains("-hls_flags append_list"), "{j}");
        assert!(j.contains("-hls_playlist_type event"), "{j}");
        assert!(!j.contains("delete_segments"), "VOD must not prune: {j}");
        assert!(
            j.ends_with("/tmp/s/index.m3u8"),
            "playlist is last arg: {j}"
        );
    }

    fn args_for_kind(kind: &str) -> Vec<String> {
        let plan = transcode(VideoOp::Copy, AudioOp::Copy, SubtitleOp::None);
        ffmpeg_args_for(&ArgSpec {
            source_avg_kbps: None,
            client_max_kbps: None,
            source_odd_size: false,
            start_millis: 0,
            plan: &plan,
            input: "/in.mkv",
            session_dir: "/tmp/s",
            start_secs: 0,
            keyframe_secs: None,
            fill_missing_ts: false,
            encoder: HwEncoder::Cpu,
            hw_decode: false,
            source_codec: None,
            media_kind: kind,
            start_number: 0,
        })
    }

    #[test]
    fn set_hls_time_changes_the_segment_length_and_nothing_else() {
        let plan = transcode(VideoOp::Copy, AudioOp::Copy, SubtitleOp::None);
        let built = ffmpeg_args(&plan, "/in.mkv", "/s", 0, HwEncoder::Cpu);
        let mut args = built.clone();
        set_hls_time(&mut args, 0.001);
        let at = built.iter().position(|a| a == "-hls_time").unwrap();
        assert_eq!(
            (built[at + 1].as_str(), args[at + 1].as_str()),
            ("2", "0.001")
        );
        args[at + 1] = built[at + 1].clone();
        assert_eq!(args, built);
    }

    #[test]
    fn start_number_emitted_only_when_nonzero() {
        let plan = transcode(VideoOp::Copy, AudioOp::Copy, SubtitleOp::None);
        let spec = |n: u64| ArgSpec {
            source_avg_kbps: None,
            client_max_kbps: None,
            source_odd_size: false,
            start_millis: 0,
            plan: &plan,
            input: "/in.mkv",
            session_dir: "/tmp/s",
            start_secs: 0,
            keyframe_secs: None,
            fill_missing_ts: false,
            encoder: HwEncoder::Cpu,
            hw_decode: false,
            source_codec: None,
            media_kind: "movie",
            start_number: n,
        };
        // Fresh session: ffmpeg's default numbering, no extra flag.
        let j0 = ffmpeg_args_for(&spec(0)).join(" ");
        assert!(!j0.contains("-start_number"), "{j0}");
        // Respawn: numbering continues from the supervisor's counter.
        let args = ffmpeg_args_for(&spec(7));
        let pos = args
            .iter()
            .position(|s| s == "-start_number")
            .expect("respawn must emit -start_number");
        assert_eq!(args[pos + 1], "7");
        // It must be a muxer (output) option: after -i.
        let i = args.iter().position(|s| s == "-i").unwrap();
        assert!(pos > i, "-start_number is an output option");
    }

    // Rig finding 1 (seek-h264-mkv-at-5, seek-ac3-51-mkv-at-5): `-ss 4` for
    // the keyframe at 4 s copied the video from the keyframe at 2 s.
    #[test]
    fn copy_resume_seeks_short_of_its_keyframe_and_copies_nothing_before_it() {
        let plan = transcode(VideoOp::Copy, AudioOp::Copy, SubtitleOp::None);
        let spec = |keyframe_secs: Option<f64>| ArgSpec {
            plan: &plan,
            input: "/in.mkv",
            session_dir: "/tmp/s",
            start_secs: 4,
            start_millis: 0,
            keyframe_secs,
            encoder: HwEncoder::Cpu,
            hw_decode: false,
            source_codec: None,
            media_kind: "movie",
            start_number: 2,
            source_avg_kbps: None,
            client_max_kbps: None,
            source_odd_size: false,
            fill_missing_ts: false,
        };
        let args = ffmpeg_args_for(&spec(Some(4.0)));
        let i = args.iter().position(|s| s == "-i").unwrap();
        let ss = args.iter().position(|s| s == "-ss").expect("-ss");
        assert_eq!(args[ss + 1], "3.998", "{args:?}");
        assert!(ss < i, "-ss is an input option");
        assert_eq!(args.iter().filter(|s| *s == "-ss").count(), 1, "{args:?}");
        let prior = args
            .iter()
            .position(|s| s == "-copypriorss")
            .expect("-copypriorss");
        assert_eq!(args[prior + 1], "0", "{args:?}");
        assert!(prior > i, "-copypriorss is an output option");
        // A ragged keyframe keeps its fraction.
        let args = ffmpeg_args_for(&spec(Some(11.511)));
        assert_eq!(
            args[args.iter().position(|s| s == "-ss").unwrap() + 1],
            "11.509"
        );
        // Everything else keeps the whole-second seek and the default copy.
        let args = ffmpeg_args_for(&spec(None));
        assert_eq!(args[args.iter().position(|s| s == "-ss").unwrap() + 1], "4");
        assert!(!args.iter().any(|s| s == "-copypriorss"), "{args:?}");
    }

    // Rig finding 5 (t-negative-audio-start-mkv): the retry of a copy that
    // died on untimed packets fills their timestamps in; nothing else does.
    #[test]
    fn missing_video_timestamps_are_filled_only_on_request_and_only_for_a_copy() {
        let copy = transcode(VideoOp::Copy, AudioOp::Copy, SubtitleOp::None);
        let encode = encode(None, false, None);
        let args = |plan: &TranscodePlan, fill_missing_ts: bool| {
            ffmpeg_args_for(&ArgSpec {
                plan,
                input: "/in.mkv",
                session_dir: "/tmp/s",
                start_secs: 0,
                start_millis: 0,
                fill_missing_ts,
                encoder: HwEncoder::Cpu,
                hw_decode: false,
                source_codec: None,
                media_kind: "movie",
                start_number: 0,
                source_avg_kbps: None,
                client_max_kbps: None,
                keyframe_secs: None,
                source_odd_size: false,
            })
        };
        let filled = args(&copy, true);
        let bsf = filled.iter().position(|s| s == "-bsf:v").expect("-bsf:v");
        assert_eq!(filled[bsf + 1], r"setts=pts=if(eq(PTS\,NOPTS)\,DTS\,PTS)");
        let i = filled.iter().position(|s| s == "-i").unwrap();
        assert!(bsf > i, "-bsf:v is an output option");
        // Without the request the argv is the proven one.
        let plain = args(&copy, false);
        assert!(!plain.iter().any(|s| s == "-bsf:v"), "{plain:?}");
        let mut expect = filled.clone();
        expect.drain(bsf..bsf + 2);
        assert_eq!(plain, expect);
        // An encoder stamps its own packets.
        assert!(!args(&encode, true).iter().any(|s| s == "-bsf:v"));
    }

    #[test]
    fn finite_vod_kinds_emit_endlist_on_eof() {
        // Movies/episodes are FINITE: omit_endlist must NOT be set, so a clean
        // ffmpeg EOF writes EXT-X-ENDLIST and the player ends the title instead
        // of polling a "live" manifest forever. (Regression: omit_endlist was
        // unconditional, copied from the live-IPTV invocation.) Unknown kinds
        // are treated as finite too — the conservative default.
        for kind in ["movie", "episode", "series", "show", "Movie", "whatever"] {
            let j = args_for_kind(kind).join(" ");
            // EVENT playlist + append-only, all segments retained, no pruning.
            assert!(j.contains("-hls_playlist_type event"), "{kind}: {j}");
            assert!(j.contains("-hls_flags append_list"), "{kind}: {j}");
            assert!(j.contains("-hls_list_size 0"), "{kind}: {j}");
            assert!(
                !j.contains("delete_segments"),
                "finite kind {kind:?} must retain segments: {j}"
            );
            assert!(
                !j.contains("omit_endlist"),
                "finite kind {kind:?} must not omit ENDLIST: {j}"
            );
        }
    }

    #[test]
    fn live_kinds_keep_omit_endlist() {
        // A live source has no real EOF: ffmpeg exiting means the upstream
        // died, and writing ENDLIST then would tell every player the programme
        // ended (no retry). Live kinds keep the omit.
        for kind in ["live", "iptv", "channel", "LIVE", " live "] {
            let j = args_for_kind(kind).join(" ");
            assert!(
                j.contains("-hls_flags delete_segments+append_list+omit_endlist"),
                "live kind {kind:?} must keep omit_endlist: {j}"
            );
        }
    }

    #[test]
    fn ffmpeg_args_wrappers_default_to_finite_kind() {
        // The historical wrappers (used by the bulk of the tests and any
        // external caller) must default to the finite/vod semantics — the only
        // sessions this crate starts today are local-library movies/episodes.
        let plan = transcode(VideoOp::Copy, AudioOp::Copy, SubtitleOp::None);
        for j in [
            ffmpeg_args(&plan, "/in.mkv", "/tmp/s", 0, HwEncoder::Cpu).join(" "),
            ffmpeg_args_hw(&plan, "/in.mkv", "/tmp/s", 0, HwEncoder::Cpu, false).join(" "),
        ] {
            assert!(!j.contains("omit_endlist"), "{j}");
        }
    }

    // ── Full-hardware VAAPI pipeline (hw_decode=true) ───────────────────────

    fn encode(scale: Option<i64>, tone_map: bool, burn: Option<i64>) -> TranscodePlan {
        transcode(
            VideoOp::EncodeH264 {
                scale_to_height: scale,
                tone_map,
                burn_subtitle_index: burn,
                source_height: None,
            },
            AudioOp::EncodeAac { bitrate_kbps: 192 },
            SubtitleOp::None,
        )
    }

    #[test]
    fn vaapi_full_hw_plain_inits_hwaccel_and_converts_nv12() {
        // Plain HEVC→H264 (no scale/tone-map): decode straight to VAAPI surfaces
        // and convert to NV12 on the GPU. NO software -vaapi_device, NO hwupload.
        let plan = encode(None, false, None);
        let args = ffmpeg_args_hw(&plan, "/in.mkv", "/tmp/s", 0, HwEncoder::Vaapi, true);
        let j = args.join(" ");
        assert!(
            j.contains(
                "-hwaccel vaapi -hwaccel_device /dev/dri/renderD128 -hwaccel_output_format vaapi"
            ),
            "{j}"
        );
        assert!(j.contains("-c:v h264_vaapi"), "{j}");
        assert!(j.contains("-low_power 1"), "{j}");
        let vf_idx = args.iter().position(|s| s == "-vf").expect("missing -vf");
        assert_eq!(args[vf_idx + 1], "scale_vaapi=format=nv12", "{j}");
        // Full-HW must NOT use the software-decode upload path.
        assert!(!j.contains("hwupload"), "no hwupload under full-HW: {j}");
        assert!(!j.contains("format=nv12,hwupload"), "{j}");
        assert!(
            !j.contains("-vaapi_device"),
            "no software -vaapi_device: {j}"
        );
        assert!(!j.contains("-preset"), "{j}");
    }

    #[test]
    fn vaapi_full_hw_hdr_uses_libplacebo_not_zscale() {
        // HDR→SDR runs on the GPU via libplacebo (Vulkan), NOT the CPU
        // zscale/tonemap and NOT tonemap_vaapi (which crash-loops on HDR10 lacking
        // mastering-display metadata). A Vulkan device is initialized for it.
        let plan = encode(None, true, None);
        let args = ffmpeg_args_hw(&plan, "/in.mkv", "/tmp/s", 0, HwEncoder::Vaapi, true);
        let vf_idx = args.iter().position(|s| s == "-vf").expect("missing -vf");
        assert_eq!(
            args[vf_idx + 1],
            "hwmap=derive_device=vulkan,libplacebo=tonemapping=bt.2390:colorspace=bt709:color_primaries=bt709:color_trc=bt709:range=tv:format=nv12,hwmap=derive_device=vaapi",
            "{}",
            args.join(" ")
        );
        let j = args.join(" ");
        assert!(
            j.contains("-init_hw_device vulkan=vk"),
            "vulkan device init: {j}"
        );
        assert!(!j.contains("tonemap_vaapi"), "no tonemap_vaapi: {j}");
        assert!(!j.contains("zscale"), "no CPU zscale under full-HW: {j}");
        assert!(
            !j.contains("tonemap=hable"),
            "no CPU tonemap under full-HW: {j}"
        );
        assert!(!j.contains("hwupload"), "{j}");
    }

    #[test]
    fn vaapi_full_hw_hdr_and_downscale_libplacebo_one_pass() {
        // 4K HDR → 1080p SDR: libplacebo tone-maps AND scales in one GPU pass.
        let plan = encode(Some(1080), true, None);
        let args = ffmpeg_args_hw(&plan, "/in.mkv", "/tmp/s", 0, HwEncoder::Vaapi, true);
        let vf_idx = args.iter().position(|s| s == "-vf").expect("missing -vf");
        assert_eq!(
            args[vf_idx + 1],
            "hwmap=derive_device=vulkan,libplacebo=tonemapping=bt.2390:colorspace=bt709:color_primaries=bt709:color_trc=bt709:range=tv:format=nv12:w=1920:h=1080:force_original_aspect_ratio=decrease:force_divisible_by=2,hwmap=derive_device=vaapi",
            "{}",
            args.join(" ")
        );
        assert!(
            args.join(" ").contains("-init_hw_device vulkan=vk"),
            "{}",
            args.join(" ")
        );
    }

    #[test]
    fn av1_hdr_tonemap_cpu_decodes_and_hwuploads_to_vulkan() {
        // AV1 HDR->SDR: VAAPI surfaces can't hwmap to Vulkan, so decode on the CPU
        // and hwupload to Vulkan for libplacebo, then hwmap back to VAAPI for the
        // h264_vaapi encode. NO -hwaccel; BOTH a Vulkan and a VAAPI device inited.
        let plan = encode(Some(1080), true, None);
        let args = ffmpeg_args_for(&ArgSpec {
            plan: &plan,
            input: "/in.mkv",
            session_dir: "/tmp/s",
            start_secs: 0,
            keyframe_secs: None,
            fill_missing_ts: false,
            encoder: HwEncoder::Vaapi,
            hw_decode: true,
            source_codec: Some("av1"),
            media_kind: "movie",
            start_number: 0,
            source_avg_kbps: None,
            client_max_kbps: None,
            source_odd_size: false,
            start_millis: 0,
        });
        let j = args.join(" ");
        let vf_idx = args.iter().position(|s| s == "-vf").expect("missing -vf");
        assert_eq!(
            args[vf_idx + 1],
            "format=p010,hwupload=derive_device=vulkan,libplacebo=tonemapping=bt.2390:colorspace=bt709:color_primaries=bt709:color_trc=bt709:range=tv:format=nv12:w=1920:h=1080:force_original_aspect_ratio=decrease:force_divisible_by=2,hwmap=derive_device=vaapi",
            "{j}"
        );
        assert!(j.contains("-init_hw_device vulkan=vk"), "vulkan dev: {j}");
        assert!(
            j.contains("-init_hw_device vaapi=va:/dev/dri/renderD128"),
            "vaapi dev: {j}"
        );
        assert!(!j.contains("-hwaccel "), "no -hwaccel (CPU decode): {j}");
        assert!(!j.contains("tonemap_vaapi"), "no tonemap_vaapi: {j}");
        assert!(
            !j.contains("format=nv12,hwupload"),
            "no trailing vaapi hwupload: {j}"
        );
    }

    #[test]
    fn av1_sdr_cpu_decodes_no_hwaccel() {
        let plan = encode(None, false, None);
        let args = ffmpeg_args_for(&ArgSpec {
            plan: &plan,
            input: "/in.mkv",
            session_dir: "/tmp/s",
            start_secs: 0,
            keyframe_secs: None,
            fill_missing_ts: false,
            encoder: HwEncoder::Vaapi,
            hw_decode: false,
            source_codec: Some("av1"),
            media_kind: "movie",
            start_number: 0,
            source_avg_kbps: None,
            client_max_kbps: None,
            source_odd_size: false,
            start_millis: 0,
        });
        let joined = args.join(" ");
        let vf = args
            .iter()
            .position(|arg| arg == "-vf")
            .map(|i| &args[i + 1])
            .expect("missing -vf");
        let codec_idx = args
            .iter()
            .position(|arg| arg == "-c:v")
            .expect("missing -c:v");

        assert!(!args.iter().any(|arg| arg == "-hwaccel"), "{joined}");
        assert!(
            !args.iter().any(|arg| arg == "-hwaccel_output_format"),
            "{joined}"
        );
        assert!(vf.ends_with("format=nv12,hwupload"), "{joined}");
        assert_eq!(args[codec_idx + 1], "h264_vaapi", "{joined}");
        assert!(!joined.contains("libplacebo"), "{joined}");
        assert!(!joined.contains("scale_vaapi"), "{joined}");
    }

    #[test]
    fn hevc_hdr_tonemap_keeps_vaapi_decode_route() {
        // HEVC surfaces DO hwmap to Vulkan, so hevc HDR keeps the fast VAAPI-decode
        // full-HW route (contrast av1 above).
        let plan = encode(Some(1080), true, None);
        let args = ffmpeg_args_for(&ArgSpec {
            plan: &plan,
            input: "/in.mkv",
            session_dir: "/tmp/s",
            start_secs: 0,
            keyframe_secs: None,
            fill_missing_ts: false,
            encoder: HwEncoder::Vaapi,
            hw_decode: true,
            source_codec: Some("hevc"),
            media_kind: "movie",
            start_number: 0,
            source_avg_kbps: None,
            client_max_kbps: None,
            source_odd_size: false,
            start_millis: 0,
        });
        let j = args.join(" ");
        assert!(j.contains("-hwaccel vaapi"), "hevc keeps VAAPI decode: {j}");
        assert!(
            j.contains("hwmap=derive_device=vulkan,libplacebo"),
            "hevc vaapi->vulkan: {j}"
        );
        assert!(
            !j.contains("format=p010,hwupload=derive_device=vulkan"),
            "not the cpu path: {j}"
        );
    }

    #[test]
    fn vaapi_full_hw_scale_only_terminates_nv12() {
        // Non-HDR downscale: scale_vaapi carries the format=nv12 conversion.
        let plan = encode(Some(720), false, None);
        let args = ffmpeg_args_hw(&plan, "/in.mkv", "/tmp/s", 0, HwEncoder::Vaapi, true);
        let vf_idx = args.iter().position(|s| s == "-vf").expect("missing -vf");
        assert_eq!(
            args[vf_idx + 1],
            "scale_vaapi=w=-2:h=720:format=nv12",
            "{}",
            args.join(" ")
        );
    }

    #[test]
    fn vaapi_full_hw_hwaccel_precedes_input_with_resume() {
        // -hwaccel* are input options: they (and -ss for resume) must precede -i.
        let plan = encode(None, false, None);
        let args = ffmpeg_args_hw(&plan, "/in.mkv", "/tmp/s", 600, HwEncoder::Vaapi, true);
        let hw = args
            .iter()
            .position(|s| s == "-hwaccel")
            .expect("missing -hwaccel");
        let fmt = args
            .iter()
            .position(|s| s == "-hwaccel_output_format")
            .expect("missing -hwaccel_output_format");
        let ss = args.iter().position(|s| s == "-ss").expect("missing -ss");
        let i = args.iter().position(|s| s == "-i").expect("missing -i");
        assert!(
            hw < i && fmt < i && ss < i,
            "hwaccel/ss must precede -i: {}",
            args.join(" ")
        );
        assert_eq!(args[ss + 1], "600");
    }

    #[test]
    fn vaapi_full_hw_falls_back_to_software_when_burning_subs() {
        // Image burn-in needs the CPU `subtitles` filter, so even with hw_decode
        // requested a burn forces the software-decode path (upload, no -hwaccel).
        let plan = encode(None, false, Some(2));
        let args = ffmpeg_args_hw(&plan, "/lib/m.mkv", "/tmp/s", 0, HwEncoder::Vaapi, true);
        let j = args.join(" ");
        assert!(
            !j.contains("-hwaccel"),
            "burn must not use full-HW decode: {j}"
        );
        assert!(j.contains("subtitles="), "{j}");
        assert!(
            j.contains("format=nv12,hwupload"),
            "burn uses software upload path: {j}"
        );
        assert!(j.contains("-vaapi_device /dev/dri/renderD128"), "{j}");
    }

    #[test]
    fn hw_decode_ignored_for_non_vaapi_family() {
        // hw_decode only drives the VAAPI full-HW path; QSV keeps its software
        // upload path even when hw_decode is set.
        let plan = encode(None, false, None);
        let j = ffmpeg_args_hw(&plan, "/in.mkv", "/tmp/s", 0, HwEncoder::Qsv, true).join(" ");
        assert!(!j.contains("-hwaccel "), "no hwaccel decode for QSV: {j}");
        assert!(j.contains("-init_hw_device qsv=hw"), "{j}");
        assert!(j.contains("format=nv12,hwupload=extra_hw_frames=64"), "{j}");
    }

    #[test]
    fn hw_decode_false_keeps_software_vaapi_path() {
        // The default (hw_decode=false) is the proven software-decode VAAPI path.
        let plan = encode(None, false, None);
        let j = ffmpeg_args_hw(&plan, "/in.mkv", "/tmp/s", 0, HwEncoder::Vaapi, false).join(" ");
        assert!(!j.contains("-hwaccel"), "{j}");
        assert!(j.contains("-vaapi_device /dev/dri/renderD128"), "{j}");
        assert!(j.contains("format=nv12,hwupload"), "{j}");
    }

    const PLANS_AND_ARGS: u64 = 0xa0f6_58f4_22a8_08d1;

    /// Every plan and argv of a matrix of files, clients, encoders and
    /// offsets, hashed. A feature a client has to ask for must not move this.
    #[test]
    fn plans_and_args_nobody_asked_to_change_stay_the_same() {
        use media_core::capability::ClientCaps;
        use media_core::models::MediaFileRow;
        let mut hash = 0xcbf2_9ce4_8422_2325u64;
        let mut add = |s: &str| {
            for b in s.bytes().chain([0]) {
                hash = (hash ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
            }
        };
        let audio = [
            "[]",
            r#"[{"index":1,"codec":"aac","channels":2,"language":"eng"}]"#,
            r#"[{"index":1,"codec":"aac","channels":6}]"#,
            r#"[{"index":1,"codec":"dts","channels":8,"language":"ita"},{"index":2,"codec":"ac3","channels":6,"language":"eng"},{"index":3,"codec":"aac"}]"#,
        ];
        let video = [
            ("h264", "High", None, 1080),
            ("hevc", "Main 10", Some("HDR10"), 2160),
            ("hevc", "Main 10", Some("Dolby Vision P5"), 2160),
            ("av1", "Main", None, 720),
        ];
        let base = ClientCaps {
            containers: vec!["mp4".into()],
            video_codecs: vec!["h264".into()],
            max_height: Some(1080),
            ..ClientCaps::default()
        };
        let clients = [
            base.clone(),
            ClientCaps {
                alt_audio: true,
                max_bitrate: Some(4_000_000),
                ..base.clone()
            },
            ClientCaps {
                video_codecs: vec!["h264".into(), "hevc".into()],
                audio_codecs: vec!["aac".into(), "ac3".into()],
                max_height: Some(2160),
                hdr: true,
                hls_fmp4_hevc: true,
                native_hls: true,
                ..base
            },
        ];
        for tracks in audio {
            for (codec, profile, hdr, height) in video {
                let file = MediaFileRow {
                    id: 1,
                    path: "/library/film.mkv".into(),
                    size_bytes: 8_000_000_000,
                    mtime: "0".into(),
                    container: Some("mp4".into()),
                    duration_secs: Some(7200),
                    video_codec: Some(codec.into()),
                    video_height: Some(height),
                    video_profile: Some(profile.into()),
                    video_codec_tag: None,
                    hdr_format: hdr.map(str::to_string),
                    audio_tracks_json: tracks.into(),
                    subtitle_tracks_json: "[]".into(),
                    scanned_at: "0".into(),
                };
                for caps in &clients {
                    for mut plan in [
                        crate::plan::plan_transcode(&file, caps),
                        crate::plan::plan_transcode_forced(&file, caps),
                    ] {
                        for padded in [false, true] {
                            if padded {
                                let short = crate::plan::ShortAudio {
                                    stream_index: 1,
                                    audio_end: 3000.0,
                                    video_end: 7200.0,
                                };
                                crate::plan::pad_short_audio(&mut plan, &file, caps, &short);
                            }
                            add(&serde_json::to_string(&plan).unwrap());
                            for (encoder, hw_decode) in
                                [(HwEncoder::Cpu, false), (HwEncoder::Vaapi, true)]
                            {
                                for start_secs in [0, 600] {
                                    let args = ffmpeg_args_for(&ArgSpec {
                                        plan: &plan,
                                        input: &file.path,
                                        session_dir: "/scratch/s",
                                        start_secs,
                                        keyframe_secs: (start_secs > 0).then_some(598.5),
                                        fill_missing_ts: false,
                                        encoder,
                                        hw_decode,
                                        source_codec: Some(codec),
                                        media_kind: "movie",
                                        start_number: start_secs / 2,
                                        source_avg_kbps: Some(8_888),
                                        client_max_kbps: caps
                                            .max_bitrate
                                            .map(|b| (b / 1000) as u32),
                                        source_odd_size: false,
                                        start_millis: 0,
                                    });
                                    add(&args.join("\n"));
                                }
                            }
                            if let TranscodePlan::Transcode { alt_audio, .. } = &plan {
                                let args = crate::trickplay::audio_renditions_args(
                                    &file.path,
                                    "/scratch/s",
                                    alt_audio,
                                    Some("600".into()),
                                    ALT_AUDIO_TS_OFFSET_SECS,
                                );
                                add(&args.join("\n"));
                            }
                        }
                    }
                }
            }
        }
        assert_eq!(hash, PLANS_AND_ARGS, "{hash:#x}");
    }
}

/// Opt-in HEVC/AV1 re-encode argv ([`VideoOp::Encode`]): one pinned argv per
/// encoder family, the shared pipeline routes, and the rate-control mapping.
/// Hardware argv is SNAPSHOT-tested only (no GPU in CI or on a dev box); the
/// libx265/libsvtav1 argv is additionally run for real in
/// `tests/real_ffmpeg.rs`.
#[cfg(test)]
mod reencode_codec_tests {
    use super::*;

    fn encode(codec: VideoCodec, scale: Option<i64>, tone_map: bool) -> VideoOp {
        VideoOp::Encode {
            codec,
            scale_to_height: scale,
            tone_map,
            burn_subtitle_index: None,
            source_height: Some(2160),
        }
    }

    fn h264(scale: Option<i64>, tone_map: bool) -> VideoOp {
        VideoOp::EncodeH264 {
            scale_to_height: scale,
            tone_map,
            burn_subtitle_index: None,
            source_height: Some(2160),
        }
    }

    fn plan(video: VideoOp) -> TranscodePlan {
        let segment_format = match &video {
            VideoOp::Encode { codec, .. } if *codec != VideoCodec::H264 => SegmentFormat::Fmp4,
            _ => SegmentFormat::MpegTs,
        };
        TranscodePlan::Transcode {
            video,
            audio: AudioOp::EncodeAac { bitrate_kbps: 192 },
            subtitle: SubtitleOp::None,
            segment_format,
            audio_index: 0,
            extra_audio: Vec::new(),
            alt_audio: Vec::new(),
            reason: "t".into(),
        }
    }

    fn spec<'a>(plan: &'a TranscodePlan, encoder: HwEncoder) -> ArgSpec<'a> {
        ArgSpec {
            plan,
            input: "/m/in.mkv",
            session_dir: "/s",
            start_secs: 0,
            start_millis: 0,
            keyframe_secs: None,
            fill_missing_ts: false,
            source_odd_size: false,
            encoder,
            hw_decode: false,
            source_codec: None,
            media_kind: "movie",
            start_number: 0,
            source_avg_kbps: None,
            client_max_kbps: None,
        }
    }

    fn argv(video: VideoOp, encoder: HwEncoder) -> String {
        let p = plan(video);
        joined(&spec(&p, encoder))
    }

    /// The argv as one line, the options every local input carries as "LOCAL".
    fn joined(spec: &ArgSpec<'_>) -> String {
        let local = media_core::local_input::LOCAL_INPUT.join(" ");
        ffmpeg_args_for(spec).join(" ").replace(&local, "LOCAL")
    }

    /// Everything from `-c:v` up to (not including) `-c:a`: the encoder block.
    fn video_block(argv: &str) -> &str {
        let start = argv.find("-c:v ").expect("-c:v");
        let end = argv.find(" -c:a ").expect("-c:a");
        &argv[start..end]
    }

    const HEAD: &str = "-hide_banner -loglevel warning -nostdin";
    const INPUT: &str = "-fflags +genpts LOCAL -i /m/in.mkv -map 0:v:0 -map 0:a:0?";
    const RATE_HEVC_1080: &str = "-b:v 7000k -maxrate 10500k -bufsize 21000k";
    const RATE_AV1_1080: &str = "-b:v 6000k -maxrate 9000k -bufsize 18000k";
    const KEYFRAMES: &str = "-force_key_frames expr:gte(t,n_forced*2)";
    const AUDIO: &str = "-c:a aac -ac 2 -b:a 192k -af aresample=first_pts=0";
    const HLS_FMP4: &str = "-f hls -hls_time 2 -hls_list_size 0 -hls_flags append_list \
        -hls_playlist_type event -hls_segment_type fmp4 -hls_fmp4_init_filename init.mp4 \
        -hls_segment_options movflags=+frag_discont+negative_cts_offsets:use_editlist=0 \
        -hls_segment_filename /s/seg_%05d.m4s /s/index.m3u8";

    #[test]
    fn hevc_cpu_argv_is_pinned() {
        assert_eq!(
            argv(encode(VideoCodec::Hevc, Some(1080), false), HwEncoder::Cpu),
            format!(
                "{HEAD} {INPUT} -c:v libx265 -preset veryfast -profile:v main -forced-idr 1 \
                 -x265-params open-gop=0:repeat-headers=1:log-level=error -tag:v hvc1 \
                 {RATE_HEVC_1080} {KEYFRAMES} -vf scale=-2:1080,format=yuv420p {AUDIO} {HLS_FMP4}"
            )
        );
    }

    #[test]
    fn hevc_vaapi_software_decode_argv_is_pinned() {
        assert_eq!(
            argv(
                encode(VideoCodec::Hevc, Some(1080), false),
                HwEncoder::Vaapi
            ),
            format!(
                "{HEAD} -vaapi_device /dev/dri/renderD128 {INPUT} -c:v hevc_vaapi -low_power 1 \
                 -rc_mode QVBR -global_quality 25 -profile:v main -tag:v hvc1 {RATE_HEVC_1080} \
                 {KEYFRAMES} -vf scale=-2:1080,format=nv12,hwupload {AUDIO} {HLS_FMP4}"
            )
        );
    }

    #[test]
    fn hevc_vaapi_full_hardware_argv_is_pinned() {
        let p = plan(encode(VideoCodec::Hevc, Some(1080), false));
        let got = joined(&ArgSpec {
            hw_decode: true,
            source_codec: Some("hevc"),
            ..spec(&p, HwEncoder::Vaapi)
        });
        assert_eq!(
            got,
            format!(
                "{HEAD} -hwaccel vaapi -hwaccel_device /dev/dri/renderD128 \
                 -hwaccel_output_format vaapi {INPUT} -c:v hevc_vaapi -low_power 1 -rc_mode QVBR \
                 -global_quality 25 -profile:v main -tag:v hvc1 {RATE_HEVC_1080} {KEYFRAMES} \
                 -vf scale_vaapi=w=-2:h=1080:format=nv12 {AUDIO} {HLS_FMP4}"
            )
        );
    }

    #[test]
    fn hevc_qsv_argv_is_pinned() {
        assert_eq!(
            argv(encode(VideoCodec::Hevc, Some(1080), false), HwEncoder::Qsv),
            format!(
                "{HEAD} -init_hw_device qsv=hw -filter_hw_device hw {INPUT} -c:v hevc_qsv \
                 -preset fast -profile:v main -forced_idr 1 -tag:v hvc1 {RATE_HEVC_1080} \
                 {KEYFRAMES} -vf scale=-2:1080,format=nv12,hwupload=extra_hw_frames=64 {AUDIO} \
                 {HLS_FMP4}"
            )
        );
    }

    #[test]
    fn hevc_nvenc_argv_is_pinned() {
        assert_eq!(
            argv(
                encode(VideoCodec::Hevc, Some(1080), false),
                HwEncoder::Nvenc
            ),
            format!(
                "{HEAD} {INPUT} -c:v hevc_nvenc -preset fast -profile:v main -forced-idr 1 \
                 -tag:v hvc1 {RATE_HEVC_1080} {KEYFRAMES} -vf scale=-2:1080,format=yuv420p \
                 {AUDIO} {HLS_FMP4}"
            )
        );
    }

    #[test]
    fn hevc_videotoolbox_argv_is_pinned() {
        assert_eq!(
            argv(
                encode(VideoCodec::Hevc, Some(1080), false),
                HwEncoder::VideoToolbox
            ),
            format!(
                "{HEAD} {INPUT} -c:v hevc_videotoolbox -profile:v main -tag:v hvc1 \
                 {RATE_HEVC_1080} {KEYFRAMES} -vf scale=-2:1080,format=yuv420p {AUDIO} {HLS_FMP4}"
            )
        );
    }

    #[test]
    fn av1_hardware_argv_is_pinned_per_family() {
        let av1 = || encode(VideoCodec::Av1, Some(1080), false);
        assert_eq!(
            argv(av1(), HwEncoder::Vaapi),
            format!(
                "{HEAD} -vaapi_device /dev/dri/renderD128 {INPUT} -c:v av1_vaapi -rc_mode VBR \
                 {RATE_AV1_1080} {KEYFRAMES} -vf scale=-2:1080,format=nv12,hwupload {AUDIO} \
                 {HLS_FMP4}"
            )
        );
        assert_eq!(
            argv(av1(), HwEncoder::Qsv),
            format!(
                "{HEAD} -init_hw_device qsv=hw -filter_hw_device hw {INPUT} -c:v av1_qsv \
                 -preset fast -forced_idr 1 {RATE_AV1_1080} {KEYFRAMES} \
                 -vf scale=-2:1080,format=nv12,hwupload=extra_hw_frames=64 {AUDIO} {HLS_FMP4}"
            )
        );
        assert_eq!(
            argv(av1(), HwEncoder::Nvenc),
            format!(
                "{HEAD} {INPUT} -c:v av1_nvenc -preset fast -forced-idr 1 {RATE_AV1_1080} \
                 {KEYFRAMES} -vf scale=-2:1080,format=yuv420p {AUDIO} {HLS_FMP4}"
            )
        );
    }

    #[test]
    fn av1_cpu_argv_pins_the_gop_by_keyint_seconds() {
        // libsvtav1 ignores forced keyframes (ffmpeg 6.x), so the GOP is the
        // segment length. VideoToolbox has no AV1 encoder and resolves to the
        // same CPU argv. Neither is reachable from a live session (the boot
        // probe never enables AV1 on these families).
        let want = format!(
            "{HEAD} {INPUT} -c:v libsvtav1 -preset 10 -svtav1-params keyint=2s -crf 32 -maxrate 9000k -bufsize 18000k \
             {KEYFRAMES} -vf scale=-2:1080,format=yuv420p {AUDIO} {HLS_FMP4}"
        );
        let av1 = || encode(VideoCodec::Av1, Some(1080), false);
        assert_eq!(argv(av1(), HwEncoder::Cpu), want);
        assert_eq!(argv(av1(), HwEncoder::VideoToolbox), want);
        assert!(!HwEncoder::Cpu.has_hw_encoder_for(VideoCodec::Av1));
        assert!(!HwEncoder::VideoToolbox.has_hw_encoder_for(VideoCodec::Av1));
        assert!(HwEncoder::Vaapi.has_hw_encoder_for(VideoCodec::Av1));
        assert!(HwEncoder::VideoToolbox.has_hw_encoder_for(VideoCodec::Hevc));
    }

    #[test]
    fn live_cpu_hevc_uses_the_fastest_preset() {
        let p = plan(encode(VideoCodec::Hevc, None, false));
        let got = ffmpeg_args_for(&ArgSpec {
            media_kind: "live",
            ..spec(&p, HwEncoder::Cpu)
        })
        .join(" ");
        assert!(got.contains("-c:v libx265 -preset ultrafast "), "{got}");
    }

    #[test]
    fn encode_with_h264_codec_is_the_encode_h264_argv() {
        // `Encode { codec: H264 }` is an alias, not a third behavior.
        for encoder in [
            HwEncoder::Cpu,
            HwEncoder::Vaapi,
            HwEncoder::Qsv,
            HwEncoder::Nvenc,
            HwEncoder::VideoToolbox,
        ] {
            for (scale, tone_map) in [(None, false), (Some(1080), false), (Some(1080), true)] {
                assert_eq!(
                    argv(encode(VideoCodec::H264, scale, tone_map), encoder),
                    argv(h264(scale, tone_map), encoder),
                    "{encoder:?} scale={scale:?} tone_map={tone_map}"
                );
            }
        }
    }

    #[test]
    fn every_pipeline_route_is_shared_with_h264() {
        // HDR tone-map, full-hardware decode and the AV1/VP9 CPU-Vulkan route
        // must work with the new encoders exactly as with H.264: the device
        // init before `-i` and the filtergraph are the SAME strings; only the
        // encoder block and the segment container differ.
        let before_input = |a: &str| a[..a.find(" -i ").unwrap()].to_string();
        let filter = |a: &str| {
            let rest = &a[a.find(" -vf ").expect("-vf") + 5..];
            rest[..rest.find(' ').unwrap()].to_string()
        };
        let mut routes = 0;
        for encoder in [HwEncoder::Vaapi, HwEncoder::Qsv, HwEncoder::Cpu] {
            for hw_decode in [false, true] {
                for source_codec in [Some("hevc"), Some("av1"), None] {
                    for (scale, tone_map) in [
                        (None, false),
                        (Some(1080), false),
                        (None, true),
                        (Some(1080), true),
                    ] {
                        let build = |video: VideoOp| {
                            let p = plan(video);
                            ffmpeg_args_for(&ArgSpec {
                                hw_decode,
                                source_codec,
                                ..spec(&p, encoder)
                            })
                            .join(" ")
                        };
                        let base = build(h264(scale, tone_map));
                        for codec in [VideoCodec::Hevc, VideoCodec::Av1] {
                            let got = build(encode(codec, scale, tone_map));
                            let ctx = format!(
                                "{codec:?} {encoder:?} hw={hw_decode} src={source_codec:?} \
                                 scale={scale:?} tm={tone_map}"
                            );
                            assert_eq!(before_input(&got), before_input(&base), "{ctx}");
                            assert_eq!(filter(&got), filter(&base), "{ctx}");
                            assert!(got.contains(KEYFRAMES), "{ctx}");
                            assert!(
                                got.contains(&format!("-c:v {} ", encoder.encoder_for(codec))),
                                "{ctx}: {got}"
                            );
                            assert!(got.ends_with(HLS_FMP4), "{ctx}: {got}");
                            routes += 1;
                        }
                    }
                }
            }
        }
        assert_eq!(routes, 3 * 2 * 3 * 4 * 2);
    }

    #[test]
    fn hdr_tonemap_routes_reach_the_hevc_vaapi_encoder() {
        // Spot-check the two Vulkan routes by their actual strings.
        let p = plan(encode(VideoCodec::Hevc, Some(1080), true));
        let full_hw = ffmpeg_args_for(&ArgSpec {
            hw_decode: true,
            source_codec: Some("hevc"),
            ..spec(&p, HwEncoder::Vaapi)
        })
        .join(" ");
        assert!(
            full_hw.starts_with(&format!(
                "{HEAD} -init_hw_device vulkan=vk -hwaccel vaapi -hwaccel_device \
                 /dev/dri/renderD128 -hwaccel_output_format vaapi "
            )),
            "{full_hw}"
        );
        assert!(
            full_hw.contains(
                "-c:v hevc_vaapi -low_power 1 -rc_mode QVBR -global_quality 25 -profile:v main \
                 -tag:v hvc1 "
            ),
            "{full_hw}"
        );
        assert!(
            full_hw.contains(
                "-vf hwmap=derive_device=vulkan,libplacebo=tonemapping=bt.2390:colorspace=bt709:\
                 color_primaries=bt709:color_trc=bt709:range=tv:format=nv12:w=1920:h=1080:force_original_aspect_ratio=decrease:force_divisible_by=2,\
                 hwmap=derive_device=vaapi "
            ),
            "{full_hw}"
        );
        // AV1 SOURCE (its VAAPI surfaces cannot reach Vulkan): CPU decode.
        let cpu_vulkan = ffmpeg_args_for(&ArgSpec {
            hw_decode: true,
            source_codec: Some("av1"),
            ..spec(&p, HwEncoder::Vaapi)
        })
        .join(" ");
        assert!(
            cpu_vulkan.starts_with(&format!(
                "{HEAD} -init_hw_device vulkan=vk -init_hw_device vaapi=va:/dev/dri/renderD128 \
                 -fflags "
            )),
            "{cpu_vulkan}"
        );
        assert!(
            cpu_vulkan.contains("-vf format=p010,hwupload=derive_device=vulkan,libplacebo="),
            "{cpu_vulkan}"
        );
        assert!(cpu_vulkan.contains("-c:v hevc_vaapi "), "{cpu_vulkan}");
    }

    #[test]
    fn resume_respawn_keeps_fmp4_numbering_and_the_init_name() {
        let p = plan(encode(VideoCodec::Hevc, None, false));
        let got = ffmpeg_args_for(&ArgSpec {
            start_secs: 14,
            start_number: 7,
            ..spec(&p, HwEncoder::Cpu)
        })
        .join(" ");
        assert!(got.contains(" -ss 14 -fflags +genpts "), "{got}");
        assert!(
            got.ends_with(
                "-hls_playlist_type event -start_number 7 -hls_segment_type fmp4 \
                 -hls_fmp4_init_filename init.mp4 -hls_segment_options \
                 movflags=+frag_discont+negative_cts_offsets:use_editlist=0 \
                 -hls_segment_filename /s/seg_%05d.m4s /s/index.m3u8"
            ),
            "{got}"
        );
        // The encoder block does not depend on where the session starts, so a
        // respawn re-creates a byte-identical init.mp4 (proven with a real
        // encode in tests/real_ffmpeg.rs).
        assert_eq!(
            video_block(&got),
            video_block(&argv(encode(VideoCodec::Hevc, None, false), HwEncoder::Cpu))
        );
    }

    #[test]
    fn hevc_copy_fmp4_argv_uses_self_describing_fragments_and_preserves_resume_offset() {
        // Every fMP4 session (copy and re-encode alike) carries timestamps in
        // fragment `tfdt` boxes rather than `init.mp4` edit lists, so `init.mp4`
        // stays identical across fresh/resume/backfill/respawn and resumed
        // `-output_ts_offset` aligns native AVPlayer WebVTT subtitles.
        let copy = TranscodePlan::Transcode {
            video: VideoOp::Copy,
            audio: AudioOp::Copy,
            subtitle: SubtitleOp::None,
            segment_format: SegmentFormat::Fmp4,
            audio_index: 0,
            extra_audio: Vec::new(),
            alt_audio: Vec::new(),
            reason: "t".into(),
        };
        let fresh = ffmpeg_args_for(&spec(&copy, HwEncoder::Vaapi)).join(" ");
        assert!(
            fresh.ends_with(
                "-c:v copy -tag:v hvc1 -c:a copy -f hls -hls_time 2 -hls_list_size 0 \
                 -hls_flags append_list -hls_playlist_type event -hls_segment_type fmp4 \
                 -hls_fmp4_init_filename init.mp4 -hls_segment_options \
                 movflags=+frag_discont+negative_cts_offsets:use_editlist=0 \
                 -hls_segment_filename /s/seg_%05d.m4s /s/index.m3u8"
            ),
            "{fresh}"
        );
        assert!(!fresh.contains("-output_ts_offset"), "{fresh}");

        let resumed = ffmpeg_args_for(&ArgSpec {
            start_secs: 1446,
            keyframe_secs: Some(1445.444),
            start_number: 361,
            ..spec(&copy, HwEncoder::Vaapi)
        })
        .join(" ");
        assert!(resumed.contains(" -ss 1445.442 "), "{resumed}");
        assert!(
            resumed.contains(" -output_ts_offset 1445.442 "),
            "{resumed}"
        );
        assert!(
            resumed.contains(
                "-hls_segment_options movflags=+frag_discont+negative_cts_offsets:use_editlist=0"
            ),
            "{resumed}"
        );

        // Live streams never emit `-output_ts_offset`.
        let live = ffmpeg_args_for(&ArgSpec {
            media_kind: "live",
            start_secs: 10,
            ..spec(&copy, HwEncoder::Vaapi)
        })
        .join(" ");
        assert!(!live.contains("-output_ts_offset"), "{live}");
    }

    #[test]
    fn alt_audio_session_shares_the_timestamp_origin_in_fmp4() {
        let mut p = plan(encode(VideoCodec::Hevc, None, false));
        if let TranscodePlan::Transcode { alt_audio, .. } = &mut p {
            alt_audio.push((1, AudioOp::EncodeAac { bitrate_kbps: 192 }));
        }
        let got = ffmpeg_args_for(&spec(&p, HwEncoder::Cpu)).join(" ");
        assert!(
            got.contains(&format!("{AUDIO} -output_ts_offset 30 -f hls ")),
            "{got}"
        );
    }

    // ── Rate control ─────────────────────────────────────────────────────

    const DEFAULT: CodecRateRatios = CodecRateRatios {
        hevc_pct: HEVC_BITRATE_RATIO_PCT_DEFAULT,
        av1_pct: AV1_BITRATE_RATIO_PCT_DEFAULT,
    };

    #[test]
    fn h264_rate_control_is_the_existing_ladder() {
        for height in [None, Some(480), Some(720), Some(1080), Some(2160)] {
            for source in [None, Some(800), Some(2_000), Some(50_000)] {
                for cap in [None, Some(100), Some(2_000), Some(12_000), Some(20_000)] {
                    assert_eq!(
                        rate_control(VideoCodec::H264, height, source, cap, DEFAULT),
                        h264_rate_control(height, source, cap),
                        "{height:?} {source:?} {cap:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn hevc_and_av1_scale_the_h264_ladder_by_the_named_ratio() {
        assert_eq!(DEFAULT, CodecRateRatios::default());
        assert_eq!((DEFAULT.hevc_pct, DEFAULT.av1_pct), (70, 60));
        let rc = |codec, h| rate_control(codec, Some(h), None, None, DEFAULT);
        // (target, 1.5x peak, 3x buffer), per ladder arm.
        assert_eq!(rc(VideoCodec::Hevc, 480), (1_400, 2_100, 4_200));
        assert_eq!(rc(VideoCodec::Hevc, 720), (2_800, 4_200, 8_400));
        assert_eq!(rc(VideoCodec::Hevc, 1080), (7_000, 10_500, 21_000));
        assert_eq!(rc(VideoCodec::Hevc, 2160), (9_800, 14_700, 29_400));
        assert_eq!(rc(VideoCodec::Av1, 1080), (6_000, 9_000, 18_000));
        assert_eq!(rc(VideoCodec::Av1, 2160), (8_400, 12_600, 25_200));
    }

    #[test]
    fn the_ratio_applies_after_the_source_cap() {
        // A 6 Mbps source: H.264 would get 90% = 5400; HEVC gets 70% of THAT
        // (same quality as the H.264 re-encode, fewer bits), not 70% of the
        // 10 Mbps arm.
        assert_eq!(
            rate_control(VideoCodec::H264, Some(1080), Some(6_000), None, DEFAULT).0,
            5_400
        );
        assert_eq!(
            rate_control(VideoCodec::Hevc, Some(1080), Some(6_000), None, DEFAULT),
            (3_780, 5_670, 11_340)
        );
        // The 1 Mbps source floor scales too, and never below 300 kbps.
        assert_eq!(
            rate_control(VideoCodec::Hevc, Some(1080), Some(200), None, DEFAULT).0,
            700
        );
        let tiny = CodecRateRatios {
            hevc_pct: 20,
            av1_pct: 20,
        };
        assert_eq!(
            rate_control(VideoCodec::Av1, Some(1080), Some(200), None, tiny).0,
            300
        );
    }

    #[test]
    fn client_cap_bounds_the_peak_with_a_one_second_vbv_for_every_codec() {
        for codec in [VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Av1] {
            for height in [Some(480), Some(1080), Some(2160)] {
                for cap in [100u32, 1_500, 4_000, 8_000, 12_000, 40_000] {
                    let (br, maxrate, bufsize) =
                        rate_control(codec, height, None, Some(cap), DEFAULT);
                    let ctx = format!("{codec:?} {height:?} cap={cap}");
                    // Peak stays under the cap less the audio allowance
                    // (floored at 500 so a nonsense cap cannot starve it).
                    let video_cap = cap.saturating_sub(DOWNMIX_AAC_BITRATE_KBPS).max(500);
                    assert!(maxrate <= video_cap, "{ctx}: {maxrate} > {video_cap}");
                    assert!(br <= maxrate, "{ctx}");
                    assert_eq!(bufsize, maxrate, "{ctx}: one-second VBV");
                    // The cap never RAISES the uncapped target.
                    let (uncapped, _, _) = rate_control(codec, height, None, None, DEFAULT);
                    assert!(br <= uncapped, "{ctx}");
                }
            }
        }
        // 4 Mbps web Quality pick at 1080p: all three codecs are peak-limited
        // to 3744; HEVC/AV1 sit at the cap rather than above it.
        assert_eq!(
            rate_control(VideoCodec::Hevc, Some(1080), None, Some(4_000), DEFAULT),
            (3_744, 3_744, 3_744)
        );
        // A roomy cap leaves the HEVC target alone and only trims the peak.
        assert_eq!(
            rate_control(VideoCodec::Hevc, Some(1080), None, Some(10_000), DEFAULT),
            (7_000, 9_744, 9_744)
        );
    }

    #[test]
    fn client_cap_reaches_the_argv_of_an_hevc_session() {
        let p = plan(encode(VideoCodec::Hevc, Some(1080), false));
        let got = ffmpeg_args_for(&ArgSpec {
            client_max_kbps: Some(4_000),
            source_avg_kbps: Some(30_000),
            ..spec(&p, HwEncoder::Vaapi)
        })
        .join(" ");
        assert!(
            got.contains("-tag:v hvc1 -b:v 3744k -maxrate 3744k -bufsize 3744k "),
            "{got}"
        );
    }

    #[test]
    fn ratio_overrides_parse_as_fractions_and_reject_nonsense() {
        let p = |v: Option<&str>| CodecRateRatios::parse_pct(v, 70);
        assert_eq!(p(None), 70);
        assert_eq!(p(Some("")), 70);
        assert_eq!(p(Some("0.55")), 55);
        assert_eq!(p(Some(" 0.8 ")), 80);
        assert_eq!(p(Some("1.0")), 100);
        // A percentage typed where a fraction belongs must not 70x the rate.
        assert_eq!(p(Some("70")), 70);
        assert_eq!(p(Some("0.05")), 70);
        assert_eq!(p(Some("-0.5")), 70);
        assert_eq!(p(Some("NaN")), 70);
        assert_eq!(p(Some("half")), 70);
        // An override flows through the pure mapping.
        let sweep = CodecRateRatios {
            hevc_pct: 55,
            av1_pct: 45,
        };
        assert_eq!(
            rate_control(VideoCodec::Hevc, Some(1080), None, None, sweep),
            (5_500, 8_250, 16_500)
        );
        assert_eq!(
            rate_control(VideoCodec::Av1, Some(1080), None, None, sweep).0,
            4_500
        );
    }

    #[test]
    fn encoder_names_cover_every_family_and_codec() {
        use HwEncoder::*;
        for family in [VideoToolbox, Nvenc, Vaapi, Qsv, Cpu] {
            assert_eq!(family.encoder_for(VideoCodec::H264), family.h264_encoder());
        }
        let names = |codec| [VideoToolbox, Nvenc, Vaapi, Qsv, Cpu].map(|f| f.encoder_for(codec));
        assert_eq!(
            names(VideoCodec::Hevc),
            [
                "hevc_videotoolbox",
                "hevc_nvenc",
                "hevc_vaapi",
                "hevc_qsv",
                "libx265"
            ]
        );
        assert_eq!(
            names(VideoCodec::Av1),
            [
                "libsvtav1",
                "av1_nvenc",
                "av1_vaapi",
                "av1_qsv",
                "libsvtav1"
            ]
        );
    }
}
