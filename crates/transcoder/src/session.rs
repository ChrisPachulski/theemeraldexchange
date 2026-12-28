//! Transcode session lifecycle — a tokio port of `server/services/iptvRemux.ts`.
//!
//! A `Session` owns one ffmpeg child (`tokio::process::Command` with
//! `kill_on_drop(true)`), a per-session tmpdir holding `index.m3u8` + segments,
//! and a supervisor task that restarts ffmpeg on unexpected exit with
//! exponential backoff (bounded attempts). The [`SessionManager`] tracks all
//! live sessions, sweeps idle ones every 5s (30s no-heartbeat → SIGTERM, then
//! SIGKILL after 5s), and bills each session against the [`Limiter`].
//!
//! The ffmpeg binary is injectable via `TRANSCODER_FFMPEG_BIN` so tests point
//! at a shell stub that writes a fake playlist and sleeps — exercising the full
//! start → heartbeat → seek (kill+respawn) → stop lifecycle and orphan cleanup
//! WITHOUT a real transcode. That is the honest verifiable boundary of this
//! scaffold; real ffmpeg transcode wiring is the multi-month long pole.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use media_core::launch::{self, Tool};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, mpsc, oneshot};

use media_core::room::FirProbe;

use crate::args::{ArgSpec, HwEncoder, ffmpeg_args_for};
use crate::concurrency::{Busy, Caps, Limiter, Permit};
use crate::plan::{SegmentFormat, SidecarSubtitle, TranscodePlan};
use crate::subs::embedded::TextStream;
use crate::subs::offer::Offer;
use crate::subs_manifest::SubtitleRendition;
use crate::trickplay::AudioRendition;
use media_core::models::AudioTrack;

mod lifecycle;
mod playlists;
/// Serving a pre-encoded title as a session (see the module's own docs). A
/// child module so it can build a [`Session`]; the logic lives with the rest
/// of the feature under `preencode/`.
#[path = "preencode/session_hook.rs"]
mod preencode_hook;
mod publication;
mod sidecars;
mod subtitles;
pub use subtitles::PictureReadOutcome;
mod supervisor;

/// 30s with no heartbeat → reap (mirrors `IDLE_MS` in iptvRemux.ts).
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// Idle sweep cadence.
const SWEEP_INTERVAL: Duration = Duration::from_secs(5);
/// Pause the keyframe warmer leaves between full-file demuxes so it never pins
/// the library disk (gentle, Plex-co-tenant-safe).
const WARM_FILE_DELAY: Duration = Duration::from_secs(3);
/// How long the warmer waits before re-scanning the library for new titles after
/// a full pass.
const WARM_RESCAN_INTERVAL: Duration = Duration::from_secs(3600);
/// Poll cadence while the warmer waits for the box to go idle (no live session).
const WARM_IDLE_POLL: Duration = Duration::from_secs(10);
/// Container extensions the warmer pre-probes (keyframes are codec-agnostic, so
/// any of these could back a copy-remux HLS session).
const WARM_EXTS: &[&str] = &["mkv", "mp4", "m4v", "mov", "ts", "webm", "avi"];
/// Grace period between SIGTERM and SIGKILL.
const KILL_GRACE: Duration = Duration::from_secs(5);
/// How often a running ffmpeg's new segments are checked to hold media (see
/// [`OutputWatch`]).
const OUTPUT_CHECK_INTERVAL: Duration = Duration::from_secs(1);
/// How long a session whose client has nothing left to play waits for room on
/// the scratch disk: past the idle reap of a session somebody just left.
const SCRATCH_WAIT: Duration = Duration::from_secs(45);
/// Supervisor restart cap before a session is declared failed.
const MAX_RESTARTS: u32 = 3;
/// A child that ran at least this long before dying is considered to have been
/// HEALTHY: its crash is treated as a fresh incident, not part of a crash-loop,
/// so the restart budget resets (see [`effective_restart_count`]).
const HEALTHY_RUN_RESET: Duration = Duration::from_secs(60);
/// Bound on waiting for a supervisor ack: [`KILL_GRACE`] for the TERM→KILL
/// escalation plus slack for the respawn itself. A closed channel (the
/// supervisor exited because the session was torn down) resolves immediately.
const CTL_ACK_TIMEOUT: Duration = Duration::from_secs(10);

/// Process-wide monotonic sequence appended to session ids. The wall-clock
/// component alone is 1s-granular, so two grants for the same title+user
/// within a second (a double-click) would otherwise mint the SAME id — the
/// second map insert would displace the first Session and orphan its running
/// ffmpeg. The sequence makes every id unique for the process lifetime.
static START_SEQ: AtomicU64 = AtomicU64::new(0);

pub type SessionId = String;

/// Filename of the pre-extracted sidecar WebVTT inside a session dir. Written by
/// the one-shot extraction at start (see `SessionManager::spawn_session_subtitles`),
/// served by the same `{segment}` asset route as the segments, and loaded by the
/// player as a `<track>`. Passes `is_safe_segment_name` (alnum + `.`).
pub const SIDECAR_SUBTITLE_NAME: &str = "subtitles.vtt";

/// The file a prepared subtitle track is published as inside a session dir
/// (served at `…/subs/<key>.vtt`). `key` has passed
/// [`crate::subs::offer::is_valid_key`].
fn track_file_name(key: &str) -> String {
    format!("sub_{key}.vtt")
}

/// The subtitle tracks one session can serve right now, shared between the
/// session and its detached extraction. A track is listed only AFTER its file
/// has been renamed into place, so everything in `ready` can be fetched.
#[derive(Debug, Default)]
pub(crate) struct SessionSubs {
    ready: std::sync::Mutex<Vec<Offer>>,
    native_picture: Mutex<Option<crate::subs_manifest::NativePicture>>,
    /// An extraction for this session is still running.
    pending: std::sync::atomic::AtomicBool,
}

impl SessionSubs {
    fn ready(&self) -> Vec<Offer> {
        let ready = self.ready.lock().unwrap_or_else(|e| e.into_inner()).clone();
        crate::subs::offer::in_household_order(crate::subs::offer::without_superseded_previews(
            ready,
        ))
    }

    fn has_key(&self, key: &str) -> bool {
        self.ready
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|o| o.key == key)
    }

    fn add(&self, offer: Offer) {
        let mut ready = self.ready.lock().unwrap_or_else(|e| e.into_inner());
        if !ready.iter().any(|o| o.key == offer.key) {
            ready.push(offer);
        }
    }

    fn pending(&self) -> bool {
        self.pending.load(Ordering::Acquire)
    }
}

/// Clears [`SessionSubs::pending`] when the extraction task ends, however it
/// ends (finished, failed, or aborted with its session).
struct PendingGuard(Arc<SessionSubs>);

impl Drop for PendingGuard {
    fn drop(&mut self) {
        self.0.pending.store(false, Ordering::Release);
    }
}

/// Write `bytes` as `dir/name` through a `.partial` sibling and a rename, so a
/// reader never sees a half-written track.
async fn publish_file(dir: &std::path::Path, name: &str, bytes: &[u8]) -> bool {
    let partial = dir.join(format!("{name}.partial"));
    tokio::fs::write(&partial, bytes).await.is_ok()
        && tokio::fs::rename(&partial, dir.join(name)).await.is_ok()
}

/// How long a native master waits for a still-running sidecar extraction before
/// it is served without the subtitle rendition. Small files finish inside this;
/// a large remux (42 s for a 7.4 GB UHD WEB-DL) starts without subtitles rather
/// than not at all, and its cues are cached for the next play.
const MASTER_SUBTITLE_WAIT: Duration = Duration::from_secs(3);
const MASTER_SUBTITLE_POLL: Duration = Duration::from_millis(100);

/// Longest a session-less quick extraction may run before it is killed. At
/// [`QUICK_SUBTITLES_BYTES_PER_SEC`] a 60 GB film takes 20 minutes.
const QUICK_SUBTITLES_TIMEOUT: Duration = Duration::from_secs(40 * 60);

/// A file is not read again for this long, whatever came of it.
const QUICK_SUBTITLES_RETRY: Duration = Duration::from_secs(6 * 60 * 60);

/// How fast that extraction may read. It goes over the whole file, on the disk
/// somebody is playing it from, which direct play never did before.
const QUICK_SUBTITLES_BYTES_PER_SEC: u64 = 50_000_000;

/// Files whose image subtitles may be read or wait at once. Each is a read of
/// the whole file, and someone trying title after title must not queue up an
/// evening of them.
const MAX_IMAGE_READS: usize = 3;

/// Small-file first-play OCR (`TRANSCODER_PLAY_OCR_MBPS=quick`, the default):
/// caps the whole source file so a full film is never scanned by default.
/// 32 MiB fits in ~1.7 s of low-priority disk reads at [`QUICK_OCR_BYTES_PER_SEC`].
const QUICK_OCR_MAX_BYTES: u64 = 32 * 1024 * 1024;
/// Average read rate for small-file first-play OCR.
const QUICK_OCR_BYTES_PER_SEC: u64 = 20_000_000;
/// Finite wall-clock bound for one quick first-play OCR task, including any
/// wait for the single slot or for load to fall.
const QUICK_OCR_TIMEOUT: Duration = Duration::from_secs(60);
/// Finite wall-clock bound for an explicit on-demand picture-subtitle read,
/// independent of file size.
const ON_DEMAND_OCR_TIMEOUT: Duration = Duration::from_secs(60 * 60);
/// Startup quiet period applied to other playback (and to own playback in
/// numeric MB/s mode).
const PLAY_OCR_QUIET: Duration = Duration::from_secs(20);
/// Cooldown before retrying a file whose first-play OCR timed out or failed
/// transiently, so direct-play polling does not spin.
const IMAGE_OCR_RETRY: Duration = Duration::from_secs(10 * 60);
/// Cap on entries kept in `image_retry` so failed paths cannot grow it forever.
const MAX_IMAGE_RETRY_ENTRIES: usize = 256;
/// Bound on quick-mode filesystem checks so slow shares cannot stall grants.
const QUICK_OCR_STAT_TIMEOUT: Duration = Duration::from_secs(1);

/// How picture subtitles are read while somebody watches. Such a read goes over
/// the whole file, on the disk the stream comes from.
#[derive(Debug, Clone, Copy)]
pub struct PlayOcr {
    /// Average read rate. A 4K disc plays at about 10 MB/s and one hard disk
    /// gives 150 or more; 50 takes a third of it.
    pub bytes_per_sec: u64,
    /// Nothing is read this long after playback starts.
    pub quiet: Duration,
    /// Nor while the machine's load average is at or above this.
    pub max_load: f64,
}

/// Effective first-play picture-subtitle policy. Numeric MB/s and explicit
/// [`SessionManager::with_play_ocr`] overrides keep uncapped whole-file
/// behavior; `quick` (and unset) bounds file size and wall time and skips the
/// 20 s startup quiet for its own small read while still yielding to load and
/// other playback.
#[derive(Debug, Clone, Copy)]
struct PlayOcrPolicy {
    rules: PlayOcr,
    max_file_bytes: Option<u64>,
    timeout: Option<Duration>,
    skip_own_quiet: bool,
}

impl PlayOcrPolicy {
    fn quick() -> Self {
        PlayOcrPolicy {
            rules: PlayOcr {
                bytes_per_sec: QUICK_OCR_BYTES_PER_SEC,
                quiet: PLAY_OCR_QUIET,
                max_load: crate::subs::background::machine_threads() as f64,
            },
            max_file_bytes: Some(QUICK_OCR_MAX_BYTES),
            timeout: Some(QUICK_OCR_TIMEOUT),
            skip_own_quiet: true,
        }
    }

    fn full(rules: PlayOcr) -> Self {
        PlayOcrPolicy {
            rules,
            max_file_bytes: None,
            timeout: None,
            skip_own_quiet: false,
        }
    }

    /// Bounded explicit on-demand policy derived from an enabled first-play
    /// setting: caps read rate at 20 MB/s, skips quiet only for own title,
    /// lifts the 32 MiB auto-quick limit, and enforces a 60-minute wall limit.
    fn on_demand(self) -> Option<Self> {
        if self.rules.bytes_per_sec == 0 {
            return None;
        }
        Some(PlayOcrPolicy {
            rules: PlayOcr {
                bytes_per_sec: self.rules.bytes_per_sec.min(QUICK_OCR_BYTES_PER_SEC),
                ..self.rules
            },
            max_file_bytes: None,
            timeout: Some(ON_DEMAND_OCR_TIMEOUT),
            skip_own_quiet: true,
        })
    }

    /// `TRANSCODER_PLAY_OCR_MBPS`: unset or `quick` enables bounded small-file
    /// first-play OCR; explicit `off`, `0`, empty, or any invalid/overflowing
    /// value leaves picture subtitles to the nightly pass; a positive integer
    /// MB/s enables full-file first-play OCR with the 20 s startup quiet period.
    fn from_setting(setting: Option<&str>) -> Option<Self> {
        match setting.map(str::trim) {
            None => Some(Self::quick()),
            Some(s) if s.eq_ignore_ascii_case("quick") => Some(Self::quick()),
            Some(s) if s.is_empty() || s.eq_ignore_ascii_case("off") => None,
            Some(s) => {
                let mbps: u64 = s.parse().ok()?;
                if mbps == 0 {
                    return None;
                }
                let bytes_per_sec = mbps.checked_mul(1_000_000)?;
                Some(Self::full(PlayOcr {
                    bytes_per_sec,
                    quiet: PLAY_OCR_QUIET,
                    max_load: crate::subs::background::machine_threads() as f64,
                }))
            }
        }
    }
}

/// How long after its last question a direct-play viewer, who has no session,
/// counts as still there. The player asks at least once a minute.
const DIRECT_VIEWER_TTL: Duration = Duration::from_secs(150);

/// How often a read looks up whether it may go on.
const READ_TURN_POLL: Duration = Duration::from_millis(500);

/// What a picture-subtitle read may do right now.
#[derive(Debug, PartialEq, Eq)]
enum ReadTurn {
    Go,
    Wait,
    /// Nobody watches the file any more.
    Stop,
}

type ImageReads = Arc<std::sync::Mutex<HashMap<String, Arc<std::sync::atomic::AtomicU64>>>>;

/// A file's entry in `image_reads`, removed however its reading ends.
struct ImageRead {
    reads: ImageReads,
    path: String,
}

impl Drop for ImageRead {
    fn drop(&mut self) {
        self.reads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.path);
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// A segment/asset name is safe to join onto the session dir iff it is a
/// single, ordinary path component: non-empty, not `.`/`..`, and built only
/// from `[A-Za-z0-9._-]` (no separators, no NUL, no absolute paths). ffmpeg
/// only ever writes `seg_%05d.ts` and `index.m3u8`, so this whitelist is
/// strictly wider than the real surface while still blocking traversal.
pub(crate) fn is_safe_segment_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

pub(crate) fn sanitize(value: &str) -> String {
    value
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Options for starting a session.
#[derive(Debug, Clone)]
pub struct StartOpts {
    pub media_kind: String,
    pub media_id: i64,
    pub sub: String,
    pub input_path: String,
    pub plan: TranscodePlan,
    pub start_secs: u64,
    /// Source video codec (e.g. `hevc`, `h264`, `av1`) from the file's probe,
    /// used to gate the full-hardware VAAPI decode path: `-hwaccel_output_format
    /// vaapi` has NO software fallback, so we only enable it for codecs the iGPU
    /// can decode (see `is_vaapi_hw_decodable`). `None` → software decode.
    pub source_codec: Option<String>,
    /// Source video profile (e.g. `High`, `High 10`) from the file's probe,
    /// used to keep 10-bit H.264 on the software-decode path.
    pub source_profile: Option<String>,
    /// The source picture is KNOWN to have an odd width or height (the grant
    /// route probes it for a video re-encode). `false` = even or unknown,
    /// which leaves the ffmpeg argv exactly as it always was.
    pub source_odd_size: bool,
    /// The source video is HDR (the probe named an HDR format). A COPY of it
    /// delivers HDR video, which a native master must declare or not wrap at
    /// all (see [`SessionManager::native_master`]).
    pub source_hdr: bool,
    /// Whole-container average bitrate of the SOURCE file (kbps), derived from
    /// size/duration by the grant route. Caps the re-encode bitrate ladder so a
    /// low-bitrate source is never inflated past its own quality (see
    /// [`crate::args`]'s ladder). `None` → ladder applies uncapped.
    pub source_avg_kbps: Option<u32>,
    /// The client's bitrate cap (kbps) from the grant's `max_bitrate`, when it
    /// sent one: caps a video re-encode's peak. `None` → unchanged encode.
    pub client_max_kbps: Option<u32>,
    /// Full source duration in seconds (from the file probe), or `None` when the
    /// probe found none. Lets native (AVPlayer) clients be served a complete VOD
    /// playlist with a finite timeline instead of the growing EVENT playlist
    /// (which AVKit renders as a live stream). See `crate::vod_manifest`.
    pub duration_secs: Option<i64>,
    /// The VERIFIED principal's sub from the grant request, binding the session
    /// to its creator so stop/seek/heartbeat can enforce owner-or-admin.
    /// `None` only in the Off/log postures where no verified identity exists
    /// (routes skip enforcement accordingly).
    pub owner: Option<String>,
    /// The device the grant came from, when the VERIFIED principal names one
    /// (a paired device's id; a browser's cookie session has none). A grant
    /// coalesces with or supersedes only a session of the same device, so two
    /// devices of one account each play their own (see
    /// [`SessionManager::start`]). `None` is a device of its own kind: such a
    /// grant shares with other grants that name none, as every grant did
    /// before devices were told apart.
    pub device: Option<String>,
    /// The TEXT subtitle to pre-extract to a sidecar `subtitles.vtt` (from
    /// [`crate::plan::plan_sidecar_subtitle`]), or `None` when the title has no
    /// text subtitle. Drives a one-shot, detached ffmpeg pass at session start,
    /// fully decoupled from the live HLS stream (see
    /// `SessionManager::spawn_session_subtitles`); the language/forced flags
    /// are kept on the session so native manifests can advertise the rendition
    /// (see [`SessionManager::native_master`]).
    pub subtitle: Option<SidecarSubtitle>,
    /// EVERY text subtitle stream of the source (probe order). All of them are
    /// offered: from the subtitle cache before `start` returns when the file
    /// was prepared before, else by one detached extraction pass (see
    /// `SessionManager::spawn_session_subtitles`). `subtitle` above stays
    /// the single track older clients are told about.
    pub subtitle_tracks: Vec<TextStream>,
    /// Source audio tracks (from the file probe, in probe order) — the metadata
    /// the native master needs to NAME/tag each alternate-audio rendition. The
    /// plan's `extra_audio` carries only indices/ops; the language + title come
    /// from here (see `SessionManager::spawn_audio_renditions` and
    /// `audio_renditions`). Empty for a single-audio title or the web path.
    pub audio_tracks: Vec<AudioTrack>,
}

/// A point-in-time view of a session for the admin inventory (§4.5 phase 7).
#[derive(Debug, Clone, serde::Serialize)]
pub struct SessionInfo {
    pub session_id: SessionId,
    pub media_kind: String,
    pub media_id: i64,
    pub sub: String,
    pub started_at: u64,
    pub last_seen: u64,
    pub start_secs: u64,
    pub restarts: u32,
    pub manifest_path: String,
    /// Verified-principal owner; `None` for sessions created without one.
    pub owner: Option<String>,
    /// Served from the pre-encode store: no ffmpeg, no concurrency slot.
    pub preencoded: bool,
}

/// Live session state. Not `Clone` — the manager holds it behind the map mutex.
///
/// Note there is NO `Child` here: the supervisor task is the sole owner of the
/// ffmpeg process for the session's whole lifetime. Map-side code reaches the
/// process only through `ctl` (see [`SessionCmd`]); a parked-in-the-map handle
/// was a no-op kill target whenever the supervisor held the real one across
/// `wait()`.
struct Session {
    info_kind: String,
    info_id: i64,
    sub: String,
    dir: PathBuf,
    started_at: u64,
    last_seen: u64,
    start_secs: u64,
    /// The offset the grant asked for. `start_secs` is that offset snapped to
    /// the segment/keyframe grid, so coalescing compares this one: an
    /// identical off-grid resume grant must match its own session.
    requested_start_secs: u64,
    /// Grants now playing this session: the one that started it plus every
    /// identical grant coalesced onto it (a retry, or a second player the
    /// principal does not tell from the first, is handed the same session
    /// id). A client's stop gives up one, and the session is torn down when
    /// none is left (see
    /// [`SessionManager::release`]). A holder that vanishes without stopping
    /// is never counted out; the idle reap ends the session once nobody
    /// heartbeats or pulls from it.
    holders: u32,
    /// First segment of each child a crash respawn appended to the playlist.
    /// Their timestamps restart, so the synthesized VOD manifest marks each
    /// with #EXT-X-DISCONTINUITY. A seek clears the dir and this list.
    crash_junctions: Vec<u64>,
    /// Whether this session's segments sit on the native manifest's absolute
    /// grid (see [`SessionManager::grid_start`]). A copy-remux started without
    /// a keyframe map is numbered from its resume point, so it keeps serving
    /// its on-disk playlist even after the cache warms.
    on_grid: bool,
    /// A client was handed the synthesized WHOLE-TITLE playlist (native
    /// clients, see [`SessionManager::vod_manifest`]). It lists every segment
    /// of the film up front on the source's keyframe grid and is not read
    /// again, so the session's segments must stay on that grid: a damage
    /// repair, which cuts every 2 s, is not done for such a session.
    whole_title_playlist_served: bool,
    /// The main ffmpeg child reached the end of the title and exited cleanly.
    /// Only then is `#EXT-X-ENDLIST` on the on-disk playlist true (see
    /// [`SessionManager::media_playlist`]). Cleared by every respawn.
    finished: bool,
    /// Highest main-pipeline segment a client has fetched. A damage repair
    /// never replaces a segment at or below it.
    max_served_segment: Option<u64>,
    /// An EVENT playlist commits a segment's discontinuity sequence even
    /// before anyone fetches the segment. Serialize reads with damage repair,
    /// separately for each timeline, without holding the session map over I/O.
    announced: Arc<Mutex<Option<u64>>>,
    /// The source has been seen to be damaged and the session's plan was
    /// switched from a stream copy to a re-encode (see
    /// [`SessionManager::begin_damage_repair`]); set once.
    tolerant: bool,
    /// Source position the next crash respawn resumes at, set by a damage
    /// repair; taken (cleared) by that respawn.
    repair_resume_secs: Option<f64>,
    /// Milliseconds past `start_secs` the current child was started at; only a
    /// damage repair starts off a whole second.
    start_millis: u32,
    /// The keyframe the CURRENT child's copy starts on, when it was spawned
    /// with the exact seek (`ArgSpec::keyframe_secs`); `None` for every other
    /// spawn. A damage repair counts on from here.
    keyframe_secs: Option<f64>,
    /// `-hls_time` of the CURRENT child when it is not the default: a copy
    /// that cuts at every keyframe to write the playlist's segments (see
    /// [`SessionManager::grid_start`]).
    hls_secs: Option<f64>,
    /// The resume offset the whole-title copy playlist a client holds was made
    /// for. The playlist is not read again, so it is made for this offset
    /// every time and a backfill starts on ITS segments, wherever the encoder
    /// has been restarted since. Cleared by a seek the client asks for.
    playlist_start_secs: Option<u64>,
    /// The playlist segment a backfill wants the next restart to start with;
    /// taken (cleared) by that restart.
    backfill_segment: Option<u64>,
    /// First segment number (`-start_number`) of the CURRENT ffmpeg child.
    /// 0 for the initial spawn; each respawn advances it past the furthest
    /// segment already written so numbering stays monotonic for the session's
    /// whole lifetime (see [`SessionManager::respawn`]).
    start_number: u64,
    /// Spawn ffmpeg with `args::FILL_MISSING_VIDEO_TS`. Set when a child of
    /// this session died having listed only an empty segment (see
    /// [`SessionManager::respawn`]) and kept for the session's lifetime: a
    /// later seek to the same stretch of the file would die the same way.
    fill_missing_ts: bool,
    /// The child that just died was refused its first packets, and the crash
    /// respawn that follows starts the same stretch over instead of resuming
    /// (see [`SessionManager::begin_untimed_retry`]); cleared by that respawn.
    restart_refused: bool,
    restarts: u32,
    /// Command channel to the supervisor (kill/respawn the real ffmpeg).
    ctl: mpsc::UnboundedSender<SessionCmd>,
    /// Held for the session's lifetime; dropping it frees the concurrency slot.
    /// `None` only for a pre-encoded session, which runs no encoder.
    _permit: Option<Permit>,
    /// The leased store entry this session is served from, if any.
    preencoded: Option<preencode_hook::Preencoded>,
    plan: TranscodePlan,
    input_path: String,
    /// Source video codec, carried for the supervisor respawn so the full-HW
    /// gate is recomputed identically on every spawn.
    source_codec: Option<String>,
    /// Source video profile, carried for identical full-HW gating on respawn.
    source_profile: Option<String>,
    /// Odd source picture size, carried for respawn arg parity.
    source_odd_size: bool,
    /// HDR source, carried for the native master (see `StartOpts::source_hdr`).
    source_hdr: bool,
    /// What the native master declares for an HDR copy, read from the source
    /// once (see [`crate::hdr_master`]). `None` inside = not known.
    hdr_variant: Arc<tokio::sync::OnceCell<Option<crate::hdr_master::HdrVariant>>>,
    /// Source average bitrate (kbps), carried for respawn arg parity.
    source_avg_kbps: Option<u32>,
    /// Client bitrate cap (kbps), carried for respawn arg parity.
    client_max_kbps: Option<u32>,
    /// Full source duration (secs) for the native VOD-manifest synthesis.
    duration_secs: Option<i64>,
    /// Verified principal sub that created the session (owner-or-admin gate).
    owner: Option<String>,
    /// The device whose grant created the session (see `StartOpts::device`).
    device: Option<String>,
    /// The sidecar subtitle being extracted for this session, if any — lets
    /// native manifests advertise it as an HLS SUBTITLES rendition.
    subtitle: Option<SidecarSubtitle>,
    /// The prepared subtitle tracks this session can serve (see [`SessionSubs`]).
    subs: Arc<SessionSubs>,
    /// Source audio tracks (probe order), so the native master can NAME/tag the
    /// alternate-audio renditions the plan's `extra_audio` indices refer to.
    audio_tracks: Vec<AudioTrack>,
}

/// Control messages for a session's supervisor — the SOLE owner of the ffmpeg
/// [`Child`]. `seek()`/`stop()` never hold a process handle; they ask the
/// supervisor, which kills (and for seek, respawns) the child itself, so a kill
/// always reaches the real process.
enum SessionCmd {
    /// Kill the current ffmpeg (if any), clear the session dir, and respawn at
    /// the session's CURRENT `start_secs` (seek updates it before sending).
    /// The ack reports whether the respawn produced a running child.
    Restart { ack: oneshot::Sender<bool> },
    /// Kill the current ffmpeg and exit the supervisor. The ack fires once the
    /// process is confirmed dead, so the caller can safely remove the dir.
    Shutdown { ack: oneshot::Sender<()> },
}

/// Spawn a `Command`, retrying the rare transient ETXTBSY ("text file busy").
///
/// On a loaded, multi-threaded host another thread's `fork()` (every concurrent
/// `Command::spawn`) can momentarily inherit a just-written executable's write
/// fd — `O_CLOEXEC` closes it only at THAT child's `exec`, so an `execve` racing
/// the fork→exec window fails with ETXTBSY. This never fires for the stable,
/// installed ffmpeg in production (it is never freshly written); it removes a
/// flake in the session tests, which write+exec a fresh stub per case. tokio's
/// `Command::spawn` borrows `&mut self`, so the same builder is retried in place.
/// Errno-specific and bounded; the backoff is a NON-blocking `tokio::time::sleep`
/// (never `std::thread::sleep`) so a retry under heavy test concurrency yields to
/// the runtime instead of stalling the worker and starving the timing-sensitive
/// poll tests. Mirrors the same guard in `media-core`'s `ffprobe` spawn.
pub(crate) async fn spawn_retrying_etxtbsy(cmd: &mut Command) -> std::io::Result<Child> {
    let mut attempt = 0u8;
    loop {
        match cmd.spawn() {
            Ok(child) => return Ok(child),
            Err(e)
                if attempt < 5
                    && (e.kind() == std::io::ErrorKind::ExecutableFileBusy
                        || e.raw_os_error() == Some(26)) =>
            {
                attempt += 1;
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(e) => return Err(e),
        }
    }
}

/// Terminate one ffmpeg child: SIGTERM (lets ffmpeg flush/finalize), then
/// SIGKILL after [`KILL_GRACE`], then reap. tokio's [`Child`] only exposes
/// SIGKILL (`start_kill`), so the polite TERM goes through `libc` with the raw
/// pid; `id()` is `None` once the child has already been reaped, in which case
/// there is nothing left to signal and `wait()` returns the cached status.
async fn kill_child(child: &mut Child, id: &str) {
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        // SAFETY: plain kill(2) on a pid we spawned and have not yet reaped
        // (the supervisor owns the Child); no pointers involved.
        unsafe {
            libc::kill(pid as i32, libc::SIGTERM);
        }
    }
    if tokio::time::timeout(KILL_GRACE, child.wait())
        .await
        .is_err()
    {
        tracing::warn!(session = %id, "ffmpeg ignored SIGTERM; escalating to SIGKILL");
        let _ = child.start_kill();
        let _ = child.wait().await;
    }
}

/// `remove_dir_all` with the failure LOGGED: a silently-failed removal on the
/// bounded /scratch tmpfs is an invisible space leak. `NotFound` is the normal
/// teardown race (another path already cleaned it) and stays quiet.
async fn remove_dir_logged(dir: &PathBuf, id: &str, context: &str) {
    if let Err(e) = tokio::fs::remove_dir_all(dir).await
        && e.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(session = %id, error = %e, "failed to remove session dir ({context})");
    }
}

/// Remove ONLY the main video pipeline's outputs from a session dir, preserving
/// the one-shot sidecar assets (`subtitles.vtt`, `thumb_*`, `audio_*`) that
/// [`SessionManager::start`] spawns exactly once and a respawn never
/// regenerates. Used by the pre-respawn clear: wiping the WHOLE dir on every
/// Seek/Crash respawn deleted those assets permanently, so a subtitle toggle /
/// scrub / alt-audio fetch after the first respawn hung the frontier wait and
/// 404'd — subtitles, thumbnails and alt-audio silently died for the rest of the
/// session. The main pipeline only ever writes `index.m3u8`, `seg_%05d.{ts,m4s}`
/// and (fMP4) `init.mp4`, so a whitelist delete clears the stale playlist +
/// segments (numbering continuity is held by `-start_number`, not by keeping old
/// files) while leaving the sidecars — including an in-progress
/// `subtitles.vtt.partial` — untouched.
async fn clear_pipeline_outputs(dir: &PathBuf, id: &str) {
    let mut entries = match tokio::fs::read_dir(dir).await {
        Ok(e) => e,
        Err(e) => {
            if e.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(session = %id, error = %e, "failed to read session dir for pre-respawn clear");
            }
            return;
        }
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let is_pipeline_output = name == "index.m3u8"
            || name == "init.mp4"
            || (name.starts_with("seg_") && (name.ends_with(".ts") || name.ends_with(".m4s")));
        if is_pipeline_output
            && let Err(e) = tokio::fs::remove_file(entry.path()).await
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(session = %id, file = %name, error = %e, "failed to remove pipeline output in pre-respawn clear");
        }
    }
}

impl Session {
    fn repairable_copy(&self) -> bool {
        !self.restart_refused
            && !self.tolerant
            && !crate::args::is_live_media_kind(&self.info_kind)
            && matches!(
                self.plan,
                TranscodePlan::Transcode {
                    video: crate::plan::VideoOp::Copy,
                    segment_format: SegmentFormat::MpegTs,
                    ..
                }
            )
    }

    fn manifest_path(&self) -> PathBuf {
        self.asset_dir("index.m3u8").join("index.m3u8")
    }

    fn info(&self, id: &str) -> SessionInfo {
        SessionInfo {
            session_id: id.to_string(),
            media_kind: self.info_kind.clone(),
            media_id: self.info_id,
            sub: self.sub.clone(),
            started_at: self.started_at,
            last_seen: self.last_seen,
            start_secs: self.position_secs(),
            restarts: self.restarts,
            manifest_path: self.manifest_path().to_string_lossy().into_owned(),
            owner: self.owner.clone(),
            preencoded: self.is_preencoded(),
        }
    }

    /// Alternate-audio renditions to advertise in this session's native master,
    /// or empty when the flag is off, the plan selected no extra tracks, or this
    /// isn't a transcode plan. The PRIMARY (English-preferred) track is the
    /// in-band rendition (`DEFAULT=YES`, no URI — it stays muxed in the video
    /// variant, so the main pipeline is untouched); each EXTRA track becomes a
    /// separate `audio_{n}.m3u8` URI rendition produced by
    /// [`SessionManager::spawn_audio_renditions`]. The two never collide —
    /// [`crate::plan::plan_extra_audio`] excludes the primary index.
    fn alt_audio_renditions(&self) -> Vec<AudioRendition> {
        if !crate::trickplay::alt_audio_enabled() || !alt_audio_advertisable(self.start_secs) {
            return Vec::new();
        }
        let TranscodePlan::Transcode {
            audio_index,
            extra_audio,
            ..
        } = &self.plan
        else {
            return Vec::new();
        };
        audio_group(&self.audio_tracks, *audio_index, extra_audio)
    }

    /// The `alt_audio` (hls.js) twin of [`Self::alt_audio_renditions`]: the
    /// plan's `alt_audio` tracks, each an `audio_{n}.m3u8` written by the web
    /// rendition pass. Not gated on the resume offset — that pass seeks with the
    /// main pipeline and shares its timestamp origin, so a resumed session lines
    /// up too. Empty without the flag or for a single-audio title.
    fn web_audio_renditions(&self) -> Vec<AudioRendition> {
        let TranscodePlan::Transcode {
            audio_index,
            alt_audio,
            ..
        } = &self.plan
        else {
            return Vec::new();
        };
        audio_group(&self.audio_tracks, *audio_index, alt_audio)
    }
}

/// One `aud` group: the primary track in-band (`DEFAULT=YES`, no URI) and each
/// of `extras` as its own `audio_{n}.m3u8` rendition, names made unique. Empty
/// when there are no extras (a lone in-band track needs no group).
fn audio_group(
    tracks: &[AudioTrack],
    primary: usize,
    extras: &[(usize, crate::plan::AudioOp)],
) -> Vec<AudioRendition> {
    if extras.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(extras.len() + 1);
    out.push(rendition_from(tracks.get(primary), primary, true, None));
    for (idx, _op) in extras {
        out.push(rendition_from(tracks.get(*idx), *idx, false, Some(*idx)));
    }
    dedupe_rendition_names(&mut out);
    out
}

/// Force every rendition in an alternate-audio group to a DISTINCT `NAME`, as
/// RFC 8216 §4.3.4.1.1 requires ("All EXT-X-MEDIA tags in the same Group MUST
/// have different NAME attributes"). [`rendition_from`] derives `NAME` from the
/// language tag, so the single most common multi-audio layout — an English main
/// track plus an English commentary — would otherwise emit two `NAME="eng"`
/// lines in the same group, which AVPlayer collapses into one picker entry (the
/// commentary becomes unselectable) or mis-keys selection between. On a collision
/// the later entries get a positional suffix (`"eng"`, `"eng (2)"`, …); the first
/// keeps its bare name. Pure over the rendition list so it is unit-testable
/// without touching the process-global `TRANSCODER_ALT_AUDIO` env or a Session.
fn dedupe_rendition_names(renditions: &mut [AudioRendition]) {
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for r in renditions.iter_mut() {
        if seen.insert(r.name.clone()) {
            continue;
        }
        // Name already taken; take the smallest positional suffix that is free
        // (guarding against a suffixed candidate itself colliding).
        let base = r.name.clone();
        let mut n = 2u32;
        let unique = loop {
            let candidate = format!("{base} ({n})");
            if seen.insert(candidate.clone()) {
                break candidate;
            }
            n += 1;
        };
        r.name = unique;
    }
}

/// Whether an alternate-audio group is coherent to advertise for a session at
/// this resume offset. The rendition passes ([`crate::trickplay::audio_rendition_args`])
/// deliberately carry NO `-ss` — each covers the WHOLE title from 0 with
/// source-rooted timestamps — but a RESUMED (`-ss`) video variant re-stamps its
/// PTS from ~0 while sitting at an absolute playlist position, so at the resume
/// point the video segment carries PTS ~0 and the audio rendition segment
/// carries PTS ~`start_secs`. RFC 8216 requires renditions played together to
/// share a timeline, so that full-resume-distance disagreement leaves AVPlayer
/// no consistent cross-rendition sync anchor (offset audio / refused switch /
/// stall). A from-start session (`start_secs == 0`) aligns because both pipelines
/// then start their mux clocks identically. Until the main pipeline is taught to
/// keep absolute PTS on resume (`-output_ts_offset`) AND that is validated on a
/// real Apple TV, suppress the group on any resumed (or post-seek) session — the
/// primary stays muxed in-band, so resume playback is unaffected; only the extra
/// language picker is withheld until a from-start play.
fn alt_audio_advertisable(start_secs: u64) -> bool {
    start_secs == 0
}

/// Build one [`AudioRendition`] from an optional source [`AudioTrack`]. `NAME`
/// prefers the language tag, then the track title, then a positional fallback —
/// it is required and must never be empty. `uri_index` is `Some` for a
/// separately-segmented rendition (`audio_{n}.m3u8`) and `None` for the in-band
/// primary.
pub(crate) fn rendition_from(
    track: Option<&AudioTrack>,
    position: usize,
    is_default: bool,
    uri_index: Option<usize>,
) -> AudioRendition {
    let language = track
        .and_then(|t| t.language.clone())
        .filter(|l| !l.trim().is_empty());
    let name = language
        .clone()
        .or_else(|| {
            track
                .and_then(|t| t.title.clone())
                .filter(|s| !s.trim().is_empty())
        })
        .unwrap_or_else(|| format!("Audio {}", position + 1));
    AudioRendition {
        name,
        language,
        is_default,
        uri: uri_index.map(crate::trickplay::audio_playlist_name),
    }
}

/// True for the on-disk assets an alternate-audio rendition pass writes — its
/// media playlist (`audio_{n}.m3u8`) and segments (`audio_{n}_%05d.ts`). The
/// segment route waits briefly on these (like the frontier video segments and
/// the sidecar VTT) so a fetch that races the detached pass' first write retries
/// instead of hard-404ing. Only rendition files start with `audio_`.
pub(crate) fn is_audio_rendition_asset(name: &str) -> bool {
    name.starts_with("audio_") && (name.ends_with(".ts") || name.ends_with(".m3u8"))
}

/// Errors a start can return.
#[derive(Debug, thiserror::Error)]
pub enum StartError {
    #[error("transcoder busy (cpu_cap={})", .0.cpu_cap)]
    Busy(Busy),
    #[error("failed to prepare session: {0}")]
    Io(String),
    #[error("failed to spawn ffmpeg: {0}")]
    Spawn(String),
    #[error("source path is not within an allowed media root: {0}")]
    Forbidden(String),
    #[error("transcode_planning_timeout")]
    PlanningTimeout,
    #[error("dolby_vision_unsupported")]
    DolbyVisionUnsupported,
}

/// Lexically normalize a path — resolve `.` and `..` components WITHOUT touching
/// the filesystem (so it works for not-yet-existing paths and in tests) and
/// without following symlinks. `..` that would climb above the root is clamped.
/// Used by [`path_within_roots`] so a crafted `source_path` cannot escape the
/// configured media root via `../` before we hand it to ffmpeg.
fn lexically_normalize(p: &std::path::Path) -> std::path::PathBuf {
    use std::path::Component;
    let mut out: Vec<Component> = Vec::new();
    for comp in p.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => match out.last() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                // Can't climb above an absolute root / prefix — ignore.
                Some(Component::RootDir) | Some(Component::Prefix(_)) => {}
                // Relative path with a leading `..` — preserve it (it can never
                // be "within" an absolute root anyway, so it will be rejected).
                _ => out.push(Component::ParentDir),
            },
            c => out.push(c),
        }
    }
    out.iter().map(|c| c.as_os_str()).collect()
}

/// True when `input` lexically resolves to a location under at least one of
/// `roots`. Both sides are normalized the same way so `..` cannot smuggle the
/// path outside a root. An empty `roots` slice means "no confinement"; callers
/// must check that separately.
fn path_within_roots(input: &str, roots: &[PathBuf]) -> bool {
    let norm = lexically_normalize(std::path::Path::new(input));
    roots
        .iter()
        .any(|r| norm.starts_with(lexically_normalize(r)))
}

/// Codecs that may use VAAPI decode (`-hwaccel vaapi
/// -hwaccel_output_format vaapi`) on this Intel iGPU. AV1/VP9 are excluded even
/// though the iGPU can decode them because their VAAPI-decoded surfaces are
/// unusable by the downstream VPP/Vulkan filters; they must CPU-decode. Anything
/// else outside this set — notably MPEG-4 part 2 / DivX, which modern Intel
/// fixed-function decode dropped — has NO software fallback and would hard-fail
/// the session. The list is deliberately conservative: an omission merely costs
/// a CPU decode, whereas a wrongly-included codec breaks playback.
fn is_vaapi_hw_decodable(codec: &str) -> bool {
    matches!(
        codec.trim().to_ascii_lowercase().as_str(),
        "hevc" | "h265" | "h264" | "avc" | "avc1"
    )
}

/// Why a supervisor respawn is happening — drives the resume position.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RespawnMode {
    /// A user seek: the session's `start_secs` was just set to the seek target
    /// and the respawn must honor it exactly.
    Seek,
    /// Crash recovery: the child died mid-encode. Resume at the approximate
    /// FURTHEST-ENCODED position, not the stale grant/seek offset — otherwise
    /// every crash silently rewinds playback to where the session started.
    Crash,
}

pub(crate) fn picture_size_args(path: &str) -> Vec<String> {
    let mut a: Vec<String> = [
        "-v",
        "error",
        "-select_streams",
        "v:0",
        "-show_entries",
        "stream=width,height",
        "-of",
        "csv=p=0",
    ]
    .map(String::from)
    .into();
    a.extend(media_core::local_input::LOCAL_INPUT.map(String::from));
    a.extend(["-i".into(), launch::file_arg(path)]);
    a
}

/// True when the first video stream of `path` has an odd coded width or
/// height. Header-only ffprobe, bounded by a timeout; ANY failure is `false`.
pub(crate) async fn probe_odd_picture_size(ffmpeg_bin: &str, path: &str) -> bool {
    let bin = crate::routes::ffprobe_bin(ffmpeg_bin);
    let Ok(mut cmd) = launch::command(Tool::Ffprobe, bin, &picture_size_args(path)) else {
        return false;
    };
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::null());
    match crate::keyframes::output_within(&mut cmd, Duration::from_secs(5)).await {
        Some(o) if o.status.success() => is_odd_picture_size(&o.stdout),
        _ => false,
    }
}

/// Parse [`probe_odd_picture_size`]'s `width,height` line. Anything that is
/// not two positive integers is "not known to be odd".
fn is_odd_picture_size(stdout: &[u8]) -> bool {
    let text = String::from_utf8_lossy(stdout);
    let Some(line) = text.lines().map(str::trim).find(|l| !l.is_empty()) else {
        return false;
    };
    let mut dims = line.split(',').map(|d| d.trim().parse::<u32>());
    match (dims.next(), dims.next()) {
        (Some(Ok(w)), Some(Ok(h))) if w > 0 && h > 0 => w % 2 == 1 || h % 2 == 1,
        _ => false,
    }
}

/// Parse a segment file name (`seg_%05d.ts`) into its index.
pub(crate) fn segment_index(name: &str) -> Option<u64> {
    // `.ts` for MPEG-TS sessions, `.m4s` for fMP4 (HEVC copy) sessions.
    let stem = name.strip_prefix("seg_")?;
    let stem = stem
        .strip_suffix(".ts")
        .or_else(|| stem.strip_suffix(".m4s"))?;
    stem.parse().ok()
}

/// The highest segment index present in a session dir, or `None` when the dir
/// is unreadable or holds no segments. The HLS sliding window
/// (`delete_segments`) prunes from the OLDEST end, so the max index present is
/// the furthest segment the previous child wrote — even after pruning.
async fn max_segment_index(dir: &PathBuf) -> Option<u64> {
    let mut rd = tokio::fs::read_dir(dir).await.ok()?;
    let mut max: Option<u64> = None;
    while let Ok(Some(entry)) = rd.next_entry().await {
        if let Some(idx) = entry.file_name().to_str().and_then(segment_index) {
            max = Some(max.map_or(idx, |m| m.max(idx)));
        }
    }
    max
}

/// Restart budget carried into the next crash, given how long the child that
/// just died had been running.
///
/// `MAX_RESTARTS` was session-LIFETIME: three transient hiccups spread over a
/// two-hour movie (each followed by a long healthy run) permanently tore the
/// session down on the third, exactly like a tight crash-loop. A child that
/// ran for [`HEALTHY_RUN_RESET`] or longer proves the respawn recipe works, so
/// its crash starts a fresh budget; only consecutive SHORT-lived children
/// (the real crash-loop signature) accumulate toward the cap. Pure so the
/// decision is unit-testable without 60s waits.
///
/// A failed RESPAWN (no child ever ran) must pass `ran_for = 0` — counting
/// time since the last successful spawn would reset the budget on every retry
/// and livelock a permanently-broken respawn.
fn effective_restart_count(prev: u32, ran_for: Duration) -> u32 {
    if ran_for >= HEALTHY_RUN_RESET {
        0
    } else {
        prev
    }
}

/// Approximate furthest-encoded position for a crash respawn: the offset the
/// crashed child was spawned at (`spawn_secs`, its baked `-ss`) plus the
/// segments it wrote (`next_number - prev_number`) times the segment length.
/// Pure so the math is unit-testable without a real crash.
/// How far past the encoder's frontier a native segment request may be before
/// it is a jump to backfill rather than a wait (5 minutes of 2 s segments):
/// deep AVPlayer prefetch on a slow CPU encode must not re-seek the session.
const BACKFILL_AHEAD_SEGMENTS: u64 = 150;

fn crash_resume_secs(spawn_secs: u64, prev_number: u64, next_number: u64) -> u64 {
    spawn_secs + next_number.saturating_sub(prev_number) * u64::from(crate::args::HLS_SEGMENT_SECS)
}

/// What ONE ffmpeg child printed on stderr, as far as source damage goes.
/// Each spawn gets its own, so nothing an earlier child (or a reader that
/// outlived its child) printed can count for a later one.
#[derive(Default)]
struct StderrTail {
    /// Non-empty lines read so far.
    lines: std::sync::atomic::AtomicU64,
    /// Number (1-based) of the last line that named source damage; 0 = none.
    last_damage: std::sync::atomic::AtomicU64,
    /// FFmpeg could not open the device required for a DV re-encode.
    missing_vulkan: std::sync::atomic::AtomicBool,
}

enum ChildFailure {
    MissingVulkan,
    Damage,
    Other,
}

/// A damage line counts only among a child's LAST lines. ffmpeg prints the
/// error that ends the run at the very end (two or three lines); the same
/// words in a warning long before an unrelated death (a kill, a full disk)
/// must not turn a healthy copy into a re-encode.
const DAMAGE_TAIL_LINES: u64 = 8;

impl StderrTail {
    fn note(&self, line: &str) {
        let n = self.lines.fetch_add(1, Ordering::SeqCst) + 1;
        if crate::args::is_damage_stderr_line(line) {
            self.last_damage.store(n, Ordering::SeqCst);
        }
    }

    /// True when the child's closing lines named source damage. Meaningful
    /// once the stderr has been read to its end.
    fn died_of_damage(&self) -> bool {
        let last = self.last_damage.load(Ordering::SeqCst);
        last > 0 && self.lines.load(Ordering::SeqCst) - last < DAMAGE_TAIL_LINES
    }
}

/// Match the device FFmpeg was asked to initialize, not a reference to
/// Vulkan in a warning or a media title. The full VAAPI path names it vk.
fn vulkan_init_failed(line: &str) -> bool {
    line.starts_with("Failed to set value 'vulkan' for option 'init_hw_device'")
        || line.starts_with("Failed to set value 'vulkan=vk' for option 'init_hw_device'")
        || (line.starts_with("[Vulkan @ ")
            && line.ends_with("Unable to open the libvulkan library!"))
}

/// The stderr of a session's CURRENT child (see `SessionManager::stderr_watch`).
struct StderrWatch {
    /// The reader task; finishes at the child's stderr EOF.
    reader: tokio::task::JoinHandle<()>,
    tail: Arc<StderrTail>,
}

/// How long the supervisor waits for a dead child's stderr to be read to the
/// end before it decides whether the child died of the source.
const STDERR_DRAIN_TIMEOUT: Duration = Duration::from_millis(500);

/// How long [`copy_start_secs`] may take. Its answer decides where a damaged
/// film resumes, the film is already interrupted, and the box is at its
/// busiest exactly when several titles play: waiting is right, a wrong
/// position is not. (It was 2 s, which a loaded machine can exceed.)
const COPY_START_PROBE_TIMEOUT: Duration = Duration::from_secs(30);

/// ffmpeg's arguments to list the one packet a stream copy starts with.
pub(crate) fn copy_start_args(path: &str, start_secs: u64, start_millis: u32) -> Vec<String> {
    let mut a: Vec<String> = [
        "-v",
        "error",
        "-nostdin",
        "-copyts",
        "-start_at_zero",
        "-ss",
        &crate::args::input_seek(start_secs, start_millis, None).unwrap_or_else(|| "0".into()),
    ]
    .map(String::from)
    .into();
    a.extend(media_core::local_input::LOCAL_INPUT.map(String::from));
    a.extend(["-i".into(), launch::file_arg(path)]);
    a.extend(["-map", "0:v:0", "-c", "copy", "-frames:v", "1"].map(String::from));
    a.extend(["-f", "framecrc", "-"].map(String::from));
    a
}

/// Title time of the first picture a stream copy of `path` starts with when
/// asked to start at `start_secs`: the keyframe before it. ffmpeg itself is
/// asked, with the seek the session uses, so the two cannot disagree. Reads
/// one packet; `None` on any failure or after [`COPY_START_PROBE_TIMEOUT`].
async fn copy_start_secs(
    ffmpeg_bin: &str,
    path: &str,
    start_secs: u64,
    start_millis: u32,
) -> Option<f64> {
    let args = copy_start_args(path, start_secs, start_millis);
    let mut cmd = launch::command(Tool::Ffmpeg, ffmpeg_bin, &args).ok()?;
    cmd.stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let out = crate::keyframes::output_within(&mut cmd, COPY_START_PROBE_TIMEOUT).await?;
    first_packet_secs(&String::from_utf8_lossy(&out.stdout))
}

/// The first packet's time in ffmpeg's `framecrc` listing: a `#tb 0: 1/1000`
/// header, then `stream, dts, pts, …` lines.
fn first_packet_secs(listing: &str) -> Option<f64> {
    let base = listing.lines().find_map(|l| l.strip_prefix("#tb 0:"))?;
    let (num, den) = base.trim().split_once('/')?;
    let (num, den): (f64, f64) = (num.parse().ok()?, den.parse().ok()?);
    let packet = listing.lines().find(|l| !l.starts_with('#'))?;
    let pts: f64 = packet.split(',').nth(2)?.trim().parse().ok()?;
    let secs = pts * num / den;
    (secs.is_finite() && secs >= 0.0).then_some(secs)
}

/// `playlist` without its `#EXT-X-ENDLIST` line (see
/// [`SessionManager::media_playlist`]). Returned untouched when there is none.
fn without_endlist(playlist: Vec<u8>) -> Vec<u8> {
    const TAG: &[u8] = b"#EXT-X-ENDLIST";
    if !playlist.windows(TAG.len()).any(|w| w == TAG) {
        return playlist;
    }
    let mut out = Vec::with_capacity(playlist.len());
    for line in playlist.split_inclusive(|b| *b == b'\n') {
        if !line.starts_with(TAG) {
            out.extend_from_slice(line);
        }
    }
    out
}

/// What a damage repair does to the on-disk playlist (see
/// [`SessionManager::begin_damage_repair`]).
#[derive(Debug, PartialEq)]
struct DamageCut {
    /// The playlist to leave on disk: the entries that stay, without
    /// `#EXT-X-ENDLIST`. `None` when no entry stays (the file is removed and
    /// the tolerant child starts the playlist afresh).
    playlist: Option<String>,
    /// Seconds of media the CURRENT child wrote that stay: how far past the
    /// child's first picture the tolerant child resumes.
    kept_secs: f64,
}

/// Decide what survives of a playlist whose writer died on a damaged packet.
///
/// The LAST listed segment is the one it died in: ffmpeg lists it, truncated,
/// together with `#EXT-X-ENDLIST`, on its way out. The muxer only stops at a
/// packet it cannot parse at all; packets damaged less badly pass into the
/// segments before that one (a decoder still chokes on them), so the segment
/// BEFORE the last is suspect too. Both are cut and written again by the
/// tolerant child, except:
/// * a segment a client already fetched (`max_served`) is never replaced, and
/// * a segment of an EARLIER child (`index < current_first`) is never
///   replaced: its timeline is not this child's to rewrite.
///
/// Nothing ahead of the damage is skipped: the resume point is the end of
/// what stays, so the tolerant child at worst writes again what was cut.
fn plan_damage_cut(playlist: &str, current_first: u64, max_served: Option<u64>) -> DamageCut {
    let entries = listed_segments(playlist);
    let keep = entries.len().saturating_sub(2);
    cut_playlist(playlist, &entries, keep, current_first, max_served)
}

/// The segments a playlist lists, in its order: (line of the URI, segment
/// index, EXTINF seconds).
fn listed_segments(playlist: &str) -> Vec<(usize, u64, f64)> {
    let mut entries = Vec::new();
    let mut extinf = 0.0;
    for (n, line) in playlist.lines().enumerate() {
        if let Some(rest) = line.strip_prefix("#EXTINF:") {
            extinf = rest
                .split(',')
                .next()
                .and_then(|d| d.trim().parse::<f64>().ok())
                .unwrap_or(0.0);
        } else if let Some(idx) = segment_index(line.trim()) {
            entries.push((n, idx, extinf));
            extinf = 0.0;
        }
    }
    entries
}

/// `playlist` cut after its first `keep` entries, or later: an earlier
/// child's segments and those a client fetched always stay.
fn cut_playlist(
    playlist: &str,
    entries: &[(usize, u64, f64)],
    keep: usize,
    current_first: u64,
    max_served: Option<u64>,
) -> DamageCut {
    let lines: Vec<&str> = playlist.lines().collect();
    let earlier = entries.iter().filter(|e| e.1 < current_first).count();
    let served = entries
        .iter()
        .filter(|e| max_served.is_some_and(|m| e.1 <= m))
        .count();
    let keep = keep.max(earlier).max(served).min(entries.len());
    let kept_secs = entries[..keep]
        .iter()
        .filter(|e| e.1 >= current_first)
        .map(|e| e.2)
        .sum::<f64>();
    let playlist = keep.checked_sub(1).map(|last| {
        let mut text = lines[..=entries[last].0].join("\n");
        text.push('\n');
        text
    });
    DamageCut {
        playlist,
        kept_secs,
    }
}

/// What the supervisor has seen the current ffmpeg write.
///
/// ffmpeg's HLS muxer drops a failed write: on a full disk it goes on listing
/// segments that are empty files, prints nothing and exits 0 (seen on 9.0.2).
/// Players got 200s without a picture and nothing was logged, so the segments
/// are looked at here.
#[derive(Default)]
struct OutputWatch {
    /// First segment number not yet seen to hold media.
    next: u64,
    /// The newest playlist whose segments all held media. A full disk can
    /// empty the playlist itself, and with it the list of the good segments.
    playlist: String,
}

impl OutputWatch {
    /// Whether ffmpeg claims media in `dir` that is not there. `exited`: it is
    /// gone, so no file is about to be filled.
    async fn write_failed(&mut self, dir: &std::path::Path, exited: bool) -> bool {
        let Ok(text) = tokio::fs::read_to_string(dir.join("index.m3u8")).await else {
            return false;
        };
        let entries = listed_segments(&text);
        for (line, index, secs) in &entries {
            if *index < self.next {
                continue;
            }
            // A zero-length entry is a refused start, not a failed write
            // (see begin_untimed_retry).
            let name = text.lines().nth(*line).unwrap_or_default().trim();
            if *secs > 0.0 && is_empty_file(&dir.join(name)).await {
                return true;
            }
            self.next = index + 1;
        }
        if !entries.is_empty() {
            self.playlist = text;
            return false;
        }
        // The playlist came out empty too. One empty segment may be about to
        // be filled, unless ffmpeg is gone; two are not.
        text.is_empty() && empty_segments(dir).await > usize::from(!exited)
    }
}

async fn is_empty_file(path: &std::path::Path) -> bool {
    tokio::fs::metadata(path)
        .await
        .is_ok_and(|m| m.is_file() && m.len() == 0)
}

async fn empty_segments(dir: &std::path::Path) -> usize {
    let mut n = 0;
    if let Ok(mut rd) = tokio::fs::read_dir(dir).await {
        while let Ok(Some(entry)) = rd.next_entry().await {
            let name = entry.file_name();
            let segment = name.to_str().is_some_and(|n| segment_index(n).is_some());
            n += usize::from(segment && is_empty_file(&entry.path()).await);
        }
    }
    n
}

/// How the supervisor deals with a scratch disk that has run full.
#[derive(Clone)]
struct Scratch {
    /// Whether the disk under a session's dir can take more segments.
    has_room: Arc<dyn Fn(&std::path::Path) -> bool + Send + Sync>,
    check_every: Duration,
    give_up_after: Duration,
}

impl Default for Scratch {
    fn default() -> Self {
        Scratch {
            has_room: Arc::new(disk_has_room),
            check_every: OUTPUT_CHECK_INTERVAL,
            give_up_after: SCRATCH_WAIT,
        }
    }
}

/// Room for a few dozen segments of the largest films (512 MB), or a
/// twentieth of a small disk. Unknown reads as room: the restart cap bounds
/// what follows.
fn disk_has_room(dir: &std::path::Path) -> bool {
    disk_space(dir).is_none_or(|(free, total)| free >= (total / 20).min(512 << 20))
}

/// Free and total bytes of the file system holding `dir`.
pub(crate) fn disk_space(dir: &std::path::Path) -> Option<(u64, u64)> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
    // SAFETY: `path` is NUL-terminated and outlives the call; statvfs only
    // writes the struct it is given, for which all-zero is a valid value.
    let (rc, fs) = unsafe {
        let mut fs: libc::statvfs = std::mem::zeroed();
        (libc::statvfs(path.as_ptr(), &mut fs), fs)
    };
    if rc != 0 {
        return None;
    }
    #[allow(clippy::unnecessary_cast)] // u32 on macOS, u64 on Linux
    let (free, total, unit) = (fs.f_bavail as u64, fs.f_blocks as u64, fs.f_frsize as u64);
    Some((free.saturating_mul(unit), total.saturating_mul(unit)))
}

/// Whether the playlist at `manifest` lists segments and none of them holds
/// media: what ffmpeg leaves when the muxer refuses its first packets (one
/// segment, `#EXTINF:0.000000`). A child that died before it listed anything
/// is not this.
async fn listed_only_empty_segments(manifest: &std::path::Path) -> bool {
    let durations: Vec<f64> = tokio::fs::read_to_string(manifest)
        .await
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.strip_prefix("#EXTINF:"))
        .filter_map(|v| v.trim_end_matches(',').trim().parse::<f64>().ok())
        .collect();
    !durations.is_empty() && durations.iter().all(|d| *d <= 0.0)
}

/// Where a crash respawn resumes: `(start_number argument, first new segment)`.
/// What the dead child finished is the timeline the new child continues, and
/// a player behind the encoder frontier still needs it, so it stays and the
/// new child appends (`append_list`, which also writes the seam's
/// #EXT-X-DISCONTINUITY). ffmpeg lists a segment only once it is complete, so
/// any newer segment file is half-written and is removed. An appending ffmpeg
/// numbers from `-start_number` plus the segments it parsed (checked against
/// ffmpeg 7.1), so the argument is the first listed segment.
async fn crash_resume(dir: &PathBuf, prev_number: u64, id: &str) -> (u64, u64) {
    let listed: Vec<u64> = tokio::fs::read_to_string(dir.join("index.m3u8"))
        .await
        .unwrap_or_default()
        .lines()
        .filter_map(segment_index)
        .collect();
    let (start_arg, next) = match listed.first() {
        Some(&first) => (first, first + listed.len() as u64),
        None => (prev_number, prev_number),
    };
    if let Ok(mut rd) = tokio::fs::read_dir(dir).await {
        while let Ok(Some(entry)) = rd.next_entry().await {
            let name = entry.file_name();
            let Some(idx) = name.to_str().and_then(segment_index) else {
                continue;
            };
            if idx >= next
                && let Err(e) = tokio::fs::remove_file(entry.path()).await
                && e.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(session = %id, file = ?name, error = %e, "failed to remove half-written segment");
            }
        }
    }
    (start_arg, next)
}

/// Where a session starts on the native manifest's absolute segment grid (see
/// [`SessionManager::grid_start`]).
struct GridStart {
    /// The offset the session records: whole seconds, inside the first segment.
    secs: u64,
    /// That segment's number (`-start_number`).
    number: u64,
    /// Copy-remux resume only: the source time of the keyframe that segment
    /// starts on, which the copied video must start on too.
    keyframe_secs: Option<f64>,
    /// Copy-remux only: `-hls_time` when the default would not write the
    /// playlist's segments from here on.
    hls_secs: Option<f64>,
}

/// `Some` for a copy that must not cut with the default `-hls_time`.
fn off_default_hls_secs(hls_secs: f64) -> Option<f64> {
    (hls_secs != f64::from(crate::args::HLS_SEGMENT_SECS)).then_some(hls_secs)
}

/// Last direct-play subtitle poll time keyed by `(source_path, principal_sub)`.
type DirectViewerTimes = HashMap<(String, Option<String>), std::time::Instant>;

/// Shared, cheap-to-clone manager (Arc'd map + config).
#[derive(Clone)]
pub struct SessionManager {
    sessions: Arc<Mutex<HashMap<SessionId, Session>>>,
    limiter: Limiter,
    ffmpeg_bin: String,
    tmp_root: PathBuf,
    encoder: HwEncoder,
    /// Directories ffmpeg is allowed to read source media from. Empty = no
    /// confinement (dev/tests). Set from `TRANSCODER_MEDIA_ROOT` in prod so an
    /// authorized caller still cannot point ffmpeg at arbitrary container files
    /// (defense-in-depth behind the principal_layer auth gate).
    media_roots: Vec<PathBuf>,
    /// When set, eligible VAAPI re-encodes run the FULL hardware pipeline
    /// (GPU decode → tonemap_vaapi/scale_vaapi → h264_vaapi, no CPU round-trip).
    /// Set by `main.rs` only after a boot probe confirms the iGPU's VAAPI VPP +
    /// encode chain works (see [`crate::encoders::vaapi_full_hw_supported`]); off
    /// by default so the manager falls back to the proven software-decode path.
    vaapi_hw_decode: bool,
    /// Codecs a video re-encode may target beyond H.264 (default: none). Set
    /// by `main.rs` from `TRANSCODER_REENCODE_CODECS` AFTER the boot probe
    /// proved the selected family's encoder for each one; the grant route
    /// hands it to the planner. See [`crate::plan::ReencodePolicy`].
    reencode_policy: Arc<crate::plan::ReencodePolicy>,
    /// Whether an HDR copy may get a native master (`TRANSCODER_HDR_MASTER`,
    /// read at boot; see [`crate::hdr_master`]).
    hdr_master: bool,
    /// Per-identity async gates that serialize same-title `start` calls so a
    /// duplicate / rapid-retry grant coalesces onto one session instead of each
    /// racing for a slot. Keyed by [`SessionManager::coalesce_key`]; entries are
    /// pruned in the idle sweep once no `start` holds a key. Without this, a user
    /// replaying a title whose previous (CPU-capped) session is still draining
    /// 503'd against the single CPU slot — surfaced in the app as "temporarily
    /// unavailable". See [`SessionManager::start`] for the coalesce/supersede
    /// policy.
    start_gates: Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>>,
    /// Durable directory (under the scratch root) holding per-file keyframe
    /// caches, so a COPY-remux session can synthesize a finite VOD playlist
    /// without a ~17s probe on the manifest path. See [`crate::keyframes`].
    cache_root: PathBuf,
    /// Source paths whose keyframe probe is in flight, so concurrent manifest
    /// polls (AVPlayer re-reads an EVENT playlist every few seconds) and the
    /// warmer never launch a second full-file demux for the same file — which
    /// would be a redundant I/O storm against the library disk.
    warming: Arc<Mutex<std::collections::HashSet<String>>>,
    /// Directories of recently-played titles, newest-first and bounded. The
    /// keyframe warmer drains these BEFORE the alphabetical library scan so the
    /// show you're actively watching (and its sibling episodes) get a finite VOD
    /// scrubber instead of the "live" badge + edge-stall — without that, on a
    /// 20k-episode library the gentle warmer reaches new episodes only after
    /// hours/days, so a first play serves ffmpeg's still-growing EVENT playlist.
    hot_dirs: Arc<Mutex<std::collections::VecDeque<PathBuf>>>,
    /// Abort handles of each session's detached sidecar passes (subtitles,
    /// trick-play thumbs, alt audio). stop() aborts them: dropping a task's
    /// future drops its Child, and kill_on_drop kills the ffmpeg.
    sidecar_tasks: Arc<std::sync::Mutex<HashMap<SessionId, Vec<tokio::task::AbortHandle>>>>,
    /// What each session's CURRENT ffmpeg child said on stderr about the
    /// source: the reader task, and whether it saw a damage line. Kept here
    /// rather than on the session because a child can print and die before
    /// its session is in the map. See [`SessionManager::begin_damage_repair`].
    stderr_watch: Arc<std::sync::Mutex<HashMap<SessionId, StderrWatch>>>,
    scratch: Scratch,
    /// Sessions with a backfill seek in flight: AVPlayer asks for several
    /// segments at once, and each must not start its own respawn.
    backfilling: Arc<Mutex<std::collections::HashSet<SessionId>>>,
    /// Measures this ffmpeg's `afir` when a room profile is first played.
    fir_probe: Arc<FirProbe>,
    /// Shared by the background boot check and live DV conversions.
    dolby_vision: Arc<crate::encoders::DolbyVisionProbe>,
    /// One nightly subtitle preparation at a time.
    subprep: Arc<tokio::sync::Semaphore>,
    /// One session-less quick subtitle extraction at a time, and the source
    /// files that have one running.
    quick_slot: Arc<tokio::sync::Semaphore>,
    quick_subs: Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
    /// When a quick extraction last began for a file. A stream that cannot be
    /// converted is never cached, and the player goes on asking.
    quick_tried: Arc<std::sync::Mutex<HashMap<String, std::time::Instant>>>,
    /// First-play reading of image subtitles: one file at a time, and the
    /// files running or waiting (see [`Self::spawn_image_subtitles`]).
    image_slot: Arc<tokio::sync::Semaphore>,
    image_reads: ImageReads,
    /// When a viewer without a session last asked for a file's tracks, keyed
    /// per `(path, principal_sub)` (`None` in unverified dev mode).
    image_asked: Arc<std::sync::Mutex<DirectViewerTimes>>,
    /// When a first-play image read last timed out or failed transiently, so
    /// direct-play polling does not spin on a stuck or unreadable file.
    image_retry: Arc<std::sync::Mutex<HashMap<String, std::time::Instant>>>,
    /// `None`: picture subtitles are read by the nightly pass only.
    play_ocr: Option<PlayOcrPolicy>,
    /// The pre-encode store, when `TRANSCODER_PREENCODE_DIR` is set. `None`
    /// leaves every code path exactly as it was.
    preencode: Option<Arc<crate::preencode::Handle>>,
    /// Play counters (live vs pre-encoded, time to first segment, busy).
    play_metrics: Arc<crate::preencode::PlayMetrics>,
}

impl SessionManager {
    /// Build a manager. `encoder` is the already-resolved (boot-detected)
    /// hardware encoder family.
    pub fn new(
        limiter: Limiter,
        ffmpeg_bin: String,
        tmp_root: PathBuf,
        encoder: HwEncoder,
    ) -> Self {
        let cache_root = tmp_root.join(crate::keyframes::KFCACHE_DIRNAME);
        SessionManager {
            sessions: Arc::new(Mutex::new(HashMap::new())),
            limiter,
            fir_probe: Arc::new(FirProbe::new(ffmpeg_bin.clone())),
            dolby_vision: Arc::default(),
            ffmpeg_bin,
            tmp_root,
            encoder,
            media_roots: Vec::new(),
            vaapi_hw_decode: false,
            reencode_policy: Arc::default(),
            hdr_master: crate::hdr_master::enabled(),
            start_gates: Arc::new(Mutex::new(HashMap::new())),
            cache_root,
            warming: Arc::new(Mutex::new(std::collections::HashSet::new())),
            hot_dirs: Arc::new(Mutex::new(std::collections::VecDeque::new())),
            sidecar_tasks: Arc::new(std::sync::Mutex::new(HashMap::new())),
            stderr_watch: Arc::new(std::sync::Mutex::new(HashMap::new())),
            scratch: Scratch::default(),
            backfilling: Arc::new(Mutex::new(std::collections::HashSet::new())),
            subprep: Arc::new(tokio::sync::Semaphore::new(1)),
            quick_slot: Arc::new(tokio::sync::Semaphore::new(1)),
            quick_subs: Arc::new(std::sync::Mutex::new(std::collections::HashSet::new())),
            quick_tried: Arc::new(std::sync::Mutex::new(HashMap::new())),
            image_slot: Arc::new(tokio::sync::Semaphore::new(1)),
            image_reads: Arc::default(),
            image_asked: Arc::new(std::sync::Mutex::new(HashMap::new())),
            image_retry: Arc::new(std::sync::Mutex::new(HashMap::new())),
            play_ocr: PlayOcrPolicy::from_setting(
                std::env::var("TRANSCODER_PLAY_OCR_MBPS").ok().as_deref(),
            ),
            preencode: None,
            play_metrics: Arc::new(crate::preencode::PlayMetrics::default()),
        }
    }

    pub fn fir_probe(&self) -> &FirProbe {
        &self.fir_probe
    }

    pub(crate) async fn dolby_vision_available(&self) -> bool {
        self.dolby_vision.available(&self.ffmpeg_bin).await
    }

    /// Use an answered probe: tests run a stub instead of ffmpeg.
    #[cfg(test)]
    pub(crate) fn with_fir_probe(mut self, probe: FirProbe) -> Self {
        self.fir_probe = Arc::new(probe);
        self
    }

    /// Record `dir` as a recently-played source directory (newest-first, deduped,
    /// bounded). Consumed by `run_keyframe_warmer` to prioritize the show the
    /// user is actually watching.
    async fn note_hot_dir(&self, dir: PathBuf) {
        const MAX_HOT_DIRS: usize = 12;
        let mut hot = self.hot_dirs.lock().await;
        hot.retain(|d| d != &dir);
        hot.push_front(dir);
        hot.truncate(MAX_HOT_DIRS);
    }

    /// Restrict source media to the given root directories. Returns `self` for
    /// chaining off [`SessionManager::new`]. An empty list leaves confinement
    /// off. Paths are compared lexically (see `path_within_roots`).
    /// Configured source-path allow-list (empty = unconfined; see
    /// [`crate::routes::require_media_root`] for the boot-time gate).
    pub fn media_roots(&self) -> &[PathBuf] {
        &self.media_roots
    }

    /// The single source-path gate: every entry point that hands a caller-
    /// supplied path to ffmpeg/ffprobe (start, warm, the grant pre-probe) must
    /// route through here so confinement cannot be bypassed by ordering.
    pub fn is_source_path_allowed(&self, input: &str) -> bool {
        self.media_roots.is_empty() || path_within_roots(input, &self.media_roots)
    }

    pub fn with_media_roots(mut self, roots: Vec<PathBuf>) -> Self {
        self.media_roots = roots;
        self
    }

    /// Set the `TRANSCODER_HDR_MASTER` switch without touching the process
    /// environment other tests read.
    #[cfg(test)]
    pub(crate) fn with_hdr_master(mut self, on: bool) -> Self {
        self.hdr_master = on;
        self
    }

    /// Enable/disable the full-hardware VAAPI pipeline (chainable form, for
    /// tests). In `main.rs` use [`SessionManager::set_vaapi_hw_decode`] after the
    /// boot probe.
    pub fn with_vaapi_hw_decode(mut self, on: bool) -> Self {
        self.vaapi_hw_decode = on;
        self
    }

    /// Enable/disable the full-hardware VAAPI pipeline in place. `main.rs` calls
    /// this once at boot with the result of the VAAPI VPP+encode capability probe
    /// (only meaningful when the resolved encoder is VAAPI).
    pub fn set_vaapi_hw_decode(&mut self, on: bool) {
        self.vaapi_hw_decode = on;
    }

    /// Set the RESOLVED re-encode codec policy (flag ∩ boot probe). Called
    /// once from `main.rs` before the manager is shared; the default is
    /// H.264 only.
    pub fn set_reencode_policy(&mut self, policy: crate::plan::ReencodePolicy) {
        self.reencode_policy = Arc::new(policy);
    }

    /// The re-encode codec policy the grant route plans with.
    pub fn reencode_policy(&self) -> &crate::plan::ReencodePolicy {
        &self.reencode_policy
    }

    /// Construct from the environment: `TRANSCODER_FFMPEG_BIN` (default
    /// `ffmpeg`), `TRANSCODER_TMP_DIR` (default `/tmp/eex-transcode`),
    /// concurrency caps, and `TRANSCODER_HW_ENCODER`.
    ///
    /// NOTE: this reads `TRANSCODER_HW_ENCODER` RAW — it does NOT verify the
    /// encoder is actually built into ffmpeg. Callers that have run boot-time
    /// detection (see [`crate::encoders::detect`]) MUST use
    /// [`SessionManager::from_env_with_encoder`] with the resolved encoder so a
    /// misconfigured HW family does not launch every ffmpeg with a `-c:v` the
    /// binary lacks (which would crash-loop the session → 503 to the user).
    pub fn from_env() -> Self {
        SessionManager::from_env_with_encoder(HwEncoder::from_env())
    }

    /// Construct from the environment, but with an already-resolved (boot-time
    /// detected) hardware encoder. This is the constructor `main.rs` uses after
    /// `encoders::detect().resolve(...)`, so the manager launches ffmpeg with an
    /// encoder the binary actually supports (and the CPU concurrency cap keys on
    /// the RESOLVED family, not the configured one).
    pub fn from_env_with_encoder(encoder: HwEncoder) -> Self {
        let ffmpeg_bin = std::env::var("TRANSCODER_FFMPEG_BIN").unwrap_or_else(|_| "ffmpeg".into());
        let tmp_root = std::env::var("TRANSCODER_TMP_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| std::env::temp_dir().join("eex-transcode"));
        // Optional path-list allow-list of directories ffmpeg may read
        // source media from (§ audit 1-3 defense-in-depth). Unset = no
        // confinement, preserving dev behavior.
        // The platform's path-list form: `:` on unix, `;` on Windows.
        let media_roots: Vec<PathBuf> =
            std::env::split_paths(&std::env::var_os("TRANSCODER_MEDIA_ROOT").unwrap_or_default())
                .filter(|p| !p.as_os_str().is_empty())
                .collect();
        SessionManager::new(
            Limiter::new(Caps::from_env()),
            ffmpeg_bin,
            tmp_root,
            encoder,
        )
        .with_media_roots(media_roots)
    }

    /// Remove session directories left over from a previous run (crash or
    /// restart). Call ONLY at boot, before any session exists. The VOD scratch
    /// now lives on durable disk (not the old auto-clearing RAM tmpfs), so
    /// orphaned `seg_*.ts`/`index.m3u8` dirs would otherwise accumulate forever
    /// and slowly fill the cache. Best-effort and fully logged; a missing root
    /// (first boot) is not an error.
    pub async fn sweep_scratch_on_boot(&self) {
        let mut rd = match tokio::fs::read_dir(&self.tmp_root).await {
            Ok(rd) => rd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(e) => {
                tracing::warn!(
                    root = %self.tmp_root.display(),
                    error = %e,
                    "scratch boot-sweep: cannot read scratch root"
                );
                return;
            }
        };
        let mut removed = 0u32;
        while let Ok(Some(entry)) = rd.next_entry().await {
            // The keyframe and subtitle caches live under the scratch root but
            // are DURABLE — they are not session dirs and must survive a restart.
            if entry.file_name() == crate::keyframes::KFCACHE_DIRNAME
                || entry.file_name() == crate::subcache::SUBCACHE_DIRNAME
                || self.is_preencode_dir(&entry.path())
            {
                continue;
            }
            if entry.file_type().await.map(|t| t.is_dir()).unwrap_or(false) {
                let path = entry.path();
                match tokio::fs::remove_dir_all(&path).await {
                    Ok(()) => removed += 1,
                    Err(e) => tracing::warn!(
                        path = %path.display(),
                        error = %e,
                        "scratch boot-sweep: failed to remove stale session dir"
                    ),
                }
            }
        }
        if removed > 0 {
            tracing::info!(
                removed,
                root = %self.tmp_root.display(),
                "scratch boot-sweep: cleared stale session dirs"
            );
        }
    }

    /// The hardware encoder this manager launches ffmpeg with (the resolved
    /// family once boot detection has run).
    pub fn encoder(&self) -> HwEncoder {
        self.encoder
    }

    pub fn limiter(&self) -> &Limiter {
        &self.limiter
    }

    /// The resolved ffmpeg binary path. The grant-time Dolby Vision probe derives
    /// `ffprobe` from it (same install prefix).
    pub fn ffmpeg_bin(&self) -> &str {
        &self.ffmpeg_bin
    }

    /// Does this session run the FULL-hardware VAAPI pipeline (GPU decode →
    /// VPP → encode, no CPU round-trip)? Mirrors `spawn_child`'s `hw_decode`
    /// gate AND `ffmpeg_args_for`'s burn-in restriction, so the concurrency
    /// accounting and the actual ffmpeg invocation can never drift.
    ///
    /// Everything else — including a VAAPI-ENCODE session whose decode/
    /// tone-map/scale run in software (full-HW probe failed, or the source
    /// codec/profile isn't safe for hardware decode, or a subtitle burn forces
    /// CPU frames) — loads the CPU materially and must be charged against the
    /// CPU cap. A 4K HDR software decode+tonemap saturates cores even when the
    /// final encode is on the GPU; charging by encoder family alone let several
    /// of those stack up and starve the box.
    ///
    /// Dolby Vision qualifies too (libplacebo applies the RPU on the GPU). On the
    /// software route it ran at 0.47x realtime for The Polar Express and 0.56x
    /// for a 4K Profile 8 title, so every 4K DV title stalled every few seconds
    /// and held the household's only CPU slot (2026-11-23).
    pub fn uses_full_hw_pipeline(
        &self,
        plan: &TranscodePlan,
        source_codec: Option<&str>,
        source_profile: Option<&str>,
    ) -> bool {
        use crate::plan::VideoOp;
        let codec_lc = source_codec.map(str::to_ascii_lowercase);
        // Intel has no fixed-function decode for 10-bit AVC. With VAAPI output
        // forced there is no software fallback, so profiles such as High 10 must
        // stay on the CPU-decode path.
        let h264_10bit = matches!(codec_lc.as_deref(), Some("h264" | "avc" | "avc1"))
            && source_profile.is_some_and(|p| p.to_ascii_lowercase().contains("10"));
        // AV1/VP9 HDR tone-map does NOT ride the full-HW VAAPI-decode pipeline: its
        // surfaces can't hwmap to Vulkan for libplacebo, so it CPU-decodes and
        // hwuploads (see args.rs `cpu_vulkan_tonemap`). Only hevc/h264 surfaces map
        // to Vulkan, so only they (plus non-tone-map plans) are full-HW here.
        let vulkan_hwmap_safe = matches!(
            codec_lc.as_deref(),
            None | Some("hevc" | "h265" | "h264" | "avc" | "avc1")
        );
        // The plain re-encode (H.264 or opt-in HEVC/AV1: one pipeline, only the
        // encoder differs) or the Dolby Vision libplacebo route.
        let (video_ok, needs_vulkan) = match plan {
            TranscodePlan::Transcode {
                video: VideoOp::EncodeDolbyVision { .. },
                ..
            } => (true, true),
            TranscodePlan::Transcode { video, .. } => match video.reencode() {
                Some(r) => (r.burn_subtitle_index.is_none(), r.tone_map),
                None => (false, false),
            },
            TranscodePlan::DirectPlay { .. } => (false, false),
        };
        self.vaapi_hw_decode
            && matches!(self.encoder, HwEncoder::Vaapi)
            && source_codec.is_some_and(is_vaapi_hw_decodable)
            && !h264_10bit
            && video_ok
            && (vulkan_hwmap_safe || !needs_vulkan)
    }
}

/// Supervisor-local child state. The `Child` lives HERE (on the supervisor's
/// stack), never in the session map — single ownership is what makes every
/// kill reach the real process.
enum ChildSlot {
    Running(Child),
    /// Clean EOF: segments kept for the player to drain; revivable by seek.
    Completed,
    /// ffmpeg was stopped because its segments did not reach the disk.
    ScratchFull,
    /// Unexpected exit or failed respawn: retried under [`MAX_RESTARTS`].
    Crashed,
}

/// Outcome of [`SessionManager::respawn`].
enum Respawn {
    Ok(Child),
    /// Spawn failed; the session still exists (the restart cap will bound retries).
    Failed,
    /// The session was removed while respawning; nothing left to supervise.
    Gone,
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod rendition_name_props;
